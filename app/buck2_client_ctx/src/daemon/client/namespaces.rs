/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! Housekeeping after shared daemons that have exited: their namespace directories under the
//! user's daemon directory, and the state they kept under the checkout that started them when
//! they did not exit normally. Clients remove the first wherever they find it and the second
//! under their own checkout, once the namespace is safely judged dead.

use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;

use buck2_common::daemon_compatibility::DaemonCompatibilityKey;
use buck2_common::daemon_dir::DaemonDir;
use buck2_common::invocation_paths::InvocationPaths;
use buck2_common::invocation_paths::UNIDAEMON_LIFETIME_LOCK_SUFFIX;
use buck2_common::invocation_paths::UNIDAEMON_NAMESPACES_DIR;
use buck2_common::invocation_paths::UnidaemonLifetimeLock;
use buck2_data::CleanStaleResult;
use buck2_data::CleanStaleResultKind;
use buck2_data::CleanStaleStats;
use buck2_data::clean_stale_result::FailurePhase;
use buck2_data::clean_stale_result::Origin;
use buck2_error::BuckErrorOptionContext;
use buck2_events::BuckEvent;
use buck2_events::daemon_id::DaemonId;
use buck2_events::sink::remote::ScribeConfig;
use buck2_events::sink::remote::new_remote_event_sink_if_enabled;
use buck2_fs::error::IoResultExt;
use buck2_fs::fs_util;
use buck2_fs::paths::abs_norm_path::AbsNormPath;
use buck2_fs::paths::abs_norm_path::AbsNormPathBuf;
use buck2_fs::paths::file_name::FileName;
use buck2_wrapper_common::invocation_id::TraceId;
use dupe::Dupe;
use fbinit::FacebookInit;

use crate::client_ctx::ClientCommandContext;
use crate::daemon::client::BuckdLifecycleLock;
#[cfg(unix)]
use crate::daemon::client::BuckdStartupLock;
use crate::daemon::client::connect::BuckdProcessInfo;
use crate::daemon::client::connect::has_active_launch_record;
use crate::events_ctx::EventsCtx;
use crate::startup_deadline::StartupDeadline;

/// Removes the namespace directories of shared daemons that have exited, except `keep`, and the
/// state daemons of those namespaces kept under this checkout, to completion. Housekeeping:
/// nothing the caller depends on is in them, so a namespace it cannot judge or remove is left
/// in place. For `clean`, `clean --stale`, and `killall`, which exist to reclaim disk and have
/// no daemon startup to keep fast.
///
/// When exited checkout state was reclaimed or failed to remove, emits a best-effort
/// `CleanStaleResult` event with `Origin::UnidaemonExitedNamespacePrune`.
pub async fn prune_exited_unidaemon_namespaces_to_completion(
    ctx: &ClientCommandContext<'_>,
    events_ctx: &mut EventsCtx,
    paths: &InvocationPaths,
    keep: Option<&DaemonCompatibilityKey>,
) {
    let start_time = Instant::now();
    let Ok(root) = paths
        .roots
        .common_buckd_dir()
        .map(|root| root.join(FileName::unchecked_new(UNIDAEMON_NAMESPACES_DIR)))
    else {
        return;
    };
    // The namespaces with a directory, and those whose lifetime lock file stays under this home
    // after their directory went: another checkout's client may have removed it, leaving state
    // under this checkout that is this checkout's to clean up. State of a namespace this home
    // has no record of is another home's, and left alone.
    let mut keys: Vec<(DaemonCompatibilityKey, bool)> = Vec::new();
    let mut roots = vec![(root, "", true)];
    if let Ok(locks) = paths.unidaemon_lifetime_locks_dir() {
        roots.push((locks, UNIDAEMON_LIFETIME_LOCK_SUFFIX, false));
    }
    for (root, suffix, has_dir) in roots {
        let Ok(mut entries) = tokio::fs::read_dir(&root).await else {
            continue;
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            if let Some(key) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.strip_suffix(suffix))
                .and_then(|name| name.parse::<DaemonCompatibilityKey>().ok())
                && !keys.iter().any(|(known, _)| *known == key)
            {
                keys.push((key, has_dir));
            }
        }
    }
    for (key, has_dir) in keys {
        if keep == Some(&key) {
            continue;
        }
        // Lock files stay for good, so a namespace known only by its lock file is visited by
        // every prune here: one with no state at the paths this client knows is skipped before
        // anything is locked or created. A client that knows fewer kinds of state than the
        // daemon kept leaves the kinds it does not know, as it would in any case.
        if !has_dir
            && !paths
                .unidaemon_namespace_state_dirs(&key)
                .iter()
                .any(|dir| fs_util::try_exists(dir).unwrap_or(false))
        {
            continue;
        }
        if let Err(error) = prune_exited_unidaemon_namespace(paths, &key).await {
            tracing::debug!("Left unidaemon namespace `{key}` in place: {error:#}");
        }
    }
    let Some((stats, error)) = remove_exited_namespace_state_with_stats(paths, start_time).await
    else {
        return;
    };
    let result = build_clean_stale_result(&ctx.trace_id, stats, error);
    if let Err(error) = events_ctx
        .instant_event(ctx.trace_id.dupe(), result.clone())
        .await
    {
        tracing::debug!("Failed to record exited namespace prune event: {error:#}");
    }
    send_clean_stale_result_to_scribe(ctx.fbinit(), &ctx.trace_id, result).await;
}

