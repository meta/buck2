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
//! Command ID or the newest local log, which it converts first. It hands back
//! the trace, the dependency graph where there is a usable one, and the
//! per-action table the analyses read beside them.
//!
//! `load` prints nothing. What a person would be told on the way is handed to
//! the caller as it arises, in the order it arises. Two layers below it still
//! write to stderr themselves: the conversion of an event log into the cache
//! says that it converts, and the reader of a graph file says how many of its
//! lines were not JSON.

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
use crate::pair;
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
    pub graph: GraphFrom<'a>,
    /// Whether to read the per-action table that `--json` and `--stats` need.
    pub extras: bool,
    /// Which run of a trace that holds several: its Command ID, or its place among them.
    pub run: Option<&'a str>,
    /// Load a graph that has a cycle, with what every result then has to say about it.
    pub repair_cycles: bool,
    pub limits: &'a LoadOpts,
    /// For an event log converted into the local cache: the size to bring that cache back
    /// under once the command is in it.
    pub cache_limit: Option<u64>,
    /// Set to stop the load. It is heeded while an event log is converted; reading
    /// converted files is not interrupted.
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

/// Loads the build that `request` names. `tell` is given, in order, what a person would be
/// told on the way; what it was given before a refusal still stands.
pub fn load(request: &Request<'_>, tell: &mut dyn FnMut(Note)) -> Result<Loaded, LoadError> {
    let cancelled = || request.cancel.is_some_and(|c| c.load(Ordering::Relaxed));
    // Whatever went wrong after the caller asked to stop is the stop, not a refusal.
    let refusal = |error: anyhow::Error| {
        if cancelled() {
            LoadError::Cancelled
        } else {
            LoadError::Refused(error)
        }
    };
    let (path, viewing) = match &request.input {
        // a trace of the local cache that is opened by its path is held too
        Input::Trace(path) => (
            (*path).to_owned(),
            store::Viewing::of_trace(Path::new(path)),
        ),
        Input::Log {
            source,
            from,
            cache,
            phases,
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
            if let Some(limit) = request.cache_limit
                && let Some(removed) = store::keep_under(limit, &out.trace_path)
            {
                tell(Note::Status(format!(
                    "retrace: {}",
                    store::trimmed_note(removed, limit)
                )));
            }
            // the conversion took the hold before it let go of its own lock
            (out.trace_path.to_string_lossy().into_owned(), out.viewing)
        }
    };

    // A conversion stops itself; a converted trace is not read for a caller that said stop.
    if cancelled() {
        return Err(LoadError::Cancelled);
    }

    let (graph_path, discovered) = match request.graph {
        GraphFrom::Beside => (graph::sibling_graph_path(&path), true),
        GraphFrom::File(graph) => (Some(graph.to_owned()), false),
        GraphFrom::Nowhere => (None, true),
    };
    // The graph is read for the trace, and beside it where that is sooner. It is taken, and
    // says what it has to say, only once the trace and the run are settled.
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
    let (mut trace, run) = settled.map_err(refusal)?;

    // A graph that was found beside the trace must not take down analyses that never asked
    // for a graph; one that was named is the caller's input and refuses loudly
    // (docs/contract.md). Whether the two belong together is judged the same way.
    let mut left_out = |trace: &mut Trace, said: String, error: anyhow::Error| {
        tell(Note::Warning(format!("{said}: {error:#}")));
        trace.health.graph_warning = Some(format!("auto-discovered graph rejected: {error:#}"));
    };
    let graph = match graph_read.map(pair::GraphRead::into_graph) {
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

    let extras = if request.extras {
        let extras = analyses::load_extras(&trace);
        if let Some(error) = &extras.source_error {
            return Err(refusal(anyhow::anyhow!("{error}")));
        }
        extras
    } else {
        Extras::default()
    };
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
            cache_limit: None,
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
}
