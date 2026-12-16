/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use core::fmt;
use std::collections::BTreeSet;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use allocative::Allocative;
use buck2_core::fs::project_rel_path::ProjectRelativePath;
use buck2_core::fs::project_rel_path::ProjectRelativePathBuf;
use buck2_core::provider::label::ConfiguredProvidersLabel;
use buck2_error::BuckErrorOptionContext;
use buck2_execute::materialize::materializer::ReadLease;
use buck2_hash::BuckDashMap;
use buck2_test_api::data::ConfiguredTargetHandle;
use dupe::Dupe;
use pagable::Pagable;

struct SlotPool(Mutex<BTreeSet<usize>>);

impl SlotPool {
    const fn new() -> Self {
        Self(Mutex::new(BTreeSet::new()))
    }

    fn acquire(&self) -> usize {
        let mut active = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let slot = (0..=active.len())
            .find(|candidate| !active.contains(candidate))
            .expect("0..=active.len() always contains an unused slot");
        active.insert(slot);
        slot
    }

    fn release(&self, slot: usize) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&slot);
    }
}

static SESSION_SLOTS: SlotPool = SlotPool::new();

/// Exclusive slot index for a live [`TestSession`], returned to [`SESSION_SLOTS`] on drop.
struct TestSessionSlot(usize);

impl TestSessionSlot {
    fn acquire() -> Self {
        Self(SESSION_SLOTS.acquire())
    }

    fn index(&self) -> usize {
        self.0
    }
}

impl Drop for TestSessionSlot {
    fn drop(&mut self) {
        SESSION_SLOTS.release(self.0);
    }
}

#[derive(
    Debug, Clone, Copy, Dupe, Default, Allocative, PartialEq, Hash, Eq, Pagable
)]
pub struct TestSessionOptions {
    /// Whether this session should allow things to run on RE.
    pub allow_re: bool,
    pub force_use_project_relative_paths: bool,
    pub force_run_from_project_root: bool,
}

impl fmt::Display for TestSessionOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "allow_re = {}, force_use_project_relative_paths = {}, force_run_from_project_root = {}",
            self.allow_re, self.force_use_project_relative_paths, self.force_run_from_project_root
        )
    }
}

/// The state of a buck2 test command.
pub struct TestSession {
    /// The next ConfiguredTargetHandle that will be assigned.
    next_id: AtomicU64,
    /// A mapping of ConfiguredTargetHandle (which Tpx can use with) to the underlying provider in
    /// Buck2.
    labels: BuckDashMap<ConfiguredTargetHandle, ConfiguredProvidersLabel>,
    /// Options overriding the behavior of tests executed in this session. This is primarily
    /// intended for unstable or debugging features.
    options: TestSessionOptions,
    /// The first error buck2 returned to the test runner for an execution it asked for. A runner
    /// may end the run on such an error.
    first_execution_error: OnceLock<buck2_error::Error>,
    /// Leases over what the test runner reads out of process, by the output root of the
    /// execution they belong to: a run's outputs, or the inputs of a command the runner executes
    /// itself. Each is held until the runner comes back to its root or the session ends.
    held: BuckDashMap<ProjectRelativePathBuf, ReadLease>,
    /// Exclusive slot for this session's materialized test outputs under the disk-state
    /// materializer. Declared after `held` so all `ReadLease`s for this slot are dropped before
    /// the slot index can be handed to another session.
    slot: TestSessionSlot,
}

impl TestSession {
    pub fn new(options: TestSessionOptions) -> Self {
        Self {
            next_id: AtomicU64::new(0),
            labels: BuckDashMap::default(),
            options,
            first_execution_error: OnceLock::new(),
            held: BuckDashMap::default(),
            slot: TestSessionSlot::acquire(),
        }
    }

    /// Returns the exclusive slot index assigned to this session for its lifetime.
    pub fn slot(&self) -> usize {
        self.slot.index()
    }

    /// Holds `lease` for the execution at `root`, in place of whatever was held for it.
    pub fn hold(&self, root: ProjectRelativePathBuf, lease: ReadLease) {
        self.held.insert(root, lease);
    }

    /// Releases what is held for the execution at `root`, ahead of producing there again.
    pub fn release(&self, root: &ProjectRelativePath) {
        self.held.remove(root);
    }

    /// Releases everything held: the runner is done reading.
    pub fn release_all(&self) {
        self.held.clear();
    }

    pub fn options(&self) -> TestSessionOptions {
        self.options
    }

    /// Keeps `error` if it is the first that buck2 returns to the test runner for an execution.
    pub fn record_execution_error(&self, error: buck2_error::Error) {
        let _ignored = self.first_execution_error.set(error);
    }

    /// The first error buck2 returned to the test runner for an execution, if any.
    pub fn first_execution_error(&self) -> Option<&buck2_error::Error> {
        self.first_execution_error.get()
    }

    /// Insert a new provider and retrieve the matching handle.
    pub fn register(&self, label: ConfiguredProvidersLabel) -> ConfiguredTargetHandle {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed).into();
        let inserted = self.labels.insert(id, label).is_none();
        assert!(inserted);
        id
    }

    /// Retrieve the provider for a given handle.
    pub fn get(&self, id: ConfiguredTargetHandle) -> buck2_error::Result<ConfiguredProvidersLabel> {
        let res = self
            .labels
            .get(&id)
            .with_internal_error(|| format!("Invalid id provided to TestSession: {id:?}"))?;

        Ok(res.clone())
    }
}

#[cfg(test)]
mod tests {
    use buck2_error::ErrorTag;
    use buck2_error::buck2_error;

    use super::*;

    #[test]
    fn test_slot_pool_reuses_smallest_free_slot() {
        let pool = SlotPool::new();
        assert_eq!(pool.acquire(), 0);
        assert_eq!(pool.acquire(), 1);
        assert_eq!(pool.acquire(), 2);

        pool.release(1);
        assert_eq!(pool.acquire(), 1);

        pool.release(0);
        pool.release(2);
        assert_eq!(pool.acquire(), 0);
        assert_eq!(pool.acquire(), 2);
    }

    #[test]
    fn test_concurrent_sessions_get_distinct_slots() {
        let s1 = TestSession::new(TestSessionOptions::default());
        let s2 = TestSession::new(TestSessionOptions::default());
        assert_ne!(s1.slot(), s2.slot());
    }

    #[test]
    fn test_first_execution_error_is_kept() {
        let session = TestSession::new(TestSessionOptions::default());
        assert!(session.first_execution_error().is_none());

        session.record_execution_error(buck2_error!(ErrorTag::ReUnavailable, "First"));
        session.record_execution_error(buck2_error!(ErrorTag::ReInternal, "Second"));
        let kept = session
            .first_execution_error()
            .expect("An error was recorded");
        assert_eq!(kept.to_string(), "First", "Later errors do not replace it");
    }
}
