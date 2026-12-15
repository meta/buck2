/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::sync::Arc;

use dupe::Dupe;

use crate::materializers::deferred::BackgroundCleanupGate;

#[tokio::test]
async fn test_background_cleanup_gate() {
    let gate = Arc::new(BackgroundCleanupGate::default());
    let command_guard = gate.register_prevention();
    assert!(gate.try_start_cleanup().is_none());
    drop(command_guard);

    let clean_guard = gate.try_start_cleanup().unwrap();
    let waiter = tokio::spawn({
        let gate = gate.dupe();
        async move {
            let command_guard = gate.register_prevention();
            command_guard.wait_for_cleanup().await;
            command_guard
        }
    });
    tokio::task::yield_now().await;
    assert!(!waiter.is_finished());

    drop(clean_guard);
    let command_guard = tokio::time::timeout(std::time::Duration::from_secs(1), waiter)
        .await
        .unwrap()
        .unwrap();
    assert!(gate.try_start_cleanup().is_none());
    drop(command_guard);
    assert!(gate.try_start_cleanup().is_some());
}

#[tokio::test]
async fn test_background_cleanup_wait_is_cancel_safe() {
    let gate = Arc::new(BackgroundCleanupGate::default());
    let clean_guard = gate.try_start_cleanup().unwrap();
    let waiter = tokio::spawn({
        let gate = gate.dupe();
        async move {
            let command_guard = gate.register_prevention();
            command_guard.wait_for_cleanup().await;
        }
    });
    tokio::task::yield_now().await;
    waiter.abort();
    assert!(waiter.await.unwrap_err().is_cancelled());

    drop(clean_guard);
    assert!(gate.try_start_cleanup().is_some());
}

pub(crate) mod state_machine {
    use std::collections::VecDeque;
    use std::sync::Arc;

    use allocative::Allocative;
    use async_trait::async_trait;
    use buck2_core::fs::project::ProjectRoot;
    use buck2_core::fs::project_rel_path::ProjectRelativePath;
    use buck2_core::fs::project_rel_path::ProjectRelativePathBuf;
    use buck2_error::buck2_error;
    use buck2_events::dispatch::EventDispatcher;
    use buck2_execute::digest_config::DigestConfig;
    use buck2_execute::directory::ActionDirectoryEntry;
    use buck2_execute::directory::ActionSharedDirectory;
    use buck2_execute::execute::blocking::IoRequest;
    use buck2_execute::materialize::materializer::CasDownloadInfo;
    use buck2_execute::re::manager::ReConnectionManager;
    use buck2_fs::fs_util::DiskSpaceStats;
    use buck2_fs::fs_util::ReadDir;
    use buck2_fs::fs_util::disk_space_stats;
    use buck2_fs::fs_util::uncategorized as fs_util;
    use buck2_fs::paths::abs_norm_path::AbsNormPathBuf;
    use buck2_fs::paths::abs_path::AbsPathBuf;
    use buck2_hash::BuckMutMap;
    use dice_futures::cancellation::CancellationContext;
    use parking_lot::Mutex;
    use tokio::time::Duration as TokioDuration;
    use tokio::time::sleep;

    use crate::materializers::deferred::MaterializeEntryError;
    use crate::materializers::deferred::clean_stale::CleanInvalidatedPathRequest;
    use crate::materializers::deferred::io_handler::IoHandler;
    use crate::materializers::v2::symlink_targets::PlannedRoots;

    #[derive(Debug, Eq, PartialEq, Allocative)]
    pub(crate) enum Op {
        Materialize,
        MaterializeError,
    }

    #[derive(Allocative)]
    pub(crate) struct StubIoHandler {
        log: Mutex<Vec<(Op, ProjectRelativePathBuf)>>,
        fail_paths: Mutex<Vec<ProjectRelativePathBuf>>,
        // If set, add a sleep when materializing to simulate a long materialization period
        materialization_config: BuckMutMap<ProjectRelativePathBuf, TokioDuration>,
        #[allocative(skip)]
        pub(crate) block_materialization: Option<Arc<tokio::sync::Semaphore>>,
        /// Async per-deletion rendezvous; see the use in `clean_invalidated_path`.
        #[allocative(skip)]
        clean_rendezvous:
            Option<tokio::sync::mpsc::UnboundedSender<tokio::sync::oneshot::Sender<()>>>,
        /// Scripted `synced_disk_space_stats` responses, popped per call; when empty the stub
        /// stats the real filesystem.
        #[allocative(skip)]
        synced_disk_space_stats: Mutex<VecDeque<DiskSpaceStats>>,
        digest_config: DigestConfig,
        buck_out_path: ProjectRelativePathBuf,
        fs: ProjectRoot,
    }

