/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

#[cfg(fbcode_build)]
use buck2_fs::fs_util;
#[cfg(fbcode_build)]
use buck2_fs::paths::abs_path::AbsPath;
#[cfg(fbcode_build)]
use buck2_fs::paths::abs_path::AbsPathBuf;
#[cfg(fbcode_build)]
use buck2_fs::paths::file_name::FileName;

pub(crate) static DOT_BUCKSETTINGS: &str = ".bucksettings.toml";
pub(crate) static DOT_BUCKSETTINGS_LOCAL: &str = ".bucksettings.local.toml";

/// Candidate CI job rollout caches in priority order, in the job's `buck-out` in the
/// same layout as the home-directory caches: the invocation isolation dir's own cache,
/// then the cache shared by every isolation dir, then the legacy cache. They replace
/// every home-directory cache, which CI jobs can share.
#[cfg(fbcode_build)]
pub(crate) fn job_rollout_candidates(
    repo_root: &AbsPath,
    isolation_dir: Option<&FileName>,
) -> Vec<AbsPathBuf> {
    let mut candidates = Vec::with_capacity(3);
    if let Some(isolation_dir) = isolation_dir
        && let Ok(path) = AbsPathBuf::new(buck2_wrapper_common::job_isolation_dir_rollouts_path(
            repo_root.as_path(),
            isolation_dir.as_str(),
        ))
    {
        candidates.push(path);
    }
    for path in [
        buck2_wrapper_common::job_unidaemon_rollouts_path(repo_root.as_path()),
        buck2_wrapper_common::job_settings_rollouts_path(repo_root.as_path()),
    ] {
        if let Ok(path) = AbsPathBuf::new(path) {
            candidates.push(path);
        }
    }
    candidates
}

/// The CI job rollout caches that are present, in priority order. The rollout cache
/// must never fail a command (see `rollout_layer`), so a probe that errors - a
/// permission or I/O problem, not simple absence - is treated as no job cache rather
/// than propagated, and a blocked candidate does not hide the present ones behind it.
/// Only regular files count: a directory at a cache path is not a cache the wrapper
/// wrote, so it must not seal the job off from the home caches.
#[cfg(fbcode_build)]
pub(crate) fn present_job_rollout_candidates(candidates: &[AbsPathBuf]) -> Vec<AbsPathBuf> {
    candidates
        .iter()
        .filter(|path| {
            fs_util::metadata::<&AbsPath>(path.as_ref())
                .map(|metadata| metadata.is_file())
                .unwrap_or(false)
        })
        .cloned()
        .collect()
}

/// Returns the wrapper-managed rollout cache for Buck2 binaries that predate
/// per-isolation-dir caches, shared by every isolation dir.
#[cfg(fbcode_build)]
pub(crate) fn rollouts_path(home_dir: &AbsPath) -> AbsPathBuf {
    home_dir.join(buck2_wrapper_common::SETTINGS_ROLLOUTS_FILENAME)
}

/// Returns the wrapper-managed rollout cache for a daemon shared between isolation dirs.
#[cfg(fbcode_build)]
pub(crate) fn unidaemon_rollouts_path(home_dir: &AbsPath) -> AbsPathBuf {
    home_dir.join(buck2_wrapper_common::unidaemon_settings_rollouts_filename())
}

/// Returns the wrapper-managed rollout cache of `isolation_dir` alone.
#[cfg(fbcode_build)]
pub(crate) fn isolation_dir_rollouts_path(
    home_dir: &AbsPath,
    isolation_dir: &FileName,
) -> AbsPathBuf {
    home_dir.join(buck2_wrapper_common::settings_rollouts_filename(
        isolation_dir.as_str(),
    ))
}

pub(crate) enum SettingsSource {
    RepoRootFile(&'static str),
    HomeFile(&'static str),
}

/// Ordered lowest to highest priority.
pub(crate) static DEFAULT_SETTINGS_SOURCES: &[SettingsSource] = &[
    SettingsSource::RepoRootFile(DOT_BUCKSETTINGS),
    SettingsSource::HomeFile(DOT_BUCKSETTINGS_LOCAL),
    SettingsSource::RepoRootFile(DOT_BUCKSETTINGS_LOCAL),
];
