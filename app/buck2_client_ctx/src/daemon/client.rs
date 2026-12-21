/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::fs::File;
use std::fs::create_dir_all;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use async_trait::async_trait;
use buck2_cli_proto::daemon_api_client::*;
use buck2_cli_proto::new_generic::NewGenericRequest;
use buck2_cli_proto::new_generic::NewGenericResponse;
use buck2_cli_proto::*;
use buck2_common::daemon_compatibility::TENANT_PROXY_SPEC_FILE;
use buck2_common::daemon_compatibility::TenantProxySpec;
use buck2_common::daemon_dir::DaemonDir;
use buck2_common::invocation_paths::UNIDAEMON_LOCKS_DIR;
use buck2_common::invocation_paths::UNIDAEMON_NAMESPACES_DIR;
use buck2_data::error::ErrorTag;
use buck2_error::BuckErrorContext;
use buck2_error::BuckErrorOptionContext;
use buck2_event_log::stream_value::StreamValue;
use buck2_events::daemon_id::DaemonId;
use buck2_fs::error::IoResultExt;
use buck2_fs::fs_util;
use buck2_fs::paths::abs_norm_path::AbsNormPathBuf;
use buck2_fs::paths::file_name::FileName;
use buck2_wrapper_common::BUCKD_LIFECYCLE;
use buck2_wrapper_common::BUCKD_STARTUP_LOCKS_DIR;
use buck2_wrapper_common::kill::process_start_time;
use buck2_wrapper_common::kill::recorded_process_may_be_running;
use buck2_wrapper_common::pid::Pid;
use futures::Stream;
use futures::StreamExt;
use futures::TryStreamExt;
use futures::future::BoxFuture;
use futures::pin_mut;
use futures::stream;
use tonic::Request;
use tonic::Status;
use tonic::codegen::InterceptedService;
use tonic::transport::Channel;

use crate::command_outcome::CommandOutcome;
use crate::console_interaction_stream::ConsoleInteractionStream;
use crate::daemon::client::connect::BuckAddAuthTokenInterceptor;
use crate::events_ctx::DaemonEventsCtx;
use crate::events_ctx::EventsCtx;
use crate::events_ctx::PartialResultCtx;
use crate::events_ctx::PartialResultHandler;

pub mod connect;
pub mod kill;
pub mod namespaces;
pub mod tenant_slot;

use crate::startup_deadline::StartupDeadline;

#[derive(Debug, buck2_error::Error)]
#[buck2(tag = Environment)]
enum LifecycleError {
    #[error("Missing `{}` file in `{}` directory", BUCKD_LIFECYCLE, _0.display())]
    MissingLifecycle(AbsNormPathBuf),
}

/// We need to make sure that all calls to the daemon in buckd flush the tailers after completion.
/// The connector wraps all buckd calls with flushing.
pub struct BuckdClientConnector {
    client: BuckdClient,
    pub(crate) daemon_pid: i64,
    pub(crate) cgroup_path_of_buck2_daemon: Option<String>,
    pub(crate) daemon_start_instant: Option<Instant>,
}

impl BuckdClientConnector {
    pub fn with_flushing(&mut self) -> FlushingBuckdClient<'_> {
        FlushingBuckdClient {
            inner: &mut self.client,
        }
    }

    pub fn daemon_constraints(&self) -> &buck2_cli_proto::DaemonConstraints {
        &self.client.constraints
    }
}

struct LockFileGuard {
    file: File,
    name: &'static str,
}

impl Drop for LockFileGuard {
    fn drop(&mut self) {
        if let Err(error) = self.file.unlock() {
            tracing::warn!("Unexpected failure to unlock {} file: {error:#}", self.name);
        }
    }
}

pub struct BuckdLifecycleLock {
    daemon_dir: DaemonDir,
    lock_file: Arc<LockFileGuard>,
    external_lifecycle: bool,
}

#[derive(Debug, buck2_error::Error)]
#[buck2(tag = BuckdLifecycleLock)]
#[error("Error locking buckd.lifecycle of `{daemon_dir}`: {error:#}")]
pub struct LifecycleLockError {
    daemon_dir: DaemonDir,
    #[source]
    error: buck2_error::Error,
}

/// How daemon directory cleanup handles `<daemon_dir>/prev/`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrevDirCleanup {
    /// Rotate/copy stale daemon logs into `<daemon_dir>/prev/` (ordinary restart).
    Backup,
    /// Remove a disposable flat `<daemon_dir>/prev/` (`buck2 clean` / namespace removal).
    Remove,
    /// Leave `<daemon_dir>/prev/` completely untouched and unlink only stale flat files inside
    /// `daemon_dir` itself (guarded `--start-daemon-only-if-vacant-unshared` warmup).
    Skip,
}

impl BuckdLifecycleLock {
    const BUCKD_PREV_DIR: &'static str = "prev";

    fn lifecycle_lock_location(
        daemon_dir: &DaemonDir,
    ) -> buck2_error::Result<(std::path::PathBuf, bool)> {
        let compatibility = daemon_dir.path.parent().filter(|parent| {
            parent.parent().is_some_and(|root| {
                root.file_name() == Some(std::ffi::OsStr::new(UNIDAEMON_NAMESPACES_DIR))
            })
        });
        let external_lifecycle = compatibility.is_some();
        let lifecycle_path = if let Some(namespace) = compatibility {
            let root = namespace
                .parent()
                .and_then(|root| root.parent())
                .internal_error("Compatibility namespace has no root")?;
            let locks = root.join(FileName::unchecked_new(UNIDAEMON_LOCKS_DIR));
            create_dir_all(&locks)?;
            locks
                .join(FileName::from_os_string(
                    &namespace
                        .file_name()
                        .internal_error("Namespace has no name")?
                        .to_os_string(),
                )?)
                .into_path_buf()
        } else {
            daemon_dir.path.as_path().join(BUCKD_LIFECYCLE)
        };
        Ok((lifecycle_path, external_lifecycle))
    }

    /// Attempt to acquire the daemon lifecycle lock without waiting. Returns `Ok(None)` when
    /// another client currently holds the lock (for example, foreground daemon startup or
    /// `--no-buckd` startup).
    pub async fn try_lock(
        daemon_dir: DaemonDir,
    ) -> Result<Option<BuckdLifecycleLock>, LifecycleLockError> {
        let dir = daemon_dir.clone();
        tokio::task::spawn_blocking(move || -> buck2_error::Result<Option<BuckdLifecycleLock>> {
            create_dir_all(&dir.path)?;
            let (lifecycle_path, external_lifecycle) = Self::lifecycle_lock_location(&dir)?;
            let file = File::create(lifecycle_path)?;
            match file.try_lock() {
                Ok(()) => {
                    create_dir_all(&dir.path)?;
                    Ok(Some(BuckdLifecycleLock {
                        lock_file: Arc::new(LockFileGuard {
                            file,
                            name: "buckd.lifecycle",
                        }),
                        daemon_dir: dir,
                        external_lifecycle,
                    }))
                }
                Err(std::fs::TryLockError::WouldBlock) => Ok(None),
                Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
            }
        })
        .await
        .map_err(|e| LifecycleLockError {
            daemon_dir: daemon_dir.clone(),
            error: e.into(),
        })?
        .map_err(|error| LifecycleLockError { daemon_dir, error })
    }

    pub async fn lock_with_timeout(
        daemon_dir: DaemonDir,
        deadline: StartupDeadline,
    ) -> Result<BuckdLifecycleLock, LifecycleLockError> {
        async fn lock_inner(
            daemon_dir: DaemonDir,
            deadline: StartupDeadline,
        ) -> buck2_error::Result<BuckdLifecycleLock> {
            create_dir_all(&daemon_dir.path)?;
            let (lifecycle_path, external_lifecycle) =
                BuckdLifecycleLock::lifecycle_lock_location(&daemon_dir)?;
            let file = File::create(lifecycle_path)?;
            let fileref = &file;
            deadline
                .retrying(
                    "locking buckd lifecycle",
                    Duration::from_millis(5),
                    Duration::from_millis(100),
                    // Contention (`WouldBlock`) must surface as an error here so the
                    // retry loop keeps polling until the lock is actually held.
                    || async { Ok(fileref.try_lock().map_err(std::io::Error::from)?) },
                )
                .await?;
            create_dir_all(&daemon_dir.path)?;

            Ok(BuckdLifecycleLock {
                lock_file: Arc::new(LockFileGuard {
                    file,
                    name: "buckd.lifecycle",
                }),
                daemon_dir,
                external_lifecycle,
            })
        }

        lock_inner(daemon_dir.clone(), deadline)
            .await
            .map_err(|error| LifecycleLockError { daemon_dir, error })
    }

    /// Remove metadata while preserving the lifecycle lock file.
    /// Acquires [`BuckdStartupLock`] with `deadline` on Unix so cleanup cannot race a detached
    /// launcher that is still daemonizing or publishing `buckd.info`, without blocking a tokio
    /// worker indefinitely. Moves owned `Arc` guards for both locks into `spawn_blocking` so even
    /// cancelling the async future cannot unlock either file before directory cleanup finishes.
    /// Callers that already hold [`BuckdStartupLock`] must call
    /// [`Self::clean_daemon_dir_with_startup_lock`] instead.
    /// `prev_cleanup` controls whether `<daemon_dir>/prev/` is backed up into, removed, or left
    /// untouched.
    pub async fn clean_daemon_dir(
        &self,
        prev_cleanup: PrevDirCleanup,
        deadline: StartupDeadline,
    ) -> buck2_error::Result<()> {
        #[cfg(unix)]
        {
            let startup_lock =
                BuckdStartupLock::lock_with_timeout(self.daemon_dir.clone(), deadline).await?;
            self.clean_daemon_dir_with_startup_lock(prev_cleanup, &startup_lock)
                .await
        }
        #[cfg(not(unix))]
        {
            let _unused = deadline;
            let daemon_dir = self.daemon_dir.clone();
            let external_lifecycle = self.external_lifecycle;
            let lifecycle_guard = self.lock_file.clone();
            tokio::task::spawn_blocking(move || {
                let _lifecycle_guard = lifecycle_guard;
                Self::clean_daemon_dir_inner(&daemon_dir, external_lifecycle, prev_cleanup)
            })
            .await?
        }
    }

    /// Remove metadata while the caller already holds [`BuckdStartupLock`] (enforcing the
    /// `BuckdLifecycleLock` -> `BuckdStartupLock` lock order without re-opening the startup lock).
    /// Runs filesystem cleanup on `spawn_blocking` while holding owned `Arc` guards for both locks
    /// so dropping the future never releases either lock before mutation completes.
    pub async fn clean_daemon_dir_with_startup_lock(
        &self,
        prev_cleanup: PrevDirCleanup,
        startup_lock: &BuckdStartupLock,
    ) -> buck2_error::Result<()> {
        let daemon_dir = self.daemon_dir.clone();
        let external_lifecycle = self.external_lifecycle;
        let lifecycle_guard = self.lock_file.clone();
        let startup_guard = startup_lock.lock_file.clone();
        tokio::task::spawn_blocking(move || {
            let _lifecycle_guard = lifecycle_guard;
            let _startup_guard = startup_guard;
            revoke_buckd_launch_record(&daemon_dir)?;
            Self::clean_daemon_dir_inner(&daemon_dir, external_lifecycle, prev_cleanup)
        })
        .await?
    }

    /// Removes the entire unidaemon namespace daemon directory (and best-effort its empty parent
    /// namespace directory) inside a single `spawn_blocking` closure that owns `Arc` clones of
    /// both [`BuckdLifecycleLock`] and [`BuckdStartupLock`]. Even if the outer async future is
    /// cancelled (e.g. `SIGINT` during `clean --stale`), neither lock is released until the
    /// recursive directory removal completes.
    #[cfg(unix)]
    pub(crate) async fn remove_namespace_dir_with_startup_lock(
        &self,
        startup_lock: &BuckdStartupLock,
    ) -> buck2_error::Result<()> {
        self.remove_namespace_dir_with_startup_lock_inner(startup_lock, || {}, || {})
            .await
    }

    #[cfg(unix)]
    pub(crate) async fn remove_namespace_dir_with_startup_lock_inner<F, G>(
        &self,
        startup_lock: &BuckdStartupLock,
        before_remove_hook: F,
        after_unlock_hook: G,
    ) -> buck2_error::Result<()>
    where
        F: FnOnce() + Send + 'static,
        G: FnOnce() + Send + 'static,
    {
        let daemon_dir = self.daemon_dir.clone();
        let external_lifecycle = self.external_lifecycle;
        let lifecycle_guard = self.lock_file.clone();
        let startup_guard = startup_lock.lock_file.clone();
        tokio::task::spawn_blocking(move || {
            let result = {
                let _lifecycle_guard = lifecycle_guard;
                let _startup_guard = startup_guard;
                revoke_buckd_launch_record(&daemon_dir)?;
                before_remove_hook();
                Self::clean_daemon_dir_inner(
                    &daemon_dir,
                    external_lifecycle,
                    PrevDirCleanup::Remove,
                )?;
                fs_util::remove_dir_all(&daemon_dir.path).categorize_internal()?;
                if let Some(parent) = daemon_dir.path.parent() {
                    let _ignored = std::fs::remove_dir(parent);
                }
                Ok(())
            };
            after_unlock_hook();
            result
        })
        .await?
    }

