/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! CPU budgets for one conversion or load.
//!
//! Cap the stages that benefit from parallel work instead of starting a pool
//! the size of the machine for each stage. This does not impose a
//! process-wide thread/RSS limit: the UI, other analyses and a cooperatively
//! canceling previous load can still be alive.
//!
//! The join of a trace to its graph is not part of a load's budget: it starts
//! once both are loaded. It adds up to eight threads that look names up,
//! the caller among them, and after those one thread that makes the successor
//! lists while the caller measures the paths. In the window the join of one
//! load can still run while the next build is loaded.

const DECODE_MAX: usize = 4;
/// The one thread that writes a trace's rows only hands finished chunks to the file, so
/// the workers that make the rows are what its speed depends on.
const TRACE_EMIT_MAX: usize = 12;
const STITCH_MAX: usize = 8;

fn available() -> usize {
    std::thread::available_parallelism().map_or(1, usize::from)
}

fn pool(cores: usize, coordinators: usize, ceiling: usize) -> usize {
    cores.max(1).saturating_sub(coordinators).min(ceiling)
}

/// Zero selects inline decoding. Parallel decode also has a framer and an
/// ordered reducer, so a one- or two-core machine keeps the serial path.
pub(crate) fn decode_workers() -> usize {
    pool(available(), 2, DECODE_MAX)
}

/// Zero selects the serial writer. A parallel writer owns one coordinator.
pub(crate) fn trace_emit_workers() -> usize {
    pool(available(), 1, TRACE_EMIT_MAX)
}

/// The threads that look up the names of a trace's actions in its graph, the caller among
/// them.
pub(crate) fn stitch_threads() -> usize {
    available().min(STITCH_MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ingest_pools_reserve_their_coordinators() {
        for cores in 0..=256 {
            let budget = cores.max(1);
            let decode = pool(cores, 2, DECODE_MAX);
            assert!(decode <= DECODE_MAX);
            assert!(decode == 0 || decode + 2 <= budget);
            let emit = pool(cores, 1, TRACE_EMIT_MAX);
            assert!(emit <= TRACE_EMIT_MAX);
            assert!(emit == 0 || emit < budget);
        }
        assert_eq!(pool(2, 2, DECODE_MAX), 0);
        assert_eq!(pool(3, 2, DECODE_MAX), 1);
        assert_eq!(pool(96, 2, DECODE_MAX), 4);
    }
}
