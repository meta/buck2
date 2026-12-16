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
use buck2_fs::paths::abs_path::AbsPath;
#[cfg(fbcode_build)]
use buck2_fs::paths::abs_path::AbsPathBuf;
#[cfg(fbcode_build)]
use buck2_fs::paths::file_name::FileName;

pub(crate) static DOT_BUCKSETTINGS: &str = ".bucksettings.toml";
pub(crate) static DOT_BUCKSETTINGS_LOCAL: &str = ".bucksettings.local.toml";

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