    /// Non-Unix counterpart of Unix startup-lock namespace directory removal, keeping the
    /// lifecycle guard owned inside `spawn_blocking` across the entire directory removal.
    #[cfg(not(unix))]
    pub(crate) async fn remove_namespace_dir_without_startup_lock(
        &self,
    ) -> buck2_error::Result<()> {
        let daemon_dir = self.daemon_dir.clone();
        let external_lifecycle = self.external_lifecycle;
        let lifecycle_guard = self.lock_file.clone();
        tokio::task::spawn_blocking(move || {
            let _lifecycle_guard = lifecycle_guard;
            Self::clean_daemon_dir_inner(&daemon_dir, external_lifecycle, PrevDirCleanup::Remove)?;
            fs_util::remove_dir_all(&daemon_dir.path).categorize_internal()?;
            if let Some(parent) = daemon_dir.path.parent() {
                let _ignored = std::fs::remove_dir(parent);
            }
            Ok(())
        })
        .await?
    }

    fn is_protected_daemon_metadata_name(name: &std::ffi::OsStr) -> bool {
        name == BUCKD_LIFECYCLE
            || name == "buckd.launch"
            || name == TENANT_PROXY_SPEC_FILE
            || name
                .to_str()
                .is_some_and(|n| n.starts_with(DaemonDir::BUCKD_REGISTERING_PREFIX))
    }

    /// Returns `true` ONLY when `path` is a real directory that matches Buck2's flat `prev/`
    /// backup layout: no daemon control metadata (`buckd.lifecycle`, `buckd.launch`,
    /// `proxy-spec.json`, `buckd.registering.*`) and no nested subdirectories.
    ///
    /// A nested checkout whose relative path starts with `<parent-isolation>/prev` creates
    /// `buckd.lifecycle` inside `prev/` (for `<parent>/prev`) or a nested subdirectory inside
    /// `prev/` (for `<parent>/prev/<sub>`). Because `clean_daemon_dir_inner` never moves
    /// `buckd.lifecycle` or subdirectories into `prev/`, any `prev/` carrying them is treated as
    /// an overlapping nested checkout daemon directory rather than disposable backup files.
    fn is_disposable_prev_backup_dir(path: &std::path::Path) -> buck2_error::Result<bool> {
        let meta = match std::fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(true),
            Err(e) => return Err(e.into()),
        };
        if !meta.file_type().is_dir() {
            return Ok(false);
        }
        for entry in std::fs::read_dir(path)? {
            let entry = entry?;
            if Self::is_protected_daemon_metadata_name(&entry.file_name())
                || entry.file_type()?.is_dir()
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Returns `true` if `daemon_dir` already exists and contains any overlapping subdirectory
    /// (any subdirectory other than a disposable flat `prev/` backup, including a `prev/` that
    /// holds nested checkout daemon metadata), which can happen when a nested checkout's relative
    /// path starts with the parent checkout's isolation directory name.
    pub(crate) fn daemon_dir_has_overlapping_subdir(
        daemon_dir: &DaemonDir,
    ) -> buck2_error::Result<bool> {
        let entries = match std::fs::read_dir(&daemon_dir.path) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        for entry in entries {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            if entry.file_name() == Self::BUCKD_PREV_DIR
                && Self::is_disposable_prev_backup_dir(&entry.path())?
            {
                continue;
            }
            return Ok(true);
        }
        Ok(false)
    }

    /// Cleans stale flat backup files inside a disposable `<daemon_dir>/prev/` non-recursively via
    /// file-only `unlink`, never touching subdirectories or daemon control metadata
    /// (`buckd.lifecycle`, `buckd.launch`, `proxy-spec.json`, `buckd.registering.*`).
    /// Returns `Ok(false)` without mutating anything if `prev` holds nested-checkout metadata or
    /// subdirectories, and stops immediately if `buckd.lifecycle` appears during the loop.
    ///
    /// Note: nested checkouts do not coordinate on the outer checkout's `buckd.lifecycle`, so a
    /// nested checkout whose daemon directory lands literally at `<outer_daemon_dir>/prev` and
    /// initializes concurrently with ordinary `PrevDirCleanup::Backup` / `PrevDirCleanup::Remove`
    /// still has a narrow check-to-unlink window on non-control files (`buckd.info`, `buckd.pid`,
    /// logs); subdirectories and daemon control metadata are never removed, and guarded warmup
    /// (`--start-daemon-only-if-vacant-unshared`) uses `PrevDirCleanup::Skip` so it never touches
    /// `prev/`.
    fn clean_disposable_prev_files(prev: &std::path::Path) -> buck2_error::Result<bool> {
        if !Self::is_disposable_prev_backup_dir(prev)? {
            return Ok(false);
        }
        let lifecycle_path = prev.join(BUCKD_LIFECYCLE);
        for entry in std::fs::read_dir(prev)? {
            let entry = entry?;
            let name = entry.file_name();
            if Self::is_protected_daemon_metadata_name(&name) {
                continue;
            }
            if entry.file_type()?.is_dir() {
                continue;
            }
            if lifecycle_path.try_exists()? {
                return Ok(false);
            }
            Self::remove_standalone_non_dir_entry(&entry.path())?;
        }
        Ok(true)
    }

    /// Removes a disposable `<daemon_dir>/prev/` directory on [`PrevDirCleanup::Remove`]
    /// (`buck2 clean`) using non-recursive file-only cleanup followed by kernel-atomic `rmdir(2)`
    /// (`remove_dir`). Never invokes `remove_dir_all`, and leaves `prev/` intact if it holds
    /// nested-checkout metadata or becomes non-empty concurrently.
    fn remove_disposable_standalone_prev_dir(prev: &std::path::Path) -> buck2_error::Result<()> {
        if !Self::clean_disposable_prev_files(prev)? {
            return Ok(());
        }
        match std::fs::remove_dir(prev) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::DirectoryNotEmpty => Ok(()),
            #[cfg(unix)]
            Err(e) if matches!(e.raw_os_error(), Some(libc::ENOTEMPTY) | Some(libc::EEXIST)) => {
                Ok(())
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Prepares `<daemon_dir>/prev` for standalone log backups WITHOUT ever calling recursive
    /// `remove_dir_all` or deleting subdirectories or nested-checkout metadata (`buckd.lifecycle`,
    /// `buckd.launch`). Returns `None` (skipping backup while preserving `<daemon_dir>/prev`
    /// intact) if `<daemon_dir>/prev` holds nested-checkout metadata or subdirectories, or on
    /// filesystem/quota errors.
    fn prepare_standalone_prev_backup_dir(daemon_dir: &DaemonDir) -> Option<std::path::PathBuf> {
        let prev = daemon_dir
            .path
            .join(FileName::new(Self::BUCKD_PREV_DIR).unwrap())
            .into_path_buf();
        let res: buck2_error::Result<bool> = (|| {
            match std::fs::symlink_metadata(&prev) {
                Ok(meta) if meta.file_type().is_dir() => {
                    if !Self::clean_disposable_prev_files(&prev)? {
                        return Ok(false);
                    }
                }
                Ok(_) => {
                    return Err(buck2_error::buck2_error!(
                        ErrorTag::Environment,
                        "Expected standalone backup path `{}` to be a real directory",
                        prev.display()
                    ));
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    std::fs::create_dir(&prev)?;
                }
                Err(e) => return Err(e.into()),
            }
            Ok(true)
        })();
        match res {
            Ok(true) => Some(prev),
            Ok(false) => {
                tracing::warn!(
                    "Skipping standalone daemon backup dir `{}` because it contains nested checkout metadata or subdirectories",
                    prev.display()
                );
                None
            }
            Err(e) => {
                // Standalone log backup is best-effort: never turn a full/read-only backup
                // directory into a hard daemon-startup failure.
                tracing::warn!(
                    "Failed to prepare standalone daemon backup dir `{}`: {e:#}; continuing without backup",
                    prev.display()
                );
                None
            }
        }
    }

    fn is_directory_unlink_error(path: &std::path::Path, err: &std::io::Error) -> bool {
        if err.kind() == std::io::ErrorKind::IsADirectory {
            return true;
        }
        #[cfg(unix)]
        {
            if err.raw_os_error() == Some(libc::EISDIR) {
                return true;
            }
            // macOS/BSD return EPERM when unlink(2) targets a directory; Windows returns
            // PermissionDenied. Confirm via symlink_metadata without following symlinks.
            if err.raw_os_error() == Some(libc::EPERM) {
                return std::fs::symlink_metadata(path)
                    .map(|m| m.file_type().is_dir())
                    .unwrap_or(false);
            }
        }
        #[cfg(windows)]
        {
            if err.kind() == std::io::ErrorKind::PermissionDenied {
                return std::fs::symlink_metadata(path)
                    .map(|m| m.file_type().is_dir())
                    .unwrap_or(false);
            }
        }
        false
    }

    /// Removes a single non-directory entry inside a standalone `daemon_dir` using file-only
    /// `remove_file` (`unlink(2)` on Unix), never recursing into or removing a directory even if
    /// an entry was replaced by a directory after `read_dir`.
    fn remove_standalone_non_dir_entry(path: &std::path::Path) -> buck2_error::Result<()> {
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) if Self::is_directory_unlink_error(path, &err) => Ok(()),
            Err(err) => Err(err.into()),
        }
    }

    /// Maximum bytes copied per file when backing up stale standalone daemon files so ordinary
    /// daemon startup stays strictly bounded even if a prior daemon wrote a multi-gigabyte log.
    const MAX_STANDALONE_BACKUP_BYTES_PER_FILE: u64 = 1024 * 1024;
    /// Maximum total bytes copied across all standalone backup files in one cleanup pass.
    const MAX_STANDALONE_BACKUP_TOTAL_BYTES: u64 = 4 * 1024 * 1024;

    /// Copies up to `min(*remaining_budget, MAX_STANDALONE_BACKUP_BYTES_PER_FILE)` trailing bytes
    /// of a verified regular file into `dst` (best-effort) without ever invoking pathname `rename`
    /// on an unverified entry, then unlinks `src` via file-only `remove_file`.
    /// Because no pathname `rename` or recursive `remove_dir_all` is ever invoked on `src`, a
    /// directory that replaces a non-directory entry after `read_dir` can never be moved or
    /// deleted, and because copy bytes are strictly capped, ordinary startup never performs
    /// unbounded log I/O while holding daemon locks.
    fn move_file_into_backup(
        src: &std::path::Path,
        dst: &std::path::Path,
        remaining_budget: &mut u64,
    ) -> buck2_error::Result<()> {
        let cap = (*remaining_budget).min(Self::MAX_STANDALONE_BACKUP_BYTES_PER_FILE);
        if cap > 0 {
            // Open `src` without following symlinks or blocking on FIFOs, verify on the opened FD
            // that it is a regular file, and stream at most `cap` trailing bytes to `dst`
            // best-effort. Track whether THIS call created `dst` so a `create_new` failure
            // (`AlreadyExists`) never unlinks a destination file another process created.
            let mut created_dst = false;
            let copy_res: std::io::Result<()> = (|| {
                use std::io::Read;
                use std::io::Seek;

                let mut opts = std::fs::OpenOptions::new();
                opts.read(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
                }
                #[cfg(not(unix))]
                {
                    if !std::fs::symlink_metadata(src)?.file_type().is_file() {
                        return Ok(());
                    }
                }
                let mut src_file = match opts.open(src) {
                    Ok(f) => f,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                    Err(e) => {
                        // Symlinks (`ELOOP`), sockets (`EOPNOTSUPP`/`ENXIO`), directories
                        // (`EISDIR`), or unreadable entries are skipped for best-effort backup and
                        // handled by file-only unlink below.
                        tracing::debug!(
                            "Skipping standalone backup copy for non-regular/unopenable `{}`: {e}",
                            src.display()
                        );
                        return Ok(());
                    }
                };
                let meta = src_file.metadata()?;
                if !meta.file_type().is_file() {
                    return Ok(());
                }
                let file_len = meta.len();
                // Charge the copy allowance BEFORE streaming so partial copies that fail mid-write
                // (e.g., ENOSPC/EDQUOT) can never leave the aggregate budget uncharged.
                let to_copy = file_len.min(cap);
                *remaining_budget = remaining_budget.saturating_sub(to_copy);
                if file_len > cap {
                    src_file.seek(std::io::SeekFrom::Start(file_len - cap))?;
                }
                let mut dst_file = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(dst)?;
                created_dst = true;
                let mut limited = (&mut src_file).take(to_copy);
                std::io::copy(&mut limited, &mut dst_file)?;
                Ok(())
            })();
            if let Err(copy_err) = copy_res {
                // Exhaust the remaining cleanup backup budget on copy error so a failing/full
                // backup filesystem does not burn repeated I/O on subsequent stale files.
                *remaining_budget = 0;
                tracing::warn!(
                    "Failed standalone backup copy `{}` -> `{}`: {copy_err}; removing stale source without backup",
                    src.display(),
                    dst.display()
                );
                if created_dst {
                    let _unused = std::fs::remove_file(dst);
                }
            }
        }
        Self::remove_standalone_non_dir_entry(src)
    }

    fn clean_daemon_dir_inner(
        daemon_dir: &DaemonDir,
        external_lifecycle: bool,
        prev_cleanup: PrevDirCleanup,
    ) -> buck2_error::Result<()> {
        // For standalone project daemon dirs (`!external_lifecycle`), preserve the `<daemon_dir>/prev`
        // backup location expected by `buck2 rage` and E2E tests on `PrevDirCleanup::Backup` while
        // NEVER invoking recursive `remove_dir_all` or pathname `rename` on any entry inside
        // `daemon_dir` or `prev/`. On `PrevDirCleanup::Skip` (guarded `--start-daemon-only-if-vacant-unshared`
        // warmup), `<daemon_dir>/prev/` is left completely untouched and only stale flat files inside
        // `daemon_dir` itself are unlinked. Unidaemon namespace dirs (`external_lifecycle`) are flat
        // hashed slots with no nested checkout overlap and keep direct `rename` into `daemon_dir/prev`.
        let prev_backup_dir = match prev_cleanup {
            PrevDirCleanup::Backup => {
                if external_lifecycle {
                    let prev = daemon_dir
                        .path
                        .join(FileName::new(Self::BUCKD_PREV_DIR).unwrap())
                        .into_path_buf();
                    if prev.is_dir() {
                        std::fs::remove_dir_all(&prev)?;
                    }
                    create_dir_all(&prev)?;
                    Some(prev)
                } else {
                    Self::prepare_standalone_prev_backup_dir(daemon_dir)
                }
            }
            PrevDirCleanup::Remove | PrevDirCleanup::Skip => None,
        };

        let mut seen_lifecycle = false;
        let mut remaining_backup_budget = Self::MAX_STANDALONE_BACKUP_TOTAL_BYTES;
        for p in fs_util::read_dir(&daemon_dir.path).categorize_internal()? {
            let p = p?;
            let file_name = p.file_name();
            if file_name == BUCKD_LIFECYCLE {
                seen_lifecycle = true;
                continue;
            }
            // On `PrevDirCleanup::Skip` (guarded `--start-daemon-only-if-vacant-unshared` warmup),
            // never touch any entry named `prev` regardless of file type.
            if prev_cleanup == PrevDirCleanup::Skip && file_name == Self::BUCKD_PREV_DIR {
                continue;
            }
            if !external_lifecycle && p.file_type()?.is_dir() {
                if prev_cleanup == PrevDirCleanup::Remove && file_name == Self::BUCKD_PREV_DIR {
                    // Remove only a disposable flat `prev/` backup dir on `PrevDirCleanup::Remove`
                    // (`buck2 clean`) via non-recursive file-only unlink + kernel-atomic `rmdir`.
                    // `PrevDirCleanup::Skip` never touches `prev/` at all.
                    Self::remove_disposable_standalone_prev_dir(p.path().as_path())?;
                }
                // Never touch any other subdirectory inside a standalone `daemon_dir`, eliminating
                // recursive deletion races against overlapping nested checkouts.
                continue;
            }
            // Never copy transient daemon coordination metadata (`buckd.launch`,
            // `buckd.registering.*`, `proxy-spec.json`) into `prev/`: doing so would make
            // `is_disposable_prev_backup_dir` classify `prev/` as an overlapping nested checkout.
            if let Some(prev_dir) = &prev_backup_dir
                && !Self::is_protected_daemon_metadata_name(&file_name)
            {
                if external_lifecycle && file_name == Self::BUCKD_PREV_DIR {
                    continue;
                }
                let dst = prev_dir.join(&file_name);
                if external_lifecycle {
                    let file_name = FileName::from_os_string(&file_name)?;
                    let dst = daemon_dir
                        .path
                        .join(FileName::new(Self::BUCKD_PREV_DIR).unwrap())
                        .join(file_name);
                    fs_util::rename(p.path(), dst).categorize_internal()?;
                } else {
                    Self::move_file_into_backup(
                        p.path().as_path(),
                        &dst,
                        &mut remaining_backup_budget,
                    )?;
                }
            } else if external_lifecycle {
                if file_name == Self::BUCKD_PREV_DIR && prev_backup_dir.is_some() {
                    continue;
                }
                fs_util::remove_all(p.path()).categorize_internal()?;
            } else {
                // File-only unlink so a directory replacing a non-directory entry after `read_dir`
                // can never be recursively deleted.
                Self::remove_standalone_non_dir_entry(p.path().as_path())?;
            }
        }
        if !seen_lifecycle && !external_lifecycle {
            // Self-check.
            return Err(LifecycleError::MissingLifecycle(daemon_dir.path.clone()).into());
        }
        Ok(())
    }

    pub fn daemon_dir(&self) -> &DaemonDir {
        &self.daemon_dir
    }
}

/// Exclusive lock serializing detached Unix daemon startup from `buckd.launch` publication through
/// daemonization and `buckd.info` publication (or failure exit).
///
/// Unlike [`BuckdLifecycleLock`], which is held by the connecting client and released immediately
/// if that client is killed, the daemon process itself acquires `BuckdStartupLock` before creating
/// any daemon files and keeps the open-file-description `flock` held across `Daemonize::start`
/// double-fork until `buckd.info` is written (or startup fails and exits).
pub struct BuckdStartupLock {
    lock_file: Arc<LockFileGuard>,
}

fn canonicalize_best_effort(path: &std::path::Path) -> std::path::PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    let mut missing = Vec::new();
    let mut cur = path;
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            missing.push(name.to_os_string());
        }
        if let Ok(mut canon) = std::fs::canonicalize(parent) {
            for component in missing.into_iter().rev() {
                canon.push(component);
            }
            return canon;
        }
        cur = parent;
    }
    path.to_path_buf()
}

