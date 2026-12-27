/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! What an incremental action, one run with `no_outputs_cleanup`, starts its next run from: the
//! outputs its last run left, as a record kept per action, rather than whatever its paths happen
//! to hold. The action writes the record from `buck2_action_impl`, the executors read it in
//! `buck2_execute_impl`, where the sqlite database behind the store lives too, and the daemon
//! attaches the store in `buck2_server`, so the types are here, as the dep-file cache's are.

use std::sync::Arc;

use allocative::Allocative;
use buck2_common::file_ops::metadata::FileDigest;
use buck2_core::content_hash::ContentBasedPathHash;
use buck2_core::fs::project_rel_path::ProjectRelativePathBuf;
use buck2_directory::directory::entry::DirectoryEntry;
use buck2_fs::paths::forward_rel_path::ForwardRelativePathBuf;
use buck2_hash::BuckFixedSortedMap;
use dice::UserComputationData;
use dupe::Dupe;

use crate::artifact_value::ArtifactValue;
use crate::execute::kind::CommandExecutionKind;
use crate::execute::request::CommandExecutionOutput;
use crate::execute::result::CommandExecutionResult;
use crate::execute::result::CommandExecutionStatus;
use crate::materialize::materializer::Materializer;

/// An incremental action's record, keyed in the store by the action
/// (`RunActionKey::incremental_state_key`).
#[derive(Debug, Allocative)]
pub enum IncrementalRecord {
    /// The outputs a run returned, by their path within the action's output directory. The record
    /// lacks a declared output that the run did not return. In that case, the next remote run
    /// starts clean, and the next local run starts from the outputs the record has.
    Outputs(BuckFixedSortedMap<ForwardRelativePathBuf, RecordedOutput>),
    /// The last local run did not succeed, and its outputs are whatever it left at its paths. The
    /// next local run starts from those, as a tool expects after its own failure; nothing vouches
    /// for them. The next remote run starts clean.
    Leftovers,
}

impl IncrementalRecord {
    /// Returns the record of `result` for the action's next run. A success or a remote failure is
    /// recorded as `Outputs`, with the outputs it returned. A local run that did not succeed is
    /// recorded as `Leftovers`. For any other result, returns `None`, and the action's record
    /// stays as it is.
    pub fn of_result(result: &CommandExecutionResult) -> Option<Self> {
        match &result.report.status {
            CommandExecutionStatus::Success { .. } => {}
            status
                if matches!(
                    status.execution_kind(),
                    Some(
                        CommandExecutionKind::Local { .. }
                            | CommandExecutionKind::LocalWorker { .. }
                            | CommandExecutionKind::LocalWorkerInit { .. }
                    )
                ) =>
            {
                return Some(Self::Leftovers);
            }
            CommandExecutionStatus::Failure { .. } => {}
            _ => return None,
        }
        Some(Self::Outputs(
            result
                .outputs
                .iter()
                .filter_map(|(output, value)| match output {
                    CommandExecutionOutput::BuildArtifact { path, .. } => {
                        Some((path.path().to_buf(), RecordedOutput::Value(value.dupe())))
                    }
                    CommandExecutionOutput::TestPath { .. } => None,
                })
                .collect(),
        ))
    }
}

/// One output of a record.
#[derive(Debug, Clone, Dupe, Allocative)]
pub enum RecordedOutput {
    /// The value, whole. It holds the value's tracked digests, so that the stash keeps a locally
    /// made output's blobs for as long as the record does.
    Value(ArtifactValue),
    /// A directory reloaded from the database, known by its fingerprint alone: the tree is the
    /// materializer's, which has it whole if it still tracks it.
    DirectoryFingerprint(FileDigest),
}

impl RecordedOutput {
    /// The hash this output's content-based path resolves with.
    pub fn content_based_path_hash(&self) -> buck2_error::Result<ContentBasedPathHash> {
        match self {
            // An action's own output carries an inferred hash, the digest's; an explicit one is
            // set only on projected artifacts, which no action declares.
            Self::Value(value) => Ok(value.content_based_path_hash()),
            Self::DirectoryFingerprint(fingerprint) => {
                ContentBasedPathHash::new(fingerprint.raw_digest().as_bytes())
            }
        }
    }
}

