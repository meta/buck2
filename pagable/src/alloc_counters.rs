/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! The allocator's per-thread byte counters, for measuring the memory that work on a
//! thread allocates and frees.

use std::cell::Cell;
use std::sync::OnceLock;

/// Reads the calling thread's cumulative `(allocated, deallocated)` byte totals.
///
/// Installed by the embedder, because the counters come from the allocator and this
/// crate stays allocator-agnostic.
pub type ThreadAllocCountersFn = fn() -> Option<(u64, u64)>;

static THREAD_ALLOC_COUNTERS: OnceLock<ThreadAllocCountersFn> = OnceLock::new();

/// Installs the reader of the counters. Later calls are ignored.
pub fn set_thread_alloc_counters(f: ThreadAllocCountersFn) {
    let _ignored = THREAD_ALLOC_COUNTERS.set(f);
}

thread_local! {
    /// What the threads that worked for this one allocated and freed while they did.
    static HELPERS: Cell<(u64, u64)> = const { Cell::new((0, 0)) };
}

/// The calling thread's cumulative `(allocated, deallocated)` byte totals, with those of
/// the threads that worked for it added. `None` when no reader is installed, or the
/// allocator does not supply the counters.
pub fn thread_alloc_counters() -> Option<(u64, u64)> {
    let (allocated, deallocated) = THREAD_ALLOC_COUNTERS.get().and_then(|f| f())?;
    let (helpers_allocated, helpers_deallocated) = HELPERS.get();
    Some((
        allocated + helpers_allocated,
        deallocated + helpers_deallocated,
    ))
}

/// What the calling thread, with the threads that worked for it, allocated and freed
/// since it read `start` from [`thread_alloc_counters`]. Zero when the counters cannot be
/// read.
pub(crate) fn thread_alloc_since(start: Option<(u64, u64)>) -> (u64, u64) {
    match (start, thread_alloc_counters()) {
        (Some((start_allocated, start_deallocated)), Some((allocated, deallocated))) => (
            allocated.saturating_sub(start_allocated),
            deallocated.saturating_sub(start_deallocated),
        ),
        _ => (0, 0),
    }
}

/// Adds to the calling thread's counters what a thread that worked for it allocated and
/// freed while it did.
pub(crate) fn add_helper_alloc((allocated, deallocated): (u64, u64)) {
    let (helpers_allocated, helpers_deallocated) = HELPERS.get();
    HELPERS.set((
        helpers_allocated + allocated,
        helpers_deallocated + deallocated,
    ));
}
