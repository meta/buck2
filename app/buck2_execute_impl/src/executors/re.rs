/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::future::Future;
use std::ops::ControlFlow;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use buck2_core::execution_types::executor_config::MetaInternalExtraParams;
use buck2_core::execution_types::executor_config::ReGangWorker;
use buck2_core::execution_types::executor_config::RemoteExecutorDependency;
use buck2_core::execution_types::executor_config::RemoteExecutorUseCase;
use buck2_core::execution_types::revision::LazyVcsRevision;
use buck2_core::fs::artifact_path_resolver::ArtifactFs;
use buck2_core::fs::project::ProjectRoot;
use buck2_core::fs::project_rel_path::ProjectRelativePath;
use buck2_core::soft_error_or_panic;
use buck2_events::dispatch::span_async;
use buck2_execute::digest_config::DigestConfig;
use buck2_execute::execute::action_digest::ActionDigest;
use buck2_execute::execute::blobs::ActionBlobs;
use buck2_execute::execute::kind::CommandExecutionKind;
use buck2_execute::execute::kind::RemoteCommandExecutionDetails;
use buck2_execute::execute::kind::RemoteExecutionOrigin;
use buck2_execute::execute::manager::CommandExecutionManager;
use buck2_execute::execute::manager::CommandExecutionManagerExt;
use buck2_execute::execute::output::CommandStdStreams;
use buck2_execute::execute::prepared::PreparedAction;
use buck2_execute::execute::prepared::PreparedCommand;
use buck2_execute::execute::prepared::PreparedCommandExecutor;
use buck2_execute::execute::request::CommandExecutionPaths;
use buck2_execute::execute::request::CommandExecutionRequest;
use buck2_execute::execute::request::ExecutorPreference;
use buck2_execute::execute::result::CommandCancellationReason;
use buck2_execute::execute::result::CommandExecutionErrorType;
use buck2_execute::execute::result::CommandExecutionMetadata;
use buck2_execute::execute::result::CommandExecutionResult;
use buck2_execute::knobs::ExecutorGlobalKnobs;
use buck2_execute::materialize::materializer::Materializer;
use buck2_execute::re::action_identity::ReActionIdentity;
use buck2_execute::re::client::CancellationReason;
use buck2_execute::re::client::ExecuteResponseOrCancelled;
use buck2_execute::re::error::RemoteExecutionError;
use buck2_execute::re::error::get_re_error_tag;
use buck2_execute::re::error::missing_input_blobs;
use buck2_execute::re::manager::ManagedRemoteExecutionClient;
use buck2_execute::re::output_trees_download_config::OutputTreesDownloadConfig;
use buck2_execute::re::remote_action_result::ExecuteResponseWithQueueStats;
use buck2_execute::re::remote_action_result::RemoteActionResult;
use buck2_hash::BuckMutInsertionMap;
use buck2_util::time_span::AnchoredTimeSpanBuilder;
use buck2_util::time_span::TimeSpan;
use dice_futures::cancellation::CancellationContext;
use dupe::Dupe;
use futures::FutureExt;
use itertools::Either;
use remote_execution as RE;
use remote_execution::TCode;
use remote_execution::TCodeReasonGroup;
use remote_execution::TDigest;
use tracing::info;

use crate::re::download::DownloadResult;
use crate::re::download::download_action_results;
use crate::re::paranoid_download::ParanoidDownloader;
use crate::storage_resource_exhausted::is_storage_resource_exhausted;

#[derive(Debug, buck2_error::Error)]
pub enum RemoteExecutorError {
    #[error("Trying to execute a `local_only = True` action on remote executor")]
    #[buck2(input)]
    LocalOnlyAction,
}