#[cfg(unix)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct UnixOwner {
    uid: u32,
    gid: u32,
}

#[cfg(unix)]
fn is_sticky_world_writable_dir(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.file_type().is_dir() && (meta.permissions().mode() & 0o1002) == 0o1002
}

/// Chooses the non-root `(uid, gid)` that `euid == 0` should adopt via `fchown` when creating or
/// opening a startup lock directory or file so a root invocation running with a non-root user's
/// `$HOME` (e.g. MetalOS CI) shares the single lock path without leaving root-owned artifacts that
/// poison later non-root invocations with `EACCES`.
///
/// Precedence:
/// 1. If the directory/ancestor itself is owned by a non-root UID, adopt that owner.
/// 2. If the directory exists as root-owned (`uid == 0`) inside a non-root parent, adopt the
///    parent's non-root owner (healing previously poisoned lock dirs).
/// 3. If the lock directory sits directly under a sticky world-writable directory (no concrete
///    non-sticky ancestor owner), fall back to `daemon_dir`'s non-root owner.
/// 4. If all concrete owners are root (`uid == 0`), return `None` (no chown needed).
#[cfg(unix)]
fn choose_root_adopt_owner(
    ancestor_owner: Option<UnixOwner>,
    daemon_dir_owner: Option<UnixOwner>,
) -> Option<UnixOwner> {
    match ancestor_owner {
        Some(owner) if owner.uid != 0 => Some(owner),
        Some(_) => None,
        None => daemon_dir_owner.filter(|o| o.uid != 0),
    }
}

