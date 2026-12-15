/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

pub mod clean_stale;
pub(crate) mod io_handler;

pub(crate) mod artifact_tree;
#[cfg(test)]
pub(crate) mod tests;

use std::sync::Arc;

use allocative::Allocative;
use buck2_execute::materialize::materializer::CasNotFoundError;
use dupe::Dupe;
use jiff::SignedDuration;
use parking_lot::Mutex;
use tokio::sync::Notify;

use crate::materializers::deferred::clean_stale::CleanStaleConfig;

/// Keeps background cleaning and the commands it would get in the way of apart: cleaning starts
/// only while nobody holds a prevention, and a prevention taken while cleaning runs waits for it
/// to stop.
#[derive(Default)]
pub(crate) struct BackgroundCleanupGate {
    state: Mutex<BackgroundCleanupGateState>,
    cleanup_finished: Notify,
}

#[derive(Default)]
struct BackgroundCleanupGateState {
    prevention_guards: usize,
    cleanup_running: bool,
}

pub(crate) struct BackgroundCleanupPreventionGuard {
    gate: Arc<BackgroundCleanupGate>,
}

impl BackgroundCleanupPreventionGuard {
    pub(crate) async fn wait_for_cleanup(&self) {
        loop {
            let notified = self.gate.cleanup_finished.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !self.gate.state.lock().cleanup_running {
                return;
            }
            notified.await;
        }
    }
}

impl Drop for BackgroundCleanupPreventionGuard {
    fn drop(&mut self) {
        self.gate.state.lock().prevention_guards -= 1;
    }
}

pub(crate) struct BackgroundCleanupRunGuard {
    gate: Arc<BackgroundCleanupGate>,
}

impl Drop for BackgroundCleanupRunGuard {
    fn drop(&mut self) {
        self.gate.state.lock().cleanup_running = false;
        self.gate.cleanup_finished.notify_waiters();
    }
}

impl BackgroundCleanupGate {
    pub(crate) fn register_prevention(self: &Arc<Self>) -> BackgroundCleanupPreventionGuard {
        self.state.lock().prevention_guards += 1;
        BackgroundCleanupPreventionGuard { gate: self.dupe() }
    }

    pub(crate) fn try_start_cleanup(self: &Arc<Self>) -> Option<BackgroundCleanupRunGuard> {
        let mut state = self.state.lock();
        if state.prevention_guards != 0 || state.cleanup_running {
            return None;
        }
        state.cleanup_running = true;
        Some(BackgroundCleanupRunGuard { gate: self.dupe() })
    }
}

#[derive(Allocative, Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct MaterializerSizeStats {
    pub(crate) final_output: u64,
    pub(crate) intermediate_only: u64,
}

pub struct DeferredMaterializerConfigs {
    pub materialize_final_artifacts: bool,
    pub defer_write_actions: bool,
    pub ttl_refresh: TtlRefreshConfiguration,
    pub update_access_times: AccessTimesUpdates,
    pub verbose_materializer_log: bool,
    pub clean_stale_config: CleanStaleConfig,
    /// Whether the files a materializer tracks are read-only from the moment it tracks them
    /// (`buck2.readonly_outputs`).
    pub readonly_outputs: bool,
    /// Removes a tracked intermediate root from disk the moment its last lease is released, so
    /// that a reader that outlives its lease fails where it would otherwise work by luck. For
    /// buck2's own tests of the disk-state core; the deferred core ignores it.
    pub strict_leases: bool,
}

pub struct TtlRefreshConfiguration {
    pub frequency: std::time::Duration,
    pub min_ttl: SignedDuration,
    pub enabled: bool,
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

// NOTE: This doesn't derive `Error` and that's on purpose.  We don't want to make it easy (or
// possible, in fact) to add  `context` to this SharedProcessingError and lose the variant.
#[derive(Debug, Clone, Dupe)]
pub enum SharedMaterializingError {
    Error(buck2_error::Error),
    NotFound(CasNotFoundError),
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

impl From<MaterializeEntryError> for SharedMaterializingError {
    fn from(e: MaterializeEntryError) -> SharedMaterializingError {
        match e {
            MaterializeEntryError::Error(e) => Self::Error(e),
            MaterializeEntryError::NotFound(e) => Self::NotFound(e),
        }
    }
}