pub struct ReExecutor {
    pub artifact_fs: ArtifactFs,
    pub project_fs: ProjectRoot,
    pub revision: Arc<LazyVcsRevision>,
    pub materializer: Arc<dyn Materializer>,
    pub re_client: ManagedRemoteExecutionClient,
    /// For what the executor materializes; the RE request itself runs under `re_client`'s.
    pub invocation_re_use_case: RemoteExecutorUseCase,
    pub re_action_key: Option<String>,
    pub knobs: ExecutorGlobalKnobs,
    pub skip_cache_read: bool,
    pub skip_cache_write: bool,
    pub re_max_queue_time: Option<Duration>,
    pub re_resource_units: Option<i64>,
    pub paranoid: Option<ParanoidDownloader>,
    pub materialize_failed_inputs: bool,
    pub materialize_failed_outputs: bool,
    pub dependencies: Vec<RemoteExecutorDependency>,
    pub gang_workers: Vec<ReGangWorker>,
    pub output_trees_download_config: OutputTreesDownloadConfig,
    pub priority: Option<i32>,
}

impl ReExecutor {
    async fn upload(
        &self,
        manager: CommandExecutionManager,
        identity: &ReActionIdentity<'_>,
        blobs: &ActionBlobs,
        paths: &CommandExecutionPaths,
    ) -> ControlFlow<CommandExecutionResult, CommandExecutionManager> {
        let re_client = &self.re_client;

        let upload_response = span_async(buck2_data::ReUploadStart {}, async move {
            let res = re_client
                .upload(
                    &self.project_fs,
                    self.materializer.as_ref(),
                    blobs,
                    ProjectRelativePath::empty(),
                    paths.input_directory(),
                    Some(identity),
                )
                .await;
            match res {
                Ok(stats) => (Ok(()), stats.to_proto()),
                Err(e) => (Err(e), buck2_data::ReUploadEnd::default()),
            }
        })
        .await;

        match upload_response {
            Ok(()) => ControlFlow::Continue(manager),
            Err(e) => ControlFlow::Break(upload_error(manager, e)),
        }
    }

    /// Uploads again the blobs that the server said it does not have when it failed to execute
    /// the action with `error`: those of `digests` that the action's inputs, or else the inputs
    /// of its worker tool, refer to. A blob that neither refers to cannot be uploaded, and fails
    /// the action.
    async fn reupload(
        &self,
        manager: CommandExecutionManager,
        identity: &ReActionIdentity<'_>,
        inputs: [Option<(&ActionBlobs, &CommandExecutionPaths)>; 2],
        digests: Vec<TDigest>,
        error: buck2_error::Error,
    ) -> ControlFlow<CommandExecutionResult, CommandExecutionManager> {
        tracing::warn!(
            "Uploading {} blob(s) again that the server does not have: {:#}",
            digests.len(),
            error
        );
        let mut unknown = digests;
        for (blobs, paths) in inputs.into_iter().flatten() {
            if unknown.is_empty() {
                break;
            }
            let re_client = &self.re_client;
            let pending = &unknown;
            let upload_response = span_async(buck2_data::ReUploadStart {}, async move {
                let res = re_client
                    .reupload(
                        &self.project_fs,
                        self.materializer.as_ref(),
                        blobs,
                        ProjectRelativePath::empty(),
                        paths.input_directory(),
                        Some(identity),
                        pending,
                    )
                    .await;
                match res {
                    Ok((stats, rest)) => (Ok(rest), stats.to_proto()),
                    Err(e) => (Err(e), buck2_data::ReUploadEnd::default()),
                }
            })
            .await;
            match upload_response {
                Ok(rest) => unknown = rest,
                Err(e) => return ControlFlow::Break(upload_error(manager, e)),
            }
        }
        if !unknown.is_empty() {
            return ControlFlow::Break(
                manager.error("remote_missing_inputs", cannot_reupload(error, &unknown)),
            );
        }
        ControlFlow::Continue(manager)
    }