#[cfg(unix)]
fn fchown_fd_as_root(fd: std::os::unix::io::RawFd, target: UnixOwner) -> std::io::Result<()> {
    let rc = unsafe { libc::fchown(fd, target.uid, target.gid) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Checks the Unix ownership and file-type boundary for both standalone and unidaemon startup
/// locks before creating or opening a lock directory or file.
///
/// - For non-root (`euid != 0`), the target (if present) or its nearest existing non-sticky
///   ancestor must be owned by `euid`, returning an actionable error otherwise.
/// - For root (`euid == 0`), existing user-owned paths remain permitted without changing their
///   owner (preserving existing Buck2 root-with-warning workflows such as MetalOS CI). When Buck2
///   itself creates a new lock directory or lock file as root, the returned non-root owner is
///   applied to that newly created entry via `fchown` (and failure cleans up the newly created
///   entry and reports an error rather than leaving a lock the regular user cannot open).
/// - Symlinks and non-directory lock directories are rejected for all UIDs.
#[cfg(unix)]
fn resolve_unix_ownership_boundary(
    path: &std::path::Path,
    require_real_dir_if_present: bool,
) -> buck2_error::Result<Option<UnixOwner>> {
    use std::os::unix::fs::MetadataExt;
    let euid = unsafe { libc::geteuid() };
    let mut cur = path;
    loop {
        let is_target = cur == path;
        let meta = if is_target {
            std::fs::symlink_metadata(cur)
        } else {
            // Ancestors may traverse OS-level symlinks (such as `/tmp -> /private/tmp` on macOS).
            std::fs::metadata(cur)
        };
        match meta {
            Ok(meta) => {
                if is_target && require_real_dir_if_present && !meta.file_type().is_dir() {
                    return Err(buck2_error::buck2_error!(
                        ErrorTag::Environment,
                        "Expected startup lock directory `{}` to be a real directory (not a symlink or file)",
                        path.display()
                    ));
                }
                if !is_target && is_sticky_world_writable_dir(&meta) {
                    return Ok(None);
                }
                let owner = UnixOwner {
                    uid: meta.uid(),
                    gid: meta.gid(),
                };
                if euid != 0 && owner.uid != euid {
                    return Err(buck2_error::buck2_error!(
                        ErrorTag::Environment,
                        "Refusing to use Buck2 startup lock path `{}`: `{}` is owned by uid {}, not current euid {euid}. Run Buck2 as uid {} or inspect and fix ownership of `{}` after stopping Buck2 daemons, then retry.",
                        path.display(),
                        cur.display(),
                        owner.uid,
                        owner.uid,
                        cur.display(),
                    ));
                }
                return Ok(Some(owner));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let Some(parent) = cur.parent() else {
                    return Ok(None);
                };
                if parent == cur {
                    return Ok(None);
                }
                cur = parent;
            }
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                return Err(buck2_error::buck2_error!(
                    ErrorTag::Environment,
                    "Permission denied accessing buckd startup lock directory `{}`: {e}. Inspect and fix ownership/permissions of `{}` after stopping Buck2 daemons, then retry.",
                    cur.display(),
                    cur.display(),
                ));
            }
            Err(e) => return Err(e.into()),
        }
    }
}

#[cfg(unix)]
fn create_dir_all_with_owner_hook<F>(
    dir: &std::path::Path,
    adopt_owner: Option<UnixOwner>,
    mut chown_dir: F,
) -> std::io::Result<()>
where
    F: FnMut(&std::path::Path, UnixOwner) -> std::io::Result<()>,
{
    let mut missing = Vec::new();
    let mut cur = dir;
    loop {
        match std::fs::symlink_metadata(cur) {
            Ok(_) => break,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                missing.push(cur.to_path_buf());
                let Some(parent) = cur.parent() else {
                    break;
                };
                if parent == cur {
                    break;
                }
                cur = parent;
            }
            Err(e) => return Err(e),
        }
    }
    let mut created = Vec::new();
    for path in missing.into_iter().rev() {
        match std::fs::create_dir(&path) {
            Ok(()) => {
                created.push(path.clone());
                if let Some(target) = adopt_owner {
                    if let Err(err) = chown_dir(&path, target) {
                        for d in created.into_iter().rev() {
                            let _ignored = std::fs::remove_dir(&d);
                        }
                        return Err(err);
                    }
                }
            }
            // Existing directory created concurrently: never change its owner.
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => {
                for d in created.into_iter().rev() {
                    let _ignored = std::fs::remove_dir(&d);
                }
                return Err(e);
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
fn create_dir_all_adopting_owner(
    dir: &std::path::Path,
    adopt_owner: Option<UnixOwner>,
) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;

    create_dir_all_with_owner_hook(dir, adopt_owner, |path, target| {
        let dir_file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)?;
        fchown_fd_as_root(dir_file.as_raw_fd(), target)
    })
}

fn ensure_real_dir(
    dir: &std::path::Path,
    #[cfg(unix)] daemon_dir_owner: Option<UnixOwner>,
) -> buck2_error::Result<()> {
    #[cfg(unix)]
    let euid = unsafe { libc::geteuid() };
    #[cfg(unix)]
    let adopt_owner = {
        let dir_or_ancestor = resolve_unix_ownership_boundary(dir, true)?;
        choose_root_adopt_owner(dir_or_ancestor, daemon_dir_owner)
    };

    let check_meta = |meta: &std::fs::Metadata| -> buck2_error::Result<()> {
        if !meta.file_type().is_dir() {
            return Err(buck2_error::buck2_error!(
                ErrorTag::Environment,
                "Expected startup lock directory `{}` to be a real directory (not a symlink or file)",
                dir.display()
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let owner = meta.uid();
            if euid != 0 && owner != euid {
                return Err(buck2_error::buck2_error!(
                    ErrorTag::Environment,
                    "Buck2 startup lock directory `{}` is owned by uid {owner}, not current euid {euid}. Inspect and fix ownership of `{}` after stopping Buck2 daemons, then retry.",
                    dir.display(),
                    dir.display(),
                ));
            }
        }
        Ok(())
    };

    match std::fs::symlink_metadata(dir) {
        Ok(meta) => {
            // Existing directory: validate file type (and UID for non-root), never changing its
            // owner even when running as root.
            check_meta(&meta)?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            #[cfg(unix)]
            let create_res = if euid == 0 {
                create_dir_all_adopting_owner(dir, adopt_owner)
            } else {
                create_dir_all(dir)
            };
            #[cfg(not(unix))]
            let create_res = create_dir_all(dir);
            if let Err(create_err) = create_res {
                if create_err.kind() == std::io::ErrorKind::PermissionDenied {
                    return Err(buck2_error::buck2_error!(
                        ErrorTag::Environment,
                        "Permission denied creating buckd startup lock directory `{}`: {create_err}. Inspect and fix ownership/permissions on `{}` after stopping Buck2 daemons, then retry.",
                        dir.display(),
                        dir.parent().unwrap_or(dir).display(),
                    ));
                }
                return Err(buck2_error::Error::from(create_err).context(format!(
                    "Creating buckd startup lock directory `{}`",
                    dir.display()
                )));
            }
            let meta = std::fs::symlink_metadata(dir)?;
            check_meta(&meta)?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            return Err(buck2_error::buck2_error!(
                ErrorTag::Environment,
                "Permission denied accessing buckd startup lock directory `{}`: {e}. Inspect and fix ownership/permissions of `{}` after stopping Buck2 daemons, then retry.",
                dir.display(),
                dir.display(),
            ));
        }
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

#[cfg(unix)]
fn open_startup_lock_file_as_root_with_hook<F>(
    lock_path: &std::path::Path,
    adopt_owner: Option<UnixOwner>,
    mut chown_file: F,
) -> buck2_error::Result<File>
where
    F: FnMut(&File, UnixOwner) -> std::io::Result<()>,
{
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::fs::OpenOptionsExt;

    for _ in 0..8 {
        // First open an existing lock file without `O_CREAT` so root uses an existing user (or
        // root) lock file as-is without changing its owner.
        let mut open_existing = std::fs::OpenOptions::new();
        open_existing
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
        match open_existing.open(lock_path) {
            Ok(file) => {
                let meta = file.metadata()?;
                if !meta.file_type().is_file() {
                    return Err(buck2_error::buck2_error!(
                        ErrorTag::Environment,
                        "Startup lock path `{}` must be a regular file",
                        lock_path.display()
                    ));
                }
                return Ok(file);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                let dir = lock_path.parent().unwrap_or(lock_path);
                return Err(buck2_error::buck2_error!(
                    ErrorTag::Environment,
                    "Permission denied opening buckd startup lock `{}`: {e}. Inspect and fix ownership/permissions of `{}` after stopping Buck2 daemons, then retry.",
                    lock_path.display(),
                    dir.display(),
                ));
            }
            Err(e) => {
                return Err(buck2_error::Error::from(e).context(format!(
                    "Opening buckd startup lock `{}`",
                    lock_path.display()
                )));
            }
        }

        // File did not exist: create exclusively with `O_CREAT | O_EXCL` so ownership is set ONLY
        // on the entry Buck2 just created, and failure cleans it up rather than leaving a lock
        // the regular user cannot open.
        let mut create_new = std::fs::OpenOptions::new();
        create_new
            .read(true)
            .write(true)
            .create_new(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
        match create_new.open(lock_path) {
            Ok(file) => {
                let meta = file.metadata()?;
                if !meta.file_type().is_file() {
                    return Err(buck2_error::buck2_error!(
                        ErrorTag::Environment,
                        "Startup lock path `{}` must be a regular file",
                        lock_path.display()
                    ));
                }
                if let Some(target) = adopt_owner {
                    if let Err(chown_err) = chown_file(&file, target) {
                        // Remove the newly created lock file only if the pathname still resolves
                        // to this exact inode, so failure neither leaves an unreadable root-owned
                        // lock behind nor unlinks a concurrent replacement.
                        if let Ok(path_meta) = std::fs::symlink_metadata(lock_path) {
                            if path_meta.dev() == meta.dev() && path_meta.ino() == meta.ino() {
                                let _ignored = std::fs::remove_file(lock_path);
                            }
                        }
                        let dir = lock_path.parent().unwrap_or(lock_path);
                        return Err(buck2_error::buck2_error!(
                            ErrorTag::Environment,
                            "Failed to set ownership {}:{} on newly created buckd startup lock `{}`: {chown_err}. Inspect and fix ownership/permissions of `{}` after stopping Buck2 daemons, then retry.",
                            target.uid,
                            target.gid,
                            lock_path.display(),
                            dir.display(),
                        ));
                    }
                }
                return Ok(file);
            }
            // Another process created the lock file concurrently: retry opening it as existing
            // without changing its owner.
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                let dir = lock_path.parent().unwrap_or(lock_path);
                return Err(buck2_error::buck2_error!(
                    ErrorTag::Environment,
                    "Permission denied creating buckd startup lock `{}`: {e}. Inspect and fix ownership/permissions of `{}` after stopping Buck2 daemons, then retry.",
                    lock_path.display(),
                    dir.display(),
                ));
            }
            Err(e) => {
                return Err(buck2_error::Error::from(e).context(format!(
                    "Creating buckd startup lock `{}`",
                    lock_path.display()
                )));
            }
        }
    }

    Err(buck2_error::buck2_error!(
        ErrorTag::Environment,
        "Could not open or create buckd startup lock `{}` after concurrent directory changes",
        lock_path.display()
    ))
}

fn open_startup_lock_file(
    lock_path: &std::path::Path,
    daemon_dir: &DaemonDir,
) -> buck2_error::Result<File> {
    #[cfg(unix)]
    let daemon_dir_owner = resolve_unix_ownership_boundary(daemon_dir.path.as_path(), false)?;
    #[cfg(not(unix))]
    let _ = daemon_dir;

    if let Some(parent) = lock_path.parent() {
        #[cfg(unix)]
        ensure_real_dir(parent, daemon_dir_owner)?;
        #[cfg(not(unix))]
        ensure_real_dir(parent)?;
    }

    #[cfg(unix)]
    if unsafe { libc::geteuid() } == 0 {
        use std::os::unix::io::AsRawFd;
        let parent_owner = lock_path
            .parent()
            .map(|p| resolve_unix_ownership_boundary(p, false))
            .transpose()?
            .flatten();
        let adopt_owner = choose_root_adopt_owner(parent_owner, daemon_dir_owner);
        return open_startup_lock_file_as_root_with_hook(lock_path, adopt_owner, |file, target| {
            fchown_fd_as_root(file.as_raw_fd(), target)
        });
    }

    let mut opts = std::fs::OpenOptions::new();
    // Open without truncation (`O_TRUNC` omitted) so concurrent lock attempts never mutate an
    // existing lock file; on Unix reject symlinks atomically (`O_NOFOLLOW`) and set `O_CLOEXEC`
    // (preserved across `Daemonize::start` fork while closing on child `exec`).
    opts.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let file = match opts.open(lock_path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            let dir = lock_path.parent().unwrap_or(lock_path);
            return Err(buck2_error::buck2_error!(
                ErrorTag::Environment,
                "Permission denied opening buckd startup lock `{}`: {e}. Inspect and fix ownership/permissions of `{}` after stopping Buck2 daemons, then retry.",
                lock_path.display(),
                dir.display(),
            ));
        }
        Err(e) => {
            return Err(buck2_error::Error::from(e).context(format!(
                "Opening buckd startup lock `{}`",
                lock_path.display()
            )));
        }
    };
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(buck2_error::buck2_error!(
            ErrorTag::Environment,
            "Startup lock path `{}` must be a regular file",
            lock_path.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let euid = unsafe { libc::geteuid() };
        let owner = meta.uid();
        if owner != euid {
            let dir = lock_path.parent().unwrap_or(lock_path);
            return Err(buck2_error::buck2_error!(
                ErrorTag::Environment,
                "Buck2 startup lock `{}` is owned by uid {owner}, not current euid {euid}. Run Buck2 as uid {owner} or inspect and fix ownership of `{}` after stopping Buck2 daemons, then retry.",
                lock_path.display(),
                dir.display(),
            ));
        }
    }
    Ok(file)
}

/// Outcome of acquiring [`BuckdStartupLock`] with a startup deadline and optional launch token.
pub enum StartupLockAcquire {
    Acquired(BuckdStartupLock),
    Superseded,
}

impl BuckdStartupLock {
    /// Returns the single startup lock file path for `daemon_dir`.
    ///
    /// Both unidaemon (`UNIDAEMON_LOCKS_DIR/<namespace>.startup`) and standalone daemons
    /// (`<buckd_root>/._buck2_startup_locks/<blake3(canonical_daemon_dir)>.lock`) map each
    /// `daemon_dir` to one reserved, non-disposable lock path disjoint from all legal isolation
    /// directories and nested checkout daemon trees, with a fixed 69-byte basename well below
    /// `NAME_MAX`, and both enforce the same Unix UID ownership boundary before creating or
    /// opening the lock.
    pub fn lock_path(daemon_dir: &DaemonDir) -> buck2_error::Result<std::path::PathBuf> {
        let compatibility = daemon_dir.path.parent().filter(|parent| {
            parent.parent().is_some_and(|root| {
                root.file_name() == Some(std::ffi::OsStr::new(UNIDAEMON_NAMESPACES_DIR))
            })
        });
        let lock_path = if let Some(namespace) = compatibility {
            let root = namespace
                .parent()
                .and_then(|root| root.parent())
                .internal_error("Compatibility namespace has no root")?;
            let locks = root.join(FileName::unchecked_new(UNIDAEMON_LOCKS_DIR));
            let mut name = namespace
                .file_name()
                .internal_error("Namespace has no name")?
                .to_os_string();
            name.push(".startup");
            locks.join(FileName::from_os_string(&name)?).into_path_buf()
        } else {
            let buckd_root = buck2_wrapper_common::buck2_home_dir()
                .map(|home| home.join(".buck").join("buckd"))
                .unwrap_or_else(|| std::env::temp_dir().join("buck2_buckd"));
            let locks_dir = buckd_root.join(BUCKD_STARTUP_LOCKS_DIR);
            let canonical = canonicalize_best_effort(daemon_dir.path.as_path());
            #[cfg(unix)]
            let key_bytes: &[u8] = {
                use std::os::unix::ffi::OsStrExt;
                canonical.as_os_str().as_bytes()
            };
            #[cfg(not(unix))]
            let key_owned = canonical.to_string_lossy().into_owned();
            #[cfg(not(unix))]
            let key_bytes: &[u8] = key_owned.as_bytes();
            let digest = blake3::hash(key_bytes).to_hex();
            locks_dir.join(format!("{digest}.lock"))
        };
        Ok(lock_path)
    }

    pub fn try_lock_blocking(daemon_dir: &DaemonDir) -> buck2_error::Result<Option<Self>> {
        let lock_path = Self::lock_path(daemon_dir)?;
        let file = open_startup_lock_file(&lock_path, daemon_dir)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Self {
                lock_file: Arc::new(LockFileGuard {
                    file,
                    name: "buckd.startup.lock",
                }),
            })),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
        }
    }

    pub fn lock_blocking(daemon_dir: &DaemonDir) -> buck2_error::Result<Self> {
        let lock_path = Self::lock_path(daemon_dir)?;
        let file = open_startup_lock_file(&lock_path, daemon_dir)?;
        file.lock()?;
        Ok(Self {
            lock_file: Arc::new(LockFileGuard {
                file,
                name: "buckd.startup.lock",
            }),
        })
    }

    /// Acquires [`BuckdStartupLock`] before `deadline`, returning [`StartupLockAcquire::Superseded`]
    /// if the deadline expires or `verify_token` is superseded while waiting or once acquired.
    ///
    /// While `WouldBlock`:
    /// - A `buckd.launch` naming a *different* `daemon_id` immediately marks this launcher
    ///   superseded without waiting out the deadline.
    /// - Once this launcher has observed its own token, a later `Missing` or corrupt `buckd.launch`
    ///   (revocation by `kill`/`clean`) immediately marks it superseded.
    /// - Before observing its own token, `Missing` is tolerated while the spawning client still
    ///   holds `BuckdStartupLock` between `spawn()` and `write_buckd_launch_record()`.
    ///
    /// Once the lock is acquired, `daemon_dir` and `verify_launch_token` are verified
    /// authoritatively before returning `Acquired`.
    pub fn lock_blocking_with_deadline(
        daemon_dir: &DaemonDir,
        deadline: Instant,
        verify_token: Option<&str>,
    ) -> buck2_error::Result<StartupLockAcquire> {
        let lock_path = Self::lock_path(daemon_dir)?;
        let file = open_startup_lock_file(&lock_path, daemon_dir)?;
        let mut saw_own_token = false;
        let mut wait_interval = Duration::from_millis(5);
        loop {
            if Instant::now() >= deadline {
                return Ok(StartupLockAcquire::Superseded);
            }
            match file.try_lock() {
                Ok(()) => {
                    if Instant::now() >= deadline {
                        return Ok(StartupLockAcquire::Superseded);
                    }
                    if let Some(token) = verify_token {
                        if !daemon_dir.path.is_dir() || !verify_launch_token(daemon_dir, token)? {
                            return Ok(StartupLockAcquire::Superseded);
                        }
                    }
                    if Instant::now() >= deadline {
                        return Ok(StartupLockAcquire::Superseded);
                    }
                    return Ok(StartupLockAcquire::Acquired(Self {
                        lock_file: Arc::new(LockFileGuard {
                            file,
                            name: "buckd.startup.lock",
                        }),
                    }));
                }
                Err(std::fs::TryLockError::WouldBlock) => {
                    if Instant::now() >= deadline {
                        return Ok(StartupLockAcquire::Superseded);
                    }
                    if let Some(token) = verify_token {
                        if !daemon_dir.path.is_dir() {
                            return Ok(StartupLockAcquire::Superseded);
                        }
                        match read_buckd_launch_record(daemon_dir)? {
                            BuckdLaunchRecordRead::Valid(rec) if rec.daemon_id != token => {
                                return Ok(StartupLockAcquire::Superseded);
                            }
                            BuckdLaunchRecordRead::Valid(_) => {
                                saw_own_token = true;
                            }
                            BuckdLaunchRecordRead::Missing
                            | BuckdLaunchRecordRead::InvalidOrCorrupt
                                if saw_own_token =>
                            {
                                return Ok(StartupLockAcquire::Superseded);
                            }
                            BuckdLaunchRecordRead::Missing
                            | BuckdLaunchRecordRead::InvalidOrCorrupt => {}
                        }
                    }
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Ok(StartupLockAcquire::Superseded);
                    }
                    std::thread::sleep(wait_interval.min(remaining));
                    wait_interval = (wait_interval * 2).min(Duration::from_millis(50));
                }
                Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
            }
        }
    }

    pub async fn try_lock(daemon_dir: DaemonDir) -> buck2_error::Result<Option<Self>> {
        tokio::task::spawn_blocking(move || Self::try_lock_blocking(&daemon_dir)).await?
    }

    pub async fn lock_with_timeout(
        daemon_dir: DaemonDir,
        deadline: StartupDeadline,
    ) -> buck2_error::Result<Self> {
        let file = tokio::task::spawn_blocking(move || -> buck2_error::Result<File> {
            let lock_path = Self::lock_path(&daemon_dir)?;
            open_startup_lock_file(&lock_path, &daemon_dir)
        })
        .await??;
        let fileref = &file;
        deadline
            .retrying(
                "waiting for in-flight buckd startup",
                Duration::from_millis(5),
                Duration::from_millis(100),
                || async { Ok(fileref.try_lock().map_err(std::io::Error::from)?) },
            )
            .await?;
        Ok(Self {
            lock_file: Arc::new(LockFileGuard {
                file,
                name: "buckd.startup.lock",
            }),
        })
    }

    async fn wait_and_fence_in_flight_startup_inner(
        daemon_dir: DaemonDir,
        lifecycle_guard: Option<Arc<LockFileGuard>>,
        deadline: StartupDeadline,
    ) -> buck2_error::Result<()> {
        let daemon_dir_for_open = daemon_dir.clone();
        let lifecycle_guard_for_open = lifecycle_guard.clone();
        let file = tokio::task::spawn_blocking(move || -> buck2_error::Result<File> {
            let _lifecycle_guard = lifecycle_guard_for_open;
            let lock_path = Self::lock_path(&daemon_dir_for_open)?;
            open_startup_lock_file(&lock_path, &daemon_dir_for_open)
        })
        .await??;

        let mut wait_interval = Duration::from_millis(5);
        loop {
            match file.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) => {
                    let rem = match deadline.rem_duration("waiting for in-flight buckd startup") {
                        Ok(rem) => rem,
                        Err(err) => {
                            let diagnostic = match read_buckd_launch_record(&daemon_dir) {
                                Ok(BuckdLaunchRecordRead::Valid(rec)) => format!(
                                    " (buckd.launch daemon_pid={:?}, launcher_pid={:?})",
                                    rec.daemon_pid, rec.launcher_pid
                                ),
                                _ => String::new(),
                            };
                            return Err(err.context(format!(
                                "Timed out waiting for in-flight buckd startup on `{}`{diagnostic}; refusing speculative SIGKILL without atomic kernel lock-ownership proof. Run `buck2 killall` if a starting daemon is wedged.",
                                daemon_dir.path
                            )));
                        }
                    };
                    tokio::time::sleep(wait_interval.min(rem)).await;
                    wait_interval = (wait_interval * 2).min(Duration::from_millis(100));
                }
                Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
            }
        }

        let startup_guard = Arc::new(LockFileGuard {
            file,
            name: "buckd.startup.lock",
        });
        tokio::task::spawn_blocking(move || {
            let _lifecycle_guard = lifecycle_guard;
            let _startup_guard = startup_guard;
            revoke_buckd_launch_record(&daemon_dir)
        })
        .await??;
        Ok(())
    }

    /// Waits for any detached Unix daemon currently holding `BuckdStartupLock` (daemonizing or
    /// publishing `buckd.info`) and authoritatively revokes any queued `buckd.launch` token while
    /// holding BOTH `BuckdLifecycleLock` (retained across async cancellation inside blocking work)
    /// and `BuckdStartupLock`. Fails closed on timeout without sending speculative signals and
    /// propagates any non-`NotFound` unlink error before releasing either lock.
    pub async fn wait_and_fence_in_flight_startup_with_lifecycle(
        lifecycle_lock: &BuckdLifecycleLock,
        deadline: StartupDeadline,
    ) -> buck2_error::Result<()> {
        Self::wait_and_fence_in_flight_startup_inner(
            lifecycle_lock.daemon_dir.clone(),
            Some(lifecycle_lock.lock_file.clone()),
            deadline,
        )
        .await
    }

    /// Waits for any detached Unix daemon currently holding `BuckdStartupLock` (daemonizing or
    /// publishing `buckd.info`) and authoritatively revokes any queued `buckd.launch` token while
    /// holding `BuckdStartupLock`. Fails closed on timeout without sending speculative signals and
    /// propagates any non-`NotFound` unlink error before releasing the lock.
    pub async fn wait_and_fence_in_flight_startup(
        daemon_dir: DaemonDir,
        deadline: StartupDeadline,
    ) -> buck2_error::Result<()> {
        Self::wait_and_fence_in_flight_startup_inner(daemon_dir, None, deadline).await
    }
}

