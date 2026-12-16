/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! One door to a build that is ready for the analyses, for the command line
//! and for any other program that links retrace.
//!
//! [`load`] takes what names a build: a converted trace, or an event log, a
//! Command ID or the newest local log. A log is converted into a cache first,
//! or read in one pass with nothing written. `load` hands back the trace, the
//! dependency graph where there is a usable one, and the per-action table the
//! analyses read beside them.
//!
//! `load` prints nothing. What a person would be told on the way is handed to
//! the caller as it arises, in the order it arises. Two layers below it still
//! write to stderr themselves where files are converted and read: the
//! conversion of an event log into the cache says that it converts, and the
//! reader of a graph file says how many of its lines were not JSON. A log
//! that is read in one pass goes through neither.

use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use thiserror::Error;

use crate::analyses;
use crate::analyses::Extras;
use crate::graph;
use crate::graph::Graph;
use crate::graph::GraphLoadOpts;
use crate::ingest;
use crate::ingest::store;
use crate::ingest::unwritten;
use crate::ingest::unwritten::Want;
use crate::pair;
use crate::parse;
use crate::parse::LoadOpts;
use crate::types::Trace;

/// What names the build.
pub enum Input<'a> {
    /// A converted trace, by its path.
    Trace(&'a str),
    /// An event log. It is converted into the directory `cache`, unless its conversion is
    /// found there, unchanged.
    Log {
        source: &'a ingest::Source,
        /// Where the search for the checkout's own logs starts.
        from: &'a Path,
        cache: &'a Path,
        /// Whether the build's phases are kept as rows of the trace.
        phases: bool,
        /// Where `cache` is the local cache: the size to bring it back under once the
        /// command is in it.
        cache_limit: Option<u64>,
    },
    /// An event log, read in one pass. Nothing is written and no cache is looked at: the
    /// log is read again by every load. The loaded build is the one that `Log` gives, with
    /// these differences: `Trace::path` and `Graph::path` name the log, since there are no
    /// files to name; no record is made of what each action ran; and no row of the trace
    /// can be read again later but the one that `keep` names.
    ///
    /// A log that has to be downloaded goes to a directory of its own, which is removed
    /// once the log is read; the build is then called by its Command ID.
    LogInOnePass {
        source: &'a ingest::Source,
        /// Where the search for the checkout's own logs starts.
        from: &'a Path,
        /// Whether the build's phases are kept as rows of the trace.
        phases: bool,
        /// The exact name of the one action whose whole row is kept, for
        /// `--json=action-detail`.
        keep: Option<&'a str>,
    },
}

/// Where the dependency graph comes from.
pub enum GraphFrom<'a> {
    /// The graph beside the trace, where there is one. One that cannot be used is left out,
    /// and a warning says why.
    Beside,
    /// The graph at this path. One that cannot be used refuses the load.
    File(&'a str),
    /// No graph is read.
    Nowhere,
}

pub struct Request<'a> {
    pub input: Input<'a>,
    /// For a log that is read in one pass the graph is the log's own: `Beside` asks for
    /// it, and a `File` is refused.
    pub graph: GraphFrom<'a>,
    /// Whether to read the per-action table that `--json` and `--stats` need.
    pub extras: bool,
    /// Which run of a trace that holds several: its Command ID, or its place among them.
    pub run: Option<&'a str>,
    /// Load a graph that has a cycle, with what every result then has to say about it.
    pub repair_cycles: bool,
    /// The largest input that is read, the most threads that read it, and the smallest
    /// piece of it that a thread reads. For a log that is read in one pass the input is
    /// the log, the threads are those that make and read the rows, and the pieces are of
    /// rows.
    pub limits: &'a LoadOpts,
    /// Set to stop the load, which then ends with [`LoadError::Cancelled`]. It is heeded
    /// while an event log is converted or read in one pass: between the steps, and within
    /// the long ones every few thousand records or rows. The longest stretch with no look
    /// at it is where the rows are put in order, a few seconds for a build of millions of
    /// actions. Reading converted files is not interrupted.
    pub cancel: Option<&'a AtomicBool>,
}

/// Something a person would be told while a build is loaded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Note {
    /// A line about what was done, as it is to be shown.
    Status(String),
    /// Something that makes the result less than it could be.
    Warning(String),
}

/// A build that is ready for the analyses.
pub struct Loaded {
    pub trace: Trace,
    /// The dependency graph, admitted for the selected run. `None` where none was asked
    /// for, none was found, or the one beside the trace could not be used.
    pub graph: Option<Graph>,
    /// Empty unless the request asked for it.
    pub extras: Extras,
    /// The run that was selected, where the trace names its runs.
    pub run: Option<String>,
    /// Keeps the command in the local cache for as long as this is alive.
    _viewing: Option<store::Viewing>,
}

/// Why there is no loaded build.
#[derive(Debug, Error)]
pub enum LoadError {
    /// The request's `cancel` was set.
    #[error("cancelled")]
    Cancelled,
    /// The input was refused, or could not be read. The chain of causes is the reason to
    /// show, and is what this prints: the whole chain, on one line, also for a plain `{}`.
    #[error("{0:#}")]
    Refused(anyhow::Error),
}