fn build_clean_stale_result(
    trace_id: &TraceId,
    stats: CleanStaleStats,
    error: Option<buck2_error::Error>,
) -> CleanStaleResult {
    let (kind, failure_phase, error) = match error {
        None => (CleanStaleResultKind::Finished, FailurePhase::None, None),
        Some(err) => (
            CleanStaleResultKind::Failed,
            FailurePhase::Clean,
            Some((&err).into()),
        ),
    };
    CleanStaleResult {
        metadata: buck2_events::metadata::collect(&DaemonId::null()),
        kind: kind.into(),
        error,
        stats: Some(stats),
        command_uuid: Some(trace_id.to_string()),
        failure_phase: failure_phase.into(),
        origin: Origin::UnidaemonExitedNamespacePrune.into(),
        ..Default::default()
    }
}

async fn send_clean_stale_result_to_scribe(
    fb: FacebookInit,
    trace_id: &TraceId,
    result: CleanStaleResult,
) {
    let event = BuckEvent::new(
        SystemTime::now(),
        trace_id.dupe(),
        None,
        None,
        buck2_data::InstantEvent {
            data: Some(result.into()),
        }
        .into(),
    );
    match new_remote_event_sink_if_enabled(
        fb,
        ScribeConfig {
            buffer_size: 1,
            retry_backoff: Duration::from_millis(100),
            retry_attempts: 2,
            message_batch_size: None,
            thrift_timeout: Duration::from_secs(1),
        },
    ) {
        Ok(Some(sink)) => {
            if let Err(error) = sink.send_now(event).await {
                tracing::debug!("Failed to send exited namespace prune event to Scribe: {error:#}");
            }
        }
        Ok(None) => {}
        Err(error) => {
            tracing::debug!("Failed to create Scribe sink for exited namespace prune: {error:#}");
        }
    }
}

/// Removes what `set_aside_namespace_state` left: this command's and earlier ones'.
async fn remove_exited_namespace_state_with_stats(
    paths: &InvocationPaths,
    start_time: Instant,
) -> Option<(CleanStaleStats, Option<buck2_error::Error>)> {
    let exited = paths.unidaemon_exited_state_dir();
    if !fs_util::try_exists(&exited).unwrap_or(false) {
        return None;
    }
    let result = tokio::task::spawn_blocking(move || remove_exited_state_dir(&exited)).await;
    match result {
        Ok(Some((mut stats, error))) => {
            stats.total_duration_s = (Instant::now() - start_time).as_secs();
            Some((stats, error))
        }
        Ok(None) => None,
        Err(error) => {
            tracing::debug!("Removing exited namespaces' state: {error:#}");
            Some((
                CleanStaleStats {
                    total_duration_s: (Instant::now() - start_time).as_secs(),
                    ..Default::default()
                },
                Some(buck2_error::Error::from(error)),
            ))
        }
    }
}

