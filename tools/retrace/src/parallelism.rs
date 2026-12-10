/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! CPU budgets for one ingest or viewer load.
//!
//! Cap the stages that benefit from parallel work instead of starting a pool
//! the size of the machine for each stage. Independent trace/graph loads share
//! a budget, including their coordinating callers. This does not impose a
//! process-wide thread/RSS limit: the UI, other analyses and a cooperatively
//! canceling previous load can still be alive. Batch limits bound ordinary
//! in-flight work, not the retained graph or an accepted oversized record.
//!
//! The join of a trace to its graph is not part of a load's budget: it starts
//! once both files are read. It adds up to eight threads that look names up,
//! the caller among them, and after those one thread that makes the successor
//! lists while the caller measures the paths. In the window the join of one
//! load can still run while the next load reads its files.

const DECODE_MAX: usize = 4;
/// The one thread that writes a trace's rows only hands finished chunks to the file, so
/// the workers that make the rows are what its speed depends on.
const TRACE_EMIT_MAX: usize = 12;
const GRAPH_MAX: usize = 4;
/// The workers of a graph load do everything that looks at a name; the caller only reads the
/// file and puts the parsed rows in order, so the load keeps gaining well past four workers.
pub(crate) const GRAPH_LOAD_MAX: usize = 16;
const TRACE_PARSE_MAX: usize = 16;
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

pub(crate) fn graph_emit_workers() -> usize {
    pool(available(), 1, GRAPH_MAX)
}

/// The threads that look up the names of a trace's actions in its graph, the caller among
/// them.
pub(crate) fn stitch_threads() -> usize {
    available().min(STITCH_MAX)
}

fn trace_limit(requested: usize) -> usize {
    if requested == 0 {
        TRACE_PARSE_MAX
    } else {
        requested
    }
}

fn trace_threads_for(cores: usize, requested: usize) -> usize {
    pool(cores, 1, trace_limit(requested)).max(1)
}

/// One parses inline. Larger values count workers in addition to the caller.
/// An explicit --threads value is an upper bound, still capped by hardware.
pub(crate) fn trace_threads(requested: usize) -> usize {
    trace_threads_for(available(), requested)
}

fn graph_workers_for(cores: usize) -> usize {
    match pool(cores, 1, GRAPH_LOAD_MAX) {
        0 | 1 => 0,
        workers => workers,
    }
}