    async fn re_execute<'a>(
        &self,
        mut manager: CommandExecutionManager,
        identity: &ReActionIdentity<'_>,
        request: &CommandExecutionRequest,
        action_digest: &ActionDigest,
        digest_config: DigestConfig,
        platform: &RE::Platform,
        dependencies: impl IntoIterator<Item = &'a RemoteExecutorDependency>,
        re_gang_workers: &[buck2_core::execution_types::executor_config::ReGangWorker],
        meta_internal_extra_params: &MetaInternalExtraParams,
        worker_tool_action_digest: Option<ActionDigest>,
        reuploads: usize,
    ) -> ControlFlow<CommandExecutionResult, Attempt> {
        info!(
            "RE command line:\n```\n$ {}\n```\n for action `{}`",
            request.all_args_str(),
            action_digest,
        );

        let execute_response_fut = self.re_client.execute(
            action_digest.dupe(),
            platform,
            dependencies,
            re_gang_workers,
            identity,
            &mut manager,
            self.skip_cache_read || request.induced_cache_miss(),
            self.skip_cache_write,
            self.re_max_queue_time,
            self.re_resource_units,
            &self.knobs,
            meta_internal_extra_params,
            worker_tool_action_digest,
            self.priority,
        );

        let execute_response =
            if let Some(timeout) = buck2_common::self_test_timeout::maybe_cap_timeout(None) {
                match tokio::time::timeout(timeout, execute_response_fut).await {
                    Ok(resp) => resp,
                    Err(_) => {
                        return ControlFlow::Break(manager.error(
                            "re_timeout_exceeded",
                            buck2_error::buck2_error!(
                                buck2_error::ErrorTag::Tier0,
                                "Command {} exceeded its timeout (timeout was {}s)",
                                &identity.action_key,
                                timeout.as_secs(),
                            ),
                        ));
                    }
                }
            } else {
                execute_response_fut.await
            };

        let remote_details = RemoteCommandExecutionDetails::new(
            action_digest.dupe(),
            None,
            self.re_client.get_session_id().await.ok(),
            self.re_client.use_case,
            platform,
            worker_tool_action_digest.is_some(),
        );

        let response = match execute_response {
            Ok(ExecuteResponseOrCancelled::Response(result)) => result,
            Ok(ExecuteResponseOrCancelled::Cancelled(cancelled, queue_stats, _)) => {
                let reason =
                    cancelled
                        .reason
                        .map_or(
                            CommandCancellationReason::NotSpecified,
                            |reason| match reason {
                                CancellationReason::NotSpecified => {
                                    CommandCancellationReason::NotSpecified
                                }
                                CancellationReason::ReQueueTimeout => {
                                    CommandCancellationReason::ReQueueTimeout
                                }
                            },
                        );
                return ControlFlow::Break(manager.cancel(
                    CommandExecutionKind::Remote {
                        details: remote_details,
                        queue_time: queue_stats.cumulative_queue_duration,
                        materialized_inputs_for_failed: None,
                        materialized_outputs_for_failed_actions: None,
                        origin: RemoteExecutionOrigin::Executed,
                        re_worker: None,
                    },
                    reason,
                    CommandExecutionMetadata {
                        queue_duration: Some(queue_stats.cumulative_queue_duration),
                        ..CommandExecutionMetadata::empty(TimeSpan::empty_now())
                    },
                ));
            }
            Err(e) => {
                if is_re_queue_full(&e) {
                    return ControlFlow::Break(manager.cancel(
                        CommandExecutionKind::Remote {
                            details: remote_details,
                            queue_time: Duration::ZERO,
                            materialized_inputs_for_failed: None,
                            materialized_outputs_for_failed_actions: None,
                            origin: RemoteExecutionOrigin::Executed,
                            re_worker: None,
                        },
                        CommandCancellationReason::ReQueueTimeout,
                        CommandExecutionMetadata::empty(TimeSpan::empty_now()),
                    ));
                }
                return match reupload_or_fail(e, reuploads) {
                    Ok(Reupload { digests, error }) => ControlFlow::Continue(Attempt::Reupload {
                        manager,
                        digests,
                        error,
                    }),
                    Err(e) => ControlFlow::Break(manager.error("remote_call_error", e)),
                };
            }
        };

        let execution_kind = response.execution_kind(remote_details);
        let manager = manager.with_execution_kind(execution_kind.clone());
        let additional_message = if response.execute_response.status.message.is_empty() {
            None
        } else {
            Some(response.execute_response.status.message.clone())
        };

        if response.execute_response.status.code != TCode::OK {
            let res = if let Some(out) = as_missing_outputs_error(&response.execute_response.status)
            {
                // TODO: Add a dedicated report variant for this.
                // NOTE: We don't get stdout / stderr from RE when this happens, so the best we can
                // do here is just pass on the error.
                manager.failure(
                    execution_kind,
                    BuckMutInsertionMap::default(),
                    CommandStdStreams::Local {
                        stdout: Vec::new(),
                        stderr: out.to_owned().into(),
                    },
                    // We also don't get this output so don't put trash in here.
                    None,
                    CommandExecutionMetadata::empty(TimeSpan::empty_now()),
                    additional_message,
                    false,
                )
            } else if let Some(timeout) =
                enforced_timeout(&response.execute_response.status, request.timeout())
            {
                manager.timeout(
                    execution_kind,
                    BuckMutInsertionMap::default(),
                    timeout,
                    CommandStdStreams::Remote(response.std_streams(&self.re_client, digest_config)),
                    // `measure_returned_attempt` fills in the attempt's interval.
                    CommandExecutionMetadata::from_re_timing(
                        response.timing(),
                        None,
                        TimeSpan::empty_now(),
                    ),
                    additional_message,
                )
            } else {
                let error_type = if is_storage_resource_exhausted(&response.execute_response.status)
                {
                    CommandExecutionErrorType::StorageResourceExhausted
                } else {
                    CommandExecutionErrorType::Other
                };
                manager.error_classified(
                    "remote_exec_error",
                    ReErrorWrapper {
                        action_digest: action_digest.dupe(),
                        inner: response.execute_response.status,
                    },
                    error_type,
                )
            };

            return ControlFlow::Break(res);
        }

        if let Some(timeout) = request.timeout() {
            let execution_time = response.timing().execution_time;

            if execution_time > timeout {
                soft_error_or_panic!(
                    "re_timeout_exceeded",
                    buck2_error::buck2_error!(
                        buck2_error::ErrorTag::Tier0,
                        "Command {} exceeded its timeout (ran for {}s, timeout was {}s)",
                        &identity.action_key,
                        execution_time.as_secs(),
                        timeout.as_secs(),
                    )
                );
            }
        }

        ControlFlow::Continue(Attempt::Done(manager, response))
    }
}

