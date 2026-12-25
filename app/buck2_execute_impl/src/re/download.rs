/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::convert::Infallible;
use std::ops::ControlFlow;
use std::ops::FromResidual;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use buck2_common::file_ops::metadata::FileDigest;
use buck2_common::file_ops::metadata::FileMetadata;
use buck2_common::file_ops::metadata::Symlink;
use buck2_common::file_ops::metadata::TrackedFileDigest;
use buck2_core::execution_types::executor_config::RemoteExecutorUseCase;
use buck2_core::fs::artifact_path_resolver::ArtifactFs;
use buck2_core::fs::buck_out_path::BuildArtifactPath;
use buck2_core::fs::project_rel_path::ProjectRelativePathBuf;
use buck2_data::timing::Micros;
use buck2_directory::directory::entry::DirectoryEntry;
use buck2_error::BuckErrorContext;
use buck2_events::dispatch::console_message;
use buck2_events::dispatch::span_async;
use buck2_execute::artifact_value::ArtifactValue;
use buck2_execute::digest::CasDigestFromReExt;
use buck2_execute::digest_config::DigestConfig;
use buck2_execute::directory::ActionDirectoryBuilder;
use buck2_execute::directory::ActionDirectoryMember;
use buck2_execute::directory::extract_artifact_value;
use buck2_execute::directory::re_tree_to_directory;
use buck2_execute::execute::executor_stage_async;
use buck2_execute::execute::kind::RemoteCommandExecutionDetails;
use buck2_execute::execute::manager::CommandExecutionManager;
use buck2_execute::execute::manager::CommandExecutionManagerExt;
use buck2_execute::execute::manager::CommandExecutionManagerWithClaim;
use buck2_execute::execute::output::CommandStdStreams;
use buck2_execute::execute::request::CommandExecutionOutput;
use buck2_execute::execute::request::CommandExecutionOutputRef;
use buck2_execute::execute::request::CommandExecutionPaths;
use buck2_execute::execute::request::CommandExecutionRequest;
use buck2_execute::execute::request::validate_mapped_entry;
use buck2_execute::execute::result::CommandExecutionErrorType;
use buck2_execute::execute::result::CommandExecutionMetadata;
use buck2_execute::execute::result::CommandExecutionResult;
use buck2_execute::materialize::materializer::CasDownloadInfo;
use buck2_execute::materialize::materializer::DeclareArtifactPayload;
use buck2_execute::materialize::materializer::MaterializationPurpose;
use buck2_execute::materialize::materializer::MaterializeRequest;
use buck2_execute::materialize::materializer::Materializer;
use buck2_execute::re::action_identity::ReActionIdentity;
use buck2_execute::re::error::RemoteExecutionError;
use buck2_execute::re::manager::ManagedRemoteExecutionClient;
use buck2_execute::re::output_trees_download_config::OutputTreesDownloadConfig;
use buck2_execute::re::remote_action_result::RemoteActionResult;
use buck2_execute::re::ttl::re_expiration_from_ttl;
use buck2_fs::paths::PathResultExt;
use buck2_fs::paths::RelativePathBuf;
use buck2_fs::paths::forward_rel_path::ForwardRelativePath;
use buck2_hash::BuckMutInsertionMap;
use buck2_hash::BuckMutSet;
use buck2_util::time_span::AnchoredTimeSpanBuilder;
use dice_futures::cancellation::CancellationContext;
use dupe::Dupe;
use futures::FutureExt;
use futures::future;
use jiff::Timestamp;
use remote_execution as RE;

use crate::executors::local::materialize_inputs;
use crate::re::paranoid_download::ParanoidDownloader;
use crate::storage_resource_exhausted::is_storage_resource_exhausted;