/// The values of recorded outputs, in order. A directory the record knows by its fingerprint
/// alone is asked of `materializer` at the path given with it, where the record left it; `None`
/// when the materializer no longer holds one of those whole, which leaves nothing to start from.
pub async fn recorded_values(
    outputs: Vec<(&RecordedOutput, ProjectRelativePathBuf)>,
    materializer: &dyn Materializer,
) -> buck2_error::Result<Option<Vec<ArtifactValue>>> {
    let mut values = Vec::with_capacity(outputs.len());
    let mut fingerprinted = Vec::new();
    for (recorded, left_at) in outputs {
        match recorded {
            RecordedOutput::Value(value) => values.push(Some(value.dupe())),
            RecordedOutput::DirectoryFingerprint(fingerprint) => {
                fingerprinted.push((values.len(), left_at, fingerprint));
                values.push(None);
            }
        }
    }
    if !fingerprinted.is_empty() {
        let entries = materializer
            .get_artifact_entries_for_materialized_paths(
                fingerprinted
                    .iter()
                    .map(|(_, left_at, _)| left_at.clone())
                    .collect(),
                false,
            )
            .await?;
        for ((index, _, fingerprint), entry) in fingerprinted.into_iter().zip(entries) {
            match entry {
                Some((_, DirectoryEntry::Dir(dir))) if dir.fingerprint().data() == fingerprint => {
                    values[index] = Some(ArtifactValue::dir(dir));
                }
                _ => return Ok(None),
            }
        }
    }
    Ok(values.into_iter().collect())
}

/// The incremental records, one per action.
pub trait IncrementalStore: Send + Sync + 'static {
    fn get(&self, key: &str) -> Option<Arc<IncrementalRecord>>;

    /// Replaces the action's record.
    fn insert(&self, key: &str, record: IncrementalRecord);
}

struct IncrementalStoreHolder(Option<Arc<dyn IncrementalStore>>);

pub trait SetIncrementalStore {
    fn set_incremental_store(&mut self, store: Option<Arc<dyn IncrementalStore>>);
}

pub trait HasIncrementalStore {
    fn get_incremental_store(&self) -> Option<&dyn IncrementalStore>;
}

impl SetIncrementalStore for UserComputationData {
    fn set_incremental_store(&mut self, store: Option<Arc<dyn IncrementalStore>>) {
        self.data.set(IncrementalStoreHolder(store));
    }
}