/// Committed fencing record written to `daemon_dir.buckd_launch()` under [`BuckdStartupLock`]
/// immediately after spawning a detached Unix daemon launcher (carrying the spawned launcher's
/// PID and start time, and updated by the daemon with its own PID and start time once it acquires
/// `BuckdStartupLock` and again immediately after double-fork daemonization), and removed once
/// `buckd.info` is published.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct BuckdLaunchRecord {
    pub daemon_id: String,
    pub launcher_pid: Option<u32>,
    pub launcher_start_time: Option<u64>,
    #[serde(default)]
    pub daemon_pid: Option<u32>,
    #[serde(default)]
    pub daemon_start_time: Option<u64>,
}

/// Bounded read limit for `buckd.launch` and `buckd.registering.*` JSON so a corrupt or
/// adversarial file cannot exhaust memory.
const MAX_BUCKD_LAUNCH_RECORD_BYTES: u64 = 8 * 1024;
/// Bounded read limit for `proxy-spec.json`, which embeds serialized daemon constraints.
const MAX_TENANT_PROXY_SPEC_BYTES: u64 = 256 * 1024;
/// Bounded read limit for `buckd.pid`.
const MAX_BUCKD_PID_BYTES: u64 = 128;

/// Typed result of reading a bounded regular file (rejecting symlinks/FIFOs/devices and I/O
/// errors as `Err` while classifying absent vs oversized/corrupt payloads).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BoundedRegularFileRead {
    Missing,
    Bytes(Vec<u8>),
    Oversized,
}

pub(crate) fn read_bounded_regular_file(
    location: &std::path::Path,
    label: &str,
    max_bytes: u64,
) -> buck2_error::Result<BoundedRegularFileRead> {
    use std::io::Read;
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Reject symlinks (`O_NOFOLLOW`), avoid blocking on FIFOs/devices (`O_NONBLOCK`), and keep
        // the FD out of child processes (`O_CLOEXEC`).
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    let file = match opts.open(location) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(BoundedRegularFileRead::Missing);
        }
        Err(e) => {
            return Err(e).with_buck_error_context(|| {
                format!("Trying to open {label} `{}`", location.display())
            });
        }
    };
    let meta = file
        .metadata()
        .with_buck_error_context(|| format!("Trying to stat {label} `{}`", location.display()))?;
    if !meta.file_type().is_file() {
        return Err(buck2_error::buck2_error!(
            ErrorTag::Environment,
            "{label} `{}` must be a regular file",
            location.display()
        ));
    }
    let mut bytes = Vec::new();
    file.take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .with_buck_error_context(|| format!("Trying to read {label} `{}`", location.display()))?;
    if bytes.len() as u64 > max_bytes {
        return Ok(BoundedRegularFileRead::Oversized);
    }
    Ok(BoundedRegularFileRead::Bytes(bytes))
}

/// Typed result of reading `buckd.launch`, explicitly distinguishing absent/reclaimable records
/// from non-regular files and I/O errors so callers fail closed on I/O or non-regular files instead
/// of treating an unreadable launch record as a vacant slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuckdLaunchRecordRead {
    Missing,
    Valid(BuckdLaunchRecord),
    InvalidOrCorrupt,
}

pub fn write_buckd_launch_record(
    daemon_dir: &DaemonDir,
    record: &BuckdLaunchRecord,
) -> buck2_error::Result<()> {
    use std::io::Write;
    let tmp_name = format!("buckd.launch.tmp.{}", std::process::id());
    let tmp_path = daemon_dir
        .path
        .join(FileName::new(&tmp_name).internal_error("valid tmp filename")?);
    let bytes = serde_json::to_vec(record)?;
    {
        let mut file = File::create(&tmp_path)?;
        file.write_all(&bytes)?;
    }
    fs_util::rename(&tmp_path, daemon_dir.buckd_launch()).categorize_internal()?;
    Ok(())
}

pub fn read_buckd_launch_record(
    daemon_dir: &DaemonDir,
) -> buck2_error::Result<BuckdLaunchRecordRead> {
    let location = daemon_dir.buckd_launch();
    match read_bounded_regular_file(
        location.as_path(),
        "buckd launch record",
        MAX_BUCKD_LAUNCH_RECORD_BYTES,
    )? {
        BoundedRegularFileRead::Missing => Ok(BuckdLaunchRecordRead::Missing),
        BoundedRegularFileRead::Oversized => Ok(BuckdLaunchRecordRead::InvalidOrCorrupt),
        BoundedRegularFileRead::Bytes(bytes) => match serde_json::from_slice(&bytes) {
            Ok(record) => Ok(BuckdLaunchRecordRead::Valid(record)),
            Err(_) => Ok(BuckdLaunchRecordRead::InvalidOrCorrupt),
        },
    }
}

/// Authoritatively revokes `buckd.launch`. Treats only `NotFound` as success and returns an error
/// on any other unlink failure so callers never report a successful fence while a token remains.
pub fn revoke_buckd_launch_record(daemon_dir: &DaemonDir) -> buck2_error::Result<()> {
    let location = daemon_dir.buckd_launch();
    match std::fs::remove_file(&location) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_buck_error_context(|| {
            format!(
                "Failed to revoke buckd launch record `{}`",
                location.display()
            )
        }),
    }
}

/// Best-effort removal of `buckd.launch` strictly after `buckd.info` publication or post-commit
/// failure handling where authoritative fencing is not being asserted.
pub fn clear_buckd_launch_record_best_effort(daemon_dir: &DaemonDir) {
    let _ignored = std::fs::remove_file(daemon_dir.buckd_launch());
}

/// Checks under [`BuckdStartupLock`] whether `buckd.launch` carries a committed token (with a
/// recorded `launcher_pid`) authorizing `expected_daemon_id` to initialize `daemon_dir`.
pub fn verify_launch_token(
    daemon_dir: &DaemonDir,
    expected_daemon_id: &str,
) -> buck2_error::Result<bool> {
    Ok(matches!(
        read_buckd_launch_record(daemon_dir)?,
        BuckdLaunchRecordRead::Valid(record)
            if record.daemon_id == expected_daemon_id && record.launcher_pid.is_some()
    ))
}

/// Shared-tenant registration intent written to `<tenant_daemon_dir>/buckd.registering.<token>`
/// while holding the tenant's [`BuckdLifecycleLock`], BEFORE releasing that lock to invoke
/// `unstable_register_tenant`.
///
/// Closes the window between releasing `tenant_lifecycle` and the shared daemon publishing the
/// tenant's proxy (`proxy-spec.json` / `buckd.info`) + disk lock: guarded unshared connectors
/// (`--start-daemon-only-if-vacant-unshared`) decline whenever any live registration intent or
/// active `proxy-spec.json` exists in the slot. Per-attempt filenames keep concurrent shared
/// registrations independent on drop without cross-client clobbering, and PID/start-time checks
/// let stale intents from killed clients expire automatically.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct BuckdRegistrationIntent {
    pub token: String,
    pub client_pid: u32,
    pub client_start_time: Option<u64>,
    pub daemon_id: String,
    pub daemon_pid: i64,
    pub daemon_start_time: u64,
}

/// RAII guard owning one `buckd.registering.<token>` intent file for an in-flight shared-tenant
/// registration. Dropping the guard removes only its own intent file.
pub struct BuckdRegistrationIntentGuard {
    path: AbsNormPathBuf,
}

impl BuckdRegistrationIntentGuard {
    /// Records registration intent inside `lifecycle.daemon_dir()` while the caller still holds
    /// `lifecycle` (`BuckdLifecycleLock`).
    pub fn record(
        lifecycle: &BuckdLifecycleLock,
        daemon_id: String,
        daemon_pid: i64,
        daemon_start_time: u64,
    ) -> buck2_error::Result<Self> {
        let token = DaemonId::new().to_string();
        let pid = std::process::id();
        let client_start_time = Pid::from_u32(pid)
            .ok()
            .and_then(|p| process_start_time(Some(p)));
        let intent = BuckdRegistrationIntent {
            token: token.clone(),
            client_pid: pid,
            client_start_time,
            daemon_id,
            daemon_pid,
            daemon_start_time,
        };
        let path = write_buckd_registration_intent(lifecycle.daemon_dir(), &intent)?;
        Ok(Self { path })
    }
}

impl Drop for BuckdRegistrationIntentGuard {
    fn drop(&mut self) {
        let _ignored = std::fs::remove_file(&self.path);
    }
}

pub fn write_buckd_registration_intent(
    daemon_dir: &DaemonDir,
    intent: &BuckdRegistrationIntent,
) -> buck2_error::Result<AbsNormPathBuf> {
    use std::io::Write;
    let final_path = daemon_dir.buckd_registering(&intent.token)?;
    let tmp_name = format!(
        "buckd.registering.tmp.{}.{}",
        std::process::id(),
        intent.token
    );
    let tmp_path = daemon_dir
        .path
        .join(FileName::new(&tmp_name).internal_error("valid registration intent tmp filename")?);
    let bytes = serde_json::to_vec(intent)?;
    let res = (|| -> buck2_error::Result<()> {
        let mut file = File::create(&tmp_path)?;
        file.write_all(&bytes)?;
        fs_util::rename(&tmp_path, &final_path).categorize_internal()?;
        Ok(())
    })();
    if res.is_err() {
        let _ignored = std::fs::remove_file(&tmp_path);
    }
    res?;
    Ok(final_path)
}