pub async fn download_action_results(
    request: &CommandExecutionRequest,
    execution_time: AnchoredTimeSpanBuilder,
    materializer: &dyn Materializer,
    re_client: &ManagedRemoteExecutionClient,
    invocation_re_use_case: RemoteExecutorUseCase,
    digest_config: DigestConfig,
    manager: CommandExecutionManager,
    identity: &ReActionIdentity<'_>,
    stage: buck2_data::executor_stage_start::Stage,
    details: RemoteCommandExecutionDetails,
    response: &dyn RemoteActionResult,
    paranoid: Option<&ParanoidDownloader>,
    cancellations: &CancellationContext,
    action_exit_code: i32,
    artifact_fs: &ArtifactFs,
    materialize_failed_re_action_inputs: bool,
    materialize_failed_re_action_outputs: bool,
    additional_message: Option<String>,
    output_trees_download_config: &OutputTreesDownloadConfig,
) -> DownloadResult {
    let std_streams = response.std_streams(re_client, digest_config);
    let std_streams = async {
        if request.prefetch_lossy_stderr() {
            let always_shown = action_exit_code != 0 || request.always_print_stderr();
            std_streams.prefetch_lossy_stderr(always_shown).await
        } else {
            std_streams
        }
    };

    if action_exit_code != 0 && manager.inner.intend_to_fallback_on_failure {
        // Do not attempt to download outputs in this case so
        // as to avoid cancelling in-flight local execution:
        // either local already finished and the outputs are
        // already there, or local hasn't finished, and then
        // it will produce outputs.

        let std_streams = std_streams.await;
        return DownloadResult::Result(manager.failure(
            response.execution_kind(details),
            BuckMutInsertionMap::default(),
            CommandStdStreams::Remote(std_streams),
            Some(action_exit_code),
            CommandExecutionMetadata::from_re_timing(
                response.timing(),
                Some(execution_time.start_time()),
                execution_time.end_now(),
            ),
            additional_message,
            false,
        ));
    }
    let downloader = CasDownloader {
        materializer,
        re_client,
        digest_config,
        paranoid,
        output_trees_download_config,
    };

    let download = downloader.download(
        artifact_fs,
        manager,
        identity,
        stage,
        request.paths(),
        response,
        &details,
        cancellations,
    );

    let (download, std_streams) = future::join(download, std_streams).await;
    let (manager, outputs) = download?;

    let res = match action_exit_code {
        0 => manager.success(
            response.execution_kind(details),
            outputs,
            CommandStdStreams::Remote(std_streams),
            CommandExecutionMetadata::from_re_timing(
                response.timing(),
                Some(execution_time.start_time()),
                execution_time.end_now(),
            ),
        ),
        e => {
            let materialized_inputs = if materialize_failed_re_action_inputs {
                executor_stage_async(
                    buck2_data::ReStage {
                        stage: Some(buck2_data::MaterializeFailedInputs {}.into()),
                    },
                    async move {
                        // Read after the command, by whoever reads the action's error: kept
                        // as the build's outputs are.
                        match materialize_inputs(
                            artifact_fs,
                            materializer,
                            request,
                            digest_config,
                            invocation_re_use_case,
                            Vec::new(),
                            MaterializationPurpose::FinalOutput { required: true },
                        )
                        .await
                        {
                            Ok(materialized_paths) => Some(materialized_paths.paths.clone()),
                            Err(e) => {
                                // TODO(minglunli): Properly handle this and the error below and add a test for it.
                                console_message(format!(
                                    "Failed to materialize inputs for failed action: {e}"
                                ));
                                None
                            }
                        }
                    },
                )
                .await
            } else {
                None
            };

            let materialized_outputs = match materialize_failed_build_outputs(
                artifact_fs,
                materializer,
                request,
                &outputs,
                materialize_failed_re_action_outputs,
                invocation_re_use_case,
            )
            .await
            {
                Ok(materialized_paths) => Some(materialized_paths.clone()),
                Err(e) => {
                    console_message(format!(
                        "Failed to materialize outputs for failed action: {e}"
                    ));
                    None
                }
            };

            manager.failure(
                response.execution_kind_for_failed_actions(
                    details,
                    materialized_inputs,
                    materialized_outputs,
                ),
                outputs,
                CommandStdStreams::Remote(std_streams),
                Some(e),
                CommandExecutionMetadata::from_re_timing(
                    response.timing(),
                    Some(execution_time.start_time()),
                    execution_time.end_now(),
                ),
                additional_message,
                false,
            )
        }
    };

    DownloadResult::Result(res)
}