#[async_trait]
impl PreparedCommandExecutor for ReExecutor {
    async fn exec_cmd(
        &self,
        command: &PreparedCommand<'_, '_>,
        manager: CommandExecutionManager,
        cancellations: &CancellationContext,
    ) -> CommandExecutionResult {
        self.exec_cmd_impl(command, manager, cancellations).await
    }

    fn is_local_execution_possible(&self, _executor_preference: ExecutorPreference) -> bool {
        false
    }
}

impl ReExecutor {
    /// The body of `exec_cmd`, as an inherent method so that its future's size can be asserted.
    async fn exec_cmd_impl(
        &self,
        command: &PreparedCommand<'_, '_>,
        manager: CommandExecutionManager,
        cancellations: &CancellationContext,
    ) -> CommandExecutionResult {
        let PreparedCommand {
            request,
            target,
            prepared_action:
                PreparedAction {
                    action_and_blobs,
                    platform,
                    remote_execution_dependencies,
                    re_gang_workers,
                    worker_tool_init_action,
                    network_access: _,
                },
            digest_config,
        } = command;

        let details = RemoteCommandExecutionDetails::new(
            command.prepared_action.digest(),
            command.request.remote_dep_file_key,
            self.re_client.get_session_id().await.ok(),
            self.re_client.use_case,
            platform,
            request.remote_worker().is_some() && worker_tool_init_action.is_some(),
        );
        let manager = manager.with_execution_kind(CommandExecutionKind::Remote {
            details: details.clone(),
            queue_time: Duration::ZERO,
            materialized_inputs_for_failed: None,
            materialized_outputs_for_failed_actions: None,
            origin: RemoteExecutionOrigin::Executed,
            re_worker: None,
        });

        if command.request.executor_preference().requires_local() {
            return ControlFlow::Break(
                manager.error("remote_prepare", RemoteExecutorError::LocalOnlyAction),
            )?;
        }

        let identity =
            ReActionIdentity::new(*target, self.re_action_key.as_deref(), request.paths());

        // TODO(bobyf, torozco): remote execution probably needs to explicitly handle cancellations
        let manager = self
            .upload(manager, &identity, &action_and_blobs.blobs, request.paths())
            .await?;

        let manager = if let (Some(worker), Some(worker_tool_init_action)) =
            (request.remote_worker(), worker_tool_init_action)
        {
            self.upload(
                manager,
                &identity,
                &worker_tool_init_action.blobs,
                &worker.input_paths,
            )
            .await?
        } else {
            manager
        };
        let worker_tool_action_digest = worker_tool_init_action.clone().map(|w| w.action);

        let execution_time = TimeSpan::start_now_with_wall_time();

        let re_gang_workers: Vec<_> = self
            .gang_workers
            .iter()
            .chain(re_gang_workers.iter())
            .cloned()
            .collect();
        let remote_execution_dependencies = self
            .dependencies
            .iter()
            .chain(remote_execution_dependencies.iter());
        // Avoid starting a VCS subprocess unless interpolation requires it. `re_execute` borrows
        // its dependencies, so keep any interpolated clones alive until that call completes.
        let resolved_remote_execution_dependencies = if remote_execution_dependencies
            .clone()
            .any(RemoteExecutorDependency::requires_revision)
        {
            let revision = self.revision.get().await;
            Some(
                remote_execution_dependencies
                    .clone()
                    .map(|dependency| dependency.with_revision(revision))
                    .collect::<Vec<_>>(),
            )
        } else {
            None
        };
        let remote_execution_dependencies = match &resolved_remote_execution_dependencies {
            Some(dependencies) => Either::Left(dependencies.iter()),
            None => Either::Right(remote_execution_dependencies),
        };

        let worker_inputs = match (request.remote_worker(), worker_tool_init_action) {
            (Some(worker), Some(init)) => Some((&init.blobs, &worker.input_paths)),
            _ => None,
        };
        let mut manager = manager;
        let mut reuploads = 0;
        let (manager, response) = loop {
            let attempt = measure_returned_attempt(
                execution_time,
                self.re_execute(
                    manager,
                    &identity,
                    request,
                    &action_and_blobs.action,
                    *digest_config,
                    platform,
                    remote_execution_dependencies.clone(),
                    &re_gang_workers,
                    command.request.meta_internal_extra_params(),
                    worker_tool_action_digest.dupe(),
                    reuploads,
                ),
            )
            .await?;
            match attempt {
                Attempt::Done(manager, response) => break (manager, response),
                Attempt::Reupload {
                    manager: attempted,
                    digests,
                    error,
                } => {
                    reuploads += 1;
                    let inputs = [
                        Some((&action_and_blobs.blobs, request.paths())),
                        worker_inputs,
                    ];
                    manager = self
                        .reupload(attempted, &identity, inputs, digests, error)
                        .boxed()
                        .await?;
                }
            }
        };

        let exit_code = response.execute_response.action_result.exit_code;
        let additional_message = if response.execute_response.status.message.is_empty() {
            None
        } else {
            Some(response.execute_response.status.message.clone())
        };

        let res = download_action_results(
            request,
            execution_time,
            &*self.materializer,
            &self.re_client,
            self.invocation_re_use_case,
            *digest_config,
            manager,
            &identity,
            buck2_data::ReStage {
                stage: Some(buck2_data::ReDownload {}.into()),
            }
            .into(),
            request.paths(),
            request.outputs(),
            details,
            &response,
            self.paranoid.as_ref(),
            cancellations,
            exit_code,
            &self.artifact_fs,
            self.materialize_failed_inputs,
            self.materialize_failed_outputs,
            additional_message,
            &self.output_trees_download_config,
        )
        .boxed()
        .await;

        let DownloadResult::Result(mut res) = res;
        res.action_result = Some(response.execute_response.action_result);

        res
    }
}

