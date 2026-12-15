/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use dupe::Dupe;

use crate::materializers::v2::clean_stale_policy::CleanStaleConfig;

pub struct MaterializerConfigs {
    /// Whether final outputs that are not required get materialized at all.
    pub materialize_final_artifacts: bool,
    /// How often the daemon refreshes the TTLs of the CAS content it relies on: content whose
    /// expiration outlasts this can be deleted from disk and fetched again later.
    pub ttl_refresh_frequency: std::time::Duration,
    pub update_access_times: AccessTimesUpdates,
    pub clean_stale_config: CleanStaleConfig,
    /// Whether tracked files are read-only from the moment they are tracked
    /// (`buck2.readonly_outputs`).
    pub readonly_outputs: bool,
    /// Removes a tracked intermediate root from disk the moment its last lease is released, so
    /// that a reader that outlives its lease fails where it would otherwise work by luck. For
    /// buck2's own tests.
    pub strict_leases: bool,
}

#[derive(Clone, Copy, Debug, Dupe, PartialEq)]
pub enum AccessTimesUpdates {
    /// Flushes when the buffer is full and periodically
    Full,
    ///Flushes only when buffer is full
    Partial,
    /// Does not flush at all
    Disabled,
}

#[derive(Debug, buck2_error::Error)]
#[buck2(tag = Input)]
pub enum AccessTimesUpdatesError {
    #[error(
        "Invalid value for buckconfig `[buck2] update_access_times`. Got `{0}`. Expected one of `full`, `partial`  or `disabled`."
    )]
    InvalidValueForConfig(String),
}

impl AccessTimesUpdates {
    pub fn try_new_from_config_value(config_value: Option<&str>) -> buck2_error::Result<Self> {
        match config_value {
            None | Some("") | Some("full") => Ok(AccessTimesUpdates::Full),
            Some("partial") => Ok(AccessTimesUpdates::Partial),
            Some("disabled") => Ok(AccessTimesUpdates::Disabled),
            Some(v) => Err(AccessTimesUpdatesError::InvalidValueForConfig(v.to_owned()).into()),
        }
    }
}