async fn materialize_failed_build_outputs(
    artifact_fs: &ArtifactFs,
    materializer: &dyn Materializer,
    request: &CommandExecutionRequest,
    available_outputs: &BuckMutInsertionMap<CommandExecutionOutput, ArtifactValue>,
    materialize_failed_re_action_outputs: bool,
    re_use_case: RemoteExecutorUseCase,
) -> buck2_error::Result<Vec<ProjectRelativePathBuf>> {
    let mut paths = vec![];
    if !materialize_failed_re_action_outputs && request.outputs_for_error_handler().is_empty() {
        // Nothing to materialize
        return Ok(paths);
    }

    let materialize_select_outputs: BuckMutSet<&BuildArtifactPath> =
        request.outputs_for_error_handler().iter().collect();

    let mut artifacts = Vec::new();
    for output in request.outputs() {
        if let CommandExecutionOutputRef::BuildArtifact { path, .. } = output {
            // If materialize_failed_re_action_outputs is not set and materialize_select_outputs is not empty,
            // only materialize outputs in the set. Otherwise, materialize all outputs.
            if !materialize_failed_re_action_outputs
                && !materialize_select_outputs.is_empty()
                && !materialize_select_outputs.contains(path)
            {
                continue;
            }

            let value = available_outputs.get(&output.cloned());
            let content_hash = value.and_then(|value| {
                if path.is_content_based_path() {
                    Some(value.content_based_path_hash())
                } else {
                    None
                }
            });

            let resolved = artifact_fs.resolve_build(path, content_hash.as_ref())?;
            // An output the failed run did not produce has nothing to materialize. Its path is
            // still reported, and the error handler decides what its absence means.
            if let Some(value) = value {
                artifacts.push((resolved.clone(), value.dupe()));
            }
            paths.push(resolved);
        }
    }

    if !artifacts.is_empty() {
        let response = materializer
            .materialize(MaterializeRequest {
                artifacts,
                outputs: Vec::new(),
                purpose: MaterializationPurpose::FinalOutput { required: true },
                re_use_case,
            })
            .await?;
        for result in response.results {
            result?;
        }
        // These are read after the command, by a human or by whatever reads the paths the event
        // names, which no lease can cover, so they are kept as the build's outputs are; the
        // error handler reads its outputs under a lease of its own
        // (`materialize_outputs_for_error_handler`).
        drop(response.lease);
    }

    Ok(paths)
}

pub struct CasDownloader<'a> {
    pub materializer: &'a dyn Materializer,
    pub re_client: &'a ManagedRemoteExecutionClient,
    pub digest_config: DigestConfig,
    pub paranoid: Option<&'a ParanoidDownloader>,
    pub output_trees_download_config: &'a OutputTreesDownloadConfig,
}

/// Where a download's time went. Measured for every download; reported for cache hits. A phase
/// the download did not reach, because it failed earlier, stays `None`.
#[derive(Default)]
struct DownloadPhases {
    tree_admission: Option<Duration>,
    tree_fetch: Option<Duration>,
    local_bookkeeping: Option<Duration>,
    tree_count: u64,
}

impl DownloadPhases {
    fn to_proto(&self) -> buck2_data::CacheHitTimings {
        let us = |d: Option<Duration>| d.map(|d| Micros::from(d).into());
        buck2_data::CacheHitTimings {
            tree_admission_us: us(self.tree_admission),
            tree_fetch_us: us(self.tree_fetch),
            local_bookkeeping_us: us(self.local_bookkeeping),
            declare_us: None,
            tree_count: self.tree_count,
        }
    }
}