#[cfg(fbcode_build)] // Relies on fbcode future sizes
buck2_util::size_assert::words_of_async_fn_future!(ReExecutor::exec_cmd_impl, (_, _, _, _), ~1005);

/// Gives any result that ends the attempt early (cancellation, timeout, RPC failure) the client
/// interval since `execution_time` started, the same start a successful execution reports once
/// its outputs are downloaded.
fn measure_returned_attempt<T>(
    execution_time: AnchoredTimeSpanBuilder,
    attempt: impl Future<Output = ControlFlow<CommandExecutionResult, T>>,
) -> impl Future<Output = ControlFlow<CommandExecutionResult, T>> {
    attempt.map(move |attempt| match attempt {
        ControlFlow::Break(mut result) => {
            result.report.timing.client_start_time = Some(execution_time.start_time());
            result.report.timing.time_span = execution_time.end_now();
            ControlFlow::Break(result)
        }
        ControlFlow::Continue(value) => ControlFlow::Continue(value),
    })
}

#[derive(buck2_error::Error, Debug)]
#[error(
    "action_digest={}, re_code={}, re_message={}",
    action_digest,
    inner.code,
    inner.message
)]
#[buck2(tag = get_re_error_tag(&inner.code))]
struct ReErrorWrapper {
    action_digest: ActionDigest,
    inner: remote_execution::TStatus,
}