impl HasIncrementalStore for UserComputationData {
    fn get_incremental_store(&self) -> Option<&dyn IncrementalStore> {
        self.data
            .get::<IncrementalStoreHolder>()
            .ok()
            .and_then(|holder| holder.0.as_deref())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use buck2_artifact::artifact::output_type::OutputType;
    use buck2_build_signals::env::WaitingData;
    use buck2_common::file_ops::metadata::FileMetadata;
    use buck2_common::file_ops::metadata::TrackedFileDigest;
    use buck2_common::liveliness_observer::NoopLivelinessObserver;
    use buck2_core::configuration::data::ConfigurationData;
    use buck2_core::deferred::base_deferred_key::BaseDeferredKey;
    use buck2_core::execution_types::executor_config::RemoteExecutorUseCase;
    use buck2_core::fs::buck_out_path::BuckOutPathKind;
    use buck2_core::fs::buck_out_path::BuildArtifactPath;
    use buck2_core::target::configured_target_label::ConfiguredTargetLabel;
    use buck2_data::local_command::EnvironmentRule;
    use buck2_events::dispatch::EventDispatcher;
    use buck2_util::time_span::TimeSpan;

    use super::*;
    use crate::digest_config::DigestConfig;
    use crate::execute::action_digest::ActionDigest;
    use crate::execute::claim::MutexClaimManager;
    use crate::execute::kind::RemoteCommandExecutionDetails;
    use crate::execute::kind::RemoteExecutionOrigin;
    use crate::execute::manager::CommandExecutionManager;
    use crate::execute::manager::CommandExecutionManagerExt;
    use crate::execute::result::CommandExecutionMetadata;

    fn action_digest() -> ActionDigest {
        ActionDigest::empty(DigestConfig::testing_default().cas_digest_config())
    }

    fn remote() -> CommandExecutionKind {
        CommandExecutionKind::Remote {
            details: RemoteCommandExecutionDetails {
                action_digest: action_digest(),
                remote_dep_file_key: None,
                session_id: None,
                use_case: RemoteExecutorUseCase::buck2_default(),
                platform: Default::default(),
            },
            queue_time: Duration::ZERO,
            materialized_inputs_for_failed: None,
            materialized_outputs_for_failed_actions: None,
            origin: RemoteExecutionOrigin::Executed,
            re_worker: None,
        }
    }

    fn local() -> CommandExecutionKind {
        CommandExecutionKind::Local {
            digest: action_digest(),
            command: Vec::new(),
            env: Default::default(),
            working_directory: Default::default(),
            environment_rule: EnvironmentRule::Unspecified,
        }
    }

    fn failure(execution_kind: CommandExecutionKind) -> CommandExecutionStatus {
        CommandExecutionStatus::Failure {
            execution_kind,
            missing_materialized_inputs: false,
        }
    }

    /// A file whose content is the output's name.
    fn value(name: &str) -> ArtifactValue {
        ArtifactValue::file(FileMetadata {
            digest: TrackedFileDigest::from_content(
                name.as_bytes(),
                DigestConfig::testing_default().cas_digest_config(),
            ),
            is_executable: false,
        })
    }

    /// A run that ended with `status` and returned the outputs in `names`.
    fn result(status: CommandExecutionStatus, names: &[&str]) -> CommandExecutionResult {
        let owner = BaseDeferredKey::TargetLabel(ConfiguredTargetLabel::testing_parse(
            "cell//pkg:target",
            ConfigurationData::testing_new(),
        ));
        let outputs = names
            .iter()
            .map(|name| {
                let output = CommandExecutionOutput::BuildArtifact {
                    path: BuildArtifactPath::new(
                        owner.dupe(),
                        ForwardRelativePathBuf::unchecked_new((*name).to_owned()),
                        BuckOutPathKind::Configuration,
                    ),
                    output_type: OutputType::File,
                };
                (output, value(name))
            })
            .collect();
        let mut result = CommandExecutionManager::new(
            Box::new(MutexClaimManager::new()),
            EventDispatcher::null(),
            NoopLivelinessObserver::create(),
            WaitingData::new(),
        )
        .failure(
            remote(),
            outputs,
            Default::default(),
            None,
            CommandExecutionMetadata::empty(TimeSpan::empty_now()),
            None,
            false,
        );
        result.report.status = status;
        result
    }

    /// Checks that the record of `result` is exactly the outputs in `names`. The caller passes
    /// `names` in sorted order.
    #[track_caller]
    fn assert_records_outputs(result: &CommandExecutionResult, names: &[&str]) {
        let record = IncrementalRecord::of_result(result);
        let Some(IncrementalRecord::Outputs(recorded)) = &record else {
            panic!("expected a record of the outputs {names:?}, got {record:?}");
        };
        let recorded: Vec<_> = recorded
            .iter()
            .map(|(path, output)| match output {
                RecordedOutput::Value(value) => (path.as_str(), value.dupe()),
                RecordedOutput::DirectoryFingerprint(_) => {
                    panic!("expected the value of `{path}`, got {output:?}")
                }
            })
            .collect();
        let expected: Vec<_> = names.iter().map(|name| (*name, value(name))).collect();
        assert_eq!(recorded, expected);
    }

    #[test]
    fn success_records_its_outputs() {
        let status = CommandExecutionStatus::Success {
            execution_kind: remote(),
        };
        assert_records_outputs(&result(status, &["log", "state"]), &["log", "state"]);
    }

    #[test]
    fn remote_failure_records_its_outputs() {
        assert_records_outputs(
            &result(failure(remote()), &["log", "state"]),
            &["log", "state"],
        );
    }

    #[test]
    fn remote_failure_without_outputs_records_an_empty_map() {
        assert_records_outputs(&result(failure(remote()), &[]), &[]);
    }

    #[test]
    fn local_run_that_did_not_succeed_records_leftovers() {
        let worker = CommandExecutionKind::LocalWorker {
            digest: action_digest(),
            command: Vec::new(),
            env: Default::default(),
            fallback_exe: Vec::new(),
        };
        let worker_init = CommandExecutionKind::LocalWorkerInit {
            command: Vec::new(),
            env: Default::default(),
        };
        let timeout = CommandExecutionStatus::TimedOut {
            execution_kind: local(),
            duration: Duration::from_secs(1),
        };
        for (name, status) in [
            ("failure", failure(local())),
            ("timeout", timeout),
            ("worker failure", failure(worker)),
            ("worker init failure", failure(worker_init)),
        ] {
            let record = IncrementalRecord::of_result(&result(status, &["log", "state"]));
            assert!(
                matches!(record, Some(IncrementalRecord::Leftovers)),
                "{name}: got {record:?}"
            );
        }
    }

    #[test]
    fn remote_timeout_with_outputs_leaves_the_record_alone() {
        let status = CommandExecutionStatus::TimedOut {
            execution_kind: remote(),
            duration: Duration::from_secs(1),
        };
        let record = IncrementalRecord::of_result(&result(status, &["log", "state"]));
        assert!(record.is_none(), "got {record:?}");
    }
}