/// A trace with its run settled, and what was read for it, before the graph is admitted.
struct Read {
    trace: Trace,
    run: Option<String>,
    /// The graph, or why it cannot be used, where there is one.
    graph: Option<anyhow::Result<Graph>>,
    /// The per-action table, where it was made while the trace was.
    table: Option<Extras>,
    viewing: Option<store::Viewing>,
    /// The graph is one the caller did not name.
    discovered: bool,
}

/// Loads the build that `request` names. `tell` is given, in order, what a person would be
/// told on the way; what it was given before a refusal still stands.
pub fn load(request: &Request<'_>, tell: &mut dyn FnMut(Note)) -> Result<Loaded, LoadError> {
    load_noting(request, tell, &|| {})
}

/// [`load`]. `graph_asks` is called each time the making of a graph from the rows of one
/// pass asks whether to go on, before the answer is looked up.
fn load_noting(
    request: &Request<'_>,
    tell: &mut dyn FnMut(Note),
    graph_asks: &dyn Fn(),
) -> Result<Loaded, LoadError> {
    let cancelled = || request.cancel.is_some_and(|c| c.load(Ordering::Relaxed));
    // Whatever went wrong after the caller asked to stop is the stop, not a refusal.
    let refusal = |error: anyhow::Error| {
        if cancelled() {
            LoadError::Cancelled
        } else {
            LoadError::Refused(error)
        }
    };
    // The trace at `path`, and the graph that the request asks for with it.
    let read_files = |path: String, viewing: Option<store::Viewing>| {
        // A conversion stops itself; a converted trace is not read for a caller that said
        // stop.
        if cancelled() {
            return Err(LoadError::Cancelled);
        }
        let (graph_path, discovered) = match request.graph {
            GraphFrom::Beside => (graph::sibling_graph_path(&path), true),
            GraphFrom::File(graph) => (Some(graph.to_owned()), false),
            GraphFrom::Nowhere => (None, true),
        };
        // The graph is read for the trace, and beside it where that is sooner. It is taken,
        // and says what it has to say, only once the trace and the run are settled.
        let (settled, graph_read) = pair::read(
            &path,
            request.limits,
            request.run,
            graph_path.as_deref(),
            GraphLoadOpts {
                max_input_bytes: request.limits.max_input_bytes,
                repair_cycles: request.repair_cycles,
                ..Default::default()
            },
        );
        let (trace, run) = settled.map_err(refusal)?;
        Ok(Read {
            trace,
            run,
            graph: graph_read.map(pair::GraphRead::into_graph),
            table: None,
            viewing,
            discovered,
        })
    };
    let read = match &request.input {
        Input::LogInOnePass {
            source,
            from,
            phases,
            keep,
        } => {
            let want = Want {
                table: request.extras,
                graph: match request.graph {
                    GraphFrom::Beside => true,
                    GraphFrom::Nowhere => false,
                    GraphFrom::File(named) => {
                        return Err(LoadError::Refused(anyhow::anyhow!(
                            "{named}: a build that is read in one pass has the dependency \
                             graph of its event log; no other graph can be named for it"
                        )));
                    }
                },
                keep: *keep,
                threads: request.limits.threads,
                chunk_bytes: request.limits.min_chunk_bytes,
            };
            let largest = request.limits.max_input_bytes;
            let made = unwritten::run(source, from, *phases, want, largest, request.cancel)
                .map_err(refusal)?;
            for warning in made.warnings {
                tell(Note::Warning(warning));
            }
            for line in made.status_lines {
                tell(Note::Status(line));
            }
            // the graph is not made for a caller that said stop on the way
            if cancelled() {
                return Err(LoadError::Cancelled);
            }
            let run = parse::select_trace_run(&made.trace, request.run).map_err(refusal)?;
            // What a load of the written graph would have given, a refusal included.
            let graph = made.graph.map(|rows| {
                let opts = GraphLoadOpts {
                    repair_cycles: request.repair_cycles,
                    ..Default::default()
                };
                rows.into_graph(opts, &|| {
                    graph_asks();
                    anyhow::ensure!(!cancelled(), "graph load stopped");
                    Ok(())
                })
            });
            // A stop while the graph was made is the stop. Without this the graph that was
            // not made would pass for one that could not be used, and be left out.
            if cancelled() {
                return Err(LoadError::Cancelled);
            }
            Read {
                trace: made.trace,
                run,
                graph,
                table: made.table,
                viewing: None,
                // the caller named no graph
                discovered: true,
            }
        }
        // a trace of the local cache that is opened by its path is held too
        Input::Trace(path) => read_files(
            (*path).to_owned(),
            store::Viewing::of_trace(Path::new(path)),
        )?,
        Input::Log {
            source,
            from,
            cache,
            phases,
            cache_limit,
        } => {
            let out = match request.cancel {
                Some(cancel) => ingest::run_cached_cancellable(
                    source,
                    cache,
                    from,
                    *phases,
                    ingest::Fetch::Allowed,
                    cancel,
                ),
                None => ingest::run_cached(source, cache, from, *phases),
            }
            .map_err(refusal)?;
            for warning in out.warnings {
                tell(Note::Warning(warning));
            }
            for line in out.status_lines {
                tell(Note::Status(line));
            }
            if let Some(limit) = *cache_limit
                && let Some(removed) = store::keep_under(limit, &out.trace_path)
            {
                tell(Note::Status(format!(
                    "retrace: {}",
                    store::trimmed_note(removed, limit)
                )));
            }
            // the conversion took the hold before it let go of its own lock
            read_files(out.trace_path.to_string_lossy().into_owned(), out.viewing)?
        }
    };
    let Read {
        mut trace,
        run,
        graph,
        table,
        viewing,
        discovered,
    } = read;

    // A graph that was found beside the trace must not take down analyses that never asked
    // for a graph; one that was named is the caller's input and refuses loudly
    // (docs/contract.md). Whether the two belong together is judged the same way.
    let mut left_out = |trace: &mut Trace, said: String, error: anyhow::Error| {
        tell(Note::Warning(format!("{said}: {error:#}")));
        trace.health.graph_warning = Some(format!("auto-discovered graph rejected: {error:#}"));
    };
    let graph = match graph {
        Some(Ok(graph)) => match graph::check_trace_pair(&trace, run.as_deref(), &graph.meta) {
            Ok(()) => Some(graph),
            Err(error) if discovered => {
                let said = "ignoring the graph beside this trace".to_owned();
                left_out(&mut trace, said, error);
                None
            }
            Err(error) => return Err(refusal(error)),
        },
        Some(Err(error)) if discovered => {
            let said = "ignoring auto-discovered graph sidecar".to_owned();
            left_out(&mut trace, said, error);
            None
        }
        Some(Err(error)) => return Err(refusal(error)),
        None => None,
    };

    let extras = match table {
        Some(made_with_the_trace) => made_with_the_trace,
        None if request.extras => analyses::load_extras(&trace),
        None => Extras::default(),
    };
    if let Some(error) = &extras.source_error {
        return Err(refusal(anyhow::anyhow!("{error}")));
    }
    Ok(Loaded {
        trace,
        graph,
        extras,
        run,
        _viewing: viewing,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest::testlog;
    use crate::testdata as fixture;

    fn request<'a>(input: Input<'a>, limits: &'a LoadOpts) -> Request<'a> {
        Request {
            input,
            graph: GraphFrom::Beside,
            extras: false,
            run: None,
            repair_cycles: false,
            limits,
            cancel: None,
        }
    }

    fn loaded(request: &Request<'_>) -> (Result<Loaded, LoadError>, Vec<Note>) {
        let mut notes = Vec::new();
        let result = load(request, &mut |note| notes.push(note));
        (result, notes)
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = crate::temp_path(name);
        std::fs::create_dir_all(&dir).expect("should make a scratch directory");
        dir
    }

    /// Puts what the fixture `name` holds at `to`, in place of what was there. A copy of the
    /// file would be read-only where the fixture is, and could not be written over.
    fn put(name: &str, to: &Path) {
        let bytes = std::fs::read(fixture(name)).expect("should read the fixture");
        std::fs::write(to, bytes).expect("should write what the fixture holds");
    }

    #[test]
    fn a_trace_is_loaded_with_the_graph_beside_it_and_what_was_asked_for() {
        let limits = LoadOpts::default();
        let trace = fixture("smoke-trace.json");
        let (plain, notes) = loaded(&request(Input::Trace(&trace), &limits));
        let plain = plain.expect("should load the fixture");
        assert_eq!(notes, Vec::new(), "a good pair has nothing to say");
        assert_eq!(plain.trace.acts.len(), 4);
        assert_eq!(
            plain.graph.as_ref().map(|g| g.n_rows),
            Some(4),
            "the graph beside the trace"
        );
        assert_eq!(plain.run.as_deref(), Some("aaaa-bbbb"));
        assert!(plain.extras.args.is_empty(), "the table was not asked for");

        let with_table = Request {
            extras: true,
            ..request(Input::Trace(&trace), &limits)
        };
        let (with_table, _) = loaded(&with_table);
        let with_table = with_table.expect("should load the fixture and its table");
        assert_eq!(with_table.extras.args.len(), with_table.trace.acts.len());
        assert!(with_table.extras.args.iter().any(|args| args.decoded));

        let without_graph = Request {
            graph: GraphFrom::Nowhere,
            ..request(Input::Trace(&trace), &limits)
        };
        let (without_graph, notes) = loaded(&without_graph);
        assert!(without_graph.expect("should load").graph.is_none());
        assert_eq!(notes, Vec::new());

        let named = fixture("smoke-graph.jsonl");
        let named = Request {
            graph: GraphFrom::File(&named),
            ..request(Input::Trace(&trace), &limits)
        };
        assert!(loaded(&named).0.expect("should load").graph.is_some());
    }

    #[test]
    fn a_graph_that_cannot_be_used_is_left_out_with_a_warning_or_refused_if_it_was_named() {
        let limits = LoadOpts::default();
        // a trace of its own directory, with a graph of another run beside it
        let dir = scratch("loading-foreign-graph");
        let trace = dir.join("build-trace.json");
        put("review-trace.json", &trace);
        let beside = dir.join("build-graph.json");
        put("review-mismatched-run-graph.jsonl", &beside);
        let trace = trace.to_str().expect("should name the trace");

        let (found, notes) = loaded(&request(Input::Trace(trace), &limits));
        let found = found.expect("a graph that was only found does not refuse the trace");
        assert!(found.graph.is_none());
        let [Note::Warning(warning)] = notes.as_slice() else {
            panic!("one warning, and nothing else: {notes:?}");
        };
        assert!(
            warning.starts_with("ignoring the graph beside this trace: "),
            "{warning}"
        );
        let kept = found.trace.health.graph_warning.as_deref();
        assert!(
            kept.is_some_and(|w| w.starts_with("auto-discovered graph rejected: ")),
            "{kept:?}"
        );

        let beside = beside.to_str().expect("should name the graph");
        let named = Request {
            graph: GraphFrom::File(beside),
            ..request(Input::Trace(trace), &limits)
        };
        let (refused, notes) = loaded(&named);
        let Err(LoadError::Refused(reason)) = refused else {
            panic!("a named graph of another run refuses the load");
        };
        assert!(format!("{reason:#}").contains("the graph is for build"));
        assert_eq!(notes, Vec::new(), "a refusal is not also a warning");

        // a graph that cannot be read at all
        put("review-cycle-graph.jsonl", Path::new(beside));
        let (found, notes) = loaded(&request(Input::Trace(trace), &limits));
        assert!(found.expect("should load the trace").graph.is_none());
        let [Note::Warning(warning)] = notes.as_slice() else {
            panic!("one warning, and nothing else: {notes:?}");
        };
        assert!(
            warning.starts_with("ignoring auto-discovered graph sidecar: "),
            "{warning}"
        );
        let repaired = Request {
            repair_cycles: true,
            ..request(Input::Trace(trace), &limits)
        };
        let (repaired, _) = loaded(&repaired);
        let graph = repaired.expect("should load").graph;
        assert!(graph.is_some_and(|g| g.targets_in_cycles > 0));
        std::fs::remove_dir_all(dir).expect("should remove the scratch directory");
    }

    #[test]
    fn what_cannot_be_loaded_is_refused_with_its_reason() {
        let limits = LoadOpts::default();
        let (missing, _) = loaded(&request(Input::Trace("no-such-trace.json"), &limits));
        let Err(refused) = missing else {
            panic!("a trace that is not there cannot be loaded");
        };
        assert!(matches!(refused, LoadError::Refused(_)));
        // The reason is the whole chain of causes, however it is printed.
        assert!(refused.to_string().contains("open no-such-trace.json"));
        assert!(refused.to_string().contains(": "), "{refused}");

        let trace = fixture("smoke-trace.json");
        let no_such_run = Request {
            run: Some("not-a-run"),
            ..request(Input::Trace(&trace), &limits)
        };
        let Err(LoadError::Refused(reason)) = loaded(&no_such_run).0 else {
            panic!("a run that the trace does not hold cannot be selected");
        };
        assert!(format!("{reason:#}").contains("not-a-run"), "{reason:#}");
    }

    #[test]
    fn an_event_log_is_converted_into_the_cache_it_is_given_and_found_there_again() {
        let limits = LoadOpts::default();
        let dir = scratch("loading-log");
        let log = testlog::demo_log(&dir, Some(1), true, true);
        let cache = dir.join("cache");
        let source = ingest::Source::Path(log);
        let of_log = |phases| {
            request(
                Input::Log {
                    source: &source,
                    from: &dir,
                    cache: &cache,
                    phases,
                    cache_limit: None,
                },
                &limits,
            )
        };
        let (first, notes) = loaded(&of_log(false));
        let first = first.expect("should convert and load the log");
        assert_eq!(first.run.as_deref(), Some(testlog::RUN_ID));
        assert!(first.graph.is_some(), "the log's own graph");
        let trace = cache.join(format!("{}-trace.json", testlog::RUN_ID));
        assert_eq!(first.trace.path, trace.to_string_lossy());
        // what the conversion had to say, as it said it
        let said: Vec<&str> = notes
            .iter()
            .map(|note| match note {
                Note::Status(line) => line.as_str(),
                Note::Warning(warning) => panic!("no warning was due: {warning}"),
            })
            .collect();
        assert!(
            said[0].starts_with(&format!("{}: ", trace.display()))
                && said[0].contains(" actions ("),
            "{said:?}"
        );
        assert!(said.iter().all(|line| !line.contains("reusing")));

        let (again, notes) = loaded(&of_log(false));
        assert_eq!(
            again.expect("should load the log again").trace.acts.len(),
            first.trace.acts.len()
        );
        assert_eq!(
            notes.first(),
            Some(&Note::Status(format!(
                "retrace: reusing cached conversion for {} (event stream not decoded)",
                testlog::RUN_ID
            )))
        );

        // with its phases kept, the log is another conversion
        let (phases, notes) = loaded(&of_log(true));
        let phases = phases.expect("should convert the log with its phases");
        assert_ne!(phases.trace.runs[0].capture, first.trace.runs[0].capture);
        assert!(notes.iter().all(|note| match note {
            Note::Status(line) => !line.contains("reusing"),
            Note::Warning(_) => true,
        }));
        std::fs::remove_dir_all(dir).expect("should remove the scratch directory");
    }

    #[test]
    fn what_a_conversion_warns_of_is_told_before_what_it_did() {
        let limits = LoadOpts::default();
        let dir = scratch("loading-warnings");
        // a record that no protobuf encoding has, after a whole build
        let log = testlog::demo_log(&dir, Some(1), true, true);
        let mut bytes = std::fs::read(&log).expect("should read the log");
        bytes.extend_from_slice(&[0x01, 0x0e]);
        std::fs::write(&log, &bytes).expect("should write the log");
        let cache = dir.join("cache");
        let source = ingest::Source::Path(log);
        let input = Input::Log {
            source: &source,
            from: &dir,
            cache: &cache,
            phases: false,
            cache_limit: None,
        };
        let (result, notes) = loaded(&request(input, &limits));
        assert!(result.is_ok(), "the readable part of the log is loaded");
        let is_warning = |note: &Note| matches!(note, Note::Warning(_));
        let Some(Note::Warning(first)) = notes.first() else {
            panic!("the warnings come first: {notes:?}");
        };
        assert!(first.contains("stopped decoding"), "{first}");
        let warnings = notes.iter().take_while(|note| is_warning(note)).count();
        assert!(warnings < notes.len(), "what was done is told too");
        assert!(
            !notes[warnings..].iter().any(is_warning),
            "no warning after the first line of what was done: {notes:?}"
        );
        std::fs::remove_dir_all(dir).expect("should remove the scratch directory");
    }

    #[test]
    fn a_load_that_was_told_to_stop_says_so_and_converts_nothing() {
        let limits = LoadOpts::default();
        let dir = scratch("loading-cancelled");
        let log = testlog::demo_log(&dir, Some(1), true, true);
        let cache = dir.join("cache");
        let source = ingest::Source::Path(log);
        let stop = AtomicBool::new(true);
        let stopped = Request {
            cancel: Some(&stop),
            ..request(
                Input::Log {
                    source: &source,
                    from: &dir,
                    cache: &cache,
                    phases: false,
                    cache_limit: None,
                },
                &limits,
            )
        };
        let (result, notes) = loaded(&stopped);
        assert!(matches!(result, Err(LoadError::Cancelled)));
        assert_eq!(notes, Vec::new());
        assert!(!cache.exists(), "nothing was converted");
        assert_eq!(LoadError::Cancelled.to_string(), "cancelled");
        let refused = LoadError::Refused(anyhow::anyhow!("the cause").context("what was asked"));
        assert_eq!(refused.to_string(), "what was asked: the cause");

        stop.store(false, Ordering::Relaxed);
        assert!(loaded(&stopped).0.is_ok(), "the same request, not stopped");

        // a converted trace is not read either
        stop.store(true, Ordering::Relaxed);
        let trace = fixture("smoke-trace.json");
        let stopped = Request {
            cancel: Some(&stop),
            ..request(Input::Trace(&trace), &limits)
        };
        assert!(matches!(loaded(&stopped).0, Err(LoadError::Cancelled)));
        std::fs::remove_dir_all(dir).expect("should remove the scratch directory");
    }

    fn in_one_pass<'a>(
        source: &'a ingest::Source,
        from: &'a Path,
        keep: Option<&'a str>,
    ) -> Input<'a> {
        Input::LogInOnePass {
            source,
            from,
            phases: false,
            keep,
        }
    }

    /// The names of what is in `dir`, in order.
    fn listed(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .expect("should list the directory")
            .map(|entry| {
                let entry = entry.expect("should read the entry");
                entry.file_name().to_string_lossy().into_owned()
            })
            .collect();
        names.sort();
        names
    }

    #[test]
    fn an_event_log_is_read_in_one_pass_and_nothing_is_written() {
        let limits = LoadOpts::default();
        let dir = scratch("loading-one-pass");
        let log = testlog::demo_log(&dir, Some(1), true, true);
        let before = listed(&dir);
        let source = ingest::Source::Path(log.clone());
        let named = log.to_string_lossy().into_owned();

        let (result, notes) = loaded(&Request {
            extras: true,
            ..request(in_one_pass(&source, &dir, None), &limits)
        });
        let build = result.expect("should load the log");
        assert_eq!(listed(&dir), before, "no file was made beside the log");
        // the build is called by its log, there being no file to call it by
        assert_eq!(build.trace.path, named);
        let graph = build.graph.as_ref().expect("the log holds a graph");
        assert_eq!(graph.path, named);
        assert!(build._viewing.is_none(), "nothing in a cache is held");
        assert_eq!(build.trace.acts.len(), build.extras.args.len());
        assert!(build.extras.source_error.is_none());
        assert_eq!(
            build.run.as_deref(),
            Some("11111111-2222-3333-4444-555555555555")
        );
        assert!(
            notes
                .iter()
                .any(|note| matches!(note, Note::Status(line) if line.starts_with(&named))),
            "{notes:?}"
        );

        // without the table and the graph, neither is made
        let (result, _) = loaded(&Request {
            graph: GraphFrom::Nowhere,
            ..request(in_one_pass(&source, &dir, None), &limits)
        });
        let bare = result.expect("should load the log");
        assert!(bare.graph.is_none());
        assert!(bare.extras.args.is_empty());
        assert_eq!(bare.trace.acts.len(), build.trace.acts.len());
        // and the table cannot be read afterwards, there being no file to read it from
        let late = analyses::load_extras(&bare.trace);
        let why = late.source_error.expect("should refuse");
        assert!(
            why.contains("loaded in one pass and has no trace file"),
            "{why}"
        );
        assert_eq!(listed(&dir), before);
        std::fs::remove_dir_all(dir).expect("should remove the scratch directory");
    }

    #[test]
    fn one_pass_keeps_the_row_it_was_asked_for_and_no_other() {
        let limits = LoadOpts::default();
        let dir = scratch("loading-one-pass-keep");
        let log = testlog::demo_log(&dir, Some(1), true, true);
        let source = ingest::Source::Path(log);
        let cache = dir.join("cache");
        let (cached, _) = loaded(&Request {
            extras: true,
            ..request(
                Input::Log {
                    source: &source,
                    from: &dir,
                    cache: &cache,
                    phases: false,
                    cache_limit: None,
                },
                &limits,
            )
        });
        let cached = cached.expect("should convert the log");
        let recipes: Vec<&str> = cached
            .trace
            .acts
            .iter()
            .filter(|act| act.flags & crate::types::F_NOT_RECIPE == 0)
            .map(|act| cached.trace.names[act.name as usize].as_str())
            .collect();
        let [kept, other] = recipes[..] else {
            panic!("the fixture has two actions: {recipes:?}");
        };
        assert_ne!(kept, other);

        let detail = |build: &Loaded, action: &str| {
            let facts = analyses::Facts::for_run(&build.trace, &build.extras, build.run.as_deref())
                .expect("should select the run");
            let asked = crate::export::TopicArgs {
                action: Some(action),
                ..Default::default()
            };
            let want = ["action-detail".to_owned()];
            let run = build.run.as_deref();
            crate::export::export(
                &build.trace,
                &facts,
                build.graph.as_ref(),
                run,
                &want,
                20,
                &asked,
            )["action_detail"]
                .clone()
        };
        // each row read as a piece of its own, by the caller alone and by workers: the row
        // that is kept is found by its place among all the rows
        for (kept, other, threads) in [(kept, other, 0), (other, kept, 1), (other, kept, 3)] {
            let pieces = LoadOpts {
                threads,
                min_chunk_bytes: usize::from(threads != 0),
                ..LoadOpts::default()
            };
            let (once, _) = loaded(&Request {
                extras: true,
                ..request(in_one_pass(&source, &dir, Some(kept)), &pieces)
            });
            let once = once.expect("should load the log");
            assert_eq!(
                detail(&once, kept),
                detail(&cached, kept),
                "{threads} threads"
            );
            let refused = detail(&once, other).to_string();
            assert!(refused.contains("read in one pass"), "{refused}");
        }
        let (once, _) = loaded(&Request {
            extras: true,
            ..request(in_one_pass(&source, &dir, Some(kept)), &limits)
        });
        let once = once.expect("should load the log");
        let held: Vec<bool> = once
            .trace
            .acts
            .iter()
            .filter(|act| act.flags & crate::types::F_NOT_RECIPE == 0)
            .map(|act| once.trace.holds_row(act))
            .collect();
        assert_eq!(
            held.iter().filter(|held| **held).count(),
            1,
            "one row is kept"
        );
        // the detail of the kept action is the one a conversion gives
        let (from_cache, from_one_pass) = (detail(&cached, kept), detail(&once, kept));
        assert!(from_cache["data"].is_object(), "{from_cache}");
        assert_eq!(from_one_pass, from_cache);
        // and that of another action says why it is not there
        let refused = detail(&once, other).to_string();
        assert!(
            refused.contains("read in one pass, which keeps the whole row of one action only"),
            "{refused}"
        );
        assert!(detail(&cached, other)["data"].is_object());

        // In a build of more rows than one worker is given at a time, the kept row is
        // found by its place among the rows of all the workers.
        let many = ingest::Source::Path(testlog::many_actions_log(&dir));
        let many_cache = dir.join("cache-of-many");
        let (cached_many, _) = loaded(&Request {
            extras: true,
            ..request(
                Input::Log {
                    source: &many,
                    from: &dir,
                    cache: &many_cache,
                    phases: false,
                    cache_limit: None,
                },
                &limits,
            )
        });
        let cached_many = cached_many.expect("should convert the log");
        let three_workers = LoadOpts {
            threads: 3,
            ..LoadOpts::default()
        };
        for row in [0, 255, 256, 700, testlog::MANY_ACTIONS as u32 - 1] {
            let act = cached_many
                .trace
                .acts
                .iter()
                .find(|act| act.seq == row)
                .expect("the trace has the row");
            let name = cached_many.trace.names[act.name as usize].as_str();
            let (once, _) = loaded(&Request {
                extras: true,
                ..request(in_one_pass(&many, &dir, Some(name)), &three_workers)
            });
            let once = once.expect("should load the log");
            let from_cache = detail(&cached_many, name);
            assert!(from_cache["data"].is_object(), "row {row}: {from_cache}");
            assert_eq!(detail(&once, name), from_cache, "row {row}, {name}");
            let held = once
                .trace
                .acts
                .iter()
                .filter(|act| once.trace.holds_row(act));
            assert_eq!(held.count(), 1, "row {row}");
        }

        // a build that kept no row holds none
        let (bare, _) = loaded(&request(in_one_pass(&source, &dir, None), &limits));
        let bare = bare.expect("should load the log");
        assert!(bare.trace.acts.iter().all(|act| !bare.trace.holds_row(act)));
        assert!(!bare.trace.rows_are_in_a_file());
        assert!(cached.trace.rows_are_in_a_file());
        std::fs::remove_dir_all(dir).expect("should remove the scratch directory");
    }

    #[test]
    fn one_pass_refuses_what_it_cannot_give() {
        let limits = LoadOpts::default();
        let dir = scratch("loading-one-pass-refused");
        let log = testlog::demo_log(&dir, Some(1), true, true);
        let before = listed(&dir);
        let source = ingest::Source::Path(log.clone());
        let refused = |request: &Request<'_>| match loaded(request).0 {
            Err(LoadError::Refused(error)) => format!("{error:#}"),
            Err(LoadError::Cancelled) => panic!("should refuse, not stop"),
            Ok(_) => panic!("should refuse"),
        };

        // a graph of the caller's own: the log's graph is the only one there is
        let graph = fixture("smoke-graph.json");
        let why = refused(&Request {
            graph: GraphFrom::File(&graph),
            ..request(in_one_pass(&source, &dir, None), &limits)
        });
        assert!(
            why.starts_with(&graph) && why.contains("no other graph can be named"),
            "{why}"
        );

        // a log over the limit on the size of an input
        let small = LoadOpts {
            max_input_bytes: 16,
            ..LoadOpts::default()
        };
        let why = refused(&request(in_one_pass(&source, &dir, None), &small));
        assert!(why.contains("over the 16 byte input cap"), "{why}");
        assert!(why.starts_with(&*log.to_string_lossy()), "{why}");

        // a log that is not there
        let missing = ingest::Source::Path(dir.join("no-such-log.pb.zst"));
        let why = refused(&request(in_one_pass(&missing, &dir, None), &limits));
        assert!(why.contains("no-such-log.pb.zst"), "{why}");

        // a run that the log does not hold
        let why = refused(&Request {
            run: Some("99999999-9999-9999-9999-999999999999"),
            ..request(in_one_pass(&source, &dir, None), &limits)
        });
        assert!(
            why.contains("99999999-9999-9999-9999-999999999999"),
            "{why}"
        );
        assert_eq!(
            listed(&dir),
            before,
            "a refusal leaves nothing behind either"
        );
        std::fs::remove_dir_all(dir).expect("should remove the scratch directory");
    }

    #[test]
    fn one_pass_that_was_told_to_stop_says_so() {
        let limits = LoadOpts::default();
        let dir = scratch("loading-one-pass-cancelled");
        let log = testlog::demo_log(&dir, Some(1), true, true);
        let source = ingest::Source::Path(log);

        // told before it began: whatever goes wrong from then on is the stop, not a refusal
        let stop = AtomicBool::new(true);
        let missing = ingest::Source::Path(dir.join("no-such-log.pb.zst"));
        for source in [&source, &missing] {
            let stopped = Request {
                cancel: Some(&stop),
                ..request(in_one_pass(source, &dir, None), &limits)
            };
            let (result, notes) = loaded(&stopped);
            assert!(matches!(result, Err(LoadError::Cancelled)));
            assert_eq!(notes, Vec::new());
        }

        // told in the middle, once the rows were read and before the graph is made of them,
        // or before the run is settled where no graph is asked for
        let stop = AtomicBool::new(false);
        for graph in [GraphFrom::Beside, GraphFrom::Nowhere] {
            stop.store(false, Ordering::Relaxed);
            let stopped = Request {
                cancel: Some(&stop),
                graph,
                ..request(in_one_pass(&source, &dir, None), &limits)
            };
            let mut told = 0;
            let result = load(&stopped, &mut |_| {
                told += 1;
                stop.store(true, Ordering::Relaxed);
            });
            assert!(matches!(result, Err(LoadError::Cancelled)));
            assert!(told >= 1, "it had got as far as saying what it read");
        }
        let stopped = Request {
            cancel: Some(&stop),
            ..request(in_one_pass(&source, &dir, None), &limits)
        };

        // the same request, never told to stop
        stop.store(false, Ordering::Relaxed);
        let whole = load(&stopped, &mut |_| {}).expect("should load");
        assert!(whole.graph.is_some());
        std::fs::remove_dir_all(dir).expect("should remove the scratch directory");
    }

    #[test]
    fn a_stop_while_the_graph_is_made_is_the_stop_and_not_a_graph_left_out() {
        let limits = LoadOpts::default();
        let dir = scratch("loading-one-pass-cancelled-in-graph");
        let log = testlog::many_actions_log(&dir);
        let source = ingest::Source::Path(log);
        let stop = AtomicBool::new(false);
        let stopped = Request {
            cancel: Some(&stop),
            ..request(in_one_pass(&source, &dir, None), &limits)
        };
        // the caller says stop the first time the making of the graph asks whether to go on
        let asked = std::cell::Cell::new(0);
        let mut notes = Vec::new();
        let result = load_noting(&stopped, &mut |note| notes.push(note), &|| {
            asked.set(asked.get() + 1);
            stop.store(true, Ordering::Relaxed);
        });
        assert!(asked.get() >= 1, "the graph was begun");
        assert!(matches!(result, Err(LoadError::Cancelled)));
        let warned = notes.iter().any(|note| matches!(note, Note::Warning(_)));
        assert!(
            !warned,
            "nothing is said of a graph that was left out: {notes:?}"
        );

        // the same request, with nobody saying stop: the graph is asked about, and made
        stop.store(false, Ordering::Relaxed);
        asked.set(0);
        let whole = load_noting(&stopped, &mut |_| {}, &|| asked.set(asked.get() + 1))
            .expect("should load");
        assert!(asked.get() >= 1);
        assert!(whole.graph.is_some());
        std::fs::remove_dir_all(dir).expect("should remove the scratch directory");
    }

    #[test]
    fn one_pass_settles_the_run_by_its_place_and_by_its_id() {
        let limits = LoadOpts::default();
        let dir = scratch("loading-one-pass-run");
        let log = testlog::demo_log(&dir, Some(1), true, true);
        let source = ingest::Source::Path(log);
        for asked in [None, Some("1"), Some(testlog::RUN_ID)] {
            let (build, _) = loaded(&Request {
                run: asked,
                ..request(in_one_pass(&source, &dir, None), &limits)
            });
            let build = build.expect("should load the log");
            assert_eq!(build.run.as_deref(), Some(testlog::RUN_ID), "{asked:?}");
            assert!(build.graph.is_some(), "{asked:?}");
        }
        // the log holds one run: there is no second
        let (second, _) = loaded(&Request {
            run: Some("2"),
            ..request(in_one_pass(&source, &dir, None), &limits)
        });
        assert!(matches!(second, Err(LoadError::Refused(_))));
        std::fs::remove_dir_all(dir).expect("should remove the scratch directory");
    }

    #[test]
    fn one_pass_repairs_a_graph_with_a_cycle_only_where_it_is_asked_to() {
        let limits = LoadOpts::default();
        let dir = scratch("loading-one-pass-cycle");
        let log = testlog::cyclic_log(&dir);
        let source = ingest::Source::Path(log);
        let cache = dir.join("cache");
        let both_ways = |repair_cycles: bool| {
            [
                in_one_pass(&source, &dir, None),
                Input::Log {
                    source: &source,
                    from: &dir,
                    cache: &cache,
                    phases: false,
                    cache_limit: None,
                },
            ]
            .map(|input| {
                let (build, notes) = loaded(&Request {
                    repair_cycles,
                    ..request(input, &limits)
                });
                let warnings: Vec<String> = notes
                    .into_iter()
                    .filter_map(|note| match note {
                        Note::Warning(warning) => Some(warning),
                        Note::Status(_) => None,
                    })
                    .collect();
                (build.expect("should load the log"), warnings)
            })
        };

        // not asked to: the graph is left out, and a warning says that it has a cycle
        for (build, warnings) in both_ways(false) {
            assert!(build.graph.is_none());
            assert!(build.trace.health.graph_warning.is_some());
            let said = warnings.join("\n");
            assert!(
                said.contains("ignoring auto-discovered graph sidecar") && said.contains("cycle"),
                "{said}"
            );
        }
        // asked to: the graph is there, and says how much of it is in a cycle
        let in_cycles = both_ways(true).map(|(build, warnings)| {
            assert_eq!(warnings, Vec::<String>::new());
            build
                .graph
                .expect("the graph was repaired")
                .targets_in_cycles
        });
        assert_eq!(in_cycles, [2, 2], "both actions, both ways");
        std::fs::remove_dir_all(dir).expect("should remove the scratch directory");
    }
}
