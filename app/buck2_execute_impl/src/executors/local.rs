/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::any::Any;
use std::borrow::Cow;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::ops::ControlFlow;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;

use allocative::Allocative;
use async_trait::async_trait;
use buck2_build_signals::env::WaitingCategory;
use buck2_common::file_ops::metadata::FileDigestConfig;
use buck2_common::file_ops::metadata::FileMetadata;
use buck2_common::liveliness_observer::LivelinessObserver;
use buck2_common::liveliness_observer::LivelinessObserverExt;
use buck2_common::liveliness_observer::NoopLivelinessObserver;
use buck2_common::local_resource_state::LocalResourceHolder;
use buck2_core::content_hash::ContentBasedPathHash;
use buck2_core::execution_types::executor_config::RemoteExecutorUseCase;
use buck2_core::fs::artifact_path_resolver::ArtifactFs;
use buck2_core::fs::project_rel_path::ProjectRelativePath;
use buck2_core::fs::project_rel_path::ProjectRelativePathBuf;
use buck2_core::soft_error_or_panic;
use buck2_core::tag_error;
use buck2_core::tag_result;
use buck2_data::local_command::EnvironmentRule;
use buck2_error::BuckErrorContext;
use buck2_error::BuckErrorOptionContext;
use buck2_error::buck2_error;
use buck2_events::daemon_id::DaemonId;
use buck2_events::dispatch::EventDispatcher;
use buck2_events::dispatch::get_dispatcher_opt;
use buck2_execute::artifact_utils::ArtifactValueBuilder;
use buck2_execute::artifact_value::ArtifactValue;
use buck2_execute::digest_config::DigestConfig;
use buck2_execute::directory::INTERNER;
use buck2_execute::directory::extract_artifact_value;
use buck2_execute::directory::insert_entry;
use buck2_execute::entry::HashingInfo;
use buck2_execute::entry::build_entry_from_disk;
use buck2_execute::execute::action_digest::ActionDigest;
use buck2_execute::execute::blocking::BlockingExecutor;
use buck2_execute::execute::clean_output_paths::CleanOutputPaths;
use buck2_execute::execute::environment_inheritance::EnvironmentInheritance;
use buck2_execute::execute::executor_stage_async;
use buck2_execute::execute::inputs_directory::inputs_directory;
use buck2_execute::execute::kind::CommandExecutionKind;
use buck2_execute::execute::manager::CommandExecutionManager;
use buck2_execute::execute::manager::CommandExecutionManagerExt;
use buck2_execute::execute::manager::CommandExecutionManagerWithClaim;
use buck2_execute::execute::output::CommandStdStreams;
use buck2_execute::execute::prepared::PreparedCommand;
use buck2_execute::execute::prepared::PreparedCommandExecutor;
use buck2_execute::execute::request::CommandExecutionInput;
use buck2_execute::execute::request::CommandExecutionOutput;
use buck2_execute::execute::request::CommandExecutionOutputRef;
use buck2_execute::execute::request::CommandExecutionRequest;
use buck2_execute::execute::request::ExecutorPreference;
use buck2_execute::execute::request::NetworkAccess;
use buck2_execute::execute::request::validate_mapped_entry;
use buck2_execute::execute::result::CommandCancellationReason;
use buck2_execute::execute::result::CommandExecutionMetadata;
use buck2_execute::execute::result::CommandExecutionResult;
use buck2_execute::incremental_state::IncrementalRecord;
use buck2_execute::incremental_state::IncrementalStore;
use buck2_execute::incremental_state::RecordedOutput;
use buck2_execute::incremental_state::recorded_values;
use buck2_execute::knobs::ExecutorGlobalKnobs;
use buck2_execute::materialize::materializer::DeclareArtifactPayload;
use buck2_execute::materialize::materializer::MaterializationError;
use buck2_execute::materialize::materializer::MaterializationPurpose;
use buck2_execute::materialize::materializer::MaterializeRequest;
use buck2_execute::materialize::materializer::Materializer;
use buck2_execute::materialize::materializer::ReadLease;
use buck2_execute::materialize::materializer::WriteLease;
use buck2_execute_local::CommandResult;
use buck2_execute_local::DefaultKillProcess;
use buck2_execute_local::GatherOutputStatus;
use buck2_execute_local::decode_command_event_stream;
use buck2_execute_local::maybe_absolutize_exe;
use buck2_execute_local::spawn_command_and_stream_events;
use buck2_execute_local::status_decoder::DefaultStatusDecoder;
use buck2_fs::IoResultExt;
use buck2_fs::async_fs_util;
use buck2_fs::fs_util;
use buck2_fs::paths::abs_norm_path::AbsNormPathBuf;
use buck2_fs::paths::abs_path::AbsPath;
use buck2_fs::paths::forward_rel_path::ForwardRelativePath;
use buck2_hash::BuckMutInsertionMap;
use buck2_resource_control::ActionFreezeEvent;
use buck2_resource_control::ActionFreezeEventReceiver;
use buck2_resource_control::CommandType;
use buck2_resource_control::action_scene::ActionCgroupSession;
use buck2_resource_control::memory_tracker::MemoryTrackerHandle;
use buck2_resource_control::path::CgroupPathBuf;
use buck2_util::process::background_command;
use buck2_util::time_span::TimeSpan;
use derive_more::From;
use dice_futures::cancellation::CancellationContext;
use dice_futures::cancellation::CancellationObserver;
use dupe::Dupe;
use futures::future::Either;
use futures::future::FutureExt;
use futures::future::Shared;
use host_sharing::HostSharingBroker;
use host_sharing::HostSharingRequirements;
use host_sharing::host_sharing::HostSharingGuard;
use tokio_stream::wrappers::UnboundedReceiverStream;
use tracing::info;

use crate::executors::local::mapped::MappedAttempt;
use crate::executors::local::mapped::output_below;
use crate::executors::local::mapped::publish_output;
use crate::executors::worker::WorkerPool;
use crate::executors::worker::WorkerRequest;
use crate::sqlite::incremental_state_db::IncrementalDbState;

mod mapped;

#[derive(Debug, buck2_error::Error)]
#[buck2(input)]
enum LocalExecutionError {
    #[error("Args list was empty")]
    NoArgs,

    #[error("Trying to execute a remote-only action on a local executor")]
    RemoteOnlyAction,
}

struct LocalAttempt {
    time_span: TimeSpan,
    start_time: SystemTime,
    result: CommandResult,
    manager: CommandExecutionManagerWithClaim,
    mapped: Option<MappedAttempt>,
}

#[derive(Clone, Dupe, Allocative)]
pub enum ForkserverAccess {
    None,
    #[cfg(unix)]
    Client(buck2_forkserver::client::ForkserverClient),
}

#[derive(Clone)]
pub struct LocalExecutor {
    artifact_fs: ArtifactFs,
    materializer: Arc<dyn Materializer>,
    incremental_db_state: Arc<IncrementalDbState>,
    blocking_executor: Arc<dyn BlockingExecutor>,
    pub(crate) host_sharing_broker: Arc<HostSharingBroker>,
    root: AbsNormPathBuf,
    forkserver: ForkserverAccess,
    #[allow(unused)]
    knobs: ExecutorGlobalKnobs,
    worker_pool: Option<Arc<WorkerPool>>,
    memory_tracker: Option<MemoryTrackerHandle>,
    daemon_id: DaemonId,
    user_version: Option<String>,
    /// Identifies the tenant instance whose actions this executor runs.
    tenant_instance_id: String,
    /// Attributed with the CAS traffic that materializing this executor's inputs causes. The
    /// buck2 invocation's, not that of any RE work the action's configuration involves.
    invocation_re_use_case: RemoteExecutorUseCase,
}

impl LocalExecutor {
    pub fn new(
        artifact_fs: ArtifactFs,
        materializer: Arc<dyn Materializer>,
        incremental_db_state: Arc<IncrementalDbState>,
        blocking_executor: Arc<dyn BlockingExecutor>,
        host_sharing_broker: Arc<HostSharingBroker>,
        root: AbsNormPathBuf,
        forkserver: ForkserverAccess,
        knobs: ExecutorGlobalKnobs,
        worker_pool: Option<Arc<WorkerPool>>,
        memory_tracker: Option<MemoryTrackerHandle>,
        daemon_id: DaemonId,
        user_version: Option<String>,
        tenant_instance_id: String,
        invocation_re_use_case: RemoteExecutorUseCase,
    ) -> Self {
        Self {
            artifact_fs,
            materializer,
            incremental_db_state,
            blocking_executor,
            host_sharing_broker,
            root,
            forkserver,
            knobs,
            worker_pool,
            memory_tracker,
            daemon_id,
            user_version,
            tenant_instance_id,
            invocation_re_use_case,
        }
    }

    /// How to kill the command. Only tests get a grace period, and only when they time out. Tests
    /// that do not run in an action cgroup also get their detached descendants killed; an action
    /// cgroup's cleanup already covers those.
    fn kill_process(
        &self,
        request: &CommandExecutionRequest,
        has_cgroup: bool,
    ) -> DefaultKillProcess {
        let Some(policy) = request.test_kill_policy() else {
            return DefaultKillProcess::default();
        };
        DefaultKillProcess {
            graceful_shutdown_timeout_s: None,
            timeout_grace_period_s: policy
                .timeout_grace_period
                .map(|d| d.as_secs().try_into().unwrap_or(u32::MAX)),
            kill_detached_descendants: !has_cgroup && policy.kill_detached_processes,
        }
    }

