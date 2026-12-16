/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::str::FromStr;
use std::sync::Arc;
use std::sync::LazyLock;

use allocative::Allocative;
use async_trait::async_trait;
use buck2_common::file_ops::metadata::FileDigest;
use buck2_core::buck2_env;
use buck2_core::fs::project::ProjectRoot;
use buck2_core::fs::project_rel_path::ProjectRelativePathBuf;
use buck2_directory::directory::directory::Directory;
use buck2_directory::directory::directory_iterator::DirectoryIterator;
use buck2_directory::directory::directory_iterator::DirectoryIteratorPathStack;
use buck2_directory::directory::entry::DirectoryEntry;
use buck2_directory::directory::walk::unordered_entry_walk;
use buck2_error::BuckErrorContext;
use buck2_error::BuckErrorOptionContext;
use buck2_error::ErrorTag;
use buck2_error::conversion::from_any_with_tag;
use buck2_events::dispatch::EventDispatcher;
use buck2_execute::digest::CasDigestFromReExt;
use buck2_execute::digest::CasDigestToReExt;
use buck2_execute::digest_config::DigestConfig;
use buck2_execute::directory::ActionDirectoryEntry;
use buck2_execute::directory::ActionDirectoryMember;
use buck2_execute::directory::ActionSharedDirectory;
use buck2_execute::execute::blocking::BlockingExecutor;
use buck2_execute::execute::blocking::IoRequest;
use buck2_execute::materialize::materializer::CasDownloadInfo;
use buck2_execute::materialize::materializer::CasNotFoundError;
use buck2_execute::re::error::RemoteExecutionError;
use buck2_execute::re::manager::ReConnectionManager;
use buck2_fs::error::IoResultExt;
use buck2_fs::fs_util;
use buck2_fs::fs_util::DiskSpaceStats;
use buck2_fs::fs_util::ReadDir;
use buck2_fs::paths::abs_norm_path::AbsNormPathBuf;
use buck2_fs::paths::abs_path::AbsPathBuf;
use buck2_hash::BuckMutSet;
use dice_futures::cancellation::CancellationContext;
use dupe::Dupe;
use parking_lot::Mutex;
use remote_execution::NamedDigest;
use remote_execution::NamedDigestWithPermissions;
use remote_execution::TCode;
use remote_execution::TDigest;
use tracing::instrument;

use crate::materializers::v2::clean_stale_policy::CleanInvalidatedPathRequest;
use crate::materializers::v2::symlink_targets::PlannedRoots;
use crate::materializers::v2::tree_structure::MaterializeTreeStructure;

#[derive(Allocative)]
pub struct DefaultIoHandler {
    fs: ProjectRoot,
    digest_config: DigestConfig,
    buck_out_path: ProjectRelativePathBuf,
    re_client_manager: Arc<ReConnectionManager>,
    /// Executor for blocking IO operations
    io_executor: Arc<dyn BlockingExecutor>,
}

/// The IO of a materializer without a CAS, for tests: directories and symlinks are made, a file
/// that would have to be downloaded fails its request, and so does an upload.
#[derive(Allocative)]
pub struct NoCasIoHandler {
    fs: ProjectRoot,
    digest_config: DigestConfig,
    buck_out_path: ProjectRelativePathBuf,
}

impl NoCasIoHandler {
    pub fn new(
        fs: ProjectRoot,
        digest_config: DigestConfig,
        buck_out_path: ProjectRelativePathBuf,
    ) -> Self {
        Self {
            fs,
            digest_config,
            buck_out_path,
        }
    }
}

struct MaterializationStat {
    file_count: u64,
    total_bytes: u64,
}

