/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! A trace and the dependency graph beside it, read for the output modes that
//! have no window. The window reads its own pair: see `gui::load_pipeline`.
//!
//! The two files are read at the same time where that is the sooner way
//! (`parallelism::pair_plan`), sharing one budget of threads. A trace that is
//! refused, for what it holds or for the run asked of it, ends the graph's
//! read there and then. What the graph's read has to say on stderr is held
//! until the caller takes the graph, so a command prints what it would print
//! reading the trace first and the graph after: nothing about the graph where
//! the trace is refused, and the graph's notice in its usual place where it
//! is not.

use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use crate::graph;
use crate::graph::DroppedLines;
use crate::graph::Graph;
use crate::graph::GraphLoadOpts;
use crate::parallelism;
use crate::parallelism::ViewerPlan;
use crate::parse;
use crate::parse::LoadOpts;
use crate::types::Trace;

/// A trace that was read, with the run of it that was asked for: see
/// [`parse::select_trace_run`].
pub type Settled = (Trace, Option<String>);

/// A graph that was read for its trace.
pub struct GraphRead {
    path: String,
    graph: anyhow::Result<Graph>,
    dropped: Option<DroppedLines>,
}

impl GraphRead {
    /// The graph, or why there is none. What its read had to say about lines that are not
    /// JSON goes to stderr first, as it does from a read of the graph on its own.
    pub fn into_graph(self) -> anyhow::Result<Graph> {
        if let Some(DroppedLines { dropped, interior }) = self.dropped {
            graph::dropped_line_notice(&self.path, dropped, interior);
        }
        self.graph
    }
}

/// Tells the graph's read to stop unless the trace was read: dropped after a refusal, and
/// dropped by a panic, it raises the flag.
struct StopUnlessRead<'a> {
    stop: &'a AtomicBool,
    read: bool,
}

impl Drop for StopUnlessRead<'_> {
    fn drop(&mut self) {
        if !self.read {
            self.stop.store(true, Ordering::Relaxed);
        }
    }
}

/// Runs `trace` on a thread of its own and `graph` on this one, and hands back what each
/// made. `graph` is given the flag that tells it to stop, which is raised as soon as `trace`
/// ends without a trace. `None` where no thread could be started: neither has run then.
fn together<T: Send, G>(
    trace_path: &str,
    trace: impl Fn() -> anyhow::Result<T> + Sync,
    graph: impl FnOnce(&AtomicBool) -> G,
) -> Option<(anyhow::Result<T>, G)> {
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        // Which of the two has this thread made no difference that five runs of the largest
        // recorded build could tell from noise, in time or in peak memory.
        let reading = std::thread::Builder::new()
            .name("retrace-trace".to_owned())
            .spawn_scoped(scope, || {
                let mut outcome = StopUnlessRead {
                    stop: &stop,
                    read: false,
                };
                let trace = trace();
                outcome.read = trace.is_ok();
                trace
            })
            .ok()?;
        let graph = graph(&stop);
        let trace = reading.join().unwrap_or_else(|_| {
            Err(anyhow::anyhow!(
                "{trace_path}: the thread that read the trace panicked"
            ))
        });
        Some((trace, graph))
    })
}

/// Whether a pair's two files were read at the same time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum How {
    AtOnce,
    OneAfterTheOther,
}

/// A trace, the run asked of it, and the graph named beside it.
#[derive(Clone, Copy)]
struct Asked<'a> {
    trace_path: &'a str,
    opts: &'a LoadOpts,
    run: Option<&'a str>,
    graph_path: &'a str,
    graph_opts: GraphLoadOpts,
}

/// The trace with its run settled. A trace that is read and then refused for its runs is a
/// refused trace like any other, so the graph beside it is not waited for.
fn settle(
    trace_path: &str,
    opts: &LoadOpts,
    run: Option<&str>,
    threads: usize,
) -> anyhow::Result<Settled> {
    let trace = parse::parse_opts_with_threads(trace_path, opts, threads)?;
    let run = parse::select_trace_run(&trace, run)?;
    Ok((trace, run))
}