impl CasDownloader<'_> {
    async fn download(
        &self,
        artifact_fs: &ArtifactFs,
        manager: CommandExecutionManager,
        identity: &ReActionIdentity<'_>,
        stage: buck2_data::executor_stage_start::Stage,
        paths: &CommandExecutionPaths,
        output_spec: &dyn RemoteActionResult,
        details: &RemoteCommandExecutionDetails,
        cancellations: &CancellationContext,
    ) -> ControlFlow<
        DownloadResult,
        (
            CommandExecutionManagerWithClaim,
            BuckMutInsertionMap<CommandExecutionOutput, ArtifactValue>,
        ),
    > {
        let manager = manager.with_execution_kind(output_spec.execution_kind(details.clone()));
        let is_cache_hit = matches!(stage, buck2_data::executor_stage_start::Stage::CacheHit(_));
        span_async(
            buck2_data::ExecutorStageStart { stage: Some(stage) },
            async {
                let mut phases = DownloadPhases::default();
                let result = self
                    .download_inner(
                        artifact_fs,
                        manager,
                        identity,
                        paths,
                        output_spec,
                        details,
                        cancellations,
                        &mut phases,
                    )
                    .await;
                let end = buck2_data::ExecutorStageEnd {
                    cache_hit: is_cache_hit.then(|| phases.to_proto()),
                    ..Default::default()
                };
                (result, end)
            },
        )
        .await
    }

    async fn download_inner(
        &self,
        artifact_fs: &ArtifactFs,
        manager: CommandExecutionManager,
        identity: &ReActionIdentity<'_>,
        paths: &CommandExecutionPaths,
        output_spec: &dyn RemoteActionResult,
        details: &RemoteCommandExecutionDetails,
        cancellations: &CancellationContext,
        phases: &mut DownloadPhases,
    ) -> ControlFlow<
        DownloadResult,
        (
            CommandExecutionManagerWithClaim,
            BuckMutInsertionMap<CommandExecutionOutput, ArtifactValue>,
        ),
    > {
        let now = Timestamp::now();
        let expires = re_expiration_from_ttl(now, output_spec.ttl(), &identity.action_key);
        // Derived from the clamped expiration rather than the raw TTL so that the two can't
        // disagree, and because the difference of two in-range datetimes can't overflow.
        let ttl = expires.duration_since(now);
        let info = CasDownloadInfo::new_execution(
            details.action_digest.dupe(),
            self.re_client.use_case,
            now,
            ttl,
        );
        let outputs = self
            .extract_artifacts(identity, paths, output_spec, expires, &info, phases)
            .await;

        let outputs = match outputs {
            Ok(outputs) => outputs,
            Err(e) => {
                let error: buck2_error::Error =
                    e.context(format!("action_digest={}", details.action_digest));
                let is_storage_resource_exhausted = error
                    .find_typed_context::<RemoteExecutionError>()
                    .is_some_and(|re_client_error| {
                        is_storage_resource_exhausted(re_client_error.as_ref())
                    });
                let error_type = if is_storage_resource_exhausted {
                    CommandExecutionErrorType::StorageResourceExhausted
                } else {
                    CommandExecutionErrorType::Other
                };
                return ControlFlow::Break(DownloadResult::Result(manager.error_classified(
                    "extract_artifacts",
                    error,
                    error_type,
                )));
            }
        };

        let manager = match self.paranoid {
            Some(paranoid) => {
                let to_download = match output_payloads(artifact_fs, &outputs) {
                    Ok(to_download) => to_download,
                    Err(e) => {
                        return ControlFlow::Break(DownloadResult::Result(manager.error(
                            "extract_artifacts",
                            e.context(format!("action_digest={}", details.action_digest)),
                        )));
                    }
                };
                paranoid
                    .declare_cas_many(self.materializer, manager, info, to_download, cancellations)
                    .await
                    .map_break(DownloadResult::Result)?
            }
            None => {
                let start = Instant::now();
                let manager = manager.claim().await;
                *phases.local_bookkeeping.get_or_insert_default() += Instant::now() - start;
                manager
            }
        };

        ControlFlow::Continue((manager, outputs))
    }

    async fn extract_artifacts(
        &self,
        identity: &ReActionIdentity<'_>,
        paths: &CommandExecutionPaths,
        output_spec: &dyn RemoteActionResult,
        expires: Timestamp,
        info: &CasDownloadInfo,
        phases: &mut DownloadPhases,
    ) -> buck2_error::Result<BuckMutInsertionMap<CommandExecutionOutput, ArtifactValue>> {
        phases.tree_count = output_spec.output_directories().len() as u64;
        let mut start = Instant::now();
        let mapped = paths.is_mapped();
        let mut output_tree = if mapped {
            ActionDirectoryBuilder::empty_non_exhaustive()
        } else {
            paths.input_directory().clone().into_builder()
        };
        let mut seen = BuckMutSet::default();
        let mut parse_path = |name| {
            let path = re_forward_path(name)?;
            if mapped && (!paths.contains_mapped_output(path) || !seen.insert(path)) {
                return Err(buck2_error::internal_error!(
                    "Unexpected or duplicate mapped output `{path}`"
                ));
            }
            Ok(path)
        };

        for x in output_spec.output_files() {
            let digest = FileDigest::from_re(&x.digest.digest, self.digest_config)?;
            let digest = TrackedFileDigest::new_expires(
                digest,
                expires,
                self.digest_config.cas_digest_config(),
            );

            let entry = DirectoryEntry::Leaf(ActionDirectoryMember::File(FileMetadata {
                digest,
                is_executable: x.executable,
            }));

            output_tree.insert(parse_path(x.name.as_str())?, entry)?;
        }

        for x in output_spec.output_symlinks() {
            if mapped {
                return Err(buck2_error::buck2_error!(
                    buck2_error::ErrorTag::Input,
                    "Cannot relocate standalone symlink at `{}`",
                    x.name
                ));
            }
            let entry =
                DirectoryEntry::Leaf(ActionDirectoryMember::Symlink(Arc::new(Symlink::new(
                    RelativePathBuf::from_system_path(Path::new(&x.target))
                        .categorize_internal()?,
                ))));
            output_tree.insert(parse_path(x.name.as_str())?, entry)?;
        }
        *phases.local_bookkeeping.get_or_insert_default() += Instant::now() - start;

        let output_directories = output_spec.output_directories();
        let remote_digests: Vec<_> = output_directories
            .iter()
            .map(|dir| &dir.tree_digest)
            .filter(|digest| !self.digest_config.is_empty_re_tree(digest))
            .cloned()
            .collect();

        let tree_permit = if let Some(semaphore) = self.output_trees_download_config.semaphore()
            && !remote_digests.is_empty()
        {
            let blob_size = remote_digests
                .iter()
                .map(|digest| digest.size_in_bytes)
                .sum::<i64>();
            let blob_size: u32 = blob_size
                .try_into()
                .unwrap_or(semaphore.max_concurrent_bytes);

            start = Instant::now();
            let permit = semaphore
                .semaphore
                .acquire_many(blob_size.min(semaphore.max_concurrent_bytes))
                .await?;
            phases.tree_admission = Some(Instant::now() - start);
            Some(permit)
        } else {
            None
        };

        let mut remote_trees = if remote_digests.is_empty() {
            Vec::new().into_iter()
        } else {
            start = Instant::now();
            let trees = self
                .re_client
                .download_typed_blobs::<RE::Tree>(Some(identity), remote_digests, info)
                .boxed()
                .await
                .buck_error_context("Failed to download trees")?;
            phases.tree_fetch = Some(Instant::now() - start);
            trees.into_iter()
        };

        start = Instant::now();
        for dir in output_directories {
            let entry = if self.digest_config.is_empty_re_tree(&dir.tree_digest) {
                ActionDirectoryBuilder::empty_exhaustive()
            } else {
                let tree = remote_trees.next().ok_or_else(|| {
                    buck2_error::buck2_error!(
                        buck2_error::ErrorTag::CasBlobCountMismatch,
                        "Missing downloaded tree for `{}`",
                        dir.tree_digest
                    )
                })?;
                re_tree_to_directory(&tree, &expires, self.digest_config)?
            };
            let path = parse_path(dir.path.as_str())?;
            let entry = DirectoryEntry::Dir(entry);
            if mapped {
                validate_mapped_entry(path.into(), &entry)?;
            }
            output_tree.insert(path, entry)?;
        }
        drop(tree_permit);

        let requested_outputs = paths.outputs_with_paths();
        let mut outputs = BuckMutInsertionMap::with_capacity(requested_outputs.len());

        for (requested, path) in requested_outputs {
            let value = extract_artifact_value(&output_tree, path, self.digest_config)?;
            if let Some(value) = value {
                outputs.insert(requested.cloned(), value);
            }
        }

        *phases.local_bookkeeping.get_or_insert_default() += Instant::now() - start;

        Ok(outputs)
    }
}