#[async_trait]
pub trait IoHandler: Sized + Sync + Send + 'static {
    async fn clean_invalidated_path<'a>(
        self: &Arc<Self>,
        request: CleanInvalidatedPathRequest,
        cancellations: &'a CancellationContext,
    ) -> buck2_error::Result<()>;

    /// Puts `entry` at `path`: its directories and symlinks, and its files from the CAS, which
    /// `info` attributes the download to. With a `plan`, the handler may resolve symlink types
    /// from it instead of from the disk.
    async fn materialize_entry(
        self: &Arc<Self>,
        path: ProjectRelativePathBuf,
        info: Arc<CasDownloadInfo>,
        entry: ActionDirectoryEntry<ActionSharedDirectory>,
        plan: Option<Arc<PlannedRoots>>,
        event_dispatcher: EventDispatcher,
        cancellations: &CancellationContext,
    ) -> Result<(), MaterializeEntryError>;

    async fn upload_materialized_artifact(
        self: &Arc<Self>,
        path: ProjectRelativePathBuf,
        entry: ActionDirectoryEntry<ActionSharedDirectory>,
        info: Arc<CasDownloadInfo>,
    ) -> buck2_error::Result<()>;

    /// Free and total space on the filesystem holding `path`, counting what deletions on it
    /// freed.
    async fn synced_disk_space_stats(
        self: &Arc<Self>,
        path: Arc<AbsPathBuf>,
    ) -> buck2_error::Result<DiskSpaceStats>;

    fn read_dir(&self, path: &AbsNormPathBuf) -> buck2_error::Result<ReadDir>;
    fn buck_out_path(&self) -> &ProjectRelativePathBuf;
    fn re_client_manager(&self) -> &Arc<ReConnectionManager>;
    fn fs(&self) -> &ProjectRoot;
    fn digest_config(&self) -> DigestConfig;
}

impl DefaultIoHandler {
    pub fn new(
        fs: ProjectRoot,
        digest_config: DigestConfig,
        buck_out_path: ProjectRelativePathBuf,
        re_client_manager: Arc<ReConnectionManager>,
        io_executor: Arc<dyn BlockingExecutor>,
    ) -> Self {
        Self {
            fs,
            digest_config,
            buck_out_path,
            re_client_manager,
            io_executor,
        }
    }

    #[instrument(level = "debug", skip(self, plan, stat, cancellations), fields(path = %path, info = %info, entry = %entry))]
    async fn materialize_entry_span(
        &self,
        path: ProjectRelativePathBuf,
        info: Arc<CasDownloadInfo>,
        entry: ActionDirectoryEntry<ActionSharedDirectory>,
        plan: Option<Arc<PlannedRoots>>,
        stat: &mut MaterializationStat,
        cancellations: &CancellationContext,
    ) -> Result<(), MaterializeEntryError> {
        // Materialize the dir structure, and symlinks
        self.io_executor
            .execute_io(
                Box::new(MaterializeTreeStructure {
                    path: path.clone(),
                    entry: entry.dupe(),
                    plan,
                }),
                cancellations,
            )
            .await?;

        // Materialize files
        let mut files = Vec::new();
        {
            let mut walk = unordered_entry_walk(entry.as_ref().map_dir(Directory::as_ref));

            while let Some((entry_path, entry)) = walk.next() {
                if let DirectoryEntry::Leaf(ActionDirectoryMember::File(f)) = entry {
                    let name = path.join(entry_path.get());
                    let digest = maybe_tombstone_digest(f.digest.data())?.to_re();

                    tracing::trace!(name = %name, digest = %digest, "push download");
                    let name = self
                        .fs
                        .resolve(&name)
                        .as_maybe_relativized_str()?
                        .to_owned();

                    files.push(NamedDigestWithPermissions {
                        named_digest: NamedDigest {
                            name,
                            digest,
                            ..Default::default()
                        },
                        is_executable: f.is_executable,
                        ..Default::default()
                    });
                }
            }
        }
        stat.file_count = files.len().try_into().unwrap_or_default();
        stat.total_bytes = files
            .iter()
            .map(|x| u64::try_from(x.named_digest.digest.size_in_bytes).unwrap_or_default())
            .sum();

        if files.is_empty() {
            // Only directories and symlinks, all created above; there is nothing to ask
            // the CAS for, and a daemon without RE must not be asked to connect.
            return Ok(());
        }

        let connection = self.re_client_manager.get_re_connection();
        let re_client = connection.get_client().with_use_case(info.re_use_case);

        re_client
            .materialize_files(files, &info)
            .await
            .map_err(|e| match e.find_typed_context::<RemoteExecutionError>() {
                Some(re_error) if re_error.code == TCode::NOT_FOUND => {
                    MaterializeEntryError::NotFound(CasNotFoundError {
                        path: Arc::from(path),
                        info: info.dupe(),
                        directory: entry,
                        error: Arc::from(e),
                    })
                }
                _ => {
                    MaterializeEntryError::Error(e.context({
                        format!("Error materializing files declared by action: {info}")
                    }))
                }
            })?;
        Ok(())
    }
}

struct SyncedDiskSpaceStatsRequest {
    path: Arc<AbsPathBuf>,
    stats: Arc<Mutex<Option<DiskSpaceStats>>>,
}