/// Zero is serial; otherwise there is one read/merge caller plus N workers.
pub(crate) fn graph_workers() -> usize {
    graph_workers_for(available())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ViewerPlan {
    pub trace_threads: usize,
    pub graph_workers: usize,
    pub overlap: bool,
}

fn viewer_plan_for(cores: usize, requested: usize, overlap_possible: bool) -> ViewerPlan {
    let cores = cores.max(1);
    if !overlap_possible || cores < 4 {
        return ViewerPlan {
            trace_threads: trace_threads_for(cores, requested),
            graph_workers: graph_workers_for(cores),
            overlap: false,
        };
    }

    // Reserve both callers, then give the graph roughly a quarter of the
    // worker budget. The trace gets the remainder, capped at sixteen by
    // default. Its one-thread mode is inline, leaving any spare cores
    // available to the graph pool.
    let graph_share = ((cores - 2) / 4).clamp(2, GRAPH_LOAD_MAX);
    let trace_threads = pool(cores, graph_share + 2, trace_limit(requested)).max(1);
    let trace_cost = if trace_threads == 1 {
        1
    } else {
        trace_threads + 1
    };
    let graph_workers = pool(cores, trace_cost + 1, GRAPH_LOAD_MAX);
    ViewerPlan {
        trace_threads,
        graph_workers,
        overlap: true,
    }
}

pub(crate) fn viewer_plan(requested: usize, overlap_possible: bool) -> ViewerPlan {
    viewer_plan_for(available(), requested, overlap_possible)
}

/// A graph file is small beside its trace where it has less than one byte for this many of
/// the trace's. Measured with a trace of 1.66 GB, on four cores and on five: graphs of 92 MB
/// and 296 MB were read sooner after the trace, and a graph of 937 MB sooner beside it. A
/// graph of 547 MB was read as soon either way on four cores, and sooner after the trace on
/// five.
const SMALL_GRAPH: u64 = 2;

fn pair_plan_for(cores: usize, requested: usize, trace_bytes: u64, graph_bytes: u64) -> ViewerPlan {
    let together = viewer_plan_for(cores, requested, true);
    let apart = viewer_plan_for(cores, requested, false);
    let trace_held_to_one_thread = together.trace_threads == 1 && apart.trace_threads > 1;
    let graph_is_small = graph_bytes < trace_bytes / SMALL_GRAPH;
    if together.overlap && trace_held_to_one_thread && graph_is_small {
        apart
    } else {
        together
    }
}

/// How the output modes that have no window read a trace and the graph beside it, given the
/// sizes of the two files.
///
/// Read at once, the two share the cores as the window's two loads do. With few cores that
/// leaves the trace one thread. Beside a small graph that is a loss: the graph is soon read,
/// and its cores then wait while one thread finishes the trace. Such a pair is read one
/// after the other, each with the threads it has on its own.
pub(crate) fn pair_plan(requested: usize, trace_bytes: u64, graph_bytes: u64) -> ViewerPlan {
    pair_plan_for(available(), requested, trace_bytes, graph_bytes)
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
            for cap in [TRACE_EMIT_MAX, GRAPH_MAX] {
                let emit = pool(cores, 1, cap);
                assert!(emit <= cap);
                assert!(emit == 0 || emit < budget);
            }
        }
        assert_eq!(pool(2, 2, DECODE_MAX), 0);
        assert_eq!(pool(3, 2, DECODE_MAX), 1);
        assert_eq!(pool(96, 2, DECODE_MAX), 4);
    }

    #[test]
    fn overlapping_loads_share_one_hardware_budget() {
        for cores in 0..=256 {
            for requested in [0, 1, 2, 4, 8, 16, 64, usize::MAX] {
                for possible in [false, true] {
                    let p = viewer_plan_for(cores, requested, possible);
                    let trace_cost = if p.trace_threads == 1 {
                        1
                    } else {
                        p.trace_threads + 1
                    };
                    let graph_cost = p.graph_workers + 1;
                    assert!(p.trace_threads >= 1);
                    assert!(p.trace_threads <= trace_limit(requested));
                    assert!(p.graph_workers <= GRAPH_LOAD_MAX);
                    assert!(p.graph_workers != 1);
                    assert!(trace_cost <= cores.max(1));
                    assert!(graph_cost <= cores.max(1));
                    if p.overlap {
                        assert!(possible && cores >= 4);
                        assert!(trace_cost + graph_cost <= cores);
                    }
                }
            }
        }
    }

    #[test]
    fn laptop_and_many_core_defaults() {
        for (cores, trace, graph, overlap) in [
            (1, 1, 0, false),
            (2, 1, 0, false),
            (3, 2, 2, false),
            (4, 1, 2, true),
            (5, 1, 3, true),
            (8, 4, 2, true),
            (12, 8, 2, true),
            (16, 11, 3, true),
            (24, 16, 6, true),
            (96, 16, 16, true),
        ] {
            assert_eq!(
                viewer_plan_for(cores, 0, true),
                ViewerPlan {
                    trace_threads: trace,
                    graph_workers: graph,
                    overlap,
                }
            );
        }
    }

    #[test]
    fn a_pair_is_read_at_once_unless_that_starves_the_trace_beside_a_small_graph() {
        const GB: u64 = 1 << 30;
        const MB: u64 = 1 << 20;
        // (cores, --threads, trace bytes, graph bytes) -> (at once, trace threads, graph workers)
        for (cores, requested, trace, graph, expected) in [
            // too few cores to read both at once, whatever the sizes
            (1, 0, 2 * GB, 90 * MB, (false, 1, 0)),
            (3, 0, 2 * GB, 2 * GB, (false, 2, 2)),
            // four and five cores: at once the trace has one thread, so a small graph waits
            (4, 0, 2 * GB, 90 * MB, (false, 3, 3)),
            (5, 0, 2 * GB, 90 * MB, (false, 4, 4)),
            (4, 0, 2 * GB, 0, (false, 3, 3)),
            (4, 0, 2 * GB, GB - 1, (false, 3, 3)),
            (5, 0, 2 * GB, 600 * MB, (false, 4, 4)),
            // a graph that is not small is read beside the trace
            (4, 0, 2 * GB, GB, (true, 1, 2)),
            (5, 0, 2 * GB, GB + 1, (true, 1, 3)),
            (4, 0, 2 * GB, 6 * GB, (true, 1, 2)),
            (4, 0, 0, 0, (true, 1, 2)),
            // the trace has one thread on its own too: nothing is lost by reading at once
            (4, 1, 2 * GB, 90 * MB, (true, 1, 2)),
            (5, 1, 2 * GB, 90 * MB, (true, 1, 3)),
            // --threads=2 is two threads on its own and one at once
            (4, 2, 2 * GB, 90 * MB, (false, 2, 3)),
            // six cores and more: the trace keeps more than one thread at once
            (6, 0, 2 * GB, 90 * MB, (true, 2, 2)),
            (8, 0, 2 * GB, 90 * MB, (true, 4, 2)),
            (8, 0, 2 * GB, 0, (true, 4, 2)),
            (16, 0, 2 * GB, 90 * MB, (true, 11, 3)),
            (96, 0, 6 * GB, 6 * GB, (true, 16, 16)),
            // --threads=1 on many cores holds the trace to one thread either way
            (96, 1, 2 * GB, 90 * MB, (true, 1, 16)),
        ] {
            let plan = pair_plan_for(cores, requested, trace, graph);
            assert_eq!(
                (plan.overlap, plan.trace_threads, plan.graph_workers),
                expected,
                "{cores} cores, --threads={requested}, trace {trace}, graph {graph}"
            );
        }
        // Whatever the sizes, the plan is one of the two the window has: both at once, or
        // each on its own.
        for cores in 0..=64 {
            for requested in [0, 1, 2, 16] {
                for (trace, graph) in [(0, 0), (GB, 0), (GB, GB / 2 - 1), (GB, GB / 2), (0, GB)] {
                    let plan = pair_plan_for(cores, requested, trace, graph);
                    let at_once = viewer_plan_for(cores, requested, true);
                    let apart = viewer_plan_for(cores, requested, false);
                    assert!(plan == at_once || plan == apart);
                    if plan != at_once {
                        assert!(at_once.trace_threads == 1 && plan.trace_threads > 1);
                        assert!(graph < trace / SMALL_GRAPH);
                    }
                }
            }
        }
    }

    #[test]
    fn explicit_limits_do_not_oversubscribe() {
        assert_eq!(trace_threads_for(8, usize::MAX), 7);
        assert_eq!(trace_threads_for(96, 0), 16);
        assert_eq!(trace_threads_for(96, 64), 64);
        assert_eq!(viewer_plan_for(8, 1, true).trace_threads, 1);
        assert_eq!(viewer_plan_for(8, 1, true).graph_workers, 6);
        assert_eq!(viewer_plan_for(96, 64, true).trace_threads, 64);
        assert_eq!(viewer_plan_for(96, 0, false).trace_threads, 16);
    }
}