    // Compiler gets confused (on the not(unix) branch only, weirdly) if you use an async fn.
    #[allow(clippy::manual_async_fn)]
    fn exec<'a>(
        &'a self,
        exe: &'a str,
        args: impl IntoIterator<Item = impl AsRef<OsStr> + Send> + Send + 'a,
        env: impl IntoIterator<Item = (impl AsRef<OsStr> + Send, impl AsRef<OsStr> + Send)> + Send + 'a,
        working_directory: &'a ProjectRelativePath,
        timeout: Option<Duration>,
        kill_process: DefaultKillProcess,
        launch_mode: LocalLaunchMode<'a>,
        liveliness_observer: impl LivelinessObserver + 'static,
        disable_miniperf: bool,
        cgroup: Option<CgroupPathBuf>,
        freeze_rx: impl ActionFreezeEventReceiver,
        network_access: Option<NetworkAccess>,
    ) -> impl futures::future::Future<Output = buck2_error::Result<CommandResult>> + Send + 'a {
        async move {
            let working_directory = self.root.join_cow(working_directory);

            let result = match &self.forkserver {
                #[cfg(unix)]
                ForkserverAccess::Client(forkserver) => {
                    unix::exec_via_forkserver(
                        forkserver,
                        exe,
                        args,
                        env,
                        &working_directory,
                        timeout,
                        kill_process,
                        launch_mode,
                        liveliness_observer,
                        self.knobs.enable_miniperf && !disable_miniperf,
                        cgroup,
                        freeze_rx,
                        network_access,
                    )
                    .await
                }
                ForkserverAccess::None => {
                    let _disable_miniperf = disable_miniperf;
                    let _network_access = network_access;
                    let program = if matches!(launch_mode, LocalLaunchMode::Mapped)
                        && !exe.contains(['/', '\\'])
                    {
                        Cow::Borrowed(Path::new(exe))
                    } else {
                        maybe_absolutize_exe(exe, &working_directory)?
                    };
                    let mut cmd = background_command(program.as_ref());
                    #[cfg(unix)]
                    if matches!(launch_mode, LocalLaunchMode::Mapped) {
                        cmd.arg0(exe);
                    }
                    cmd.current_dir(working_directory.as_path());
                    cmd.args(args);
                    launch_mode.apply_environment(&mut cmd, &working_directory, env);

                    let alive = liveliness_observer
                        .while_alive()
                        .map(|()| Ok(GatherOutputStatus::Cancelled));

                    let stream = spawn_command_and_stream_events(
                        cmd,
                        timeout,
                        alive,
                        DefaultStatusDecoder,
                        kill_process,
                        None,
                        true,
                        cgroup,
                        freeze_rx,
                    )
                    .await?;
                    decode_command_event_stream(stream).await
                }
                .with_buck_error_context(|| format!("Failed to gather output from command: {exe}")),
            }?;

            if !result.orphan_processes.is_empty() {
                buck2_events::dispatch::instant_event(buck2_data::OrphanProcessesKilled {
                    orphan_processes: result
                        .orphan_processes
                        .iter()
                        .map(|o| buck2_data::orphan_processes_killed::OrphanProcess {
                            pid: o.pid,
                            comm: o.comm.clone(),
                        })
                        .collect(),
                });
            }

            buck2_error::Ok(result)
        }
    }

    #[allow(clippy::result_large_err)]
    async fn exec_once(
        &self,
        action_digest: &ActionDigest,
        request: &CommandExecutionRequest,
        manager: CommandExecutionManagerWithClaim,
        cancellations: &CancellationContext,
        liveliness_observer: impl LivelinessObserver + 'static,
        scratch_path: &ScratchPath,
        args: &[String],
        worker: Option<WorkerRequest>,
        env: &[(&str, StrOrOsStr<'_>)],
        cgroup: Option<CgroupPathBuf>,
        freeze_rx: impl ActionFreezeEventReceiver,
        network_access: Option<NetworkAccess>,
        held: Arc<dyn Any + Send + Sync>,
    ) -> Result<LocalAttempt, CommandExecutionResult> {
        let is_mapped = request.paths().is_mapped();
        let mapped = match executor_stage_async(
            buck2_data::LocalStage {
                stage: Some(buck2_data::LocalPrepareOutputDirs {}.into()),
            },
            async {
                let create = create_output_dirs(
                    &self.artifact_fs,
                    request,
                    &*self.blocking_executor,
                    cancellations,
                );
                if is_mapped {
                    create.await?;
                    let attempt = self
                        .blocking_executor
                        .execute_io_inline(|| MappedAttempt::prepare(&self.artifact_fs, request))
                        .await?;
                    buck2_error::Ok(Some(attempt))
                } else {
                    tokio::try_join!(create, prep_scratch_path(scratch_path, &self.artifact_fs))
                        .buck_error_context("Error creating output directories")?;
                    Ok(None)
                }
            },
        )
        .boxed()
        .await
        {
            Ok(mapped) => mapped,
            Err(e) => {
                let e = if is_mapped {
                    e.context("Error preparing local execution paths")
                } else {
                    e
                };
                return Err(manager.error("prepare_output_dirs_failed", e));
            }
        };
        let working_directory = mapped.as_ref().map_or(
            request.working_directory(),
            MappedAttempt::working_directory,
        );
        let launch_mode = if mapped.is_some() {
            LocalLaunchMode::Mapped
        } else {
            LocalLaunchMode::Project(request.local_environment_inheritance())
        };

        let (time_span, start_time, res) = executor_stage_async(
            {
                let env = env
                    .iter()
                    .copied()
                    .map(|(k, v)| buck2_data::EnvironmentEntry {
                        key: k.to_owned(),
                        value: v.into_string_lossy(),
                    })
                    .collect();

                let stage = match &worker {
                    None => buck2_data::LocalExecute {
                        command: Some(buck2_data::LocalCommand {
                            action_digest: action_digest.to_string(),
                            argv: args.to_vec(),
                            env,
                            context: mapped.as_ref().map(|_| buck2_data::LocalCommandContext {
                                working_directory: Some(working_directory.to_string()),
                                environment_rule: EnvironmentRule::Cleared.into(),
                            }),
                        }),
                    }
                    .into(),
                    Some(_) => buck2_data::WorkerExecute {
                        command: Some(buck2_data::WorkerCommand {
                            action_digest: action_digest.to_string(),
                            argv: request.args().to_vec(),
                            env,
                            fallback_exe: request.exe().to_vec(),
                        }),
                    }
                    .into(),
                };
                buck2_data::LocalStage { stage: Some(stage) }
            },
            async move {
                let execution_start = TimeSpan::start_now_with_wall_time();
                let start_time = execution_start.start_time();

                let env = env.iter().map(|(k, v)| (k, v.into_os_str()));
                let r = if let Some(worker) = worker {
                    let env: Vec<(OsString, OsString)> = env
                        .into_iter()
                        .map(|(k, v)| (OsString::from(k), v.to_owned()))
                        .collect();
                    Ok(worker
                        .exec_cmd(
                            request.args(),
                            env,
                            request.timeout(),
                            &liveliness_observer,
                            held,
                        )
                        .await)
                } else {
                    self.exec(
                        &args[0],
                        &args[1..],
                        env,
                        working_directory,
                        request.timeout(),
                        self.kill_process(request, cgroup.is_some()),
                        launch_mode,
                        liveliness_observer,
                        request.disable_miniperf(),
                        cgroup,
                        freeze_rx,
                        network_access,
                    )
                    .await
                };

                let time_span = execution_start.end_now();

                (time_span, start_time, r)
            },
        )
        .boxed()
        .await;

        match res {
            Ok(result) => Ok(LocalAttempt {
                time_span,
                start_time,
                result,
                manager,
                mapped,
            }),
            Err(e) => Err(manager.error("exec_failed", e)),
        }
    }

    #[allow(clippy::result_large_err)]
    async fn exec_with_resource_control(
        &self,
        action_digest: &ActionDigest,
        request: &CommandExecutionRequest,
        mut manager: CommandExecutionManagerWithClaim,
        cancellations: &CancellationContext,
        liveliness_observer: impl LivelinessObserver + 'static,
        scratch_path: &ScratchPath,
        args: &[String],
        worker: Option<WorkerRequest>,
        env: &[(&str, StrOrOsStr<'_>)],
        network_access: Option<NetworkAccess>,
        held: &Arc<dyn Any + Send + Sync>,
    ) -> Result<LocalAttempt, CommandExecutionResult> {
        let mut worker = worker;
        let (cgroup_session, mut start_future) =
            if worker.is_some() || request.skip_resource_control() {
                (None, None)
            } else {
                let command_type = if request.is_test() {
                    CommandType::Test
                } else {
                    CommandType::Build
                };
                let disable_kill_and_retry_suspend = !request.outputs_cleanup;
                match ActionCgroupSession::maybe_create(
                    self.memory_tracker.dupe(),
                    command_type,
                    Some(action_digest.to_string()),
                    disable_kill_and_retry_suspend,
                )
                .await
                {
                    Ok(Some((session, start_future))) => (Some(session), Some(start_future)),
                    Ok(None) => (None, None),
                    Err(e) => return Err(manager.error("initializing_resource_control", e)),
                }
            };

        let liveliness_observer: Arc<dyn LivelinessObserver> = Arc::new(liveliness_observer);

        let mut res = loop {
            let (kill_future, freeze_rx) = if let Some(start_future) = start_future {
                start_future.0.await.ok().unzip()
            } else {
                (None, None)
            };
            let freeze_rx = match freeze_rx {
                Some(x) => Either::Left(UnboundedReceiverStream::new(x)),
                None => Either::Right(futures::stream::pending::<ActionFreezeEvent>()),
            };

            let retry_future = Arc::new(std::sync::Mutex::new(None));

            let kill_observer = if let Some(kill_future) = kill_future {
                let kill_awaiter = buck2_util::async_move_clone!(retry_future, {
                    if let Ok(r) = kill_future.0.await {
                        *retry_future.lock().unwrap() = Some(r);
                    } else {
                        // If the other end hung up for some reason, we definitely do not want to
                        // treat that as indicating a kill, so never return from this future
                        std::future::pending().await
                    }
                });

                struct FutureLivelinessObserver<F: Future<Output = ()> + Send + Sync>(Shared<F>);

                #[async_trait::async_trait]
                impl<F: Future<Output = ()> + Send + Sync> LivelinessObserver for FutureLivelinessObserver<F> {
                    async fn while_alive(&self) {
                        self.0.clone().await
                    }
                }

                Arc::new(FutureLivelinessObserver(kill_awaiter.shared()))
                    as Arc<dyn LivelinessObserver>
            } else {
                Arc::new(NoopLivelinessObserver) as Arc<dyn LivelinessObserver>
            };

            let liveliness_observer = liveliness_observer.dupe().and(kill_observer);
            let res = self
                .exec_once(
                    action_digest,
                    request,
                    manager,
                    cancellations,
                    liveliness_observer,
                    scratch_path,
                    args,
                    // A worker's command has no cgroup session to be killed and retried
                    // under, so its request is made once.
                    worker.take(),
                    env,
                    cgroup_session.as_ref().map(|s| s.path.clone()),
                    freeze_rx,
                    network_access,
                    held.dupe(),
                )
                .await;

            let res = match res {
                Ok(attempt) => {
                    if matches!(attempt.result.status, GatherOutputStatus::Cancelled) {
                        let f = retry_future.lock().unwrap().take();
                        if let Some(retry_future) = f {
                            start_future = Some(retry_future);
                            manager = attempt.manager;
                            continue;
                        }
                    }
                    Ok(attempt)
                }
                Err(e) => Err(e),
            };

            break res;
        };

        if let Some(cgroup_session) = cgroup_session {
            let cgroup_res = cgroup_session.action_finished().await;
            if let Ok(res) = &mut res {
                res.result.cgroup_result = Some(cgroup_res);
            }
        }

        res
    }

    async fn exec_request(
        &self,
        action_digest: &ActionDigest,
        request: &CommandExecutionRequest,
        mut manager: CommandExecutionManager,
        cancellation: CancellationObserver,
        cancellations: &CancellationContext,
        digest_config: DigestConfig,
        local_resource_holders: &[LocalResourceHolder],
        network_access: Option<NetworkAccess>,
    ) -> CommandExecutionResult {
        let Some(executable) = request.all_args().next() else {
            return manager.error("no_args", LocalExecutionError::NoArgs);
        };
        let args = request.all_args_vec();
        let mapped = request.paths().is_mapped();
        if mapped && (request.worker().is_some() || !request.outputs_cleanup) {
            return manager.error(
                "local_prepare",
                buck2_error::internal_error!("Mapped actions require a fresh non-worker execution"),
            );
        }
        let environment_rule = local_environment_rule(request);

        // Cancel-before-materialization: a supersede that landed while this action was queued
        // must not pay for input fetch. Skip materialization entirely when the command's own
        // liveliness has already ended (see `superseded_before_materialization`); the timing
        // below carries zero materialization cost.
        if superseded_before_materialization(&manager.inner.command_liveliness_observer).await {
            return manager.cancel(
                CommandExecutionKind::Local {
                    digest: action_digest.dupe(),
                    command: args,
                    env: request.env().clone(),
                    working_directory: request.working_directory().to_owned(),
                    environment_rule,
                },
                CommandCancellationReason::NotSpecified,
                CommandExecutionMetadata::empty(TimeSpan::start_now().end_now()),
            );
        }

        manager.start_waiting_category(WaitingCategory::MaterializingInputs);
        let executor_stage_result = executor_stage_async(
            buck2_data::LocalStage {
                stage: Some(buck2_data::LocalMaterializeInputs {}.into()),
            },
            async {
                let start = Instant::now();

                // An incremental action starts from its record, resolved before the lease
                // over its outputs is taken (`recorded_outputs`).
                let incremental = if request.outputs_cleanup {
                    None
                } else {
                    Some(self.recorded_outputs(request).await?)
                };

                // One request for the inputs' read lease and the outputs' write lease, held
                // until the outputs have been reported. Everything this run deletes or writes
                // under its output paths happens under the latter, including the per-attempt
                // cleanup in `exec_once`, so a retry never acquires again.
                let materialized_inputs = materialize_inputs(
                    &self.artifact_fs,
                    self.materializer.as_ref(),
                    request,
                    digest_config,
                    self.invocation_re_use_case,
                    output_paths(&self.artifact_fs, request)?,
                    MaterializationPurpose::IntermediateOnly,
                )
                .await?;

                buck2_error::Ok((materialized_inputs, incremental, Instant::now() - start))
            },
        )
        .boxed()
        .await;

        let (materialized_inputs, incremental, mut input_materialization_duration) =
            match executor_stage_result {
                Ok(x) => x,
                Err(e) => return manager.error("materialize_inputs_failed", e),
            };
        // The command reads its inputs until its outputs have been hashed, which is the end of
        // this function; its hold on the outputs lasts as long.
        let MaterializedInputPaths {
            scratch: scratch_path,
            lease: inputs_lease,
            outputs: outputs_lease,
            ..
        } = materialized_inputs;
        // An action with neither outputs nor a scratch path has nothing to report under it.
        let outputs_lease = Arc::new(outputs_lease.unwrap_or_else(WriteLease::empty));
        // This call holds the leases to its end, and so does a worker's request, which may still
        // be running the command after this call has returned.
        let held: Arc<dyn Any + Send + Sync> = Arc::new((inputs_lease, outputs_lease.dupe()));
        // Set once the run's outputs have been reported, from when on the lease over them is the
        // result's readers'.
        let mut reported = false;

        let mut result = async {
            manager.start_waiting_category(WaitingCategory::Unknown);

            // TODO: Release here.
            let manager = manager.claim().boxed().await;

            if let Some(incremental) = incremental {
                let start = Instant::now();
                let prepared = executor_stage_async(
                    buck2_data::LocalStage {
                        stage: Some(buck2_data::LocalMaterializeInputs {}.into()),
                    },
                    self.prepare_incremental_outputs(
                        &manager,
                        request,
                        incremental,
                        &outputs_lease,
                        cancellations,
                    ),
                )
                .boxed()
                .await;
                if let Err(e) = prepared {
                    return manager.error("prepare_incremental_outputs_failed", e);
                }
                input_materialization_duration += Instant::now() - start;
            }

            info!(
                "Local execution command line:\n```\n$ {}\n```",
                args.join(" "),
            );

            let dispatcher = match get_dispatcher_opt() {
                Some(dispatcher) => dispatcher,
                None => {
                    return manager.error(
                        "no_dispatcher",
                        buck2_error!(
                            buck2_error::ErrorTag::DispatcherUnavailable,
                            "No dispatcher available"
                        ),
                    );
                }
            };
            let build_id;
            let daemon_id;

            let mut env = vec![];

            let scratch_path_abs;

            if let Some(scratch_path) = &scratch_path.0 {
                // For the $TMPDIR - important it is absolute
                scratch_path_abs = self.artifact_fs.fs().resolve(scratch_path);

                if cfg!(windows) {
                    const MAX_PATH: usize = 260;
                    if scratch_path_abs.as_os_str().len() > MAX_PATH {
                        return manager.error(
                            "scratch_dir_too_long",
                            buck2_error!(
                                buck2_error::ErrorTag::Environment,
                                "Scratch directory path is longer than MAX_PATH: {}",
                                scratch_path_abs
                            ),
                        );
                    }
                    env.push(("TEMP", StrOrOsStr::OsStr(scratch_path_abs.as_os_str())));
                    env.push(("TMP", StrOrOsStr::OsStr(scratch_path_abs.as_os_str())));
                } else {
                    env.push(("TMPDIR", StrOrOsStr::OsStr(scratch_path_abs.as_os_str())));
                }
            }
            env.extend(
                request
                    .env()
                    .iter()
                    .map(|(k, v)| (k.as_str(), StrOrOsStr::from(v.as_str()))),
            );

            if !mapped {
                env.extend(local_resource_holders.iter().flat_map(|h| {
                    h.as_ref().0.iter().map(|env_var| {
                        (
                            env_var.key.as_str(),
                            StrOrOsStr::from(env_var.value.as_str()),
                        )
                    })
                }));
                daemon_id = self.daemon_id.to_string();
                env.push(("BUCK2_DAEMON_UUID", StrOrOsStr::from(daemon_id.as_str())));
                if let Some(user_version) = &self.user_version {
                    env.push((
                        "BUCK2_DAEMON_USER_VERSION",
                        StrOrOsStr::from(user_version.as_str()),
                    ));
                }
                env.push((
                    "BUCK2_DAEMON_TENANT_INSTANCE_ID",
                    StrOrOsStr::from(self.tenant_instance_id.as_str()),
                ));
                build_id = dispatcher.trace_id().to_string();
                env.push(("BUCK_BUILD_ID", StrOrOsStr::from(build_id.as_str())));
            }

            let liveliness_observer = manager.inner.liveliness_observer.dupe().and(cancellation);

            let (worker, manager) = self
                .initialize_worker(request, manager, dispatcher.dupe())
                .boxed()
                .await?;

            let use_worker = worker.is_some();
            let LocalAttempt {
                time_span,
                start_time,
                result: res,
                manager,
                mapped,
            } = match self
                .exec_with_resource_control(
                    action_digest,
                    request,
                    manager,
                    cancellations,
                    liveliness_observer,
                    &scratch_path,
                    &args,
                    worker,
                    &env,
                    network_access,
                    &held,
                )
                .await
            {
                Ok(x) => x,
                Err(e) => return e,
            };

            let execution_kind = if use_worker {
                CommandExecutionKind::LocalWorker {
                    digest: action_digest.dupe(),
                    command: request.args().to_vec(),
                    env: request.env().clone(),
                    fallback_exe: request.exe().to_vec(),
                }
            } else {
                CommandExecutionKind::Local {
                    digest: action_digest.dupe(),
                    command: args,
                    env: request.env().clone(),
                    working_directory: mapped
                        .as_ref()
                        .map_or(
                            request.working_directory(),
                            MappedAttempt::working_directory,
                        )
                        .to_owned(),
                    environment_rule,
                }
            };

            let CommandResult {
                status,
                stdout,
                stderr,
                cgroup_result,
                ..
            } = res;

            let std_streams = CommandStdStreams::Local { stdout, stderr };

            let mut timing = Box::new(CommandExecutionMetadata {
                time_span,
                client_start_time: Some(start_time),
                execution_time: time_span.duration(),
                start_time,
                execution_stats: None, // We fill this in later if available.
                input_materialization_duration,
                hashing_duration: Duration::ZERO, // We fill hashing info in later if available.
                hashed_artifacts_count: 0,
                queue_duration: None,
                suspend_duration: None,
                suspend_count: None,
            });

            match status {
                GatherOutputStatus::Finished {
                    exit_code,
                    execution_stats,
                } => {
                    // N.B. calculate_and_declare_output_values ignores missing
                    // output files in order to guarantee we run the accounting
                    // checks below. If the output is missing because the action
                    // failed, we'll run the `exit_code != 0` branch below, allowing
                    // us to detect corrupted materializer state in check_inputs. If
                    // the output is just missing because the action didn't produce
                    // it, that's detected when BuckActionExecutor.execute validates
                    // that all outputs were actually returned.
                    let (outputs, hashing_time) = match self
                        .finalize_outputs(request, digest_config, &outputs_lease, mapped.as_ref())
                        .await
                    {
                        Ok(finalized) => {
                            reported = true;
                            finalized
                        }
                        Err(e) => {
                            return manager.error("calculate_output_values_failed", e);
                        }
                    };

                    let mut execution_stats =
                        execution_stats.map(|s| buck2_data::CommandExecutionStats {
                            cpu_instructions_user: s.cpu_instructions_user,
                            cpu_instructions_kernel: s.cpu_instructions_kernel,
                            userspace_events: s.userspace_events,
                            kernel_events: s.kernel_events,
                            memory_peak: None,
                            execution_isa: s
                                .execution_isa
                                .as_deref()
                                .and_then(buck2_data::ExecutionIsa::from_arch)
                                .map(|isa| isa as i32),
                        });

                    if let Some(memory_peak) =
                        cgroup_result.as_ref().and_then(|r| r.memory_peak.as_ref())
                    {
                        execution_stats.get_or_insert_default().memory_peak = Some(*memory_peak);
                    }

                    timing.execution_stats = execution_stats;
                    if let Some(cgroup_result) = cgroup_result {
                        if let Some(e) = cgroup_result.error {
                            soft_error_or_panic!("action_cgroup_error", e);
                        }
                        timing.suspend_duration = cgroup_result.suspend_duration;
                        timing.suspend_count = Some(cgroup_result.suspend_count);
                    }

                    timing.hashing_duration = hashing_time.hashing_duration;
                    timing.hashed_artifacts_count = hashing_time.hashed_artifacts_count;

                    if exit_code == 0 {
                        manager.success(execution_kind, outputs, std_streams, *timing)
                    } else {
                        let (manager, missing_materialized_inputs) = check_inputs(
                            manager,
                            &self.artifact_fs,
                            self.blocking_executor.as_ref(),
                            request,
                        )
                        .boxed()
                        .await?;

                        manager.failure(
                            execution_kind,
                            outputs,
                            std_streams,
                            Some(exit_code),
                            *timing,
                            None,
                            missing_materialized_inputs,
                        )
                    }
                }
                GatherOutputStatus::SpawnFailed(reason) => {
                    let (manager, missing_materialized_inputs) = check_inputs(
                        manager,
                        &self.artifact_fs,
                        self.blocking_executor.as_ref(),
                        request,
                    )
                    .boxed()
                    .await?;

                    // We are lying about the std streams here because we don't have a good mechanism
                    // to report that the command does not exist, and because that's exactly what RE
                    // also does when this happens.
                    if matches!(execution_kind, CommandExecutionKind::Local { .. }) {
                        manager.failure(
                            execution_kind,
                            Default::default(),
                            CommandStdStreams::Local {
                                stdout: Default::default(),
                                stderr: format!(
                                    "Spawning executable `{executable}` failed: {reason}"
                                )
                                .into_bytes(),
                            },
                            None,
                            *timing,
                            None,
                            missing_materialized_inputs,
                        )
                    } else {
                        // Workers executing tests often employ a health check to avoid producing
                        // invalid test results. Differentiating a worker spawn failure from a normal
                        // spawn or execution failure allows the test runner to handle this case
                        // accordingly.
                        manager.worker_failure(
                            execution_kind,
                            // Could probably use a better error message.
                            format!("Spawning executable `{executable}` failed: {reason}"),
                            *timing,
                        )
                    }
                }
                GatherOutputStatus::TimedOut(duration) => {
                    let (outputs, hashing_time) = match self
                        .finalize_outputs(request, digest_config, &outputs_lease, mapped.as_ref())
                        .await
                    {
                        Ok(finalized) => {
                            reported = true;
                            finalized
                        }
                        Err(e) => {
                            return manager.error("calculate_output_values_failed", e);
                        }
                    };

                    timing.hashing_duration = hashing_time.hashing_duration;
                    timing.hashed_artifacts_count = hashing_time.hashed_artifacts_count;

                    manager.timeout(
                        execution_kind,
                        outputs,
                        duration,
                        std_streams,
                        *timing,
                        None,
                    )
                }
                GatherOutputStatus::Cancelled => manager.cancel_claim(execution_kind, *timing),
            }
        }
        .await;
        if reported {
            result.held_outputs = Some(ReadLease::new(outputs_lease));
        }

        result
    }

    /// [`Self::calculate_and_declare_output_values`], as the action's `LocalFinalizeOutputs` stage.
    async fn finalize_outputs(
        &self,
        request: &CommandExecutionRequest,
        digest_config: DigestConfig,
        outputs_lease: &WriteLease,
        mapped: Option<&MappedAttempt>,
    ) -> buck2_error::Result<(
        BuckMutInsertionMap<CommandExecutionOutput, ArtifactValue>,
        HashingInfo,
    )> {
        executor_stage_async(
            buck2_data::LocalStage {
                stage: Some(buck2_data::LocalFinalizeOutputs {}.into()),
            },
            async {
                match mapped {
                    Some(attempt) => {
                        self.collect_mapped_outputs(request, attempt, digest_config, outputs_lease)
                            .await
                    }
                    None => {
                        self.calculate_and_declare_output_values(
                            request,
                            digest_config,
                            outputs_lease,
                        )
                        .await
                    }
                }
            }
            .boxed(),
        )
        .await
    }

    async fn calculate_and_declare_output_values(
        &self,
        request: &CommandExecutionRequest,
        digest_config: DigestConfig,
        outputs_lease: &WriteLease,
    ) -> buck2_error::Result<(
        BuckMutInsertionMap<CommandExecutionOutput, ArtifactValue>,
        HashingInfo,
    )> {
        let mut builder = inputs_directory(request.inputs(), digest_config, &self.artifact_fs)?;

        // Read outputs from disk and add them to the builder
        let mut entries = Vec::new();
        let mut total_hashing_time = Duration::ZERO;
        let mut total_hashed_outputs = 0;
        for output in request.outputs() {
            let path = output
                .resolve(
                    &self.artifact_fs,
                    Some(&ContentBasedPathHash::for_output_artifact()),
                )?
                .into_path();
            let abspath = self.root.join(&path);
            let (entry, hashing_info) = build_entry_from_disk(
                abspath,
                FileDigestConfig::build(digest_config.cas_digest_config()),
                self.blocking_executor.as_ref(),
                self.artifact_fs.fs().root(),
            )
            .await
            .with_buck_error_context(|| format!("collecting output {path:?}"))?;
            total_hashing_time += hashing_info.hashing_duration;
            total_hashed_outputs += hashing_info.hashed_artifacts_count;
            if let Some(entry) = entry {
                insert_entry(&mut builder, path.clone(), entry)?;
                entries.push((output.cloned(), path));
            }
        }

        let mut to_declare = vec![];
        let mut mapped_outputs = BuckMutInsertionMap::with_capacity(entries.len());

        // Test outputs are reported like build outputs: the test orchestrator asks the
        // materializer for them by value before it hands them to the test runner.
        for (output, output_path) in entries {
            let value = extract_artifact_value(&builder, &output_path, digest_config)?;
            if let Some(value) = value {
                // A content-based output is produced at a placeholder path, since its real path
                // is only known once the content is hashed, and is reported where it is: its
                // consumers find the content by digest. The placeholder is shared by every
                // configuration of this action, and the lease the result carries keeps the next
                // configuration out until the result's readers are done.
                to_declare.push(DeclareArtifactPayload {
                    path: output_path,
                    artifact: value.dupe(),
                });
                mapped_outputs.insert(output, value);
            }
        }

        self.materializer
            .declare_existing(outputs_lease, to_declare)
            .await?;

        Ok((
            mapped_outputs,
            HashingInfo {
                hashing_duration: total_hashing_time,
                hashed_artifacts_count: total_hashed_outputs,
            },
        ))
    }

    async fn collect_mapped_outputs(
        &self,
        request: &CommandExecutionRequest,
        attempt: &MappedAttempt,
        digest_config: DigestConfig,
        outputs_lease: &WriteLease,
    ) -> buck2_error::Result<(
        BuckMutInsertionMap<CommandExecutionOutput, ArtifactValue>,
        HashingInfo,
    )> {
        let requested_outputs = request.paths().outputs_with_paths();
        let mut to_declare = Vec::with_capacity(requested_outputs.len());
        let mut outputs = BuckMutInsertionMap::with_capacity(requested_outputs.len());
        let mut hashing_info = HashingInfo::default();
        let project_fs = self.artifact_fs.fs();
        let buck_out = self.artifact_fs.buck_out_path_resolver().root();
        let buck_out_abs = project_fs.resolve(buck_out);
        let working_directory = request.working_directory();
        for (output, mapped_path) in requested_outputs {
            let Some(source) = attempt.output_path(working_directory, mapped_path)? else {
                continue;
            };
            let (entry, info) = build_entry_from_disk(
                source,
                FileDigestConfig::build(digest_config.cas_digest_config()),
                self.blocking_executor.as_ref(),
                project_fs.root(),
            )
            .await
            .with_buck_error_context(|| format!("Collecting mapped output `{mapped_path}`"))?;
            hashing_info = hashing_info + info;
            let Some(entry) = entry else {
                continue;
            };
            validate_mapped_entry(mapped_path, &entry)?;
            let value = ArtifactValue::new(
                entry.map_dir(|dir| {
                    dir.fingerprint(digest_config.as_directory_serializer())
                        .shared(&*INTERNER)
                }),
                None,
            );

            let path = output
                .resolve(
                    &self.artifact_fs,
                    Some(&ContentBasedPathHash::for_output_artifact()),
                )?
                .into_path();
            let source = attempt
                .output_path(working_directory, mapped_path)?
                .with_internal_error(|| format!("Mapped output `{mapped_path}` disappeared"))?;
            let dest = output_below(
                &buck_out_abs,
                ForwardRelativePath::empty(),
                path.strip_prefix(buck_out)?,
            )?
            .with_internal_error(|| format!("Parent directory for `{path}` disappeared"))?;
            self.blocking_executor
                .execute_io_inline(|| publish_output(&value, source, &dest))
                .await?;
            to_declare.push(DeclareArtifactPayload {
                path,
                artifact: value.dupe(),
            });
            outputs.insert(output.cloned(), value);
        }
        self.materializer
            .declare_existing(outputs_lease, to_declare)
            .await?;
        Ok((outputs, hashing_info))
    }

    async fn acquire_worker_permit(
        &self,
        request: &CommandExecutionRequest,
    ) -> Option<HostSharingGuard> {
        if let (Some(worker_spec), Some(worker_pool)) = (request.worker(), self.worker_pool.dupe())
        {
            if let Some(broker) = &worker_pool.get_worker_broker(worker_spec) {
                Some(
                    executor_stage_async(
                        buck2_data::LocalStage {
                            stage: Some(buck2_data::WorkerQueued {}.into()),
                        },
                        broker.acquire(&HostSharingRequirements::default()),
                    )
                    .await,
                )
            } else {
                None
            }
        } else {
            None
        }
    }

    #[cfg(not(unix))]
    async fn initialize_worker(
        &self,
        _request: &CommandExecutionRequest,
        manager: CommandExecutionManagerWithClaim,
        _dispatcher: EventDispatcher,
    ) -> ControlFlow<
        CommandExecutionResult,
        (Option<WorkerRequest>, CommandExecutionManagerWithClaim),
    > {
        ControlFlow::Continue((None, manager))
    }

    #[cfg(unix)]
    async fn initialize_worker(
        &self,
        request: &CommandExecutionRequest,
        manager: CommandExecutionManagerWithClaim,
        dispatcher: EventDispatcher,
    ) -> ControlFlow<
        CommandExecutionResult,
        (Option<WorkerRequest>, CommandExecutionManagerWithClaim),
    > {
        if let (Some(worker_spec), Some(worker_pool), ForkserverAccess::Client(_)) =
            (request.worker(), self.worker_pool.dupe(), &self.forkserver)
        {
            // A request on the worker may pass its timeout between the pool handing the worker
            // out and this action taking it for its own request. The worker is then to be
            // killed, and the pool starts another.
            loop {
                let env = worker_spec
                    .env
                    .iter()
                    .map(|(k, v)| (OsString::from(k), OsString::from(v)));
                let (new_worker, worker_fut) = worker_pool.get_or_create_worker(
                    worker_spec,
                    env,
                    &self.root,
                    self.forkserver.dupe(),
                    dispatcher.dupe(),
                );

                let worker = if let Some(Ok(worker)) = worker_fut.peek() {
                    worker.dupe()
                } else {
                    // Might make more sense for the stage to always be `WorkerWait` and for `WorkerInit` to be a separate, top level event
                    let stage = if new_worker {
                        buck2_data::LocalStage {
                            stage: Some(
                                buck2_data::WorkerInit {
                                    command: Some(buck2_data::WorkerInitCommand {
                                        argv: worker_spec.exe.clone(),
                                        env: worker_spec
                                            .env
                                            .iter()
                                            .map(|(k, v)| buck2_data::EnvironmentEntry {
                                                key: k.to_owned(),
                                                value: v.to_owned(),
                                            })
                                            .collect(),
                                    }),
                                }
                                .into(),
                            ),
                        }
                    } else {
                        buck2_data::LocalStage {
                            stage: Some(buck2_data::WorkerWait {}.into()),
                        }
                    };

                    match executor_stage_async(stage, worker_fut).await {
                        Ok(worker) => worker,
                        Err(e) => {
                            let res = {
                                let (manager, _missing_materialized_inputs) = check_inputs(
                                    manager,
                                    &self.artifact_fs,
                                    self.blocking_executor.as_ref(),
                                    request,
                                )
                                .await?;

                                e.to_command_execution_result(request, manager)
                            };
                            return ControlFlow::Break(res);
                        }
                    }
                };
                if let Some(worker_request) = worker.begin_request() {
                    return ControlFlow::Continue((Some(worker_request), manager));
                }
            }
        } else {
            ControlFlow::Continue((None, manager))
        }
    }

    /// Resolves an incremental action's record into what its run starts from. Asked before the
    /// lease over the outputs is taken: a directory the record knows by its fingerprint alone,
    /// reloaded from sqlite, is asked of the materializer at the path it was left at, which the
    /// lease displaces, and one the materializer no longer tracks whole makes the run a clean one.
    async fn recorded_outputs(
        &self,
        request: &CommandExecutionRequest,
    ) -> buck2_error::Result<IncrementalStart> {
        let record = request
            .run_action_key()
            .as_deref()
            .and_then(|key| self.incremental_db_state.get(key));
        let recorded = match record.as_deref() {
            None => return Ok(IncrementalStart::Clean),
            Some(IncrementalRecord::Leftovers) => return Ok(IncrementalStart::Leftovers),
            Some(IncrementalRecord::Outputs(recorded)) => recorded,
        };
        let mut outputs = Vec::new();
        // The recorded outputs, each with the index of its output and its path, which is where
        // the run that made the record left it.
        let mut left: Vec<(usize, &RecordedOutput, ProjectRelativePathBuf)> = Vec::new();
        for output in request.outputs() {
            let path = output
                .resolve(
                    &self.artifact_fs,
                    Some(&ContentBasedPathHash::for_output_artifact()),
                )?
                .into_path();
            let CommandExecutionOutputRef::BuildArtifact { path: artifact, .. } = output else {
                // Not the record's: `IncrementalRecord::of_result` names build artifacts only,
                // and no test command runs without `outputs_cleanup`. A test's path is left as
                // it is.
                continue;
            };
            if let Some(recorded) = recorded.get(artifact.path()) {
                left.push((outputs.len(), recorded, path.clone()));
            }
            outputs.push(IncrementalOutput {
                path,
                recorded: None,
            });
        }
        let Some(values) = recorded_values(
            left.iter()
                .map(|(_, recorded, left_at)| (*recorded, left_at.clone()))
                .collect(),
            self.materializer.as_ref(),
        )
        .await?
        else {
            return Ok(IncrementalStart::Clean);
        };
        for ((index, _, _), value) in left.into_iter().zip(values) {
            outputs[index].recorded = Some(value);
        }
        Ok(IncrementalStart::Outputs(outputs))
    }

    /// Puts an incremental action's previous outputs at its output paths, under the write lease
    /// the run holds over them, all of them or none: a fill that fails, content the CAS no
    /// longer has, say, makes the run a clean one. It writes at the output paths, so it takes
    /// the run's claim: until then another executor may still win the action and declare its
    /// own outputs there.
    async fn prepare_incremental_outputs(
        &self,
        _claimed: &CommandExecutionManagerWithClaim,
        request: &CommandExecutionRequest,
        start: IncrementalStart,
        lease: &WriteLease,
        cancellations: &CancellationContext,
    ) -> buck2_error::Result<()> {
        let outputs = match start {
            // The tool's own writes: writable already, and linked to nothing.
            IncrementalStart::Leftovers => return Ok(()),
            IncrementalStart::Clean => return self.clean_outputs(request, cancellations).await,
            IncrementalStart::Outputs(outputs) => outputs,
        };
        let mut recorded = Vec::new();
        let mut unrecorded = Vec::new();
        for output in outputs {
            match output.recorded {
                Some(value) => recorded.push((output.path, value)),
                None => unrecorded.push(output.path),
            }
        }
        let filled = fill_each(recorded, |(path, value)| async move {
            self.materializer
                .fill(
                    lease,
                    path.clone(),
                    value,
                    self.invocation_re_use_case,
                    cancellations,
                )
                .await
                .with_buck_error_context(|| {
                    format!(
                        "Filling `{path}` with the action's previous output, so the run starts clean"
                    )
                })
        })
        .await;
        if let Err(e) = filled {
            buck2_core::soft_error!("incremental_fill_failed", e);
            return self.clean_outputs(request, cancellations).await;
        }
        if !unrecorded.is_empty() {
            self.clean_paths(unrecorded, cancellations).await?;
        }
        // The run writes its previous outputs in place, which the store may hold by hardlink
        // and the core may have made read-only.
        self.materializer
            .make_outputs_writable(lease, output_paths(&self.artifact_fs, request)?)
            .await
    }

    async fn clean_outputs(
        &self,
        request: &CommandExecutionRequest,
        cancellations: &CancellationContext,
    ) -> buck2_error::Result<()> {
        self.clean_paths(output_paths(&self.artifact_fs, request)?, cancellations)
            .await
    }

    async fn clean_paths(
        &self,
        paths: Vec<ProjectRelativePathBuf>,
        cancellations: &CancellationContext,
    ) -> buck2_error::Result<()> {
        self.blocking_executor
            .execute_io(Box::new(CleanOutputPaths { paths }), cancellations)
            .await
            .buck_error_context("Failed to cleanup output directory")
    }
}

/// Whether a queued action was superseded before it fetched its inputs: its command's own
/// liveliness ended (a superseded test session, or one past `--overall-timeout`; test executions
/// run under a never-cancelled context, so liveliness is how a supersede reaches them). A hybrid
/// local leg's claim guard is deliberately not part of this: the remote leg restores it when it
/// fails after claiming, and the local leg then has to run as the fallback.
async fn superseded_before_materialization(
    command_liveliness: &Arc<dyn LivelinessObserver>,
) -> bool {
    !command_liveliness.is_alive().await
}

/// Fills every output at once, as input materialization fetches its roots, and answers with
/// the first error once every fill has ended. None is abandoned over another's failure: a fill
/// dropped part-way may go on writing under the lease.
async fn fill_each<T, F>(
    outputs: impl IntoIterator<Item = T, IntoIter: ExactSizeIterator>,
    fill: impl Fn(T) -> F,
) -> buck2_error::Result<()>
where
    F: Future<Output = buck2_error::Result<()>>,
{
    buck2_util::future::join_all(outputs.into_iter().map(fill))
        .await
        .into_iter()
        .collect()
}

/// What an incremental action's run starts from, as its record says.
enum IncrementalStart {
    /// Its output paths cleared, as a run with `outputs_cleanup` starts: the action has no
    /// record, or one that cannot be made good.
    Clean,
    /// Whatever is at its output paths, as its last local run left it.
    Leftovers,
    /// Each output path holding the value the record has for it, kept where it does already and
    /// filled where it does not; paths the record lacks cleared.
    Outputs(Vec<IncrementalOutput>),
}

/// One output path of an incremental action and what its record has for it.
struct IncrementalOutput {
    path: ProjectRelativePathBuf,
    /// The recorded value; `None` for an output the record lacks.
    recorded: Option<ArtifactValue>,
}

#[async_trait]
impl PreparedCommandExecutor for LocalExecutor {
    async fn exec_cmd(
        &self,
        command: &PreparedCommand<'_, '_>,
        manager: CommandExecutionManager,
        cancellations: &CancellationContext,
    ) -> CommandExecutionResult {
        let mut manager = manager.with_execution_kind(CommandExecutionKind::Local {
            digest: command.prepared_action.digest(),
            command: command.request.all_args_vec(),
            env: command.request.env().clone(),
            working_directory: command.request.working_directory().to_owned(),
            environment_rule: local_environment_rule(command.request),
        });
        if command.request.executor_preference().requires_remote() {
            return manager.error("local_prepare", LocalExecutionError::RemoteOnlyAction);
        }

        let PreparedCommand {
            request,
            target: _,
            prepared_action,
            digest_config,
        } = command;

        // `All` makes the forkserver skip the network namespace; see
        // `CommandExecutionRequest::disable_local_network_isolation`.
        let network_access = if request.disable_local_network_isolation() {
            Some(NetworkAccess::All)
        } else {
            prepared_action.network_access
        };

        manager.start_waiting_category(WaitingCategory::LocalQueued);
        let local_resource_holders = executor_stage_async(
            buck2_data::LocalStage {
                stage: Some(buck2_data::AcquireLocalResource {}.into()),
            },
            async move {
                let mut holders = vec![];
                // Acquire resources in a sorted way to avoid deadlock.
                // It might happen if 2 tests both requiring resources A and B are run simultaneously and there is only 1 instance of resource per type.
                // If tests are not acquiring them in a sorted way the following situation might happen:
                // Test 1 acquires resource B and test 2 acquires resource A.
                // Now test 1 is waiting on resource B and test 2 is waiting on resource A.
                for r in request.required_local_resources() {
                    holders.push(r.acquire_resource().await);
                }
                holders
            },
        )
        .await;

        let _worker_permit = self.acquire_worker_permit(request).await;

        let _permit = executor_stage_async(
            buck2_data::LocalStage {
                stage: Some(buck2_data::LocalQueued {}.into()),
            },
            self.host_sharing_broker.acquire_with_priority(
                request.host_sharing_requirements(),
                request.local_priority(),
            ),
        )
        .await;
        manager.start_waiting_category(WaitingCategory::Unknown);

        // If we start running something, we don't want this task to get dropped, because if we do
        // we might interfere with e.g. clean up.
        cancellations
            .with_structured_cancellation(|cancellation| {
                Self::exec_request(
                    self,
                    &prepared_action.action_and_blobs.action,
                    request,
                    manager,
                    cancellation,
                    cancellations,
                    *digest_config,
                    &local_resource_holders,
                    network_access,
                )
            })
            .await
    }

    fn is_local_execution_possible(&self, _executor_preference: ExecutorPreference) -> bool {
        true
    }
}

/// Either a str or a OsStr, so that we can turn it back into a String without having to check for
/// valid utf-8, while using the same struct.
#[derive(Copy, Clone, Dupe, From)]
enum StrOrOsStr<'a> {
    Str(&'a str),
    OsStr(&'a OsStr),
}

impl<'a> StrOrOsStr<'a> {
    fn into_string_lossy(self) -> String {
        match self {
            Self::Str(s) => s.to_owned(),
            Self::OsStr(s) => s.to_string_lossy().into_owned(),
        }
    }

    fn into_os_str(self) -> &'a OsStr {
        match self {
            Self::Str(s) => OsStr::new(s),
            Self::OsStr(s) => s,
        }
    }
}

pub struct MaterializedInputPaths {
    pub scratch: ScratchPath,
    pub paths: Vec<ProjectRelativePathBuf>,
    /// Held for as long as the inputs are needed.
    pub lease: ReadLease,
    /// Held while the command produces its outputs and scratch content, up to and including
    /// their report; `None` when there were no such paths.
    pub outputs: Option<WriteLease>,
}

/// Materialize all inputs artifact for CommandExecutionRequest so the command can be executed
/// locally, and take the write lease over `outputs` and the request's scratch path in the same
/// request.
///
/// This also discovers the scratch directory if any was passed, but does not yet do anything with
/// it - call `prep_scratch_path`.
pub async fn materialize_inputs(
    artifact_fs: &ArtifactFs,
    materializer: &dyn Materializer,
    request: &CommandExecutionRequest,
    digest_config: DigestConfig,
    re_use_case: RemoteExecutorUseCase,
    mut outputs: Vec<ProjectRelativePathBuf>,
    purpose: MaterializationPurpose,
) -> buck2_error::Result<MaterializedInputPaths> {
    let mut artifacts = Vec::new();
    request.paths().visit_mapped_inputs(&mut |input| {
        if input.requires_materialization {
            artifacts.push((input.source.clone(), input.value.dupe()));
        }
        Ok(())
    })?;
    let mut scratch = ScratchPath(None);

    for input in request.inputs().iter().chain(
        request
            .worker()
            .as_ref()
            .map(|w| w.inputs())
            .unwrap_or_default(),
    ) {
        match input {
            CommandExecutionInput::Artifact(group) => {
                for (artifact, artifact_value) in group.iter() {
                    if artifact.requires_materialization(artifact_fs) {
                        let configuration_hash_path =
                            artifact.resolve_configuration_hash_path(artifact_fs)?;

                        if artifact.has_content_based_path() {
                            let content_based_path = artifact.resolve_path(
                                artifact_fs,
                                Some(&artifact_value.content_based_path_hash()),
                            )?;

                            // TODO(ianc) We want to also create symlinks here for projected artifacts.
                            if artifact.is_projected() {
                                artifacts.push((content_based_path, artifact_value.dupe()));
                            } else {
                                let mut builder = ArtifactValueBuilder::new(digest_config);
                                builder.add_symlinked(
                                    artifact_value,
                                    content_based_path,
                                    &configuration_hash_path,
                                )?;
                                let symlink_value = builder.build(&configuration_hash_path)?;
                                artifacts.push((configuration_hash_path, symlink_value));
                            }
                        } else {
                            artifacts.push((configuration_hash_path, artifact_value.dupe()));
                        }
                    }
                }
            }
            CommandExecutionInput::ActionMetadata(metadata) => {
                let path = artifact_fs
                    .buck_out_path_resolver()
                    .resolve_gen(&metadata.path, Some(&metadata.content_hash))?;
                artifacts.push((
                    path,
                    ArtifactValue::file(FileMetadata {
                        digest: metadata.digest.dupe(),
                        is_executable: false,
                    }),
                ));
            }
            CommandExecutionInput::ScratchPath(path) => {
                // The action writes into its scratch path, so it is an output for leasing.
                let path = artifact_fs.buck_out_path_resolver().resolve_scratch(path)?;

                if scratch.0.is_some() {
                    return Err(buck2_error::internal_error!(
                        "Multiple scratch paths for one action"
                    ));
                }
                outputs.push(path.clone());
                scratch.0 = Some(path);
            }
            CommandExecutionInput::IncrementalRemoteOutput(..) => {
                // Ignore, should be already materialized
            }
        }
    }

    let paths = artifacts.iter().map(|(path, _)| path.clone()).collect();
    let response = materializer
        .materialize(MaterializeRequest {
            artifacts,
            outputs,
            purpose,
            re_use_case,
        })
        .await?;
    let (lease, outputs) = match response.into_leases() {
        Ok(leases) => leases,
        Err(MaterializationError::NotFound { source }) => {
            let corrupted = source.info.origin.guaranteed_by_action_cache();

            return Err(tag_error!(
                "cas_missing_fatal",
                MaterializationError::NotFound { source }.into(),
                task: false,
                daemon_in_memory_state_is_corrupted: true,
                action_cache_is_corrupted: corrupted
            ));
        }
        Err(e) => return Err(e.into()),
    };

    Ok(MaterializedInputPaths {
        scratch,
        paths,
        lease,
        outputs,
    })
}

/// A scratch path discovered during `materialize_inputs`.
pub struct ScratchPath(Option<ProjectRelativePathBuf>);

pub async fn prep_scratch_path(
    scratch_path: &ScratchPath,
    artifact_fs: &ArtifactFs,
) -> buck2_error::Result<()> {
    let Some(path) = scratch_path.0.as_ref() else {
        return Ok(());
    };
    CleanOutputPaths::clean(std::iter::once(path.as_ref()), artifact_fs.fs())?;
    async_fs_util::create_dir_all(artifact_fs.fs().resolve(path)).await
}

async fn check_inputs(
    manager: CommandExecutionManagerWithClaim,
    artifact_fs: &ArtifactFs,
    blocking_executor: &dyn BlockingExecutor,
    request: &CommandExecutionRequest,
) -> ControlFlow<CommandExecutionResult, (CommandExecutionManagerWithClaim, bool)> {
    let res = blocking_executor
        .execute_io_inline(|| {
            let mut missing_materialized_inputs = false;
            if request.paths().is_mapped() {
                request.paths().visit_mapped_inputs(&mut |input| {
                    if input.requires_materialization {
                        missing_materialized_inputs |= tag_input_error_and_check_missing(
                            &artifact_fs.fs().resolve(&input.source),
                        );
                    }
                    Ok(())
                })?;
                return Ok(missing_materialized_inputs);
            }
            for input in request.inputs() {
                match input {
                    CommandExecutionInput::Artifact(group) => {
                        for (artifact, artifact_value) in group.iter() {
                            if artifact.requires_materialization(artifact_fs) {
                                let path = artifact.resolve_path(
                                    artifact_fs,
                                    if artifact.has_content_based_path() {
                                        Some(artifact_value.content_based_path_hash())
                                    } else {
                                        None
                                    }
                                    .as_ref(),
                                )?;
                                missing_materialized_inputs |= tag_input_error_and_check_missing(
                                    &artifact_fs.fs().resolve(&path),
                                );
                            }
                        }
                    }
                    CommandExecutionInput::ActionMetadata(..) => {
                        // Ignore those here.
                    }
                    CommandExecutionInput::ScratchPath(..) => {
                        // Nothing to look at
                    }
                    CommandExecutionInput::IncrementalRemoteOutput(..) => {
                        // Ignore
                    }
                }
            }

            Ok(missing_materialized_inputs)
        })
        .await;

    match res {
        Ok(missing_materialized_inputs) => {
            ControlFlow::Continue((manager, missing_materialized_inputs))
        }
        Err(err) => ControlFlow::Break(manager.error("local_check_inputs", err)),
    }
}

fn tag_input_error_and_check_missing(path: &AbsPath) -> bool {
    let metadata = fs_util::symlink_metadata(path);
    let missing = metadata
        .as_ref()
        .is_err_and(|error| error.io_error_kind() == Some(std::io::ErrorKind::NotFound));
    let _ignored = tag_result!(
        "missing_local_inputs",
        metadata.categorize_internal().buck_error_context("Missing input"),
        task: false,
        daemon_materializer_state_is_corrupted: true
    );
    missing
}

/// The command's output paths as `create_output_dirs` prepares them, for the write lease that
/// covers the run.
pub fn output_paths(
    artifact_fs: &ArtifactFs,
    request: &CommandExecutionRequest,
) -> buck2_error::Result<Vec<ProjectRelativePathBuf>> {
    request
        .outputs()
        .map(|output| {
            Ok(output
                .resolve(
                    artifact_fs,
                    Some(&ContentBasedPathHash::for_output_artifact()),
                )?
                .path
                .to_owned())
        })
        .collect()
}

/// Clears the command's output paths when the command asks for it and creates the directories
/// its outputs need. Runs once per attempt, under the write lease the caller holds over those
/// paths (`Materializer::prepare_outputs`).
pub async fn create_output_dirs(
    artifact_fs: &ArtifactFs,
    request: &CommandExecutionRequest,
    blocking_executor: &dyn BlockingExecutor,
    cancellations: &CancellationContext,
) -> buck2_error::Result<()> {
    let outputs: Vec<_> = request
        .outputs()
        .map(|output| {
            output.resolve(
                artifact_fs,
                Some(&ContentBasedPathHash::for_output_artifact()),
            )
        })
        .collect::<buck2_error::Result<Vec<_>>>()?;

    if request.outputs_cleanup {
        let output_paths = outputs
            .iter()
            .map(|output| output.path.to_owned())
            .collect::<Vec<_>>();
        blocking_executor
            .execute_io(
                Box::new(CleanOutputPaths {
                    paths: output_paths,
                }),
                cancellations,
            )
            .await
            .buck_error_context("Failed to cleanup output directory")?;
    }

    let project_fs = artifact_fs.fs();
    for output in outputs {
        if let Some(path) = output.path_to_create() {
            fs_util::create_dir_all(project_fs.resolve(path))?;
        }
    }

    Ok(())
}

enum LocalLaunchMode<'a> {
    Project(Option<&'a EnvironmentInheritance>),
    Mapped,
}

impl LocalLaunchMode<'_> {
    fn apply_environment(
        self,
        builder: &mut impl EnvironmentBuilder,
        working_directory: &AbsPath,
        env: impl IntoIterator<Item = (impl AsRef<OsStr>, impl AsRef<OsStr>)>,
    ) {
        match self {
            Self::Project(inheritance) => {
                apply_local_execution_environment(builder, working_directory, env, inheritance);
            }
            Self::Mapped => {
                apply_execution_environment(builder, env, Some(&EnvironmentInheritance::empty()));
            }
        }
    }
}

fn local_environment_rule(request: &CommandExecutionRequest) -> EnvironmentRule {
    if request.paths().is_mapped() {
        EnvironmentRule::Cleared
    } else {
        request.local_environment_rule()
    }
}

pub fn apply_local_execution_environment(
    builder: &mut impl EnvironmentBuilder,
    working_directory: &AbsPath,
    env: impl IntoIterator<Item = (impl AsRef<OsStr>, impl AsRef<OsStr>)>,
    env_inheritance: Option<&EnvironmentInheritance>,
) {
    apply_execution_environment(builder, env, env_inheritance);
    builder.set("PWD", working_directory.as_path());
}

fn apply_execution_environment(
    builder: &mut impl EnvironmentBuilder,
    env: impl IntoIterator<Item = (impl AsRef<OsStr>, impl AsRef<OsStr>)>,
    env_inheritance: Option<&EnvironmentInheritance>,
) {
    if let Some(env_inheritance) = env_inheritance {
        if env_inheritance.clear() {
            builder.clear();
        }

        for key in env_inheritance.exclusions() {
            builder.remove(key);
        }

        for (key, val) in env_inheritance.values() {
            builder.set(key, val);
        }
    }
    for (key, val) in env {
        builder.set(key, val);
    }
}

pub trait EnvironmentBuilder {
    fn clear(&mut self);

    fn set<K, V>(&mut self, key: K, val: V)
    where
        K: AsRef<OsStr>,
        V: AsRef<OsStr>;

    fn remove<K>(&mut self, key: K)
    where
        K: AsRef<OsStr>;
}

impl EnvironmentBuilder for Command {
    fn clear(&mut self) {
        Command::env_clear(self);
    }

    fn set<K, V>(&mut self, key: K, val: V)
    where
        K: AsRef<OsStr>,
        V: AsRef<OsStr>,
    {
        Command::env(self, key, val);
    }

    fn remove<K>(&mut self, key: K)
    where
        K: AsRef<OsStr>,
    {
        Command::env_remove(self, key);
    }
}

#[cfg(unix)]
mod unix {
    use std::os::unix::ffi::OsStrExt;

    use super::*;

    pub(super) async fn exec_via_forkserver(
        forkserver: &buck2_forkserver::client::ForkserverClient,
        exe: impl AsRef<OsStr>,
        args: impl IntoIterator<Item = impl AsRef<OsStr>>,
        env: impl IntoIterator<Item = (impl AsRef<OsStr>, impl AsRef<OsStr>)>,
        working_directory: &AbsPath,
        command_timeout: Option<Duration>,
        kill_process: DefaultKillProcess,
        launch_mode: LocalLaunchMode<'_>,
        liveliness_observer: impl LivelinessObserver + 'static,
        enable_miniperf: bool,
        cgroup_path: Option<CgroupPathBuf>,
        freeze_rx: impl ActionFreezeEventReceiver,
        network_access: Option<NetworkAccess>,
    ) -> buck2_error::Result<CommandResult> {
        let exe = exe.as_ref();

        let mut req = buck2_forkserver_proto::CommandRequest {
            exe: exe.as_bytes().to_vec(),
            argv: args
                .into_iter()
                .map(|s| s.as_ref().as_bytes().to_vec())
                .collect(),
            cwd: Some(buck2_forkserver_proto::WorkingDirectory {
                path: working_directory.as_path().as_os_str().as_bytes().to_vec(),
            }),
            env: vec![],
            timeout: command_timeout.map(|d| d.try_into()).transpose()?,
            enable_miniperf,
            std_redirects: None,
            graceful_shutdown_timeout_s: kill_process.graceful_shutdown_timeout_s,
            command_cgroup: cgroup_path.map(|p| p.to_string()),
            network_access: network_access.map(|n| n.into()),
            timeout_grace_period_s: kill_process.timeout_grace_period_s,
            kill_detached_descendants: Some(kill_process.kill_detached_descendants),
            mapped_execution: matches!(launch_mode, LocalLaunchMode::Mapped),
        };
        launch_mode.apply_environment(&mut req, working_directory, env);
        forkserver
            .execute(
                req,
                async move { liveliness_observer.while_alive().await },
                freeze_rx,
            )
            .await
    }

    trait CommandRequestExt {
        fn push_env_directive<D>(&mut self, directive: D)
        where
            D: Into<buck2_forkserver_proto::env_directive::Data>;
    }

    impl CommandRequestExt for buck2_forkserver_proto::CommandRequest {
        fn push_env_directive<D>(&mut self, directive: D)
        where
            D: Into<buck2_forkserver_proto::env_directive::Data>,
        {
            self.env.push(buck2_forkserver_proto::EnvDirective {
                data: Some(directive.into()),
            });
        }
    }

    impl EnvironmentBuilder for buck2_forkserver_proto::CommandRequest {
        fn clear(&mut self) {
            self.push_env_directive(buck2_forkserver_proto::EnvClear {});
        }

        fn set<K, V>(&mut self, key: K, val: V)
        where
            K: AsRef<OsStr>,
            V: AsRef<OsStr>,
        {
            self.push_env_directive(buck2_forkserver_proto::EnvSet {
                key: key.as_ref().as_bytes().to_vec(),
                value: val.as_ref().as_bytes().to_vec(),
            })
        }

        fn remove<K>(&mut self, key: K)
        where
            K: AsRef<OsStr>,
        {
            self.push_env_directive(buck2_forkserver_proto::EnvRemove {
                key: key.as_ref().as_bytes().to_vec(),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use std::assert_matches;
    use std::cell::Cell;
    use std::str;

    use buck2_artifact::artifact::artifact_type::Artifact;
    use buck2_artifact::artifact::source_artifact::SourceArtifact;
    use buck2_common::liveliness_observer::LivelinessGuard;
    use buck2_common::liveliness_observer::NoopLivelinessObserver;
    use buck2_core::cells::CellResolver;
    use buck2_core::cells::cell_root_path::CellRootPathBuf;
    use buck2_core::cells::name::CellName;
    use buck2_core::fs::buck_out_path::BuckOutPathResolver;
    use buck2_core::fs::project::ProjectRoot;
    use buck2_core::fs::project::ProjectRootTemp;
    use buck2_core::package::source_path::SourcePath;
    use buck2_error::internal_error;
    use buck2_execute::directory::INTERNER;
    use buck2_execute::execute::blocking::testing::DummyBlockingExecutor;
    use buck2_execute::execute::request::CommandExecutionPaths;
    use buck2_execute::execute::request::MappedInputTreeBuilder;
    use buck2_hash::BuckMutMap;
    use host_sharing::HostSharingStrategy;
    use tokio::sync::Semaphore;

    use super::*;
    use crate::materializer::core::DiskStateMaterializer;

    fn artifact_fs(project_fs: ProjectRoot) -> ArtifactFs {
        ArtifactFs::new(
            CellResolver::testing_with_name_and_path(
                CellName::testing_new("cell"),
                CellRootPathBuf::new(ProjectRelativePathBuf::unchecked_new("cell_path".into())),
            ),
            BuckOutPathResolver::new(ProjectRelativePathBuf::unchecked_new("buck_out/v2".into())),
            project_fs,
        )
    }

    #[test]
    fn test_shared_mapped_local_attempt_stages_input_in_mapped_cwd() -> buck2_error::Result<()> {
        let temp = ProjectRootTemp::new()?;
        let fs = artifact_fs(temp.path().dupe());
        temp.write_file("cell_path/pkg/original", "declared input");
        let artifact = Artifact::from(SourceArtifact::new(SourcePath::testing_new(
            "cell//pkg",
            "original",
        )));
        let digest = DigestConfig::testing_default();
        let value = ArtifactValue::file(FileMetadata::empty(digest.cas_digest_config()));
        let mapped_path = ProjectRelativePath::new("a/b/input").unwrap();
        let mut tree = MappedInputTreeBuilder::new();
        tree.insert(&artifact, mapped_path, &value)?;
        let paths = CommandExecutionPaths::new_shared_mapped(
            Arc::new(tree.finish(digest, &INTERNER)?),
            &fs,
            Vec::new(),
            ProjectRelativePath::new("work").unwrap().to_buf(),
            digest,
            None,
        )?;
        let request =
            CommandExecutionRequest::new(Vec::new(), Vec::new(), paths, Default::default());
        assert_eq!(local_environment_rule(&request), EnvironmentRule::Cleared);
        let attempt = MappedAttempt::prepare(&fs, &request)?;
        assert!(attempt.working_directory().as_str().ends_with("/work"));
        assert_eq!(
            fs_util::read_to_string(
                fs.fs()
                    .resolve(attempt.working_directory().join(mapped_path))
            )
            .categorize_internal()?,
            "declared input",
        );
        Ok(())
    }

    fn test_executor() -> buck2_error::Result<(LocalExecutor, AbsNormPathBuf, ProjectRootTemp)> {
        let temp = ProjectRootTemp::new().unwrap();
        let project_fs = temp.path();
        let artifact_fs = artifact_fs(project_fs.dupe());

        let executor = LocalExecutor::new(
            artifact_fs,
            Arc::new(DiskStateMaterializer::testing_new(project_fs.dupe())?),
            Arc::new(IncrementalDbState::db_disabled()),
            Arc::new(DummyBlockingExecutor {
                fs: project_fs.dupe(),
            }),
            Arc::new(HostSharingBroker::new(
                HostSharingStrategy::SmallerTasksFirst,
                1,
            )),
            temp.path().root().to_buf(),
            ForkserverAccess::None,
            ExecutorGlobalKnobs::default(),
            None,
            None,
            DaemonId::new(),
            None,
            "tenant".to_owned(),
            RemoteExecutorUseCase::buck2_default(),
        );

        Ok((executor, temp.path().root().to_buf(), temp))
    }

    #[tokio::test]
    async fn test_exec_cmd_environment() -> buck2_error::Result<()> {
        let (executor, root, _tmpdir) = test_executor()?;

        let interpreter = if cfg!(windows) { "powershell" } else { "sh" };
        let CommandResult { status, stdout, .. } = executor
            .exec(
                interpreter,
                ["-c", "echo $PWD; pwd"],
                &BuckMutMap::<String, String>::default(),
                ProjectRelativePath::empty(),
                None,
                DefaultKillProcess::default(),
                LocalLaunchMode::Project(None),
                NoopLivelinessObserver::create(),
                false,
                None,
                futures::stream::pending(),
                None,
            )
            .await?;
        assert_matches!(status, GatherOutputStatus::Finished { exit_code, .. } if exit_code == 0);

        let stdout = std::str::from_utf8(&stdout).buck_error_context("Invalid stdout")?;

        if cfg!(windows) {
            let lines: Vec<&str> = stdout.split("\r\n").collect();
            let expected_path = format!("{root}");

            assert_eq!(lines[3], expected_path);
            assert_eq!(lines[4], expected_path);
        } else {
            assert_eq!(stdout, format!("{root}\n{root}\n"));
        }

        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_exec_cmd_exact_environment() -> buck2_error::Result<()> {
        let (executor, _, _tmpdir) = test_executor()?;
        let CommandResult { status, stdout, .. } = executor
            .exec(
                "/usr/bin/env",
                std::iter::empty::<&str>(),
                [("PWD", "from-request")],
                ProjectRelativePath::empty(),
                None,
                DefaultKillProcess::default(),
                LocalLaunchMode::Mapped,
                NoopLivelinessObserver::create(),
                false,
                None,
                futures::stream::pending(),
                None,
            )
            .await?;
        assert_matches!(status, GatherOutputStatus::Finished { exit_code, .. } if exit_code == 0);
        assert_eq!(stdout, b"PWD=from-request\n");
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_exec_cmd_preserves_mapped_argv0() -> buck2_error::Result<()> {
        let (executor, root, _tmpdir) = test_executor()?;
        let script = root.join(ForwardRelativePath::unchecked_new("tool"));
        buck2_fs::symlink::symlink_file("/bin/sh", &script).categorize_internal()?;
        let CommandResult { status, stdout, .. } = executor
            .exec(
                "./tool",
                ["-c", "printf %s \"$0\""],
                std::iter::empty::<(&str, &str)>(),
                ProjectRelativePath::empty(),
                None,
                DefaultKillProcess::default(),
                LocalLaunchMode::Mapped,
                NoopLivelinessObserver::create(),
                false,
                None,
                futures::stream::pending(),
                None,
            )
            .await?;
        assert_matches!(status, GatherOutputStatus::Finished { exit_code, .. } if exit_code == 0);
        assert_eq!(stdout, b"./tool");
        Ok(())
    }

    #[cfg(fbcode_build)]
    #[tokio::test]
    async fn test_exec_cmd_timeout() -> buck2_error::Result<()> {
        let (executor, _, _tmpdir) = test_executor()?;

        let interpreter = if cfg!(windows) { "powershell" } else { "sh" };
        let command = if cfg!(windows) {
            "Start-Sleep -Seconds 2"
        } else {
            "sleep 2"
        };
        let CommandResult { status, .. } = executor
            .exec(
                interpreter,
                ["-c", command],
                &BuckMutMap::<String, String>::default(),
                ProjectRelativePath::empty(),
                Some(Duration::from_secs(1)),
                DefaultKillProcess::default(),
                LocalLaunchMode::Project(None),
                NoopLivelinessObserver::create(),
                false,
                None,
                futures::stream::pending(),
                None,
            )
            .await?;
        assert_matches!(status, GatherOutputStatus::TimedOut ( duration ) if duration == Duration::from_secs(1));

        Ok(())
    }

    #[cfg(unix)] // TODO: something similar on Windows: T123279320
    #[tokio::test]
    async fn test_exec_cmd_environment_filtering() -> buck2_error::Result<()> {
        let (executor, _root, _tmpdir) = test_executor()?;

        let CommandResult { status, stdout, .. } = executor
            .exec(
                "sh",
                ["-c", "echo $USER"],
                &BuckMutMap::<String, String>::default(),
                ProjectRelativePath::empty(),
                None,
                DefaultKillProcess::default(),
                LocalLaunchMode::Project(Some(&EnvironmentInheritance::empty())),
                NoopLivelinessObserver::create(),
                false,
                None,
                futures::stream::pending(),
                None,
            )
            .await?;
        assert_matches!(status, GatherOutputStatus::Finished { exit_code, .. } if exit_code == 0);
        assert_eq!(stdout, b"\n");

        Ok(())
    }

    /// Fills that wait at a gate, which counts the ones that got to it.
    struct Gate {
        started: Cell<usize>,
        open: Semaphore,
    }

    impl Gate {
        fn new() -> Self {
            Self {
                started: Cell::new(0),
                open: Semaphore::new(0),
            }
        }

        async fn fill(&self) -> buck2_error::Result<()> {
            self.started.set(self.started.get() + 1);
            self.open.acquire().await.expect("never closed").forget();
            Ok(())
        }

        fn let_through(&self, fills: usize) {
            self.open.add_permits(fills);
        }
    }

    #[tokio::test]
    async fn test_fills_are_made_at_once() {
        let gate = Gate::new();
        let fills = fill_each(0..3, |_| gate.fill());
        futures::pin_mut!(fills);

        assert!(futures::poll!(&mut fills).is_pending());
        assert_eq!(gate.started.get(), 3);

        gate.let_through(3);
        assert!(fills.await.is_ok());
    }

    #[tokio::test]
    async fn test_a_failed_fill_waits_for_the_others() {
        let gate = Gate::new();
        let fills = fill_each(0..3, |output| {
            let gate = &gate;
            async move {
                if output == 0 {
                    Err(internal_error!("The fill of `{output}` failed"))
                } else {
                    gate.fill().await
                }
            }
        });
        futures::pin_mut!(fills);

        assert!(futures::poll!(&mut fills).is_pending());
        assert_eq!(gate.started.get(), 2);

        gate.let_through(2);
        assert!(fills.await.is_err());
    }

    /// A hybrid local leg's manager liveliness is the command's own ANDed with the remote leg's
    /// claim guard (hybrid.rs `local_exec_cmd`). RE cancels that guard when it claims and restores
    /// it when it fails after claiming, so the leg must not be read as superseded while RE holds
    /// its claim: only the command's own liveliness counts.
    #[tokio::test]
    async fn test_hybrid_claim_guard_is_not_a_supersede() {
        let (command, _command_guard) = LivelinessGuard::create();
        let (claim, claim_guard) = LivelinessGuard::create();
        let leg: Arc<dyn LivelinessObserver> = Arc::new(command.dupe().and(claim));

        let claimed = claim_guard.cancel();
        assert!(
            !leg.is_alive().await,
            "the leg's liveliness reads ended while RE holds its claim"
        );
        assert!(
            !superseded_before_materialization(&command).await,
            "RE's claim alone must not cancel the local leg before materialization"
        );

        let _released = claimed.restore().expect("RE released its claim");
        assert!(
            leg.is_alive().await,
            "the leg's liveliness is back once RE fails after claiming"
        );
    }

    #[tokio::test]
    async fn test_superseded_when_command_liveliness_ends() {
        let (command, command_guard) = LivelinessGuard::create();
        assert!(
            !superseded_before_materialization(&command).await,
            "a live command is not superseded"
        );

        drop(command_guard);
        assert!(
            superseded_before_materialization(&command).await,
            "a command whose own liveliness ended (a superseded test session) is superseded"
        );
    }
}