impl IoRequest for SyncedDiskSpaceStatsRequest {
    fn execute(self: Box<Self>, _project_fs: &ProjectRoot) -> buck2_error::Result<()> {
        fs_util::sync_filesystem(&*self.path)?;
        *self.stats.lock() = Some(fs_util::disk_space_stats(&*self.path)?);
        Ok(())
    }
}

#[async_trait]
impl IoHandler for DefaultIoHandler {
    /// Used to clean paths that are already invalidated and don't need to notify the materializer
    async fn clean_invalidated_path<'a>(
        self: &Arc<Self>,
        request: CleanInvalidatedPathRequest,
        cancellations: &'a CancellationContext,
    ) -> buck2_error::Result<()> {
        self.io_executor
            .execute_io(Box::new(request), cancellations)
            .await
    }

    #[instrument(level = "debug", skip(self, plan, cancellations), fields(path = %path, info = %info, entry = %entry))]
    async fn materialize_entry(
        self: &Arc<Self>,
        path: ProjectRelativePathBuf,
        info: Arc<CasDownloadInfo>,
        entry: ActionDirectoryEntry<ActionSharedDirectory>,
        plan: Option<Arc<PlannedRoots>>,
        event_dispatcher: EventDispatcher,
        cancellations: &CancellationContext,
    ) -> Result<(), MaterializeEntryError> {
        let action_digest = info.action_digest().map(|digest| digest.to_string());
        let materialization_start = buck2_data::MaterializationStart {
            action_digest: action_digest.clone(),
        };
        event_dispatcher
            .span_async(materialization_start, async move {
                let path_string = path.as_str().to_owned();
                let mut stat = MaterializationStat {
                    file_count: 0,
                    total_bytes: 0,
                };
                let res = self
                    .materialize_entry_span(path, info, entry, plan, &mut stat, cancellations)
                    .await;
                let error = res.as_ref().err().map(|e| format!("{e:#}"));

                (
                    res,
                    buck2_data::MaterializationEnd {
                        action_digest,
                        file_count: stat.file_count,
                        total_bytes: stat.total_bytes,
                        path: path_string,
                        success: error.is_none(),
                        error,
                        method: Some(buck2_data::MaterializationMethod::CasDownload as i32),
                    },
                )
            })
            .await?;
        Ok(())
    }

    async fn upload_materialized_artifact(
        self: &Arc<Self>,
        path: ProjectRelativePathBuf,
        entry: ActionDirectoryEntry<ActionSharedDirectory>,
        info: Arc<CasDownloadInfo>,
    ) -> buck2_error::Result<()> {
        let files = {
            let mut files = Vec::new();
            let mut walk = unordered_entry_walk(entry.as_ref().map_dir(Directory::as_ref));
            while let Some((entry_path, entry)) = walk.next() {
                if let DirectoryEntry::Leaf(ActionDirectoryMember::File(file)) = entry {
                    let path = self.fs.resolve(path.join(entry_path.get()));
                    files.push(NamedDigest {
                        name: path.as_maybe_relativized_str()?.to_owned(),
                        digest: file.digest.to_re(),
                        ..Default::default()
                    });
                }
            }
            files
        };

        let connection = self.re_client_manager.get_re_connection();
        let re_client = connection.get_client().with_use_case(info.re_use_case);
        re_client
            .upload_files_and_directories(files, vec![], vec![])
            .await?;

        Ok(())
    }

    async fn synced_disk_space_stats(
        self: &Arc<Self>,
        path: Arc<AbsPathBuf>,
    ) -> buck2_error::Result<DiskSpaceStats> {
        let stats = Arc::new(Mutex::new(None));
        self.io_executor
            .execute_io(
                Box::new(SyncedDiskSpaceStatsRequest {
                    path,
                    stats: stats.dupe(),
                }),
                CancellationContext::never_cancelled(),
            )
            .await?;
        stats
            .lock()
            .take()
            .internal_error("Synced disk space stats request finished without stats")
    }

    fn read_dir(&self, path: &AbsNormPathBuf) -> buck2_error::Result<ReadDir> {
        fs_util::read_dir(path).categorize_internal()
    }

    fn buck_out_path(&self) -> &ProjectRelativePathBuf {
        &self.buck_out_path
    }

    fn re_client_manager(&self) -> &Arc<ReConnectionManager> {
        &self.re_client_manager
    }

    fn fs(&self) -> &ProjectRoot {
        &self.fs
    }

    fn digest_config(&self) -> DigestConfig {
        self.digest_config
    }
}

