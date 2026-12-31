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
//! [`load`] takes what names a build: a conversion file, or an event log, a
//! Command ID or the newest local log. A log is converted into a cache first,
//! unless its conversion is found there, or read in one pass with nothing
//! written. `load` hands back the trace, the dependency graph where there is a
//! usable one, and the per-action table the analyses read beside them.
//!
//! `load` prints nothing. What a person would be told on the way is handed to
//! the caller as it arises, in the order it arises. One layer below it still
//! writes to stderr itself: the conversion of an event log into the cache
//! says that it converts. A log that is read in one pass does not go through
//! it.

use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use thiserror::Error;

use crate::analyses;
use crate::analyses::Extras;
use crate::conversion;
use crate::conversion::Build;
use crate::graph;
use crate::graph::Graph;
use crate::graph::GraphLoadOpts;
use crate::ingest;
use crate::ingest::store;
use crate::ingest::unwritten;
use crate::ingest::unwritten::Built;
use crate::ingest::unwritten::Want;
use crate::parse;
use crate::parse::LoadOpts;
use crate::types::Trace;

/// What names the build.
pub enum Input<'a> {
    /// A converted build, by its path: a conversion file as a cache keeps it
    /// (`<Command ID>.retrace`). Any other file is refused: see [`not_opened`].
    Trace(&'a str),
    /// An event log. It is converted into the directory `cache`, unless its conversion is
    /// found there, unchanged. A conversion that is made here hands the trace and the graph
    /// over as it has them in memory; one that is found is read from its file.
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
        /// Whether a command that has no log on this machine may have its log fetched.
        fetch: ingest::Fetch,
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
pub enum GraphFrom {
    /// The build's own graph, where it has one: the graph of the event log, or the one
    /// that a conversion file holds. One that cannot be used is left out, and a warning
    /// says why.
    Beside,
    /// No graph is read.
    Nowhere,
}

pub struct Request<'a> {
    pub input: Input<'a>,
    pub graph: GraphFrom,
    /// Whether to read the per-action table that `--json` and `--stats` need.
    pub extras: bool,
    /// Which run of a trace that holds several: its Command ID, or its place among them.
    pub run: Option<&'a str>,
    /// Load a graph that has a cycle, with what every result then has to say about it.
    pub repair_cycles: bool,
    /// The largest input that is read and, for a log that is read in one pass, the most
    /// threads that make and read its rows.
    pub limits: &'a LoadOpts,
    /// Set to stop the load, which then ends with [`LoadError::Cancelled`]. It is heeded
    /// while an event log is converted or read in one pass, and while the graph is made
    /// of what either has in memory: between the steps, and within the long ones every
    /// few thousand records or rows. The longest stretch with no look at it is where the
    /// rows are put in order, a few seconds for a build of millions of actions. Reading
    /// a converted build is not interrupted.
    pub cancel: Option<&'a AtomicBool>,
    /// Told `true` once the conversion of an event log is found in its cache and is about
    /// to be read: nothing is converted from then on. Told `false` if that conversion
    /// cannot be read after all, and the log is converted.
    pub found: Option<&'a (dyn Fn(bool) + Sync)>,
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
pub(crate) struct Read {
    pub(crate) trace: Trace,
    pub(crate) run: Option<String>,
    /// The graph, or why it cannot be used, where there is one.
    pub(crate) graph: Option<anyhow::Result<Graph>>,
    /// The per-action table, where it was made while the trace was.
    pub(crate) table: Option<Extras>,
    pub(crate) viewing: Option<store::Viewing>,
}

/// What is said of `what`, which was given to be opened and is not an event log, a Command
/// ID or a conversion file by its name. Nothing else is opened: a trace JSON is not.
pub fn not_opened(what: &str) -> String {
    format!(
        "{what} is not an event log, a Command ID or a .retrace file: give retrace one of \
         those (it does not open a trace JSON)"
    )
}

/// Loads the build that `request` names. `tell` is given, in order, what a person would be
/// told on the way; what it was given before a refusal still stands.
pub fn load(request: &Request<'_>, tell: &mut dyn FnMut(Note)) -> Result<Loaded, LoadError> {
    load_noting(request, tell, &|| {})
}

/// Reads the build that `request` names, and settles its run. The graph is not yet held to
/// the trace: it comes back as it was read, or with why it could not be. `kept_at` is told
/// where the conversion of an event log is once it is in its cache, made or found, and
/// before its build is settled: a load that is refused from there on leaves it there.
pub(crate) fn read(
    request: &Request<'_>,
    tell: &mut dyn FnMut(Note),
    kept_at: &mut dyn FnMut(&Path),
) -> Result<Read, LoadError> {
    read_noting(request, tell, &|| {}, kept_at)
}

/// [`read`]. `graph_asks` is called each time the making of a graph from the rows of one
/// pass asks whether to go on, before the answer is looked up.
fn read_noting(
    request: &Request<'_>,
    tell: &mut dyn FnMut(Note),
    graph_asks: &dyn Fn(),
    kept_at: &mut dyn FnMut(&Path),
) -> Result<Read, LoadError> {
    let cancelled = || request.cancel.is_some_and(|c| c.load(Ordering::Relaxed));
    // Whatever went wrong after the caller asked to stop is the stop, not a refusal.
    let refusal = |error: anyhow::Error| {
        if cancelled() {
            LoadError::Cancelled
        } else {
            LoadError::Refused(error)
        }
    };
    let largest = request.limits.max_input_bytes;
    // The build of a conversion file, with its run settled. The file's rows are what the
    // limit on the size of an input is held against: they are the text of the build. A
    // file that was there is held to it before it is read, and one that this load made is
    // held to it here. Its graph has its cycles, and is refused here for them unless the
    // request repairs them: the same file opens both ways.
    let read_kept = |build: Build, viewing: Option<store::Viewing>| {
        if cancelled() {
            return Err(LoadError::Cancelled);
        }
        let Build {
            trace,
            graph,
            table,
        } = build;
        if let Some(file) = trace.conversion() {
            conversion::check_rows_bytes(file, largest).map_err(refusal)?;
        }
        let run = parse::select_trace_run(&trace, request.run).map_err(refusal)?;
        Ok(Read {
            trace,
            run,
            graph: graph.map(|graph| graph.cycles_allowed(request.repair_cycles)),
            table,
            viewing,
        })
    };
    // The build that was put together in one pass, with its run settled and its graph made
    // of the rows it was handed.
    let read_built = |built: Built| {
        // the graph is not made for a caller that said stop on the way
        if cancelled() {
            return Err(LoadError::Cancelled);
        }
        let run = parse::select_trace_run(&built.trace, request.run).map_err(refusal)?;
        // What a load of the written graph would have given, a refusal included.
        let graph = built.graph.map(|rows| {
            let opts = GraphLoadOpts {
                repair_cycles: request.repair_cycles,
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
        Ok(Read {
            trace: built.trace,
            run,
            graph,
            table: built.table,
            viewing: None,
        })
    };
    let own_graph = matches!(request.graph, GraphFrom::Beside);
    match &request.input {
        Input::LogInOnePass {
            source,
            from,
            phases,
            keep,
        } => {
            let want = Want {
                table: request.extras,
                graph: own_graph,
                keep: *keep,
                threads: request.limits.threads,
                chunk_rows: request.limits.chunk_rows,
                max_input_bytes: largest,
                found: None,
            };
            let made =
                unwritten::run(source, from, *phases, want, request.cancel).map_err(refusal)?;
            for warning in made.warnings {
                tell(Note::Warning(warning));
            }
            for line in made.status_lines {
                tell(Note::Status(line));
            }
            read_built(made.build)
        }
        Input::Trace(path) if !conversion::is_named(Path::new(path)) => {
            Err(LoadError::Refused(anyhow::anyhow!(not_opened(path))))
        }
        // a conversion of the local cache that is opened by its path is held too
        Input::Trace(path) => {
            let viewing = store::Viewing::of_conversion(Path::new(path));
            let file = ingest::kept(Path::new(path)).map_err(refusal)?;
            // by what its header says of them, before its tables are read
            conversion::check_rows_bytes(&file, largest).map_err(refusal)?;
            let build = file
                .build(own_graph, request.extras, &cancelled)
                .map_err(refusal)?;
            read_kept(build, viewing)
        }
        Input::Log {
            source,
            from,
            cache,
            phases,
            cache_limit,
            fetch,
        } => {
            // A log that is converted here is put together in memory by the conversion
            // that writes its file, and its trace and graph are not read back. The table
            // is read from the file in either case.
            let want = Want {
                table: request.extras,
                graph: own_graph,
                keep: None,
                // a conversion sizes its own pools
                threads: 0,
                chunk_rows: request.limits.chunk_rows,
                max_input_bytes: largest,
                found: request.found,
            };
            let converted = ingest::run_cached_keeping(
                source,
                cache,
                from,
                *phases,
                *fetch,
                want,
                request.cancel,
            );
            let (out, build) = converted.map_err(refusal)?;
            for warning in out.warnings {
                tell(Note::Warning(warning));
            }
            for line in out.status_lines {
                tell(Note::Status(line));
            }
            if let Some(limit) = *cache_limit
                && let Some(removed) = store::keep_under(limit, &out.path)
            {
                tell(Note::Status(format!(
                    "retrace: {}",
                    store::trimmed_note(removed, limit)
                )));
            }
            kept_at(&out.path);
            // the conversion took the hold before it let go of its own lock
            read_kept(build.map_err(refusal)?, out.viewing)
        }
    }
}

/// [`load`]. `graph_asks` is as for [`read_noting`].
fn load_noting(
    request: &Request<'_>,
    tell: &mut dyn FnMut(Note),
    graph_asks: &dyn Fn(),
) -> Result<Loaded, LoadError> {
    let cancelled = || request.cancel.is_some_and(|c| c.load(Ordering::Relaxed));
    let refusal = |error: anyhow::Error| {
        if cancelled() {
            LoadError::Cancelled
        } else {
            LoadError::Refused(error)
        }
    };
    let Read {
        mut trace,
        run,
        graph,
        table,
        viewing,
    } = read_noting(request, tell, graph_asks, &mut |_| {})?;

    // A graph that cannot be used must not take down the analyses that never asked for a
    // graph: it is left out, and a warning says why (docs/contract.md). So is one that is
    // not the graph of the trace's run.
    let mut left_out = |trace: &mut Trace, said: &str, error: anyhow::Error| {
        tell(Note::Warning(format!("{said}: {error:#}")));
        trace.health.graph_warning = Some(format!("dependency graph rejected: {error:#}"));
    };
    let graph = match graph {
        Some(Ok(graph)) => match graph::check_trace_pair(&trace, run.as_deref(), &graph.meta) {
            Ok(()) => Some(graph),
            Err(error) => {
                left_out(&mut trace, "ignoring the graph beside this trace", error);
                None
            }
        },
        Some(Err(error)) => {
            left_out(&mut trace, "ignoring the dependency graph", error);
            None
        }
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
            found: None,
        }
    }

    fn loaded(request: &Request<'_>) -> (Result<Loaded, LoadError>, Vec<Note>) {
        let mut notes = Vec::new();
        let result = load(request, &mut |note| notes.push(note));
        (result, notes)
    }

    /// The conversion file, in `dir`, of the fixture `trace` and, where one is named, of the
    /// fixture `graph`.
    fn converted(dir: &Path, trace: &str, graph: Option<&str>) -> String {
        let to = dir.join(Path::new(trace).with_extension("retrace"));
        let graph = graph.map(fixture);
        let graph = graph.as_deref().map(Path::new);
        let file = testlog::conversion_of(fixture(trace).as_ref(), graph, None, &to);
        file.to_string_lossy().into_owned()
    }

    #[test]
    fn a_conversion_is_loaded_with_its_graph_and_what_was_asked_for() {
        let limits = LoadOpts::default();
        let (dir, _scratch) = crate::scratch_dir();
        let trace = converted(&dir, "smoke-trace.json", Some("smoke-graph.jsonl"));
        let (plain, notes) = loaded(&request(Input::Trace(&trace), &limits));
        let plain = plain.expect("should load the fixture");
        assert_eq!(notes, Vec::new(), "a good build has nothing to say");
        assert_eq!(plain.trace.acts.len(), 4);
        assert_eq!(
            plain.graph.as_ref().map(|g| g.n_rows),
            Some(4),
            "the graph of the build"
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
    }

    #[test]
    fn a_graph_that_cannot_be_used_is_left_out_with_a_warning() {
        let limits = LoadOpts::default();
        // a build whose graph is of another run
        let (dir, _scratch) = crate::scratch_dir();
        let graph = "review-mismatched-run-graph.jsonl";
        let trace = converted(&dir, "review-trace.json", Some(graph));

        let (found, notes) = loaded(&request(Input::Trace(&trace), &limits));
        let found = found.expect("a graph that cannot be used does not refuse the trace");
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
            kept.is_some_and(|w| w.starts_with("dependency graph rejected: ")),
            "{kept:?}"
        );

        // a graph that has a cycle
        let trace = converted(&dir, "review-trace.json", Some("review-cycle-graph.jsonl"));
        let (found, notes) = loaded(&request(Input::Trace(&trace), &limits));
        assert!(found.expect("should load the trace").graph.is_none());
        let [Note::Warning(warning)] = notes.as_slice() else {
            panic!("one warning, and nothing else: {notes:?}");
        };
        assert!(
            warning.starts_with("ignoring the dependency graph: "),
            "{warning}"
        );
        let repaired = Request {
            repair_cycles: true,
            ..request(Input::Trace(&trace), &limits)
        };
        let (repaired, _) = loaded(&repaired);
        let graph = repaired.expect("should load").graph;
        assert!(graph.is_some_and(|g| g.targets_in_cycles > 0));
    }

    #[test]
    fn what_cannot_be_loaded_is_refused_with_its_reason() {
        let limits = LoadOpts::default();
        let (missing, _) = loaded(&request(Input::Trace("no-such-build.retrace"), &limits));
        let Err(refused) = missing else {
            panic!("a conversion that is not there cannot be loaded");
        };
        assert!(matches!(refused, LoadError::Refused(_)));
        // The reason is the whole chain of causes, however it is printed.
        assert!(refused.to_string().contains("open no-such-build.retrace"));
        assert!(refused.to_string().contains(": "), "{refused}");

        // A file that is not named as a conversion is not opened, whatever it holds: a
        // trace JSON is such a file.
        let json = fixture("smoke-trace.json");
        let Err(LoadError::Refused(reason)) = loaded(&request(Input::Trace(&json), &limits)).0
        else {
            panic!("a trace JSON is not opened");
        };
        assert_eq!(
            reason.to_string(),
            format!(
                "{json} is not an event log, a Command ID or a .retrace file: give retrace \
                 one of those (it does not open a trace JSON)"
            )
        );

        let (dir, _scratch) = crate::scratch_dir();
        let trace = converted(&dir, "smoke-trace.json", None);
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
        let (dir, _scratch) = crate::scratch_dir();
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
                    fetch: ingest::Fetch::Allowed,
                },
                &limits,
            )
        };
        let (first, notes) = loaded(&of_log(false));
        let first = first.expect("should convert and load the log");
        assert_eq!(first.run.as_deref(), Some(testlog::RUN_ID));
        assert!(first.graph.is_some(), "the log's own graph");
        let trace = cache.join(format!("{}.retrace", testlog::RUN_ID));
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
    }

    #[test]
    fn a_log_that_is_converted_and_one_that_is_found_give_the_build_of_the_same_file() {
        let limits = LoadOpts::default();
        let (dir, _scratch) = crate::scratch_dir();
        let log = testlog::many_actions_log(&dir);
        let cache = dir.join("cache");
        let source = ingest::Source::Path(log);
        let of_log = Request {
            extras: true,
            ..request(
                Input::Log {
                    source: &source,
                    from: &dir,
                    cache: &cache,
                    phases: false,
                    cache_limit: None,
                    fetch: ingest::Fetch::Allowed,
                },
                &limits,
            )
        };
        // A graph that is made of the rows of one pass asks, as it is made, whether to go
        // on. A conversion makes the graph for its file, and one that is found reads it
        // from there: neither asks here.
        let asked = std::cell::Cell::new(0);
        let load = |request: &Request<'_>| {
            asked.set(0);
            let mut notes = Vec::new();
            let build = load_noting(request, &mut |note| notes.push(note), &|| {
                asked.set(asked.get() + 1)
            });
            let found = matches!(notes.first(), Some(Note::Status(line))
                if line.starts_with("retrace: reusing cached conversion"));
            (build.expect("should load the log"), found, asked.get())
        };
        let (first, found, asked_of_rows) = load(&of_log);
        assert!(!found, "the log is converted");
        assert_eq!(asked_of_rows, 0, "the graph is the one made for the file");
        let (again, found, asked_of_rows) = load(&of_log);
        assert!(found, "the conversion is found");
        assert_eq!(asked_of_rows, 0, "the graph is read from the file");

        // What was handed over is what the file gives: the same file is named, and every
        // row is at the same place in it.
        let run = first.run.as_deref().expect("the log names its command");
        let file = cache.join(format!("{run}.retrace"));
        assert!(first.trace.rows_are_in_a_file());
        assert_eq!(first.trace.path, file.to_string_lossy());
        assert_eq!(first.trace.path, again.trace.path);
        let places = |build: &Loaded| -> Vec<(u32, u64, u32)> {
            let acts = build.trace.acts.iter();
            acts.map(|act| (act.seq, act.off, act.len)).collect()
        };
        assert_eq!(places(&first), places(&again));
        assert!(places(&first).iter().all(|(_, _, len)| *len != 0));
        // and the graph is called by the same file, with the edges that the file has
        let graph = |build: &Loaded| {
            let graph = build.graph.as_ref().expect("the log holds a graph");
            (graph.path.clone(), graph.n_edges)
        };
        assert_eq!(graph(&first), graph(&again));
        assert!(graph(&first).0 == first.trace.path && graph(&first).1 > 0);
        // So the table can be read again later from the build that was handed over, as
        // the window reads it for each analysis.
        let later = analyses::load_extras(&first.trace);
        assert_eq!(later.source_error, None);
        assert_eq!(
            format!("{:?}", later.args),
            format!("{:?}", again.extras.args)
        );
        assert_eq!(
            format!("{:?}", first.extras.args),
            format!("{:?}", again.extras.args)
        );

        // The file by its path gives the same again, and needs no log.
        let by_path = Request {
            extras: true,
            ..request(Input::Trace(&first.trace.path), &limits)
        };
        let (of_file, found, _) = load(&by_path);
        assert!(
            !found,
            "nothing is said of a conversion that was not looked for"
        );
        assert_eq!(places(&of_file), places(&first));
        assert_eq!(graph(&of_file), graph(&first));
        assert_eq!(
            format!("{:?}", of_file.extras.args),
            format!("{:?}", first.extras.args)
        );
    }

    #[test]
    fn a_conversion_that_is_not_the_file_that_was_written_is_refused_by_its_path() {
        let limits = LoadOpts::default();
        let (dir, _scratch) = crate::scratch_dir();
        let source = ingest::Source::Path(testlog::demo_log(&dir, Some(1), true, true));
        let out = ingest::run(&source, &dir.join("out"), &dir, false).expect("should convert");
        let path = out.path.to_string_lossy().into_owned();
        let refused = || match loaded(&request(Input::Trace(&path), &limits)).0 {
            Ok(_) => None,
            Err(refused) => Some(refused.to_string()),
        };
        assert_eq!(refused(), None, "the file as it was written");

        let whole = std::fs::read(&out.path).expect("should read the file");
        std::fs::write(&out.path, &whole[..whole.len() - 1]).expect("should cut the file");
        let why = refused().expect("a file that is cut is not read");
        assert!(why.contains("this conversion is cut short"), "{why}");

        std::fs::write(&out.path, b"[\n]\n").expect("should write another file");
        let why = refused().expect("a file that is no conversion is not read");
        assert!(
            why.contains("this is not a conversion that retrace keeps"),
            "{why}"
        );
    }

    #[test]
    fn rows_over_the_limit_on_input_refuse_their_file_before_its_tables_are_read() {
        let limits = LoadOpts::default();
        let (dir, _scratch) = crate::scratch_dir();
        let cache = dir.join("cache");
        let source = ingest::Source::Path(testlog::demo_log(&dir, Some(1), true, true));
        let of_log = || Input::Log {
            source: &source,
            from: &dir,
            cache: &cache,
            phases: false,
            cache_limit: None,
            fetch: ingest::Fetch::Allowed,
        };
        let (kept, _) = loaded(&request(of_log(), &limits));
        let path = kept.expect("should convert the log").trace.path;
        // One byte of the tables of the trace is changed: whoever reads them is refused.
        let mut bytes = std::fs::read(&path).expect("should read the file");
        let header: serde_json::Value = serde_json::from_slice(&bytes[..1024]).expect("a header");
        let tables = header["trace"]["at"]
            .as_u64()
            .expect("where the tables are");
        bytes[tables as usize] ^= 1;
        std::fs::write(&path, &bytes).expect("should change the file");
        let said = |input: Input<'_>, limits: &LoadOpts| match loaded(&request(input, limits)) {
            (Err(LoadError::Refused(why)), notes) => (format!("{why:#}"), notes),
            _ => panic!("the file should be refused"),
        };
        let (why, _) = said(Input::Trace(&path), &limits);
        assert!(why.contains("the tables of the trace"), "{why}");

        // A limit that the rows are over is held against what the header says of them. So
        // the limit is what refuses the file, by its path and found in the cache, and the
        // file is as it was: it is found, it is not read, and the log is not converted
        // again.
        let small = LoadOpts {
            max_input_bytes: 16,
            ..LoadOpts::default()
        };
        let (why, notes) = said(Input::Trace(&path), &small);
        assert!(why.contains("over the 16 byte input cap"), "{why}");
        assert_eq!(notes, Vec::new());
        let (why, notes) = said(of_log(), &small);
        assert!(why.contains("over the 16 byte input cap"), "{why}");
        assert_eq!(
            notes.first(),
            Some(&Note::Status(format!(
                "retrace: reusing cached conversion for {} (event stream not decoded)",
                testlog::RUN_ID
            )))
        );
        let left = std::fs::read(&path).expect("should read the file");
        assert!(left == bytes, "the file was written again");
    }

    #[test]
    fn what_a_conversion_warns_of_is_told_before_what_it_did() {
        let limits = LoadOpts::default();
        let (dir, _scratch) = crate::scratch_dir();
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
            fetch: ingest::Fetch::Allowed,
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
    }

    #[test]
    fn a_load_that_was_told_to_stop_says_so_and_converts_nothing() {
        let limits = LoadOpts::default();
        let (dir, _scratch) = crate::scratch_dir();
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
                    fetch: ingest::Fetch::Allowed,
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

        // a conversion is not read either
        stop.store(true, Ordering::Relaxed);
        let trace = converted(&dir, "smoke-trace.json", None);
        let stopped = Request {
            cancel: Some(&stop),
            ..request(Input::Trace(&trace), &limits)
        };
        assert!(matches!(loaded(&stopped).0, Err(LoadError::Cancelled)));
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

    /// What `--json=action-detail` gives of the row of `build` whose name is `action`.
    fn detail_of(build: &Loaded, action: &str) -> serde_json::Value {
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
        let (dir, _scratch) = crate::scratch_dir();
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
    }

    /// The row that one pass keeps can be that of a test of the command, or of one of the
    /// command's own steps: its detail is then the one that a conversion gives, and says
    /// what it is the detail of.
    #[test]
    fn one_pass_keeps_the_row_of_a_test_or_of_a_step_that_it_was_asked_for() {
        let limits = LoadOpts::default();
        let (dir, _scratch) = crate::scratch_dir();
        let built = testlog::TestCommand {
            actions: true,
            torn: false,
        };
        // each log in a directory of its own
        let of = |name: &str| {
            let of = dir.join(name);
            std::fs::create_dir(&of).expect("should make a directory");
            of
        };
        let tests = testlog::test_command_log(&of("tests"), built);
        let steps = testlog::command_steps_log(&of("steps"), testlog::CommandSteps::Installed);
        for (log, name, what) in [
            (&tests, "alpha_test (test: 3 cases)", "test"),
            (&tests, "alpha_test (test listing)", "test listing"),
            (&steps, "file watcher sync", "step"),
        ] {
            let source = ingest::Source::Path(log.clone());
            let cache = dir.join(format!("cache of {what}"));
            let (cached, _) = loaded(&Request {
                extras: true,
                ..request(
                    Input::Log {
                        source: &source,
                        from: &dir,
                        cache: &cache,
                        phases: false,
                        cache_limit: None,
                        fetch: ingest::Fetch::Allowed,
                    },
                    &limits,
                )
            });
            let cached = cached.expect("should convert the log");
            let from_cache = detail_of(&cached, name);
            assert_eq!(from_cache["data"]["target"], name, "{from_cache}");
            assert_eq!(from_cache["data"]["what"], what, "{name}");

            let (once, _) = loaded(&Request {
                extras: true,
                ..request(in_one_pass(&source, &dir, Some(name)), &limits)
            });
            let once = once.expect("should load the log");
            assert_eq!(detail_of(&once, name), from_cache, "{name}");
            let held = once
                .trace
                .acts
                .iter()
                .filter(|act| once.trace.holds_row(act));
            assert_eq!(held.count(), 1, "{name}: one row is kept");
        }
    }

    #[test]
    fn one_pass_keeps_the_row_it_was_asked_for_and_no_other() {
        let limits = LoadOpts::default();
        let (dir, _scratch) = crate::scratch_dir();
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
                    fetch: ingest::Fetch::Allowed,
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

        let detail = detail_of;
        // each row read as a piece of its own, by the caller alone and by workers: the row
        // that is kept is found by its place among all the rows
        for (kept, other, threads) in [(kept, other, 0), (other, kept, 1), (other, kept, 3)] {
            let pieces = LoadOpts {
                threads,
                chunk_rows: usize::from(threads != 0),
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
        // The row that is kept is the line of the converted trace, byte for byte, less its
        // pointer into the record of what the action ran, which one pass does not make.
        let whole_row = |build: &Loaded| {
            let acts = &build.trace.acts;
            let act = acts
                .iter()
                .find(|act| build.trace.names[act.name as usize] == kept)
                .expect("the trace has the action");
            let mut row = vec![0; act.len as usize];
            let mut rows = build.trace.source_reader().expect("should read the rows");
            std::io::Seek::seek(&mut rows, std::io::SeekFrom::Start(act.off)).expect("its place");
            std::io::Read::read_exact(&mut rows, &mut row).expect("should read the row");
            String::from_utf8(row).expect("the row is text")
        };
        let line = whole_row(&cached);
        let mut row: serde_json::Value =
            serde_json::from_str(line.trim_end().trim_end_matches(',')).expect("a row");
        let args = row["args"].as_object_mut().expect("the row has arguments");
        assert!(args.remove("execution").is_some(), "{line}");
        assert_eq!(whole_row(&once), format!("{row},\n"));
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
                    fetch: ingest::Fetch::Allowed,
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
    }

    #[test]
    fn one_pass_refuses_what_it_cannot_give() {
        let limits = LoadOpts::default();
        let (dir, _scratch) = crate::scratch_dir();
        let log = testlog::demo_log(&dir, Some(1), true, true);
        let before = listed(&dir);
        let source = ingest::Source::Path(log.clone());
        let refused = |request: &Request<'_>| match loaded(request).0 {
            Err(LoadError::Refused(error)) => format!("{error:#}"),
            Err(LoadError::Cancelled) => panic!("should refuse, not stop"),
            Ok(_) => panic!("should refuse"),
        };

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
    }

    #[test]
    fn one_pass_that_was_told_to_stop_says_so() {
        let limits = LoadOpts::default();
        let (dir, _scratch) = crate::scratch_dir();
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
    }

    #[test]
    fn a_stop_while_the_graph_is_made_is_the_stop_and_not_a_graph_left_out() {
        let limits = LoadOpts::default();
        let (dir, _scratch) = crate::scratch_dir();
        let log = testlog::many_actions_log(&dir);
        let source = ingest::Source::Path(log);
        let cache = dir.join("cache");
        // In one pass the caller says stop the first time the making of the graph asks
        // whether to go on. A conversion has made the graph by the time it has anything to
        // say: there the caller says stop as the first thing is said.
        for one_pass in [true, false] {
            let input = if one_pass {
                in_one_pass(&source, &dir, None)
            } else {
                Input::Log {
                    source: &source,
                    from: &dir,
                    cache: &cache,
                    phases: false,
                    cache_limit: None,
                    fetch: ingest::Fetch::Allowed,
                }
            };
            let stop = AtomicBool::new(false);
            let stopped = Request {
                cancel: Some(&stop),
                ..request(input, &limits)
            };
            let asked = std::cell::Cell::new(0);
            let mut notes = Vec::new();
            let result = load_noting(
                &stopped,
                &mut |note| {
                    if !one_pass {
                        stop.store(true, Ordering::Relaxed);
                    }
                    notes.push(note);
                },
                &|| {
                    asked.set(asked.get() + 1);
                    stop.store(true, Ordering::Relaxed);
                },
            );
            assert_eq!(
                asked.get() >= 1,
                one_pass,
                "the graph of one pass was begun"
            );
            assert!(matches!(result, Err(LoadError::Cancelled)));
            let warned = notes.iter().any(|note| matches!(note, Note::Warning(_)));
            assert!(
                !warned,
                "nothing is said of a graph that was left out: {notes:?}"
            );

            // The same request, with nobody saying stop. One pass makes the graph of the
            // log's rows again. The conversion was whole before the stop, and the cache has
            // kept it: it is found, and its graph is read from its file.
            stop.store(false, Ordering::Relaxed);
            asked.set(0);
            let mut notes = Vec::new();
            let whole = load_noting(&stopped, &mut |note| notes.push(note), &|| {
                asked.set(asked.get() + 1)
            });
            assert!(whole.expect("should load").graph.is_some());
            let found = matches!(notes.first(), Some(Note::Status(line))
                if line.starts_with("retrace: reusing cached conversion"));
            assert_eq!((asked.get() >= 1, found), (one_pass, !one_pass));
        }
    }

    #[test]
    fn one_pass_settles_the_run_by_its_place_and_by_its_id() {
        let limits = LoadOpts::default();
        let (dir, _scratch) = crate::scratch_dir();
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
    }

    #[test]
    fn one_pass_repairs_a_graph_with_a_cycle_only_where_it_is_asked_to() {
        let limits = LoadOpts::default();
        let (dir, _scratch) = crate::scratch_dir();
        let log = testlog::cyclic_log(&dir);
        let source = ingest::Source::Path(log);
        let both_ways = |repair_cycles: bool, cache: &Path| {
            [
                in_one_pass(&source, &dir, None),
                Input::Log {
                    source: &source,
                    from: &dir,
                    cache,
                    phases: false,
                    cache_limit: None,
                    fetch: ingest::Fetch::Allowed,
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

        let check = |repair_cycles: bool, cache: &Path| {
            for (build, warnings) in both_ways(repair_cycles, cache) {
                if repair_cycles {
                    // asked to: the graph is there, and says how much of it is in a cycle
                    assert_eq!(warnings, Vec::<String>::new());
                    let graph = build.graph.expect("the graph was repaired");
                    assert_eq!(graph.targets_in_cycles, 2, "both actions");
                } else {
                    // not asked to: the graph is left out, and a warning says that it has
                    // a cycle
                    assert!(build.graph.is_none());
                    assert!(build.trace.health.graph_warning.is_some());
                    let said = warnings.join("\n");
                    assert!(
                        said.contains("ignoring the dependency graph") && said.contains("cycle"),
                        "{said}"
                    );
                }
            }
        };
        // A cache converts the log the first time, and gives the graph as the conversion
        // has it in memory; the second time it reads the graph from the conversion's file,
        // which keeps the graph with its cycle. Either of the two may be the one that is
        // asked to repair.
        for (cache, repaired_first) in [("cache", false), ("cache-repaired-first", true)] {
            let cache = dir.join(cache);
            check(repaired_first, &cache);
            check(!repaired_first, &cache);
        }
    }
}