fn remove_exited_state_dir(
    exited: &AbsNormPath,
) -> Option<(CleanStaleStats, Option<buck2_error::Error>)> {
    let (files, bytes) = measure_path(exited);
    match fs_util::remove_all(exited).categorize_internal() {
        Ok(()) => {
            if files == 0 && bytes == 0 {
                return None;
            }
            Some((
                CleanStaleStats {
                    cleaned_artifact_count: files,
                    cleaned_bytes: bytes,
                    ..Default::default()
                },
                None,
            ))
        }
        Err(error) => {
            tracing::debug!("Left exited namespaces' state in place: {error:#}");
            Some((CleanStaleStats::default(), Some(error)))
        }
    }
}

/// Best-effort count of non-directory entries and byte sizes without following symlinks.
fn measure_path(path: &AbsNormPath) -> (u64, u64) {
    let Ok(metadata) = fs_util::symlink_metadata(path) else {
        return (0, 0);
    };
    if !metadata.is_dir() {
        return (1, metadata.len());
    }
    let Ok(read_dir) = fs_util::read_dir(path) else {
        return (0, 0);
    };
    let mut files = 0;
    let mut bytes = 0;
    for entry in read_dir.flatten() {
        let (sub_files, sub_bytes) = measure_path(&entry.path());
        files += sub_files;
        bytes += sub_bytes;
    }
    (files, bytes)
}

/// Sets the state of the exited namespace `key` aside, out of the paths a daemon of the
/// namespace would find it at. Called under the namespace's lifecycle lock, so that no daemon
/// of the namespace starts meanwhile; the removal comes after, where it holds nothing up.
fn set_aside_namespace_state(
    paths: &InvocationPaths,
    key: &DaemonCompatibilityKey,
) -> buck2_error::Result<()> {
    let state: Vec<_> = paths
        .unidaemon_namespace_state_dirs(key)
        .into_iter()
        .filter(|dir| fs_util::try_exists(dir).unwrap_or(false))
        .collect();
    if state.is_empty() {
        return Ok(());
    }
    let exited = paths.unidaemon_exited_state_dir();
    fs_util::create_dir_all(&exited)?;
    let aside = AbsNormPathBuf::new(
        tempfile::Builder::new()
            .prefix(&format!("{}.", key.file_name()))
            .tempdir_in(&exited)?
            .keep(),
    )?;
    for dir in state {
        let kind = dir
            .parent()
            .and_then(|parent| parent.file_name())
            .and_then(|kind| kind.to_str())
            .internal_error("Namespace state has a kind")?;
        fs_util::rename(&dir, aside.join(FileName::new(kind)?)).categorize_internal()?;
    }
    Ok(())
}

async fn prune_exited_unidaemon_namespace(
    paths: &InvocationPaths,
    key: &DaemonCompatibilityKey,
) -> buck2_error::Result<()> {
    let dir = paths.unidaemon_dir(key)?;
    if unidaemon_namespace_may_be_live(paths, key, &dir).await? {
        return Ok(());
    }
    let Ok(lifecycle) = BuckdLifecycleLock::lock_with_timeout(
        dir.clone(),
        StartupDeadline::duration_from_now(Duration::from_millis(100))?,
    )
    .await
    else {
        return Ok(());
    };
    // Acquire `BuckdStartupLock` non-blocking under `BuckdLifecycleLock` so pruning never races a
    // detached daemon that passed `verify_launch_token` and has not yet taken
    // `UnidaemonLifetimeLock` or published `buckd.info`.
    #[cfg(unix)]
    let Some(startup_lock) = BuckdStartupLock::try_lock(dir.clone()).await? else {
        return Ok(());
    };
    // Starters hold the lifecycle and startup locks, so asking again under both catches a daemon
    // started or queued since.
    if unidaemon_namespace_may_be_live(paths, key, &dir).await? {
        return Ok(());
    }
    set_aside_namespace_state(paths, key)?;
    #[cfg(unix)]
    {
        lifecycle
            .remove_namespace_dir_with_startup_lock(&startup_lock)
            .await
    }
    #[cfg(not(unix))]
    {
        remove_unidaemon_namespace_dir(&lifecycle).await
    }
}

