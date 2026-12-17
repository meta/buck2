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

/// The calling thread's cumulative `(allocated, deallocated)` byte totals. `None` when
/// no reader is installed, or the allocator does not supply the counters.
pub fn thread_alloc_counters() -> Option<(u64, u64)> {
    THREAD_ALLOC_COUNTERS.get().and_then(|f| f())
}