/// The outputs at the paths they resolve to, for the paranoid download to put there.
fn output_payloads(
    artifact_fs: &ArtifactFs,
    outputs: &BuckMutInsertionMap<CommandExecutionOutput, ArtifactValue>,
) -> buck2_error::Result<Vec<DeclareArtifactPayload>> {
    outputs
        .iter()
        .map(|(output, value)| {
            let content_hash = output
                .has_content_based_path()
                .then(|| value.content_based_path_hash());
            Ok(DeclareArtifactPayload {
                path: output
                    .as_ref()
                    .resolve(artifact_fs, content_hash.as_ref())?
                    .path
                    .to_owned(),
                artifact: value.dupe(),
            })
        })
        .collect()
}

/// Takes a path that came from RE and tries to convert it to
/// a `ForwardRelativePath`. These paths are supposed to be forward relative,
/// so if the conversion fails, RE is broken.
fn re_forward_path(re_path: &str) -> buck2_error::Result<&ForwardRelativePath> {
    // RE sends us paths with trailing slash.
    ForwardRelativePath::new_trim_trailing_slashes(re_path)
        .categorize_internal()
        .buck_error_context("Path received from RE is not normalized.")
}

/// Did this download work out?
pub enum DownloadResult {
    /// Got a result: might be a success, might be a failure. Caller needs to deal with this
    /// result.
    Result(CommandExecutionResult),
}