fn as_missing_outputs_error(err: &remote_execution::TStatus) -> Option<&str> {
    // A dedicated error code would be better for this :(
    if err.message.contains("OUTMISS") {
        Some(&err.message)
    } else {
        None
    }
}

/// The timeout RE enforced when it stopped the action for running too long, or `None` if the
/// status is not an action timeout or we requested no timeout (then the status is an error).
///
/// RE reports a timeout the worker enforced as "Execution timed out: …", and that timeout is the
/// one we requested. An action that outlived the platform's maximum action timeout, which caps the
/// timeout we request, is reported as "… did not complete within max action timeout of N seconds",
/// and the timeout enforced was the lower of the two.
fn enforced_timeout(
    status: &remote_execution::TStatus,
    requested: Option<Duration>,
) -> Option<Duration> {
    #[cfg(fbcode_build)]
    {
        const PLATFORM_MAX_PREFIX: &str = "did not complete within max action timeout of ";

        let requested = requested?;
        // Not ideal, but DEADLINE_EXCEEDED will show up if you e.g. timeout connecting to RE, so we
        // need to actually match on the message :(
        if status.code != TCode::DEADLINE_EXCEEDED {
            return None;
        }
        if status.message.contains("Execution timed out") {
            return Some(requested);
        }
        let (_, after) = status.message.split_once(PLATFORM_MAX_PREFIX)?;
        let platform_max = after
            .split(|c: char| !c.is_ascii_digit())
            .next()
            .and_then(|secs| secs.parse::<u64>().ok())
            .map(Duration::from_secs);
        Some(platform_max.map_or(requested, |max| max.min(requested)))
    }

    #[cfg(not(fbcode_build))]
    {
        // Not obvious what this looks like in the GRPC API.
        let _ignored = (status, requested);
        None
    }
}

/// How an execution that was not cut short went.
#[allow(clippy::large_enum_variant)] // One per execution, and moved straight out of.
enum Attempt {
    Done(CommandExecutionManager, ExecuteResponseWithQueueStats),
    /// The server does not have blobs that the action needs, and executing it again after
    /// uploading them can succeed.
    Reupload {
        manager: CommandExecutionManager,
        digests: Vec<TDigest>,
        error: buck2_error::Error,
    },
}

/// How many times one action uploads again the blobs that a server said it does not have, and is
/// executed again. A server that is still missing blobs after that keeps losing them, and the
/// action fails.
const MAX_REUPLOADS: usize = 2;

/// Blobs to upload before executing an action again, and the error that named them.
#[derive(Debug)]
struct Reupload {
    digests: Vec<TDigest>,
    error: buck2_error::Error,
}

/// What to do after an execution failed with `error`, when the action's blobs were uploaded
/// again `reuploads` times already: upload the blobs the server named as missing, or fail.
fn reupload_or_fail(
    error: buck2_error::Error,
    reuploads: usize,
) -> Result<Reupload, buck2_error::Error> {
    let Some(digests) = missing_input_blobs(&error) else {
        return Err(error);
    };
    if reuploads >= MAX_REUPLOADS {
        return Err(error.context(format!(
            "The server still does not have blobs the action needs after they were uploaded \
             again {reuploads} time(s)"
        )));
    }
    Ok(Reupload { digests, error })
}