impl Asked<'_> {
    fn trace(&self, threads: usize) -> anyhow::Result<Settled> {
        settle(self.trace_path, self.opts, self.run, threads)
    }

    fn graph(&self, workers: usize, stop: &AtomicBool) -> GraphRead {
        let (graph, dropped) =
            graph::load_graph_beside_trace(self.graph_path, self.graph_opts, workers, stop);
        GraphRead {
            path: self.graph_path.to_owned(),
            graph,
            dropped,
        }
    }

    fn one_after_the_other(
        &self,
        plan: ViewerPlan,
    ) -> (anyhow::Result<Settled>, Option<GraphRead>) {
        let trace = self.trace(plan.trace_threads);
        if trace.is_err() {
            return (trace, None);
        }
        let graph = self.graph(plan.graph_workers, &AtomicBool::new(false));
        (trace, Some(graph))
    }

    /// Reads the pair as `plan` says, and says how it was read: a pair that was to be read
    /// at once is read one after the other where no thread can be started.
    fn read_as(&self, plan: ViewerPlan) -> (How, anyhow::Result<Settled>, Option<GraphRead>) {
        if plan.overlap {
            let both = together(
                self.trace_path,
                || self.trace(plan.trace_threads),
                |stop| self.graph(plan.graph_workers, stop),
            );
            if let Some((trace, graph)) = both {
                let graph = trace.is_ok().then_some(graph);
                return (How::AtOnce, trace, graph);
            }
        }
        let apart = if plan.overlap {
            parallelism::viewer_plan(self.opts.threads, false)
        } else {
            plan
        };
        let (trace, graph) = self.one_after_the_other(apart);
        (How::OneAfterTheOther, trace, graph)
    }
}