/// Returns `true` if `daemon_dir` contains any `buckd.registering.*` intent file whose registering
/// client process may still be running. Fails closed on I/O errors or non-regular intent files
/// (such as symlinks/FIFOs).
pub(crate) fn has_active_registration_intent(daemon_dir: &DaemonDir) -> buck2_error::Result<bool> {
    let entries = match std::fs::read_dir(&daemon_dir.path) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => {
            return Err(e).with_buck_error_context(|| {
                format!(
                    "Reading daemon directory `{}` for registration intents",
                    daemon_dir.path.display()
                )
            });
        }
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with(DaemonDir::BUCKD_REGISTERING_PREFIX)
            || name_str.starts_with("buckd.registering.tmp.")
        {
            continue;
        }
        let path = entry.path();
        let bytes = match read_bounded_regular_file(
            &path,
            "buckd registration intent",
            MAX_BUCKD_LAUNCH_RECORD_BYTES,
        )? {
            BoundedRegularFileRead::Missing | BoundedRegularFileRead::Oversized => continue,
            BoundedRegularFileRead::Bytes(bytes) => bytes,
        };
        let Ok(intent) = serde_json::from_slice::<BuckdRegistrationIntent>(&bytes) else {
            continue;
        };
        let recorded_at = std::fs::metadata(&path)
            .ok()
            .and_then(|meta| meta.modified().ok());
        if recorded_process_may_be_running(
            Pid::from_u32(intent.client_pid)?,
            intent.client_start_time.unwrap_or(0),
            recorded_at,
        )? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Returns `true` if `daemon_dir` contains a `proxy-spec.json` whose shared daemon process may
/// still be running (covering the window where the shared daemon has written `proxy-spec.json` and
/// is spawning/publishing the tenant proxy before `buckd.info` exists). Fails closed on I/O errors
/// or non-regular files.
pub(crate) fn has_active_proxy_spec(daemon_dir: &DaemonDir) -> buck2_error::Result<bool> {
    let spec_path = daemon_dir
        .path
        .join(FileName::unchecked_new(TENANT_PROXY_SPEC_FILE));
    let bytes = match read_bounded_regular_file(
        spec_path.as_path(),
        "tenant proxy spec",
        MAX_TENANT_PROXY_SPEC_BYTES,
    )? {
        BoundedRegularFileRead::Missing | BoundedRegularFileRead::Oversized => return Ok(false),
        BoundedRegularFileRead::Bytes(bytes) => bytes,
    };
    let Ok(spec) = serde_json::from_slice::<TenantProxySpec>(&bytes) else {
        return Ok(false);
    };
    if spec.daemon.pid <= 0 {
        return Ok(false);
    }
    let Ok(pid) = Pid::from_i64(spec.daemon.pid) else {
        return Ok(false);
    };
    let recorded_at = std::fs::metadata(spec_path.as_path())
        .ok()
        .and_then(|meta| meta.modified().ok());
    recorded_process_may_be_running(pid, spec.daemon.pid_start_time, recorded_at)
}

/// Reads `buckd.pid` safely without following symlinks or blocking on FIFOs.
pub(crate) fn read_buckd_pid_file(daemon_dir: &DaemonDir) -> buck2_error::Result<Option<String>> {
    let pid_path = daemon_dir.buckd_pid();
    match read_bounded_regular_file(pid_path.as_path(), "buckd pid file", MAX_BUCKD_PID_BYTES)? {
        BoundedRegularFileRead::Missing => Ok(None),
        BoundedRegularFileRead::Oversized => Err(buck2_error::buck2_error!(
            ErrorTag::Environment,
            "buckd pid file `{}` exceeds maximum size",
            pid_path.display()
        )),
        BoundedRegularFileRead::Bytes(bytes) => String::from_utf8(bytes)
            .map(Some)
            .map_err(buck2_error::Error::from),
    }
}

/// This provides a thin wrapper around the proto-generated DaemonApiClient and hides
/// some of the complexity/verbosity of making calls with that. For example, the user
/// doesn't need to deal with tonic::Response/Request and this may provide functions
/// that take more primitive types than the protobuf structure itself.
pub struct BuckdClient {
    pub(crate) client: DaemonApiClient<InterceptedService<Channel, BuckAddAuthTokenInterceptor>>,
    constraints: buck2_cli_proto::DaemonConstraints,
    pub(crate) daemon_dir: DaemonDir,
}

#[derive(Debug, buck2_error::Error)]
#[buck2(tag = Tier0)]
enum GrpcToStreamError {
    #[error("buck daemon returned an empty CommandProgress")]
    EmptyCommandProgress,
}

/// Convert tonic error to our error.
///
/// This function **must** be used explicitly to convert the error, because we want a tag.
pub(crate) fn tonic_status_to_error(status: tonic::Status) -> buck2_error::Error {
    let mut tags = vec![ErrorTag::ClientGrpc];
    if status.code() == tonic::Code::ResourceExhausted {
        // The error looks like this:
        // ```
        // status: ResourceExhausted
        // message: "Cannot return body with more than 4GB of data but got 4294992775 bytes"
        // details: [], metadata: MetadataMap { headers: {} }
        // ```
        if status
            .message()
            .contains("Cannot return body with more than")
        {
            tags.push(ErrorTag::GrpcResponseMessageTooLarge);
        }
    }
    buck2_error::Error::from(status).tag(tags)
}

/// Translates a tonic streaming response into a stream of StreamValues, the set of things that can flow across the gRPC
/// event stream.
fn grpc_to_stream(
    response: buck2_error::Result<tonic::Response<tonic::Streaming<MultiCommandProgress>>>,
) -> impl Stream<Item = buck2_error::Result<StreamValue>> {
    let stream = match response {
        Ok(response) => response.into_inner(),
        Err(e) => return futures::stream::once(futures::future::ready(Err(e))).left_stream(),
    };

    let stream = stream
        .map_err(tonic_status_to_error)
        .map_ok(|e| stream::iter(e.messages.into_iter().map(buck2_error::Ok)))
        .try_flatten();

    stream::unfold(stream, |mut stream| async {
        let msg = match stream.try_next().await {
            Ok(Some(msg)) => msg,
            Ok(None) => return None,
            Err(e) => return Some((Err(e), stream)),
        };
        let value = match msg.progress {
            Some(command_progress::Progress::Event(e)) => Some(Ok(StreamValue::Event(e))),
            Some(command_progress::Progress::Result(res)) => Some(Ok(StreamValue::Result(res))),
            Some(command_progress::Progress::PartialResult(res)) => {
                Some(Ok(StreamValue::PartialResult(res)))
            }
            None => Some(Err(GrpcToStreamError::EmptyCommandProgress.into())),
        };

        value.map(|v| (v, stream))
    })
    .right_stream()
}

impl BuckdClient {
    /// Some commands stream events back from the server.
    /// For these commands, we want to be able to manipulate CLI state.
    async fn stream<'i, 'j, T, Res, Handler, Command>(
        &mut self,
        command: Command,
        request: T,
        events_ctx: &mut DaemonEventsCtx<'j>,
        partial_result_handler: &mut Handler,
        console_interaction: Option<ConsoleInteractionStream<'i>>,
    ) -> buck2_error::Result<CommandOutcome<Res>>
    where
        Command: for<'b> FnOnce(
            &'b mut DaemonApiClient<InterceptedService<Channel, BuckAddAuthTokenInterceptor>>,
            Request<T>,
        ) -> BoxFuture<
            'b,
            Result<tonic::Response<tonic::Streaming<MultiCommandProgress>>, Status>,
        >,
        Res: TryFrom<command_result::Result, Error = command_result::Result>,
        Handler: PartialResultHandler,
    {
        let Self { client, .. } = self;

        let response = command(client, Request::new(request))
            .await
            .map_err(tonic_status_to_error)
            .buck_error_context("Error dispatching request");
        let stream = grpc_to_stream(response);
        pin_mut!(stream);
        events_ctx
            .unpack_stream(partial_result_handler, stream, console_interaction)
            .await
    }

    pub async fn status<'a>(
        &mut self,
        events_ctx: &mut DaemonEventsCtx<'a>,
        snapshot: bool,
        include_tokio_runtime_metrics: bool,
    ) -> buck2_error::Result<StatusResponse> {
        let outcome = events_ctx
            // Safe to unwrap tailers here because they are instantiated prior to a command being called.
            .unpack_oneshot(self.client.status(Request::new(StatusRequest {
                snapshot,
                include_tokio_runtime_metrics,
            })))
            .await;
        // TODO(nmj): We have a number of things that wish to use status() and return an buck2_error::Result,
        // for now we'll just turn a "CommandMessage" into a error, but that's really not what we
        // want long term.
        match outcome? {
            CommandOutcome::Success(r) => Ok(r),
            CommandOutcome::Failure(_) => Err(buck2_error::buck2_error!(
                buck2_error::ErrorTag::DaemonStatus,
                "Unexpected failure message in status()"
            )),
        }
    }

    pub async fn set_log_filter<'a>(
        &mut self,
        _events_ctx: &mut DaemonEventsCtx<'a>,
        req: SetLogFilterRequest,
    ) -> buck2_error::Result<()> {
        self.client.set_log_filter(Request::new(req)).await?;

        Ok(())
    }
}

pub struct FlushingBuckdClient<'a> {
    inner: &'a mut BuckdClient,
}

#[allow(clippy::empty_enums)]
pub enum NoPartialResult {}

impl TryFrom<buck2_cli_proto::partial_result::PartialResult> for NoPartialResult {
    type Error = buck2_cli_proto::partial_result::PartialResult;

    fn try_from(v: buck2_cli_proto::partial_result::PartialResult) -> Result<Self, Self::Error> {
        Err(v)
    }
}

pub struct NoPartialResultHandler;

#[async_trait]
impl PartialResultHandler for NoPartialResultHandler {
    type PartialResult = NoPartialResult;

    async fn handle_partial_result(
        &mut self,
        _ctx: PartialResultCtx<'_>,
        partial_res: Self::PartialResult,
    ) -> buck2_error::Result<()> {
        match partial_res {}
    }
}

/// Receives StdoutBytes, writes them to stdout.
pub struct StdoutPartialResultHandler;

#[async_trait]
impl PartialResultHandler for StdoutPartialResultHandler {
    type PartialResult = buck2_cli_proto::StdoutBytes;

    async fn handle_partial_result(
        &mut self,
        mut ctx: PartialResultCtx<'_>,
        partial_res: Self::PartialResult,
    ) -> buck2_error::Result<()> {
        ctx.stdout(&partial_res.data).await
    }
}

/// Implement a streaming method with full event reporting.
macro_rules! stream_method {
    ($method: ident, $req: ty, $res: ty, $message: ty) => {
        stream_method!($method, $method, $req, $res, $message);
    };

    ($method: ident, $grpc_method: ident, $req: ty, $res: ty, $message: ty) => {
        pub async fn $method<'i, 'j: 'i>(
            &mut self,
            req: $req,
            events_ctx: &mut EventsCtx,
            console_interaction: Option<ConsoleInteractionStream<'j>>,
            handler: &mut impl PartialResultHandler<PartialResult = $message>,
        ) -> buck2_error::Result<CommandOutcome<$res>> {
            // The enclosing function is generic and so is instantiated in every command
            // crate. The gRPC call is not generic; a non-inlined function keeps its
            // instantiation (the request encoder, the response decoder) in this crate.
            #[inline(never)]
            fn call<'b>(
                client: &'b mut DaemonApiClient<
                    InterceptedService<Channel, BuckAddAuthTokenInterceptor>,
                >,
                req: Request<$req>,
            ) -> BoxFuture<
                'b,
                Result<tonic::Response<tonic::Streaming<MultiCommandProgress>>, Status>,
            > {
                Box::pin(DaemonApiClient::$grpc_method(client, req))
            }

            let mut events_ctx = DaemonEventsCtx::new(self.inner, events_ctx)?;
            let res = self
                .inner
                .stream(
                    call,
                    req,
                    &mut events_ctx,
                    // For now we only support handlers that can be constructed like so, and we
                    // don't let anything go out. Eventually if we wanted to stream structured
                    // data, that could change.
                    handler,
                    console_interaction,
                )
                .await;
            events_ctx.flush().await?;
            res
        }
    };
}

/// Implement a bi-directional streaming method with full event reporting.
macro_rules! bidirectional_stream_method {
    ($method: ident, $req: ty, $res: ty, $message: ty) => {
        bidirectional_stream_method!($method, $method, $req, $res, $message);
    };

    ($method: ident, $grpc_method: ident, $req: ty, $res: ty, $message: ty) => {
        pub async fn $method(
            &mut self,
            context: ClientContext,
            requests: impl Stream<Item = $req> + Send + Sync + 'static,
            events_ctx: &mut EventsCtx,
            handler: &mut impl PartialResultHandler<PartialResult = $message>,
        ) -> buck2_error::Result<CommandOutcome<$res>> {
            let mut events_ctx = DaemonEventsCtx::new(self.inner, events_ctx)?;
            let req = create_client_stream(context, requests);
            let res = self
                .inner
                .stream(
                    |d, r| Box::pin(DaemonApiClient::$method(d, r)),
                    req,
                    &mut events_ctx,
                    handler,
                    None,
                )
                .await;
            events_ctx.flush().await?;
            res
        }
    };
}

/// Implement a oneshot method with full event reporting.
macro_rules! oneshot_method {
    ($method: ident, $req: ty, $res: ty) => {
        oneshot_method!($method, $method, $req, $res);
    };

    ($method: ident, $grpc_method: ident, $req: ty, $res: ty) => {
        pub async fn $method(
            &mut self,
            req: $req,
            events_ctx: &mut EventsCtx,
        ) -> buck2_error::Result<CommandOutcome<$res>> {
            // See `stream_method!`.
            #[inline(never)]
            fn call(
                client: &mut DaemonApiClient<
                    InterceptedService<Channel, BuckAddAuthTokenInterceptor>,
                >,
                req: Request<$req>,
            ) -> BoxFuture<'_, Result<tonic::Response<CommandResult>, Status>> {
                Box::pin(client.$grpc_method(req))
            }

            let mut events_ctx = DaemonEventsCtx::new(self.inner, events_ctx)?;
            let res = events_ctx
                .unpack_oneshot(call(&mut self.inner.client, Request::new(req)))
                .await;
            events_ctx.flush().await?;
            res
        }
    };
}