    impl StubIoHandler {
        pub(crate) fn take_log(&self) -> Vec<(Op, ProjectRelativePathBuf)> {
            std::mem::take(&mut *self.log.lock())
        }

        pub(crate) fn set_fail_on(&self, paths: Vec<ProjectRelativePathBuf>) {
            *self.fail_paths.lock() = paths;
        }

        pub(crate) fn new(fs: ProjectRoot) -> Self {
            Self {
                log: Default::default(),
                fail_paths: Default::default(),
                materialization_config: BuckMutMap::default(),
                block_materialization: None,
                clean_rendezvous: None,
                synced_disk_space_stats: Default::default(),
                digest_config: DigestConfig::testing_default(),
                buck_out_path: make_path("buck-out/v2"),
                fs,
            }
        }

        pub fn with_materialization_config(
            mut self,
            materialization_config: BuckMutMap<ProjectRelativePathBuf, TokioDuration>,
        ) -> Self {
            self.materialization_config = materialization_config;
            self
        }

        pub(crate) fn with_clean_rendezvous(
            mut self,
            rendezvous: tokio::sync::mpsc::UnboundedSender<tokio::sync::oneshot::Sender<()>>,
        ) -> Self {
            self.clean_rendezvous = Some(rendezvous);
            self
        }

        pub(crate) fn with_synced_disk_space_stats(self, stats: Vec<DiskSpaceStats>) -> Self {
            *self.synced_disk_space_stats.lock() = stats.into_iter().collect();
            self
        }
    }

    #[async_trait]
    impl IoHandler for StubIoHandler {
        async fn clean_invalidated_path<'a>(
            self: &Arc<Self>,
            request: CleanInvalidatedPathRequest,
            _cancellations: &'a CancellationContext,
        ) -> buck2_error::Result<()> {
            if let Some(rendezvous) = self.clean_rendezvous.as_ref() {
                // Hand each deletion to the test, parked until it releases it. A test that arms
                // this must drain it, or deletions hang.
                let (release, released) = tokio::sync::oneshot::channel();
                rendezvous
                    .send(release)
                    .expect("a test that arms clean rendezvous must drain it");
                released
                    .await
                    .expect("a test that arms clean rendezvous must release every deletion");
            }
            Box::new(request).execute(&self.fs)
        }

        async fn materialize_entry(
            self: &Arc<Self>,
            path: ProjectRelativePathBuf,
            _info: Arc<CasDownloadInfo>,
            _entry: ActionDirectoryEntry<ActionSharedDirectory>,
            _plan: Option<Arc<PlannedRoots>>,
            _event_dispatcher: EventDispatcher,
            _cancellations: &CancellationContext,
        ) -> Result<(), MaterializeEntryError> {
            if let Some(started) = &self.block_materialization {
                started.add_permits(1);
                futures::future::pending::<()>().await;
            }
            // Simulate a non-immediate materialization if configured
            if let Some(duration) = self.materialization_config.get(&path) {
                sleep(*duration).await;
            }

            if self.fail_paths.lock().contains(&path) {
                self.log.lock().push((Op::MaterializeError, path));
                Err(buck2_error::buck2_error!(
                    buck2_error::ErrorTag::MaterializationError,
                    "Injected error"
                )
                .into())
            } else {
                self.log.lock().push((Op::Materialize, path));
                Ok(())
            }
        }

        /// The stub has no CAS to upload to; a caller sees the failure it would see offline.
        async fn upload_materialized_artifact(
            self: &Arc<Self>,
            path: ProjectRelativePathBuf,
            _entry: ActionDirectoryEntry<ActionSharedDirectory>,
            _info: Arc<CasDownloadInfo>,
        ) -> buck2_error::Result<()> {
            Err(buck2_error!(
                buck2_error::ErrorTag::Tier0,
                "The IO stub cannot upload `{path}`"
            ))
        }

        async fn synced_disk_space_stats(
            self: &Arc<Self>,
            path: Arc<AbsPathBuf>,
        ) -> buck2_error::Result<DiskSpaceStats> {
            if let Some(stats) = self.synced_disk_space_stats.lock().pop_front() {
                return Ok(stats);
            }
            disk_space_stats(&*path)
        }

        fn read_dir(&self, path: &AbsNormPathBuf) -> buck2_error::Result<ReadDir> {
            fs_util::read_dir(path)
        }

        fn buck_out_path(&self) -> &ProjectRelativePathBuf {
            &self.buck_out_path
        }

        fn re_client_manager(&self) -> &Arc<ReConnectionManager> {
            unimplemented!()
        }

        fn fs(&self) -> &ProjectRoot {
            &self.fs
        }

        fn digest_config(&self) -> DigestConfig {
            self.digest_config
        }
    }

    fn make_path(p: &str) -> ProjectRelativePathBuf {
        ProjectRelativePath::new(p).unwrap().to_owned()
    }
}