/// Removes the namespace daemon directory that `lifecycle` locks, and the namespace with it when
/// nothing else is left there. The caller has established that no daemon of the namespace is
/// running, or is that daemon on its way out. Best-effort with respect to `BuckdStartupLock`:
/// if another launcher or daemon currently holds the startup lock, this yields immediately
/// without blocking the async runtime while holding `lifecycle`.
pub async fn remove_unidaemon_namespace_dir(
    lifecycle: &BuckdLifecycleLock,
) -> buck2_error::Result<()> {
    #[cfg(unix)]
    {
        let Some(startup_lock) = BuckdStartupLock::try_lock(lifecycle.daemon_dir().clone()).await?
        else {
            return Ok(());
        };
        lifecycle
            .remove_namespace_dir_with_startup_lock(&startup_lock)
            .await
    }
    #[cfg(not(unix))]
    {
        lifecycle.remove_namespace_dir_without_startup_lock().await
    }
}

/// Whether a daemon may still run in the namespace: one holds its lifetime lock, has a live
/// committed `buckd.launch` record, or its `buckd.info` record names a process that may be
/// running, as it does for a daemon of a release without the lock.
async fn unidaemon_namespace_may_be_live(
    paths: &InvocationPaths,
    key: &DaemonCompatibilityKey,
    dir: &DaemonDir,
) -> buck2_error::Result<bool> {
    if UnidaemonLifetimeLock::is_held(paths, key).await? {
        return Ok(true);
    }
    match BuckdProcessInfo::load_if_exists(dir) {
        Ok(Some(info)) => info.may_be_running(),
        Ok(None) => has_active_launch_record(dir),
        // A record that cannot be read is no evidence that its daemon is gone.
        Err(_) => Ok(true),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use buck2_common::daemon_compatibility::DaemonCompatibilityKey;
    use buck2_common::invocation_roots::InvocationRoots;
    use buck2_fs::paths::file_name::FileNameBuf;
    use buck2_wrapper_common::kill::process_start_time;
    use buck2_wrapper_common::pid::Pid;

    use super::*;
    use crate::daemon::client::BuckdLaunchRecord;
    use crate::daemon::client::write_buckd_launch_record;

    fn test_paths(root: &std::path::Path) -> InvocationPaths {
        let project_root = buck2_core::fs::project::ProjectRoot::new_unchecked(
            AbsNormPathBuf::new(root.to_owned()).unwrap(),
        );
        InvocationPaths::new(
            InvocationRoots {
                project_root,
                cwd: buck2_core::fs::project_rel_path::ProjectRelativePath::empty().to_buf(),
            },
            FileNameBuf::try_from("v2".to_owned()).unwrap(),
            Some(buck2_common::daemon_routing::DaemonRouting::Shared),
        )
    }

    #[tokio::test]
    async fn test_prune_skips_namespace_with_startup_lock_or_active_launch_record() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = test_paths(tmp.path());
        let key = DaemonCompatibilityKey::new("v1", None, "cfg", false);
        let dir = paths.unidaemon_dir(&key).unwrap();
        std::fs::create_dir_all(&dir.path).unwrap();

        // 1. Holding `BuckdStartupLock` prevents pruning even when no `UnidaemonLifetimeLock`
        // or `buckd.info` exists yet.
        let startup_lock = BuckdStartupLock::lock_blocking(&dir).unwrap();
        prune_exited_unidaemon_namespace(&paths, &key)
            .await
            .unwrap();
        assert!(
            dir.path.is_dir(),
            "prune must not remove a namespace while BuckdStartupLock is held"
        );
        drop(startup_lock);

        // 2. An active committed `buckd.launch` also prevents pruning.
        write_buckd_launch_record(
            &dir,
            &BuckdLaunchRecord {
                daemon_id: "unidaemon-starting".to_owned(),
                launcher_pid: Some(std::process::id()),
                launcher_start_time: process_start_time(Pid::from_u32(std::process::id()).ok()),
                daemon_pid: None,
                daemon_start_time: None,
            },
        )
        .unwrap();
        prune_exited_unidaemon_namespace(&paths, &key)
            .await
            .unwrap();
        assert!(
            dir.path.is_dir(),
            "prune must not remove a namespace while a committed launcher is live"
        );
    }

    #[tokio::test]
    async fn remove_unidaemon_namespace_dir_keeps_locks_held_across_future_cancellation() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = test_paths(tmp.path());
        let key = DaemonCompatibilityKey::new("v1", None, "cfg-cancel", false);
        let dir = paths.unidaemon_dir(&key).unwrap();
        std::fs::create_dir_all(&dir.path).unwrap();
        std::fs::write(dir.path.as_path().join("entry_0"), b"payload").unwrap();

        let lifecycle = BuckdLifecycleLock::lock_with_timeout(
            dir.clone(),
            StartupDeadline::duration_from_now(std::time::Duration::from_secs(5)).unwrap(),
        )
        .await
        .unwrap();
        let startup = BuckdStartupLock::try_lock(dir.clone())
            .await
            .unwrap()
            .expect("uncontended startup lock");

        // Synchronize deterministically right INSIDE the single `spawn_blocking` closure after
        // `revoke_buckd_launch_record` and BEFORE `remove_dir_all` completes, AND receive a
        // completion signal strictly AFTER both `_lifecycle_guard` and `_startup_guard` drop.
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let (unlocked_tx, unlocked_rx) = std::sync::mpsc::channel::<()>();
        let handle = tokio::spawn(async move {
            {
                let fut = lifecycle.remove_namespace_dir_with_startup_lock_inner(
                    &startup,
                    move || {
                        let _ = entered_tx.send(());
                        let _ = release_rx.recv();
                    },
                    move || {
                        let _ = unlocked_tx.send(());
                    },
                );
                tokio::pin!(fut);
                // Poll once to schedule the `spawn_blocking` task, wait until the blocking thread
                // is deterministically paused mid-delete, then drop `fut` at the end of this block
                // and drop both outer `lifecycle` and `startup` guard handles.
                let waker = futures::task::noop_waker();
                let mut cx = std::task::Context::from_waker(&waker);
                assert!(
                    fut.as_mut().poll(&mut cx).is_pending(),
                    "blocking removal must remain pending while paused inside mid-delete hook"
                );
                entered_rx
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .expect("blocking removal closure must enter mid-delete hook");
            }
            drop(lifecycle);
            drop(startup);
        });
        handle.await.unwrap();

        // While the blocking closure is paused mid-delete — AFTER the outer future and both outer
        // guard handles were dropped — BOTH `BuckdLifecycleLock` AND `BuckdStartupLock` MUST remain
        // exclusively locked (`WouldBlock`).
        assert!(
            BuckdLifecycleLock::try_lock(dir.clone())
                .await
                .unwrap()
                .is_none(),
            "BuckdLifecycleLock must stay held during mid-deletion after future cancellation"
        );
        assert!(
            BuckdStartupLock::try_lock(dir.clone())
                .await
                .unwrap()
                .is_none(),
            "BuckdStartupLock must stay held during mid-deletion after future cancellation"
        );
        assert!(
            dir.path.exists(),
            "namespace dir must still exist while blocked mid-delete"
        );

        // Unblock the single blocking closure, wait for explicit post-unlock completion, and verify
        // BOTH locks can be reacquired cleanly and the directory is gone.
        release_tx.send(()).unwrap();
        unlocked_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("single-closure namespace removal must complete and drop both locks");
        assert!(!dir.path.exists(), "namespace dir must be removed");
        assert!(
            BuckdLifecycleLock::try_lock(dir.clone())
                .await
                .unwrap()
                .is_some(),
            "BuckdLifecycleLock must be released once blocking removal completes"
        );
        assert!(
            BuckdStartupLock::try_lock(dir.clone())
                .await
                .unwrap()
                .is_some(),
            "BuckdStartupLock must be released once blocking removal completes"
        );
    }
}