/// Implement a method that does not produce a CommandResult and does not produce any events.
macro_rules! debug_method {
    ($method: ident, $req: ty, $res: ty) => {
        debug_method!($method, $method, $req, $res);
    };

    ($method: ident, $grpc_method: ident, $req: ty, $res: ty) => {
        pub async fn $method(
            &mut self,
            req: $req,
            events_ctx: &mut EventsCtx,
        ) -> buck2_error::Result<$res> {
            // See `stream_method!`.
            #[inline(never)]
            fn call(
                client: &mut DaemonApiClient<
                    InterceptedService<Channel, BuckAddAuthTokenInterceptor>,
                >,
                req: Request<$req>,
            ) -> BoxFuture<'_, Result<tonic::Response<$res>, Status>> {
                Box::pin(client.$grpc_method(req))
            }

            let mut events_ctx = DaemonEventsCtx::new(self.inner, events_ctx)?;
            let out = call(&mut self.inner.client, Request::new(req)).await;
            events_ctx.flush().await?;
            Ok(out?.into_inner())
        }
    };
}

/// Wrap a method that exists on the BuckdClient, with flushing.
macro_rules! wrap_method {
    ($method: ident ($($param: ident : $param_type: ty),*), $res: ty) => {
        pub async fn $method(&mut self, events_ctx: &mut EventsCtx, $($param: $param_type)*) -> buck2_error::Result<$res> {
            let mut events_ctx = DaemonEventsCtx::new(self.inner, events_ctx)?;
            let out = self
                .inner
                .$method(&mut events_ctx, $($param)*)
                .await;
            events_ctx.flush().await?;
            out
        }
    };
 }

impl FlushingBuckdClient<'_> {
    stream_method!(
        aquery,
        AqueryRequest,
        AqueryResponse,
        buck2_cli_proto::StdoutBytes
    );
    stream_method!(
        cquery,
        CqueryRequest,
        CqueryResponse,
        buck2_cli_proto::StdoutBytes
    );
    stream_method!(
        uquery,
        UqueryRequest,
        UqueryResponse,
        buck2_cli_proto::StdoutBytes
    );
    stream_method!(
        targets,
        TargetsRequest,
        TargetsResponse,
        buck2_cli_proto::StdoutBytes
    );
    stream_method!(
        targets_show_outputs,
        TargetsRequest,
        TargetsShowOutputsResponse,
        NoPartialResult
    );
    stream_method!(
        ctargets,
        ConfiguredTargetsRequest,
        ConfiguredTargetsResponse,
        buck2_cli_proto::StdoutBytes
    );
    stream_method!(build, BuildRequest, BuildResponse, NoPartialResult);
    stream_method!(bxl, BxlRequest, BxlResponse, buck2_cli_proto::StdoutBytes);
    stream_method!(test, TestRequest, TestResponse, NoPartialResult);
    stream_method!(install, InstallRequest, InstallResponse, NoPartialResult);
    stream_method!(
        audit,
        GenericRequest,
        GenericResponse,
        buck2_cli_proto::StdoutBytes
    );
    stream_method!(
        starlark,
        GenericRequest,
        GenericResponse,
        buck2_cli_proto::StdoutBytes
    );
    stream_method!(
        new_generic_impl,
        NewGenericRequestMessage,
        NewGenericResponseMessage,
        NoPartialResult
    );
    stream_method!(
        clean_stale,
        CleanStaleRequest,
        CleanStaleResponse,
        NoPartialResult
    );
    stream_method!(
        file_status,
        FileStatusRequest,
        GenericResponse,
        buck2_cli_proto::StdoutBytes
    );
    stream_method!(
        profile,
        profile2,
        ProfileRequest,
        ProfileResponse,
        NoPartialResult
    );
    stream_method!(
        allocative,
        AllocativeRequest,
        AllocativeResponse,
        NoPartialResult
    );

    bidirectional_stream_method!(lsp, LspRequest, LspResponse, LspMessage);
    bidirectional_stream_method!(dap, DapRequest, DapResponse, DapMessage);
    bidirectional_stream_method!(
        subscription,
        SubscriptionRequestWrapper,
        SubscriptionCommandResponse,
        SubscriptionResponseWrapper
    );

    debug_method!(restart, RestartRequest, RestartResponse);
    oneshot_method!(flush_dep_files, FlushDepFilesRequest, GenericResponse);
    stream_method!(
        hydration,
        HydrationRequest,
        HydrationResponse,
        NoPartialResult
    );

    oneshot_method!(unstable_crash, UnstableCrashRequest, GenericResponse);
    debug_method!(
        unstable_heap_dump,
        UnstableHeapDumpRequest,
        UnstableHeapDumpResponse
    );
    debug_method!(
        unstable_recent_alloc_dump,
        UnstableRecentAllocDumpRequest,
        UnstableRecentAllocDumpResponse
    );
    debug_method!(
        unstable_flush_pgo_profile,
        UnstableFlushPgoProfileRequest,
        UnstableFlushPgoProfileResponse
    );
    debug_method!(
        unstable_allocator_stats,
        UnstableAllocatorStatsRequest,
        UnstableAllocatorStatsResponse
    );
    debug_method!(
        unstable_list_tenants,
        UnstableListTenantsRequest,
        UnstableListTenantsResponse
    );
    debug_method!(evict_tenant, EvictTenantRequest, EvictTenantResponse);
    debug_method!(
        evict_project_tenants,
        EvictProjectTenantsRequest,
        EvictProjectTenantsResponse
    );
    debug_method!(
        unstable_dice_dump,
        UnstableDiceDumpRequest,
        UnstableDiceDumpResponse
    );

    pub async fn status(
        &mut self,
        events_ctx: &mut EventsCtx,
        snapshot: bool,
        include_tokio_runtime_metrics: bool,
    ) -> buck2_error::Result<StatusResponse> {
        let mut events_ctx = DaemonEventsCtx::new(self.inner, events_ctx)?;
        let out = self
            .inner
            .status(&mut events_ctx, snapshot, include_tokio_runtime_metrics)
            .await;
        events_ctx.flush().await?;
        out
    }

    wrap_method!(set_log_filter(log_filter: SetLogFilterRequest), ());
    stream_method!(trace_io, TraceIoRequest, TraceIoResponse, NoPartialResult);

    pub async fn new_generic(
        &mut self,
        context: buck2_cli_proto::ClientContext,
        req: NewGenericRequest,
        events_ctx: &mut EventsCtx,
        stdin: Option<ConsoleInteractionStream<'_>>,
    ) -> buck2_error::Result<CommandOutcome<NewGenericResponse>> {
        let req = serde_json::to_string(&req)
            .buck_error_context("Could not serialize `NewGenericRequest`")?;
        let req = buck2_cli_proto::NewGenericRequestMessage {
            context: Some(context),
            new_generic_request: req,
        };
        let command_outcome: CommandOutcome<buck2_cli_proto::NewGenericResponseMessage> = self
            .new_generic_impl(req, events_ctx, stdin, &mut NoPartialResultHandler)
            .await?;
        match command_outcome {
            CommandOutcome::Success(resp) => {
                let resp = serde_json::from_str(&resp.new_generic_response)
                    .buck_error_context("Could not deserialize `NewGenericResponse`")?;
                Ok(CommandOutcome::Success(resp))
            }
            CommandOutcome::Failure(code) => Ok(CommandOutcome::Failure(code)),
        }
    }
}

/// Create a stream that is sent over as a parameter via GRPC to the daemon.
///
/// Ensures that we send a proper ClientContext message, and that the inner type is wrapped
/// properly into a [`StreamingRequest`]
fn create_client_stream<
    T: Into<StreamingRequest>,
    InStream: Stream<Item = T> + Send + Sync + 'static,