impl FromResidual<ControlFlow<Self, Infallible>> for DownloadResult {
    fn from_residual(residual: ControlFlow<Self, Infallible>) -> Self {
        match residual {
            ControlFlow::Break(v) => v,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_download_phases_to_proto() {
        let phases = DownloadPhases {
            tree_admission: None,
            tree_fetch: Some(Duration::from_micros(2)),
            local_bookkeeping: Some(Duration::from_micros(3)),
            tree_count: 1,
        };
        assert_eq!(
            phases.to_proto(),
            buck2_data::CacheHitTimings {
                tree_admission_us: None,
                tree_fetch_us: Some(2),
                local_bookkeeping_us: Some(3),
                declare_us: None,
                tree_count: 1,
            },
            "each phase goes to its own field, and an unmeasured one stays unset"
        );
    }
}

#[cfg(test)]
mod mapped_result_tests {
    use buck2_artifact::artifact::output_type::OutputType;
    use buck2_core::configuration::data::ConfigurationData;
    use buck2_core::deferred::base_deferred_key::BaseDeferredKey;
    use buck2_core::fs::buck_out_path::BuckOutPathKind;
    use buck2_core::fs::project::ProjectRootTemp;
    use buck2_core::target::configured_target_label::ConfiguredTargetLabel;
    use buck2_events::dispatch::EventDispatcher;
    use buck2_events::dispatch::with_dispatcher;
    use buck2_execute::digest::CasDigestToReExt;
    use buck2_execute::execute::target::CommandExecutionTarget;
    use buck2_execute::re::manager::UnconfiguredRemoteExecutionClient;
    use buck2_execute::re::remote_action_result::ActionCacheResult;
    use buck2_fs::paths::forward_rel_path::ForwardRelativePathBuf;
    use prost::Message;

    use super::*;
    use crate::materializer::core::DiskStateMaterializer;

    #[derive(Debug)]
    struct MappedResultTarget;

    impl CommandExecutionTarget for MappedResultTarget {
        fn re_action_key(&self) -> String {
            "mapped-result".to_owned()
        }

        fn re_affinity_key(&self) -> String {
            String::new()
        }

        fn as_proto_action_key(&self) -> buck2_data::ActionKey {
            buck2_data::ActionKey::default()
        }

        fn as_proto_action_name(&self) -> buck2_data::ActionName {
            buck2_data::ActionName::default()
        }
    }

    fn build_output(name: &str, output_type: OutputType) -> CommandExecutionOutput {
        let owner = BaseDeferredKey::TargetLabel(ConfiguredTargetLabel::testing_parse(
            "root//pkg:owner",
            ConfigurationData::testing_new(),
        ));
        CommandExecutionOutput::BuildArtifact {
            path: BuildArtifactPath::new(
                owner,
                ForwardRelativePathBuf::unchecked_new(name.to_owned()),
                BuckOutPathKind::Configuration,
            ),
            output_type,
        }
    }

    fn file_digest(content: &[u8]) -> FileDigest {
        FileDigest::from_content(content, DigestConfig::testing_default().cas_digest_config())
    }

    fn output_file(name: &str, digest: &FileDigest) -> RE::TFile {
        RE::TFile {
            name: name.to_owned(),
            digest: RE::DigestWithStatus {
                digest: digest.to_re(),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    async fn extract_mapped_result(
        outputs: impl IntoIterator<Item = (CommandExecutionOutput, &'static str)>,
        action_result: RE::TActionResult2,
    ) -> buck2_error::Result<BuckMutInsertionMap<CommandExecutionOutput, ArtifactValue>> {
        let digest_config = DigestConfig::testing_default();
        let paths = CommandExecutionPaths::new_mapped(
            Vec::new(),
            outputs
                .into_iter()
                .map(|(output, name)| {
                    (
                        output,
                        ProjectRelativePathBuf::unchecked_new(name.to_owned()),
                    )
                })
                .collect(),
            ProjectRelativePathBuf::default(),
            digest_config,
            None,
        )
        .expect("valid mapped output declarations");
        let target = MappedResultTarget;
        let identity = with_dispatcher(EventDispatcher::null(), || {
            ReActionIdentity::new(&target, None, &paths)
        });
        let use_case = RemoteExecutorUseCase::buck2_default();
        let re_client =
            UnconfiguredRemoteExecutionClient::testing_new_dummy().with_use_case(use_case);
        let temp = ProjectRootTemp::new().unwrap();
        let materializer = DiskStateMaterializer::testing_new(temp.path().dupe()).unwrap();
        let response = ActionCacheResult(
            RE::ActionResultResponse {
                action_result,
                ..Default::default()
            },
            buck2_data::CacheType::ActionCache,
        );

        CasDownloader {
            materializer: &materializer,
            re_client: &re_client,
            digest_config,
            paranoid: None,
            output_trees_download_config: &OutputTreesDownloadConfig::new(None),
        }
        .extract_artifacts(
            &identity,
            &paths,
            &response,
            Timestamp::UNIX_EPOCH,
            &CasDownloadInfo::new_test_artifact(use_case),
            &mut DownloadPhases::default(),
        )
        .await
    }

    #[tokio::test]
    async fn test_mapped_result_files_bind_to_buck_artifacts_by_path() {
        let a = build_output("buck-a.txt", OutputType::File);
        let z = build_output("buck-z.txt", OutputType::File);
        let a_digest = file_digest(b"artifact a");
        let z_digest = file_digest(b"artifact z with different content");

        // Mapped sorting reverses the Buck artifact order. The response reverses it again.
        let outputs = extract_mapped_result(
            [
                (a.as_ref().cloned(), "out/z.txt"),
                (z.as_ref().cloned(), "out/a.txt"),
            ],
            RE::TActionResult2 {
                output_files: vec![
                    output_file("out/z.txt", &a_digest),
                    output_file("out/a.txt", &z_digest),
                ],
                ..Default::default()
            },
        )
        .await
        .unwrap();

        assert_eq!(outputs.len(), 2);
        assert_eq!(
            outputs.get(&a).and_then(ArtifactValue::digest),
            Some(&a_digest)
        );
        assert_eq!(
            outputs.get(&z).and_then(ArtifactValue::digest),
            Some(&z_digest)
        );
    }

    #[tokio::test]
    async fn test_mapped_result_rejects_undeclared_file() {
        let output = build_output("buck-file.txt", OutputType::File);
        let digest = file_digest(b"file contents");
        let error = extract_mapped_result(
            [(output, "out/declared.txt")],
            RE::TActionResult2 {
                output_files: vec![
                    output_file("out/declared.txt", &digest),
                    output_file("out/extra.txt", &digest),
                ],
                ..Default::default()
            },
        )
        .await
        .expect_err("the result contains an undeclared file");

        let message = format!("{error:#}");
        assert!(
            message.contains("mapped output `out/extra.txt`"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn test_mapped_result_rejects_duplicate_file() {
        let output = build_output("buck-file.txt", OutputType::File);
        let error = extract_mapped_result(
            [(output, "out/file.txt")],
            RE::TActionResult2 {
                output_files: vec![
                    output_file("out/file.txt", &file_digest(b"first file")),
                    output_file("out/file.txt", &file_digest(b"second file")),
                ],
                ..Default::default()
            },
        )
        .await
        .expect_err("the result contains two files at one mapped path");

        let message = format!("{error:#}");
        assert!(
            message.contains("mapped output `out/file.txt`"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn test_mapped_result_rejects_standalone_symlink_at_declared_path() {
        let error = extract_mapped_result(
            [
                (build_output("buck-link", OutputType::File), "out/link"),
                (build_output("buck-target", OutputType::File), "out/target"),
            ],
            RE::TActionResult2 {
                output_symlinks: vec![RE::TSymlink {
                    name: "out/link".to_owned(),
                    target: "target".to_owned(),
                    ..Default::default()
                }],
                output_files: vec![output_file("out/target", &file_digest(b"target"))],
                ..Default::default()
            },
        )
        .await
        .expect_err("a declared output is a standalone symlink");
        assert!(error.has_tag(buck2_error::ErrorTag::Input), "{error:#}");

        let message = format!("{error:#}");
        assert!(
            message.contains("standalone symlink at `out/link`"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn test_mapped_result_extracts_empty_directory_without_rpc() {
        let output = build_output("buck-dir", OutputType::Directory);
        let tree = RE::Tree {
            root: Some(RE::Directory::default()),
            children: Vec::new(),
        };
        let outputs = extract_mapped_result(
            [(output.as_ref().cloned(), "out/dir")],
            RE::TActionResult2 {
                output_directories: vec![RE::TDirectory2 {
                    path: "out/dir".to_owned(),
                    tree_digest: file_digest(&tree.encode_to_vec()).to_re(),
                    root_directory_digest: file_digest(&[]).to_re(),
                    ..Default::default()
                }],
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let value = outputs
            .get(&output)
            .expect("the directory output is present");
        let DirectoryEntry::Dir(dir) = value.entry() else {
            panic!("expected a directory, got {value:?}");
        };
        assert!(dir.exhaustiveness_hash().is_exhaustive());
        assert!(dir.entries().into_iter().next().is_none());
    }
}