/// Reads the trace at `trace_path`, settles which of its runs `run` asks for, and reads the
/// graph that `graph_path` names, where it names one.
///
/// There is no graph to take where none was named, and none where the trace was refused:
/// the graph's read is stopped as soon as the trace is.
pub fn read(
    trace_path: &str,
    opts: &LoadOpts,
    run: Option<&str>,
    graph_path: Option<&str>,
    graph_opts: GraphLoadOpts,
) -> (anyhow::Result<Settled>, Option<GraphRead>) {
    let Some(graph_path) = graph_path else {
        let threads = parallelism::trace_threads(opts.threads);
        return (settle(trace_path, opts, run, threads), None);
    };
    // A file whose size cannot be had counts as empty here; its own read says what is wrong.
    let bytes = |path: &str| std::fs::metadata(path).map_or(0, |file| file.len());
    let plan = parallelism::pair_plan(opts.threads, bytes(trace_path), bytes(graph_path));
    let asked = Asked {
        trace_path,
        opts,
        run,
        graph_path,
        graph_opts,
    };
    let (_, trace, graph) = asked.read_as(plan);
    (trace, graph)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;
    use std::time::Instant;

    use super::*;
    use crate::testdata as fixture;

    fn quiet() -> GraphLoadOpts {
        GraphLoadOpts {
            quiet: true,
            ..Default::default()
        }
    }

    const AT_ONCE: ViewerPlan = ViewerPlan {
        trace_threads: 1,
        graph_workers: 2,
        overlap: true,
    };
    const APART: ViewerPlan = ViewerPlan {
        trace_threads: 2,
        graph_workers: 2,
        overlap: false,
    };

    fn asked<'a>(
        trace_path: &'a str,
        opts: &'a LoadOpts,
        graph_path: &'a str,
        graph_opts: GraphLoadOpts,
    ) -> Asked<'a> {
        Asked {
            trace_path,
            opts,
            run: None,
            graph_path,
            graph_opts,
        }
    }

    /// A graph's read that goes on until it is told to stop, and then says what a read
    /// that was told to stop says.
    fn read_until_stopped(stop: &AtomicBool) -> anyhow::Result<Graph> {
        let limit = Instant::now() + Duration::from_secs(30);
        while !stop.load(Ordering::Relaxed) {
            assert!(
                Instant::now() < limit,
                "the graph's read was not told to stop"
            );
            std::thread::yield_now();
        }
        graph::load_graph_beside_trace(&fixture("smoke-graph.jsonl"), quiet(), 2, stop).0
    }

    #[test]
    fn a_pair_read_together_is_the_pair_read_one_after_the_other() {
        let trace_path = fixture("smoke-trace.json");
        let graph_path = fixture("smoke-graph.jsonl");
        let opts = LoadOpts::default();
        let alone = parse::parse(&trace_path).expect("should read the trace on its own");
        let mut graph_alone =
            graph::load_graph(&graph_path).expect("should read the graph on its own");
        graph_alone.load_ms = 0;

        let pair = asked(&trace_path, &opts, &graph_path, quiet());
        for (plan, expected) in [(AT_ONCE, How::AtOnce), (APART, How::OneAfterTheOther)] {
            let (how, trace, graph_read) = pair.read_as(plan);
            assert_eq!(
                how, expected,
                "no thread could be started for the trace, so this run has not seen a pair \
                 read at once"
            );
            let (trace, run) = trace.expect("should read the trace of the pair");
            assert_eq!(run.as_deref(), Some("aaaa-bbbb"));
            assert_eq!(format!("{:?}", trace.acts), format!("{:?}", alone.acts));
            assert_eq!(trace.names, alone.names);
            assert_eq!(format!("{:?}", trace.runs), format!("{:?}", alone.runs));
            assert_eq!((trace.span, trace.busy), (alone.span, alone.busy));
            let mut graph = graph_read
                .expect("should have read the graph that was named")
                .into_graph()
                .expect("should read the graph of the pair");
            graph.load_ms = 0;
            assert_eq!(graph, graph_alone, "{how:?}");
        }

        // as the machine's own plan has it, with a graph and without
        let (trace, graph_read) = read(&trace_path, &opts, None, Some(&graph_path), quiet());
        assert_eq!(trace.expect("should read the trace").0.acts.len(), 4);
        let mut graph = graph_read
            .expect("should have read the graph that was named")
            .into_graph()
            .expect("should read the graph of the pair");
        graph.load_ms = 0;
        assert_eq!(graph, graph_alone);
        let (by_itself, none) = read(&trace_path, &opts, None, None, quiet());
        let (by_itself, _) = by_itself.expect("should read a trace with no graph");
        assert_eq!(by_itself.acts.len(), 4);
        assert!(none.is_none(), "no graph was named");
    }

    #[test]
    fn a_refused_trace_leaves_no_graph_to_take() {
        // a graph where the trace should be: the trace's reader refuses it
        let graph_path = fixture("smoke-graph.jsonl");
        let opts = LoadOpts::default();
        let pair = asked(&graph_path, &opts, &graph_path, quiet());
        for (plan, expected) in [(AT_ONCE, How::AtOnce), (APART, How::OneAfterTheOther)] {
            let (how, trace, read_graph) = pair.read_as(plan);
            assert_eq!(how, expected);
            let refusal = format!("{:#}", trace.expect_err("should refuse a graph as a trace"));
            assert!(refusal.contains("--graph="), "{refusal}");
            assert!(read_graph.is_none(), "{how:?}");
        }
        let (trace, read_graph) = read(&graph_path, &opts, None, Some(&graph_path), quiet());
        assert!(trace.is_err() && read_graph.is_none());

        // And the graph's read is cut short: this one would go on for ever, were it not told
        // to stop by the refusal.
        let (trace, graph) = together(
            "refused",
            || -> anyhow::Result<()> { anyhow::bail!("the trace is refused") },
            read_until_stopped,
        )
        .expect("should start a thread for the trace");
        assert!(trace.is_err());
        let stopped = format!("{:#}", graph.expect_err("should stop the graph's read"));
        assert!(stopped.contains("graph load stopped"), "{stopped}");

        // a trace that is read leaves the graph's read alone
        let (trace, graph) = together(
            "read",
            || Ok(7),
            |stop| {
                let graph = graph::load_graph_beside_trace(&graph_path, quiet(), 2, stop).0;
                (graph.is_ok(), stop.load(Ordering::Relaxed))
            },
        )
        .expect("should start a thread for the trace");
        assert_eq!(
            trace.expect("should hand back what the trace's thread made"),
            7
        );
        assert_eq!(graph, (true, false));
    }

    #[test]
    #[cfg(panic = "unwind")]
    fn a_panic_of_the_thread_that_reads_the_trace_stops_the_graphs_read() {
        let (trace, graph) = together(
            "panicked-trace.json",
            || -> anyhow::Result<()> {
                panic!("injected panic of the thread that reads the trace")
            },
            read_until_stopped,
        )
        .expect("should start a thread for the trace");
        let panicked = format!(
            "{:#}",
            trace.expect_err("should say that the thread panicked")
        );
        assert_eq!(
            panicked,
            "panicked-trace.json: the thread that read the trace panicked"
        );
        let stopped = format!("{:#}", graph.expect_err("should stop the graph's read"));
        assert!(stopped.contains("graph load stopped"), "{stopped}");
    }

    #[test]
    fn a_trace_refused_for_its_runs_is_a_refused_trace() {
        // Two runs. With no run asked for, or one the trace does not have, the trace is
        // refused as soon as it is read, and the graph beside it is not waited for.
        let two_runs = crate::temp_path("pair-two-runs-trace.json");
        std::fs::write(
            &two_runs,
            concat!(
                "[\n",
                r#"{"ph":"X","name":"a","ts":0,"dur":1,"args":{"run":"r1"}},"#,
                "\n",
                r#"{"ph":"X","name":"b","ts":1,"dur":1,"args":{"run":"r2"}}"#,
                "\n]\n"
            ),
        )
        .expect("should write a trace of two runs");
        let trace_path = two_runs
            .to_str()
            .expect("should name the trace of two runs");
        let graph_path = fixture("smoke-graph.jsonl");
        let opts = LoadOpts::default();
        for (run, said) in [(None, "--run="), (Some("r3"), "r3")] {
            let pair = Asked {
                run,
                ..asked(trace_path, &opts, &graph_path, quiet())
            };
            for plan in [AT_ONCE, APART] {
                let (how, trace, read_graph) = pair.read_as(plan);
                let refusal = format!("{:#}", trace.expect_err("should refuse the trace's runs"));
                assert!(refusal.contains(said), "{how:?}: {refusal}");
                assert!(read_graph.is_none(), "{how:?}");
            }
            let (trace, read_graph) = read(trace_path, &opts, run, None, quiet());
            assert!(trace.is_err() && read_graph.is_none());
        }
        // a run that the trace has is settled, and the graph is there to take
        let pair = Asked {
            run: Some("r2"),
            ..asked(trace_path, &opts, &graph_path, quiet())
        };
        for plan in [AT_ONCE, APART] {
            let (_, trace, read_graph) = pair.read_as(plan);
            let (trace, run) = trace.expect("should read the trace of two runs");
            assert_eq!((trace.acts.len(), run.as_deref()), (2, Some("r2")));
            assert!(read_graph.is_some());
        }
        std::fs::remove_file(two_runs).expect("should remove the trace of two runs");
    }

    #[test]
    fn what_the_graph_says_of_its_dropped_lines_is_held_for_the_caller() {
        let trace_path = fixture("smoke-trace.json");
        let torn = crate::temp_path("pair-torn-graph.jsonl");
        let whole = std::fs::read_to_string(fixture("smoke-graph.jsonl"))
            .expect("should read the graph fixture");
        std::fs::write(&torn, format!("{whole}{{\"t\":\"torn")).expect("should write a torn graph");
        let torn_path = torn.to_str().expect("should name the torn graph");
        let opts = LoadOpts::default();
        let loud = asked(&trace_path, &opts, torn_path, GraphLoadOpts::default());
        for plan in [AT_ONCE, APART] {
            let (how, trace, read_graph) = loud.read_as(plan);
            assert!(trace.is_ok());
            let read_graph = read_graph.expect("should have read the torn graph");
            assert_eq!(
                read_graph.dropped,
                Some(DroppedLines {
                    dropped: 1,
                    interior: 0
                }),
                "{how:?}"
            );
            assert_eq!(read_graph.path, torn_path);
            let graph = read_graph.into_graph().expect("should load a torn graph");
            assert_eq!(graph.dropped_lines, 1);
        }
        // a quiet read has nothing to say, and a refused graph still hands over what it had
        let (_, _, read_graph) = asked(&trace_path, &opts, torn_path, quiet()).read_as(AT_ONCE);
        assert_eq!(
            read_graph.expect("should have read the torn graph").dropped,
            None
        );
        std::fs::write(
            &torn,
            format!("{whole}{{broken}}\n{{\"t\":\"a\",\"d\":[\"ghost\"]}}\n"),
        )
        .expect("should write a graph with an undefined reference");
        let (_, _, read_graph) = loud.read_as(AT_ONCE);
        let read_graph = read_graph.expect("should have read the refused graph");
        assert_eq!(
            read_graph.dropped,
            Some(DroppedLines {
                dropped: 1,
                interior: 1
            })
        );
        assert!(read_graph.graph.is_err());
        std::fs::remove_file(torn).expect("should remove the torn graph");
    }
}