>(
    context: ClientContext,
    requests: InStream,
) -> impl Stream<Item = StreamingRequest> + Send + Sync + 'static {
    let init_req = StreamingRequest {
        request: Some(streaming_request::Request::Context(context)),
    };
    stream::once(async move { init_req }).chain(requests.map(|request| request.into()))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use buck2_fs::paths::abs_norm_path::AbsNormPathBuf;

    use super::*;
    use crate::startup_deadline::StartupDeadline;

    async fn try_lock(dir: &DaemonDir, timeout: Duration) -> Option<BuckdLifecycleLock> {
        BuckdLifecycleLock::lock_with_timeout(
            dir.clone(),
            StartupDeadline::duration_from_now(timeout).unwrap(),
        )
        .await
        .ok()
    }

    /// A second lock attempt must block until the holder releases, never
    /// spuriously succeed while the lock is held (the fs4 0.13 regression).
    #[tokio::test]
    async fn test_lifecycle_lock_is_exclusive() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = DaemonDir {
            path: AbsNormPathBuf::new(tmp.path().to_owned()).unwrap(),
        };

        let held = try_lock(&dir, Duration::from_secs(10)).await.unwrap();
        assert!(
            try_lock(&dir, Duration::from_millis(300)).await.is_none(),
            "acquired the lifecycle lock while another handle held it"
        );
        drop(held);
        assert!(try_lock(&dir, Duration::from_secs(10)).await.is_some());
    }

    #[test]
    fn test_move_file_into_backup_is_best_effort_on_backup_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("buckd.stderr");
        std::fs::write(&src, b"prior stderr").unwrap();
        // Destination parent does not exist -> backup move fails, but stale source must still be
        // removed so a backup error never aborts daemon startup.
        let missing_dst = tmp
            .path()
            .join("nonexistent_backup_dir")
            .join("buckd.stderr");
        let mut budget = BuckdLifecycleLock::MAX_STANDALONE_BACKUP_TOTAL_BYTES;
        BuckdLifecycleLock::move_file_into_backup(&src, &missing_dst, &mut budget)
            .expect("best-effort backup failure must not fail daemon dir cleanup");
        assert!(
            !src.exists(),
            "stale source file must be removed even when backup fails"
        );
    }

    #[test]
    fn test_move_file_into_backup_bounds_large_log_to_tail_and_total_budget() {
        let tmp = tempfile::tempdir().unwrap();
        let per_file_cap = BuckdLifecycleLock::MAX_STANDALONE_BACKUP_BYTES_PER_FILE as usize;
        let total_cap = BuckdLifecycleLock::MAX_STANDALONE_BACKUP_TOTAL_BYTES;
        let expected_full_entries =
            (total_cap / BuckdLifecycleLock::MAX_STANDALONE_BACKUP_BYTES_PER_FILE) as usize;
        assert_eq!(expected_full_entries, 4);

        // Start with the real 4 MiB total cleanup budget so this test independently exercises both
        // the 1 MiB per-file clamp and the 4 MiB multi-entry aggregate cap.
        let mut budget = total_cap;
        for i in 0..expected_full_entries {
            let tail_byte = b'1' + (i as u8);
            let src = tmp.path().join(format!("buckd.log.{i}"));
            let mut payload = vec![b'A'; per_file_cap];
            payload.extend(std::iter::repeat_n(tail_byte, per_file_cap));
            std::fs::write(&src, &payload).unwrap();

            let dst = tmp.path().join(format!("backup.log.{i}"));
            BuckdLifecycleLock::move_file_into_backup(&src, &dst, &mut budget)
                .expect("bounded backup copy must succeed");
            assert!(
                !src.exists(),
                "source {i} must be unlinked after bounded backup"
            );
            let backed_up = std::fs::read(&dst).unwrap();
            assert_eq!(
                backed_up.len(),
                per_file_cap,
                "each file backup must be clamped to MAX_STANDALONE_BACKUP_BYTES_PER_FILE"
            );
            assert!(
                backed_up.iter().all(|&b| b == tail_byte),
                "bounded backup {i} must retain the trailing tail bytes"
            );
        }
        assert_eq!(budget, 0, "4 MiB aggregate backup budget must be exhausted");

        // Once the aggregate 4 MiB budget is exhausted, a 5th file skips copying and still unlinks.
        let src5 = tmp.path().join("buckd.log.4");
        std::fs::write(&src5, b"fifth stale file").unwrap();
        let dst5 = tmp.path().join("backup.log.4");
        BuckdLifecycleLock::move_file_into_backup(&src5, &dst5, &mut budget)
            .expect("zero-budget cleanup must still unlink stale source");
        assert!(!src5.exists(), "5th stale source must be unlinked");
        assert!(
            !dst5.exists(),
            "5th file must not be copied once 4 MiB total backup budget is exhausted"
        );

        // A copy failure (e.g., ENOSPC/missing backup parent) must exhaust the remaining budget so
        // subsequent files skip copying and still unlink instead of retrying I/O on a failing FS.
        let mut fail_budget = total_cap;
        let fail_src = tmp.path().join("buckd.fail.1");
        std::fs::write(&fail_src, b"failing backup entry").unwrap();
        let bad_dst = tmp.path().join("missing_parent").join("buckd.fail.1");
        BuckdLifecycleLock::move_file_into_backup(&fail_src, &bad_dst, &mut fail_budget)
            .expect("failed backup must still unlink source");
        assert!(!fail_src.exists(), "failing source must be unlinked");
        assert_eq!(
            fail_budget, 0,
            "copy error must exhaust remaining backup budget"
        );

        let after_fail_src = tmp.path().join("buckd.fail.2");
        std::fs::write(&after_fail_src, b"subsequent stale entry").unwrap();
        let good_dst = tmp.path().join("backup.after_fail");
        BuckdLifecycleLock::move_file_into_backup(&after_fail_src, &good_dst, &mut fail_budget)
            .expect("post-failure cleanup must still unlink source");
        assert!(
            !after_fail_src.exists(),
            "subsequent stale source must be unlinked"
        );
        assert!(
            !good_dst.exists(),
            "subsequent file must not copy after an earlier copy error exhausted the budget"
        );
    }

    /// Directly proves mutation-time directory safety: even if a path originally seen as a file in
    /// `read_dir` is replaced by a directory before mutation, neither `move_file_into_backup` nor
    /// `remove_standalone_non_dir_entry` ever moves or deletes a directory.
    #[test]
    fn test_standalone_clean_and_backup_never_remove_or_move_directory_at_mutation_time() {
        let tmp = tempfile::tempdir().unwrap();
        let nested_dir = tmp.path().join("replaced_by_dir");
        std::fs::create_dir_all(&nested_dir).unwrap();
        let sentinel = nested_dir.join("child.txt");
        std::fs::write(&sentinel, b"must-survive").unwrap();

        let backup_dst = tmp.path().join("backup_target");
        let mut budget = BuckdLifecycleLock::MAX_STANDALONE_BACKUP_TOTAL_BYTES;
        BuckdLifecycleLock::move_file_into_backup(&nested_dir, &backup_dst, &mut budget)
            .expect("move_file_into_backup must skip directory without moving or deleting it");
        assert!(
            sentinel.exists() && !backup_dst.exists(),
            "move_file_into_backup must neither move nor delete a directory"
        );

        BuckdLifecycleLock::remove_standalone_non_dir_entry(&nested_dir)
            .expect("remove_standalone_non_dir_entry must skip directory without deleting it");
        assert!(
            sentinel.exists(),
            "remove_standalone_non_dir_entry must leave directory and contents untouched"
        );
    }

    #[test]
    fn test_move_file_into_backup_does_not_delete_preexisting_destination() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("buckd.stderr");
        std::fs::write(&src, b"new stderr").unwrap();
        let dst = tmp.path().join("existing.stderr");
        std::fs::write(&dst, b"created-by-another-process").unwrap();

        let mut budget = BuckdLifecycleLock::MAX_STANDALONE_BACKUP_TOTAL_BYTES;
        BuckdLifecycleLock::move_file_into_backup(&src, &dst, &mut budget)
            .expect("AlreadyExists backup failure must not fail daemon dir cleanup");
        assert!(!src.exists(), "stale source file must still be unlinked");
        assert_eq!(
            std::fs::read(&dst).unwrap(),
            b"created-by-another-process",
            "backup copy failure (AlreadyExists) must never unlink a destination another process created"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_standalone_startup_lock_uses_single_path_and_enforces_ownership_boundary() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = DaemonDir {
            path: AbsNormPathBuf::new(tmp.path().to_owned()).unwrap(),
        };
        let lock_path = BuckdStartupLock::lock_path(&dir).unwrap();
        let parent_name = lock_path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap();
        assert_eq!(
            parent_name, BUCKD_STARTUP_LOCKS_DIR,
            "standalone startup lock dir must use one shared path per daemon_dir (not split by euid)"
        );

        // Both standalone and unidaemon paths must enforce the Unix ownership boundary for
        // non-root while preserving root-over-user compatibility without root lock poisoning.
        if unsafe { libc::geteuid() } != 0 {
            let root_owned = std::path::Path::new("/usr");
            if root_owned.exists() {
                let err = resolve_unix_ownership_boundary(
                    &root_owned.join("buck2_test_nonexistent_locks"),
                    true,
                )
                .expect_err("non-sticky root-owned ancestor must be rejected for non-root euid");
                assert!(
                    format!("{err:#}").contains("owned by uid 0"),
                    "ownership error must explain UID mismatch, got: {err:#}"
                );
            }
        }
        // Sticky world-writable ancestors like `/tmp` remain permitted for user-owned subdirs.
        resolve_unix_ownership_boundary(&tmp.path().join("fresh_locks_dir"), true).expect(
            "fresh lock dir inside user-owned tempdir under /tmp must pass ownership check",
        );

        let user_owner = UnixOwner {
            uid: 30041,
            gid: 100,
        };
        let root_owner = UnixOwner { uid: 0, gid: 0 };
        assert_eq!(
            choose_root_adopt_owner(Some(user_owner), Some(user_owner)),
            Some(user_owner),
            "root running under user-owned HOME must adopt user owner for newly created entries"
        );
        assert_eq!(
            choose_root_adopt_owner(Some(root_owner), Some(user_owner)),
            None,
            "root running under root-owned ancestor must not chown newly created entries to another uid"
        );
        assert_eq!(
            choose_root_adopt_owner(None, Some(user_owner)),
            Some(user_owner),
            "root creating lock dir under sticky /tmp must fall back to daemon_dir's non-root owner"
        );

        // Existing directory must NEVER be chowned by root; newly created nested dirs ARE chowned
        // in parent-to-child order; a chown failure rolls back newly created dirs and returns Err.
        let existing_dir = tmp.path().join("existing_lock_dir");
        std::fs::create_dir_all(&existing_dir).unwrap();
        let mut chowned_existing = Vec::new();
        create_dir_all_with_owner_hook(&existing_dir, Some(user_owner), |p, o| {
            chowned_existing.push((p.to_path_buf(), o));
            Ok(())
        })
        .unwrap();
        assert!(
            chowned_existing.is_empty(),
            "existing lock directory must never be chowned"
        );

        let nested_new = tmp.path().join("new_parent").join("new_child");
        let mut chowned_new = Vec::new();
        create_dir_all_with_owner_hook(&nested_new, Some(user_owner), |p, o| {
            chowned_new.push((p.to_path_buf(), o));
            Ok(())
        })
        .unwrap();
        assert_eq!(
            chowned_new,
            vec![
                (tmp.path().join("new_parent"), user_owner),
                (nested_new.clone(), user_owner),
            ],
            "newly created lock directories must adopt target owner in parent-to-child order"
        );

        let failing_dir = tmp.path().join("fail_parent").join("fail_child");
        let err = create_dir_all_with_owner_hook(&failing_dir, Some(user_owner), |p, _| {
            if p == failing_dir {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "simulated fchown failure",
                ))
            } else {
                Ok(())
            }
        })
        .expect_err("failed dir ownership adoption must return error");
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(
            !tmp.path().join("fail_parent").exists(),
            "failed dir ownership adoption must remove newly created dirs instead of leaving root-owned dirs"
        );

        // Existing lock file must NEVER be chowned; newly created lock file IS chowned; a chown
        // failure on a newly created lock file removes it and returns Err.
        let existing_lock = existing_dir.join("existing.lock");
        std::fs::write(&existing_lock, b"").unwrap();
        let mut file_chown_calls = 0usize;
        let _f =
            open_startup_lock_file_as_root_with_hook(&existing_lock, Some(user_owner), |_, _| {
                file_chown_calls += 1;
                Ok(())
            })
            .unwrap();
        assert_eq!(
            file_chown_calls, 0,
            "root opening an existing startup lock file must not change its owner"
        );

        let fresh_lock = existing_dir.join("fresh.lock");
        let mut fresh_target = None;
        let _f =
            open_startup_lock_file_as_root_with_hook(&fresh_lock, Some(user_owner), |_, target| {
                fresh_target = Some(target);
                Ok(())
            })
            .unwrap();
        assert_eq!(
            fresh_target,
            Some(user_owner),
            "root creating a new startup lock file must set ownership on that new file"
        );
        assert!(fresh_lock.exists());

        let failed_lock = existing_dir.join("failed.lock");
        let err =
            open_startup_lock_file_as_root_with_hook(&failed_lock, Some(user_owner), |_, _| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "simulated lock fchown failure",
                ))
            })
            .expect_err("failed ownership adoption on newly created lock file must return error");
        assert!(
            format!("{err:#}").contains("Failed to set ownership 30041:100"),
            "error must report failed ownership adoption, got: {err:#}"
        );
        assert!(
            !failed_lock.exists(),
            "failed ownership adoption must remove newly created lock file so non-root users are not locked out"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_startup_lock_with_deadline_rejects_expired_deadline_when_lock_free_and_token_matches() {
        let tmp = tempfile::tempdir().unwrap();
        let daemon_dir = DaemonDir {
            path: AbsNormPathBuf::new(tmp.path().join("expired_free_slot")).unwrap(),
        };
        std::fs::create_dir_all(&daemon_dir.path).unwrap();
        write_buckd_launch_record(
            &daemon_dir,
            &BuckdLaunchRecord {
                daemon_id: "daemon-expired".to_owned(),
                launcher_pid: Some(std::process::id()),
                launcher_start_time: None,
                daemon_pid: None,
                daemon_start_time: None,
            },
        )
        .unwrap();

        let expired = Instant::now() - Duration::from_millis(1);
        let res = BuckdStartupLock::lock_blocking_with_deadline(
            &daemon_dir,
            expired,
            Some("daemon-expired"),
        )
        .unwrap();
        assert!(
            matches!(res, StartupLockAcquire::Superseded),
            "expired deadline must return Superseded even when lock is free and token matches"
        );

        let res_no_token =
            BuckdStartupLock::lock_blocking_with_deadline(&daemon_dir, expired, None).unwrap();
        assert!(
            matches!(res_no_token, StartupLockAcquire::Superseded),
            "expired deadline must return Superseded even when lock is free and verify_token is None"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_startup_lock_with_deadline_handles_expiry_token_change_revocation_and_fast_start() {
        let tmp = tempfile::tempdir().unwrap();
        let daemon_dir = DaemonDir {
            path: AbsNormPathBuf::new(tmp.path().join("deadline_slot")).unwrap(),
        };
        std::fs::create_dir_all(&daemon_dir.path).unwrap();

        let held = BuckdStartupLock::lock_blocking(&daemon_dir).unwrap();

        // 1. Deadline expiry while lock is held -> Superseded promptly.
        let started = Instant::now();
        let res = BuckdStartupLock::lock_blocking_with_deadline(
            &daemon_dir,
            Instant::now() + Duration::from_millis(60),
            Some("daemon-A"),
        )
        .unwrap();
        assert!(matches!(res, StartupLockAcquire::Superseded));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "expired startup deadline must exit promptly"
        );

        // 2. Different launch token written while lock is held -> Superseded immediately without
        // waiting out a long deadline.
        write_buckd_launch_record(
            &daemon_dir,
            &BuckdLaunchRecord {
                daemon_id: "daemon-B".to_owned(),
                launcher_pid: Some(std::process::id()),
                launcher_start_time: None,
                daemon_pid: None,
                daemon_start_time: None,
            },
        )
        .unwrap();
        let started = Instant::now();
        let res = BuckdStartupLock::lock_blocking_with_deadline(
            &daemon_dir,
            Instant::now() + Duration::from_secs(30),
            Some("daemon-A"),
        )
        .unwrap();
        assert!(matches!(res, StartupLockAcquire::Superseded));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "changed launch token must supersede waiter immediately"
        );

        // 3. Own token observed then revoked while lock is held -> Superseded immediately.
        write_buckd_launch_record(
            &daemon_dir,
            &BuckdLaunchRecord {
                daemon_id: "daemon-A".to_owned(),
                launcher_pid: Some(std::process::id()),
                launcher_start_time: None,
                daemon_pid: None,
                daemon_start_time: None,
            },
        )
        .unwrap();
        let dir_for_revoke = daemon_dir.clone();
        let revoker = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(40));
            revoke_buckd_launch_record(&dir_for_revoke).unwrap();
        });
        let started = Instant::now();
        let res = BuckdStartupLock::lock_blocking_with_deadline(
            &daemon_dir,
            Instant::now() + Duration::from_secs(30),
            Some("daemon-A"),
        )
        .unwrap();
        revoker.join().unwrap();
        assert!(matches!(res, StartupLockAcquire::Superseded));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "revoked launch token must supersede waiter immediately"
        );

        // 4. Fast-start window: `buckd.launch` absent initially while spawning client holds
        // `BuckdStartupLock`, then client writes matching token and releases lock -> Acquired.
        let dir_for_release = daemon_dir.clone();
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(40));
            write_buckd_launch_record(
                &dir_for_release,
                &BuckdLaunchRecord {
                    daemon_id: "daemon-C".to_owned(),
                    launcher_pid: Some(std::process::id()),
                    launcher_start_time: None,
                    daemon_pid: None,
                    daemon_start_time: None,
                },
            )
            .unwrap();
            drop(held);
        });
        let res = BuckdStartupLock::lock_blocking_with_deadline(
            &daemon_dir,
            Instant::now() + Duration::from_secs(5),
            Some("daemon-C"),
        )
        .unwrap();
        releaser.join().unwrap();
        assert!(
            matches!(res, StartupLockAcquire::Acquired(_)),
            "fast-start launcher must acquire once spawning client commits matching token and releases lock"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_open_startup_lock_file_returns_actionable_error_on_eacces() {
        use std::os::unix::fs::PermissionsExt;

        // Root bypasses POSIX 0o500 directory write checks; only assert EACCES when non-root.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let locked_dir = tmp.path().join("._buck2_startup_locks.test");
        std::fs::create_dir_all(&locked_dir).unwrap();
        std::fs::set_permissions(&locked_dir, std::fs::Permissions::from_mode(0o500)).unwrap();

        let daemon_dir = DaemonDir {
            path: AbsNormPathBuf::new(tmp.path().join("slot")).unwrap(),
        };
        let lock_path = locked_dir.join("slot.lock");
        let err = open_startup_lock_file(&lock_path, &daemon_dir)
            .expect_err("opening a startup lock in a non-writable directory must fail");
        // Restore permissions so tempdir cleanup succeeds cleanly.
        let _unused = std::fs::set_permissions(&locked_dir, std::fs::Permissions::from_mode(0o700));

        let msg = format!("{err:#}");
        assert!(
            msg.contains("Permission denied")
                && msg.contains(&locked_dir.display().to_string())
                && msg.contains("Inspect and fix ownership/permissions"),
            "EACCES error must name the offending lock directory and remediation, got: {msg}"
        );
    }
}