/// The error of an action whose server said it does not have blobs that the action does not
/// refer to, so that the client cannot upload them.
fn cannot_reupload(error: buck2_error::Error, unknown: &[TDigest]) -> buck2_error::Error {
    let unknown: Vec<String> = unknown.iter().map(|digest| digest.to_string()).collect();
    error.context(format!(
        "The server does not have blob(s) that the action does not refer to, so they cannot be \
         uploaded: {}",
        unknown.join(" ")
    ))
}

fn upload_error(manager: CommandExecutionManager, e: buck2_error::Error) -> CommandExecutionResult {
    let is_storage_resource_exhausted = e
        .find_typed_context::<RemoteExecutionError>()
        .is_some_and(|re_client_error| is_storage_resource_exhausted(re_client_error.as_ref()));
    let error_type = if is_storage_resource_exhausted {
        CommandExecutionErrorType::StorageResourceExhausted
    } else {
        CommandExecutionErrorType::Other
    };
    manager.error_classified("remote_upload_error", e, error_type)
}

fn is_re_queue_full(e: &buck2_error::Error) -> bool {
    #[cfg(all(fbcode_build, target_os = "linux"))]
    let enabled = justknobs::eval(
        "buck2/remote_execution:re_queue_full_as_cancelled",
        None,
        None,
    )
    .unwrap_or(false);

    #[cfg(not(all(fbcode_build, target_os = "linux")))]
    let enabled = true;

    if !enabled {
        return false;
    }

    e.find_typed_context::<RemoteExecutionError>()
        .is_some_and(|re_err| re_err.group == TCodeReasonGroup::USER_QUEUE_FULL)
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use buck2_build_signals::env::WaitingData;
    use buck2_common::cas_digest::CasDigest;
    use buck2_common::liveliness_observer::LivelinessGuard;
    use buck2_data::local_command::EnvironmentRule;
    use buck2_error::ErrorTag;
    use buck2_events::dispatch::EventDispatcher;
    use buck2_execute::execute::claim::MutexClaimManager;
    use buck2_execute::execute::result::CommandExecutionStatus;
    use buck2_execute::re::error::MissingInputBlobs;
    use buck2_execute::re::error::test_re_error;

    use super::*;

    fn manager() -> CommandExecutionManager {
        let (observer, guard) = LivelinessGuard::create();
        guard.forget();
        CommandExecutionManager::new(
            Box::new(MutexClaimManager::new()),
            EventDispatcher::null(),
            observer,
            WaitingData::new(),
        )
    }

    #[tokio::test]
    async fn test_early_results_get_the_attempt_interval() {
        let before = SystemTime::now();
        let result = measure_returned_attempt(TimeSpan::start_now_with_wall_time(), async {
            tokio::time::sleep(Duration::from_millis(5)).await;
            ControlFlow::<_, ()>::Break(manager().cancel(
                CommandExecutionKind::Local {
                    digest: CasDigest::new_blake3([0; 32], 0),
                    command: Vec::new(),
                    env: Default::default(),
                    working_directory: Default::default(),
                    environment_rule: EnvironmentRule::Unspecified,
                },
                CommandCancellationReason::ReQueueTimeout,
                CommandExecutionMetadata::empty(TimeSpan::empty_now()),
            ))
        })
        .await
        .break_value()
        .unwrap();
        assert!(matches!(
            result.report.status,
            CommandExecutionStatus::Cancelled { .. }
        ));
        let timing = result.report.timing;
        assert!(timing.client_start_time.unwrap() >= before);
        assert!(
            timing.time_span.duration() >= Duration::from_millis(5),
            "covers the attempt"
        );
    }

    #[tokio::test]
    async fn test_successful_attempts_pass_through() {
        assert_eq!(
            measure_returned_attempt(TimeSpan::start_now_with_wall_time(), async {
                ControlFlow::<CommandExecutionResult, _>::Continue(42)
            })
            .await
            .continue_value(),
            Some(42),
        );
    }

    fn digest(hash: &str) -> TDigest {
        TDigest {
            hash: hash.to_owned(),
            size_in_bytes: 3,
            ..Default::default()
        }
    }

    /// The error of an execution whose server says it does not have `digests`.
    fn missing_inputs(digests: &[TDigest]) -> buck2_error::Error {
        test_re_error("Inputs are not in the CAS", TCode::FAILED_PRECONDITION).context(
            MissingInputBlobs {
                digests: digests.to_vec(),
            },
        )
    }

    #[test]
    fn test_blobs_the_server_does_not_have_are_uploaded_again_a_bounded_number_of_times() {
        let digests = [digest("aa"), digest("bb")];
        for reuploads in 0..MAX_REUPLOADS {
            let reupload = reupload_or_fail(missing_inputs(&digests), reuploads).unwrap();
            assert_eq!(reupload.digests, digests);
            assert!(reupload.error.has_tag(ErrorTag::ReFailedPrecondition));
        }

        let error = reupload_or_fail(missing_inputs(&digests), MAX_REUPLOADS).unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains(
                "The server still does not have blobs the action needs after they were uploaded \
                 again 2 time(s)"
            ),
            "{message}"
        );
        assert!(message.contains("Inputs are not in the CAS"), "{message}");
        assert!(error.has_tag(ErrorTag::ReFailedPrecondition));
    }

    #[test]
    fn test_an_execution_error_that_names_no_missing_blob_is_not_retried() {
        let error = test_re_error("Injected error", TCode::FAILED_PRECONDITION);
        let message = format!("{error:#}");
        let error = reupload_or_fail(error, 0).unwrap_err();
        assert_eq!(format!("{error:#}"), message);
    }

    #[test]
    fn test_a_blob_the_action_does_not_refer_to_is_named_in_the_error() {
        let error = cannot_reupload(missing_inputs(&[digest("aa")]), &[digest("aa")]);
        let message = format!("{error:#}");
        assert!(
            message.contains(
                "The server does not have blob(s) that the action does not refer to, so they \
                 cannot be uploaded: aa:3"
            ),
            "{message}"
        );
        assert!(message.contains("Inputs are not in the CAS"), "{message}");
    }

    #[cfg(fbcode_build)]
    #[test]
    fn test_enforced_timeout() {
        let status = |code, message: &str| remote_execution::TStatus {
            code,
            message: message.to_owned(),
            ..Default::default()
        };
        let secs = Duration::from_secs;
        let worker = status(
            TCode::DEADLINE_EXCEEDED,
            "Execution timed out: Action timeout of 60s was reached",
        );
        let platform_max = status(
            TCode::DEADLINE_EXCEEDED,
            "Action execution at worker [::1]:19906 did not complete within max action timeout of 3600 seconds",
        );

        assert_eq!(
            enforced_timeout(&worker, Some(secs(60))),
            Some(secs(60)),
            "the worker enforced the requested timeout"
        );
        assert_eq!(
            enforced_timeout(&platform_max, Some(secs(4200))),
            Some(secs(3600)),
            "the platform's 3600s maximum cut short the 4200s we asked for"
        );
        assert_eq!(
            enforced_timeout(&platform_max, Some(secs(600))),
            Some(secs(600)),
            "the platform maximum never reports more than the timeout we asked for"
        );
        assert_eq!(
            enforced_timeout(
                &status(
                    TCode::DEADLINE_EXCEEDED,
                    "did not complete within max action timeout of an hour",
                ),
                Some(secs(4200)),
            ),
            Some(secs(4200)),
            "an unreadable maximum falls back to the timeout we asked for"
        );
        assert_eq!(
            enforced_timeout(&platform_max, None),
            None,
            "without a requested timeout the status stays an error"
        );
        assert_eq!(
            enforced_timeout(
                &status(
                    TCode::DEADLINE_EXCEEDED,
                    "Deadline exceeded while connecting to RE"
                ),
                Some(secs(60)),
            ),
            None,
            "a deadline on the RE call itself is not an action timeout"
        );
        assert_eq!(
            enforced_timeout(
                &status(
                    TCode::UNAVAILABLE,
                    "Execution timed out: Action timeout of 60s was reached"
                ),
                Some(secs(60)),
            ),
            None,
            "only DEADLINE_EXCEEDED statuses are timeouts"
        );
    }
}