#[async_trait]
impl IoHandler for NoCasIoHandler {
    async fn clean_invalidated_path<'a>(
        self: &Arc<Self>,
        request: CleanInvalidatedPathRequest,
        _cancellations: &'a CancellationContext,
    ) -> buck2_error::Result<()> {
        Box::new(request).execute(&self.fs)
    }

    async fn materialize_entry(
        self: &Arc<Self>,
        path: ProjectRelativePathBuf,
        _info: Arc<CasDownloadInfo>,
        entry: ActionDirectoryEntry<ActionSharedDirectory>,
        plan: Option<Arc<PlannedRoots>>,
        _event_dispatcher: EventDispatcher,
        _cancellations: &CancellationContext,
    ) -> Result<(), MaterializeEntryError> {
        let mut walk = unordered_entry_walk(entry.as_ref().map_dir(Directory::as_ref));
        while let Some((_, entry)) = walk.next() {
            if let DirectoryEntry::Leaf(ActionDirectoryMember::File(file)) = entry {
                return Err(buck2_error::buck2_error!(
                    ErrorTag::Tier0,
                    "`{path}` needs `{}` downloaded, and this materializer has no CAS",
                    file.digest
                )
                .into());
            }
        }
        Box::new(MaterializeTreeStructure { path, entry, plan }).execute(&self.fs)?;
        Ok(())
    }

    async fn upload_materialized_artifact(
        self: &Arc<Self>,
        path: ProjectRelativePathBuf,
        _entry: ActionDirectoryEntry<ActionSharedDirectory>,
        _info: Arc<CasDownloadInfo>,
    ) -> buck2_error::Result<()> {
        Err(buck2_error::buck2_error!(
            ErrorTag::Tier0,
            "`{path}` cannot be uploaded: this materializer has no CAS"
        ))
    }

    async fn synced_disk_space_stats(
        self: &Arc<Self>,
        path: Arc<AbsPathBuf>,
    ) -> buck2_error::Result<DiskSpaceStats> {
        fs_util::disk_space_stats(&*path)
    }

    fn read_dir(&self, path: &AbsNormPathBuf) -> buck2_error::Result<ReadDir> {
        fs_util::read_dir(path).categorize_internal()
    }

    fn buck_out_path(&self) -> &ProjectRelativePathBuf {
        &self.buck_out_path
    }

    fn re_client_manager(&self) -> &Arc<ReConnectionManager> {
        panic!("This materializer has no CAS")
    }

    fn fs(&self) -> &ProjectRoot {
        &self.fs
    }

    fn digest_config(&self) -> DigestConfig {
        self.digest_config
    }
}

/// This is used for testing to ingest digests (via BUCK2_TEST_TOMBSTONED_DIGESTS).
fn maybe_tombstone_digest(digest: &FileDigest) -> buck2_error::Result<&FileDigest> {
    // This has to be of size 1 since size 0 will result in the RE client just producing an empty
    // instead of a not-found error.
    static TOMBSTONE_DIGEST: LazyLock<FileDigest> =
        LazyLock::new(|| FileDigest::new_sha1([0; 20], 1));

    fn convert_digests(val: &str) -> buck2_error::Result<BuckMutSet<FileDigest>> {
        val.split(' ')
            .map(|digest| {
                let digest = TDigest::from_str(digest)
                    .map_err(|e| from_any_with_tag(e, ErrorTag::InvalidDigest))
                    .with_buck_error_context(|| format!("Invalid digest: `{digest}`"))?;
                // This code is only used by E2E tests, so while it's not *a test*, testing_default
                // is an OK choice here.
                let digest = FileDigest::from_re(&digest, DigestConfig::testing_default())?;
                buck2_error::Ok(digest)
            })
            .collect()
    }

    let tombstoned_digests = buck2_env!(
        "BUCK2_TEST_TOMBSTONED_DIGESTS",
        type=BuckMutSet<FileDigest>,
        converter=convert_digests,
        applicability=testing,
    )?;
    if let Some(digests) = tombstoned_digests {
        if digests.contains(digest) {
            return Ok(&*TOMBSTONE_DIGEST);
        }
    }

    Ok(digest)
}

#[derive(buck2_error::Error, Debug)]
#[buck2(tag = Tier0)]
pub enum MaterializeEntryError {
    #[error(transparent)]
    Error(buck2_error::Error),

    /// The artifact wasn't found. This typically means it expired in the CAS.
    #[error(transparent)]
    NotFound(CasNotFoundError),
}

impl From<buck2_error::Error> for MaterializeEntryError {
    fn from(e: buck2_error::Error) -> MaterializeEntryError {
        Self::Error(e)
    }
}
