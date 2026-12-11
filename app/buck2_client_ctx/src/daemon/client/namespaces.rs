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

use buck2_common::daemon_compatibility::DaemonCompatibilityKey;
use buck2_common::daemon_dir::DaemonDir;
use buck2_common::invocation_paths::InvocationPaths;
use buck2_common::invocation_paths::UNIDAEMON_LIFETIME_LOCK_SUFFIX;
use buck2_common::invocation_paths::UNIDAEMON_NAMESPACES_DIR;
use buck2_common::invocation_paths::UnidaemonLifetimeLock;
use buck2_error::BuckErrorOptionContext;
use buck2_fs::error::IoResultExt;
use buck2_fs::fs_util;
use buck2_fs::paths::abs_norm_path::AbsNormPathBuf;
use buck2_fs::paths::file_name::FileName;

use crate::daemon::client::BuckdLifecycleLock;
use crate::daemon::client::connect::BuckdProcessInfo;
use crate::startup_deadline::StartupDeadline;

/// How long a command waits on the removal of exited namespaces' state before going on without
/// it. A stash may be large; what is left is removed by the next command here.
const EXITED_STATE_REMOVAL_BUDGET: Duration = Duration::from_secs(1);

/// Removes the namespace directories of shared daemons that have exited, except `keep`, and the
/// state daemons of those namespaces kept under this checkout. Housekeeping: nothing the caller
/// depends on is in them, so a namespace it cannot judge or remove is left in place.
pub async fn prune_exited_unidaemon_namespaces(
    paths: &InvocationPaths,
    keep: Option<&DaemonCompatibilityKey>,
) {
    prune_exited_unidaemon_namespaces_impl(paths, keep, Some(EXITED_STATE_REMOVAL_BUDGET)).await;
}

/// Like `prune_exited_unidaemon_namespaces`, but removes exited namespaces' state to completion
/// rather than within `EXITED_STATE_REMOVAL_BUDGET`. For `clean` and `clean --stale`, which exist
/// to reclaim disk and have no daemon startup to keep fast.
pub async fn prune_exited_unidaemon_namespaces_to_completion(
    paths: &InvocationPaths,
    keep: Option<&DaemonCompatibilityKey>,
) {
    prune_exited_unidaemon_namespaces_impl(paths, keep, None).await;
}

async fn prune_exited_unidaemon_namespaces_impl(
    paths: &InvocationPaths,
    keep: Option<&DaemonCompatibilityKey>,
    removal_budget: Option<Duration>,
) {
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
    remove_exited_namespace_state(paths, removal_budget).await;
}

/// Removes what `set_aside_namespace_state` left: this command's and earlier ones'. With a
/// budget, what is left is removed by the next command here.
async fn remove_exited_namespace_state(paths: &InvocationPaths, removal_budget: Option<Duration>) {
    let exited = paths.unidaemon_exited_state_dir();
    if !fs_util::try_exists(&exited).unwrap_or(false) {
        return;
    }
    let removal =
        tokio::task::spawn_blocking(move || fs_util::remove_all(&exited).categorize_internal());
    let result = match removal_budget {
        Some(budget) => match tokio::time::timeout(budget, removal).await {
            Ok(result) => result,
            Err(_) => {
                tracing::debug!("Left the rest of exited namespaces' state to the next command");
                return;
            }
        },
        None => removal.await,
    };
    match result {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            tracing::debug!("Left exited namespaces' state in place: {error:#}");
        }
        Err(error) => tracing::debug!("Removing exited namespaces' state: {error:#}"),
    }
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
    // Starters hold the lifecycle lock, so asking again under it catches a daemon started since.
    if unidaemon_namespace_may_be_live(paths, key, &dir).await? {
        return Ok(());
    }
    set_aside_namespace_state(paths, key)?;
    remove_unidaemon_namespace_dir(&lifecycle).await
}

/// Removes the namespace daemon directory that `lifecycle` locks, and the namespace with it when
/// nothing else is left there. The caller has established that no daemon of the namespace is
/// running, or is that daemon on its way out.
pub async fn remove_unidaemon_namespace_dir(
    lifecycle: &BuckdLifecycleLock,
) -> buck2_error::Result<()> {
    lifecycle.clean_daemon_dir(false)?;
    let dir = lifecycle.daemon_dir();
    tokio::fs::remove_dir_all(&dir.path).await?;
    let _ignored = tokio::fs::remove_dir(
        dir.path
            .parent()
            .internal_error("Namespace has no parent")?,
    )
    .await;
    Ok(())
}

/// Whether a daemon may still run in the namespace: one holds its lifetime lock, or its record
/// names a process that may be running, as it does for a daemon of a release without the lock.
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
        Ok(None) => Ok(false),
        // A record that cannot be read is no evidence that its daemon is gone.
        Err(_) => Ok(true),
    }
}
