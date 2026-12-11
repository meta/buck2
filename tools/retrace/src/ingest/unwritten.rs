/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! An event log read in one pass into the loaded build, with nothing written.
//!
//! The rows of the trace are made as a conversion makes them. Each chunk of
//! them is then read, by the worker that made it, with the readers of a trace
//! file (`parse::rows_of`, `analyses::chunk_for_analyses`), and the rows of the
//! graph go as they are to the second half of the loader of a graph file. So
//! there is one way to make a row and one way to read one: only the file
//! between the two is left out.
//!
//! Nothing is written: no trace, no graph, no record of what each action ran,
//! no receipt and no lock in a cache, and no cache is looked at. A log that has
//! to be downloaded goes to a directory of its own ([`Scratch`]), which is
//! removed once the log has been scanned.

use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Instant;

use anyhow::Context as _;
use buck2_event_log::read::EventLogPathBuf;

use super::Local;
use super::Source;
use super::emit;
use super::scan;
use super::stamp;
use crate::analyses;
use crate::analyses::ChunkForAnalyses;
use crate::analyses::Extras;
use crate::analyses::ExtrasFromChunks;
use crate::graph::UnwrittenRows;
use crate::parse;
use crate::parse::ChunkOut;
use crate::parse::KeptRow;
use crate::types::F_NOT_RECIPE;
use crate::types::Trace;

/// What is to be made of the log beside the trace.
#[derive(Clone, Copy)]
pub(crate) struct Want<'a> {
    /// The per-action table that the analyses read (`analyses::Extras`).
    pub(crate) table: bool,
    /// The dependency graph. Left out, the graph is still worked out as far as a
    /// conversion refuses or warns of it, and no further.
    pub(crate) graph: bool,
    /// The exact name of an action whose whole row is kept as text, to be read again
    /// later. No other row can be.
    pub(crate) keep: Option<&'a str>,
    /// The most threads that make and read rows; 0 leaves it to the machine.
    pub(crate) threads: usize,
    /// About how many bytes of rows a thread makes and reads at a time, where that is less
    /// than the usual size; 0 for the usual size. Every row is whole in its piece.
    pub(crate) chunk_bytes: usize,
}

/// What one pass over an event log made.
pub(crate) struct Unwritten {
    pub(crate) trace: Trace,
    /// The table, where it was wanted.
    pub(crate) table: Option<Extras>,
    /// The graph's rows, where a graph was wanted and the log holds one.
    pub(crate) graph: Option<UnwrittenRows>,
    pub(crate) status_lines: Vec<String>,
    pub(crate) warnings: Vec<String>,
}

/// Reads the log that `source` names, in one pass. `from` is where the search for the
/// checkout's own logs starts, and `phases` keeps the build's phases as rows.
///
/// Unless `max_input_bytes` is 0, a log of more bytes than that is refused, and so is a
/// build whose rows add up to more. The rows are the trace file that a conversion writes,
/// less each row's pointer into the record of what its action ran, so the limit refuses
/// here very nearly what it refuses there.
pub(crate) fn run(
    source: &Source,
    from: &Path,
    phases: bool,
    want: Want<'_>,
    max_input_bytes: u64,
    cancel: Option<&AtomicBool>,
) -> anyhow::Result<Unwritten> {
    let Fetched {
        log,
        label,
        scratch,
    } = fetch(source, from, cancel)?;
    let bytes = std::fs::metadata(log.path())
        .map_err(|e| anyhow::anyhow!("{label}: {e}"))?
        .len();
    if max_input_bytes > 0 && bytes > max_input_bytes {
        anyhow::bail!(
            "{label} is {bytes} bytes, over the {max_input_bytes} byte input cap; pass \
             --max-input-bytes=N (0 = uncapped) if this is really the file you mean"
        );
    }
    let id = super::command_of(&log, source)?;
    let log_read = stamp::Log::read(log.path(), cancel)
        .map_err(|e| anyhow::anyhow!("{}: {e:#}", log.path().display()))?;
    let scanned = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(scan::scan_without_details_cancellable(&log, phases, cancel))?;
    anyhow::ensure!(
        scanned.trace_id == id,
        "event log was replaced during conversion"
    );
    // The scan has read the log to its end: what is known of the log now is what was read,
    // and a copy that was downloaded for this is not needed again.
    let capture = log_read.stamp(phases);
    drop(scratch);

    let incomplete = scanned.incomplete.clone();
    super::check_cancel(cancel)?;
    let mut memory = InMemory::new(&label, want, max_input_bytes);
    let summary = emit::emit_unwritten(scanned, phases, &capture, &mut memory, cancel)?;
    super::check_cancel(cancel)?;
    let mut status_lines = summary.status_lines;
    let mut warnings = summary.warnings;
    super::say_of_the_log(
        incomplete,
        &summary.dep_capture,
        summary.outcome,
        &mut status_lines,
        &mut warnings,
    );
    let (trace, table) = memory
        .built
        .context("the rows of the trace were not read to their end")?;
    Ok(Unwritten {
        trace,
        table,
        graph: memory.graph,
        status_lines,
        warnings,
    })
}

/// An event log that is ready to be read.
struct Fetched {
    log: EventLogPathBuf,
    /// What the build is called where the path of a trace file would stand: the log as it
    /// was named, or the Command ID of a log that was downloaded and is gone again.
    label: String,
    /// Holds a downloaded log until it has been read.
    scratch: Option<Scratch>,
}

fn fetch(source: &Source, from: &Path, cancel: Option<&AtomicBool>) -> anyhow::Result<Fetched> {
    match super::local_log(source, from)? {
        Local::Here(log) => {
            let label = match source {
                Source::Path(named) => named.display().to_string(),
                Source::TraceId(_) | Source::Last => log.path().display().to_string(),
            };
            Ok(Fetched {
                log,
                label,
                scratch: None,
            })
        }
        Local::Nowhere(id) => {
            let scratch = Scratch::new_in(&std::env::temp_dir())?;
            let log = super::fetch_log(&id, &scratch.path, &super::none_here(from), cancel)?;
            Ok(Fetched {
                log,
                label: id,
                scratch: Some(scratch),
            })
        }
    }
}

/// A directory of this process's own, removed with all that is in it when this is dropped.
///
/// A process that is killed drops nothing, and its directory stays, with what was
/// downloaded of the log so far. So each directory holds a file that its process keeps
/// locked for as long as it lives, and making a new directory first removes those beside
/// it that no living process holds ([`Scratch::sweep`]).
struct Scratch {
    path: PathBuf,
    /// The lock that says a living process has the directory. Unlocked once the
    /// directory is gone.
    _in_use: std::fs::File,
}

impl Scratch {
    /// What the name of every such directory starts with.
    const PREFIX: &'static str = "retrace-log-";
    /// The file in the directory that its process holds locked.
    const IN_USE: &'static str = "in-use.lock";
    /// The name the lock file has until it is locked.
    const NOT_YET_LOCKED: &'static str = "in-use.lock.new";

    /// A new directory in `dir`, once the directories there that killed processes left
    /// have been removed.
    fn new_in(dir: &Path) -> anyhow::Result<Self> {
        static MADE: AtomicU64 = AtomicU64::new(0);
        Self::sweep(dir);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos());
        Self::make(dir.join(format!(
            "{}{}-{now}-{}",
            Self::PREFIX,
            std::process::id(),
            MADE.fetch_add(1, Ordering::Relaxed)
        )))
    }

    /// Makes the directory `path`, which must not be there yet.
    fn make(path: PathBuf) -> anyhow::Result<Self> {
        let failed = |e: std::io::Error| anyhow::anyhow!("{}: {e}", path.display());
        let mut builder = std::fs::DirBuilder::new();
        // Not made if something is there already: a directory that is not this process's
        // own is never written into.
        builder.recursive(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            builder.mode(0o700);
        }
        builder.create(&path).map_err(failed)?;
        // The lock file gets its name once it is locked, so that a sweep never finds one
        // that it could take from a process that is only just starting.
        let unnamed = path.join(Self::NOT_YET_LOCKED);
        let in_use = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&unnamed)
            .map_err(failed)?;
        let locked = in_use
            .try_lock()
            .map_err(|refused| not_locked(&path, refused));
        let named = locked
            .and_then(|()| std::fs::rename(&unnamed, path.join(Self::IN_USE)).map_err(failed));
        if let Err(error) = named {
            std::fs::remove_dir_all(&path).ok();
            return Err(error);
        }
        Ok(Self {
            path,
            _in_use: in_use,
        })
    }

    /// Removes the directories in `dir` that a retrace of this user made for a downloaded
    /// log and that no living process holds: what a retrace that was killed left behind.
    ///
    /// Only a directory itself is removed, never what a link of that name points to, and
    /// only one whose lock can be taken at once. One that has no lock yet is left alone:
    /// its process may be about to make it. (A process killed in that instant leaves an
    /// empty directory that stays.)
    fn sweep(dir: &Path) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if !name
                .to_str()
                .is_some_and(|name| name.starts_with(Self::PREFIX))
            {
                continue;
            }
            let path = entry.path();
            // of the entry itself, not of what a link points to
            let is_ours = std::fs::symlink_metadata(&path)
                .is_ok_and(|entry| entry.is_dir() && made_by_this_user(&entry));
            let lock = path.join(Self::IN_USE);
            if !is_ours || !std::fs::symlink_metadata(&lock).is_ok_and(|lock| lock.is_file()) {
                continue;
            }
            let Ok(lock) = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(lock)
            else {
                continue;
            };
            // never waited for: a lock that is held is a living retrace's
            if lock.try_lock().is_ok() {
                std::fs::remove_dir_all(&path).ok();
            }
        }
    }
}

/// Why the lock file in the new directory `path` was not locked. Only a lock that is held
/// means another process has the directory. Anything else is the file system's own error,
/// one that has no locks for instance, and is given as it is.
fn not_locked(path: &Path, refused: std::fs::TryLockError) -> anyhow::Error {
    match refused {
        std::fs::TryLockError::WouldBlock => {
            anyhow::anyhow!("{}: another process has this new directory", path.display())
        }
        std::fs::TryLockError::Error(error) => anyhow::anyhow!("{}: {error}", path.display()),
    }
}

/// Whether what `entry` describes belongs to the user this process runs as.
#[cfg(unix)]
fn made_by_this_user(entry: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    // SAFETY: `geteuid` takes nothing, changes nothing and cannot fail.
    entry.uid() == unsafe { libc::geteuid() }
}

/// Whether what `entry` describes belongs to the user this process runs as. The temporary
/// directory is the user's own here.
#[cfg(not(unix))]
fn made_by_this_user(_entry: &std::fs::Metadata) -> bool {
    true
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // removed while the lock is still held, so that no sweep removes it at the same time
        std::fs::remove_dir_all(&self.path).ok();
    }
}

/// A chunk of the trace's rows as its readers read it.
pub(super) struct ChunkRead {
    chunk: ChunkOut,
    for_table: Option<ChunkForAnalyses>,
    /// The rows to keep as text, each with its place among the chunk's action rows.
    kept: Vec<(u32, Vec<u8>)>,
    /// The chunk's text, only where a command profile is among its rows: that row is read
    /// again when the chunk is taken.
    text: Option<Vec<u8>>,
    /// How long the chunk's text was.
    bytes: usize,
}

impl Want<'_> {
    /// Reads `text`, whole rows of the trace, as the readers of a trace file read them.
    /// This is the work of the thread that made the rows.
    pub(super) fn read(&self, text: Vec<u8>) -> ChunkRead {
        let mut chunk = parse::rows_of(&text);
        let for_table = self
            .table
            .then(|| analyses::chunk_for_analyses(&text, chunk.acts()));
        let kept = match self.keep {
            Some(name) => chunk
                .acts()
                .iter()
                .enumerate()
                .filter(|(_, act)| act.flags & F_NOT_RECIPE == 0 && chunk.name(act) == name)
                .map(|(at, act)| {
                    let row = &text[act.off as usize..][..act.len as usize];
                    (at as u32, row.to_vec())
                })
                .collect(),
            None => Vec::new(),
        };
        chunk.forget_text();
        let bytes = text.len();
        let text = chunk.has_profiles().then_some(text);
        ChunkRead {
            chunk,
            for_table,
            kept,
            text,
            bytes,
        }
    }
}

/// The build as one pass puts it together.
pub(super) struct InMemory<'a> {
    label: &'a str,
    want: Want<'a>,
    /// The most bytes of rows that are taken; 0 for any number.
    max_bytes: u64,
    /// How many bytes of rows were taken so far.
    bytes: u64,
    started: Instant,
    rows: parse::RowsRead,
    table: Option<ExtrasFromChunks>,
    kept: Vec<KeptRow>,
    /// The trace and its table, once the last row is taken.
    built: Option<(Trace, Option<Extras>)>,
    graph: Option<UnwrittenRows>,
}

impl<'a> InMemory<'a> {
    fn new(label: &'a str, want: Want<'a>, max_bytes: u64) -> Self {
        Self {
            label,
            want,
            max_bytes,
            bytes: 0,
            started: Instant::now(),
            rows: parse::RowsRead::default(),
            table: None,
            kept: Vec::new(),
            built: None,
            graph: None,
        }
    }

    /// What the build is called where the path of a file would stand.
    pub(super) fn label(&self) -> &'a str {
        self.label
    }

    pub(super) fn want(&self) -> Want<'a> {
        self.want
    }

    /// Says, before the first chunk is taken, how many action rows the trace will have.
    pub(super) fn expect(&mut self, actions: usize) {
        self.table = self.want.table.then(|| ExtrasFromChunks::new(actions));
    }

    /// Takes the chunk that follows those taken so far. It is refused once the rows add up
    /// to more than a trace file may hold, as the reader of the file refuses the file.
    pub(super) fn take(&mut self, read: ChunkRead) -> anyhow::Result<()> {
        self.bytes = self.bytes.saturating_add(read.bytes as u64);
        if self.max_bytes > 0 && self.bytes > self.max_bytes {
            anyhow::bail!(
                "{}: the trace is over the {} byte input cap; pass --max-input-bytes=N \
                 (0 = uncapped) if this is really the build you mean",
                self.label,
                self.max_bytes
            );
        }
        let before = self.rows.actions() as u32;
        self.kept
            .extend(read.kept.into_iter().map(|(at, text)| KeptRow {
                seq: before + at,
                text,
            }));
        if let (Some(table), Some(chunk)) = (&mut self.table, read.for_table) {
            table.take(chunk);
        }
        let text = read.text.as_deref().unwrap_or_default();
        self.rows.take(text, 0, vec![read.chunk]);
        Ok(())
    }

    /// The last row is taken: makes the trace and its table of the rows.
    pub(super) fn rows_end(
        &mut self,
        check: &dyn Fn() -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let rows = std::mem::take(&mut self.rows);
        let kept = std::mem::take(&mut self.kept);
        let made_ms = self.started.elapsed().as_millis();
        let trace = parse::trace_of_unwritten_rows(self.label, rows, kept, made_ms, check)?;
        let table = self.table.take().map(|table| table.finish(&trace));
        self.built = Some((trace, table));
        Ok(())
    }

    /// The label, and where the graph's rows go if the graph is wanted.
    pub(super) fn label_and_graph(&mut self) -> (&'a str, Option<&mut Option<UnwrittenRows>>) {
        (self.label, self.want.graph.then_some(&mut self.graph))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;
    use std::time::SystemTime;

    use super::super::testlog;
    use super::super::testlog::CommandOnlyResult;
    use super::super::testlog::StructureCase;
    use super::super::testlog::WaitStateCase;
    use super::*;
    use crate::export;
    use crate::loading;
    use crate::loading::GraphFrom;
    use crate::loading::Input;
    use crate::loading::LoadError;
    use crate::loading::Loaded;
    use crate::loading::Note;
    use crate::parse::LoadOpts;
    use crate::types::TraceSource;

    fn scratch(name: &str) -> PathBuf {
        let dir = crate::temp_path(name);
        std::fs::create_dir_all(&dir).expect("should make a scratch directory");
        dir
    }

    /// The fixtures of `testlog.rs`: for each function there that writes a log, its name
    /// and the logs it was asked for here, each written into a directory of its own under
    /// `dir`.
    fn fixtures(dir: &Path) -> Vec<(&'static str, Vec<PathBuf>)> {
        let mut made = 0;
        let mut room = || {
            made += 1;
            let room = dir.join(format!("log-{made}"));
            std::fs::create_dir_all(&room).expect("should make a directory for a log");
            room
        };
        let start = testlog::Start {
            args: &["buck2", "build", "//demo:lib"],
            working_dir: "/repo",
            at: SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000),
            user: Some("someone"),
        };
        let id = "8f1c0e2a-4b77-4a2c-9e31-2d5f0a6c1b83";
        let named = |room: PathBuf| room.join(format!("20261120-090000_build_{id}_events.pb"));
        let only_started = named(room());
        testlog::invocation_only_log(&only_started, id, &start);
        let finished = named(room());
        let end = testlog::End {
            succeeded: true,
            bytes: 4096,
        };
        testlog::finished_log(&finished, id, &start, &end);
        let whole = testlog::demo_log(&room(), Some(1), true, true);
        let exact = testlog::DemoOpts {
            footer: Some(testlog::FooterSpec::exact(1, true)),
            define_tset: true,
            with_result: true,
            with_start_stamp: true,
            with_command_end: true,
        };
        let nonfinal = testlog::DemoOpts {
            footer: Some(testlog::FooterSpec {
                nonfinal: true,
                ..testlog::FooterSpec::exact(1, true)
            }),
            ..exact
        };
        vec![
            (
                "command_only_log",
                [
                    CommandOnlyResult::Success,
                    CommandOnlyResult::Error,
                    CommandOnlyResult::TestFailure,
                    CommandOnlyResult::Missing,
                    CommandOnlyResult::Unrecognized,
                    CommandOnlyResult::Truncated,
                ]
                .into_iter()
                .flat_map(|result| [false, true].map(|phases| (result, phases)))
                .map(|(result, phases)| testlog::command_only_log(&room(), result, phases))
                .collect(),
            ),
            ("invocation_only_log", vec![only_started]),
            ("finished_log", vec![finished]),
            (
                "demo_log",
                vec![
                    testlog::demo_log(&room(), None, false, true),
                    testlog::demo_log(&room(), Some(1), true, false),
                    testlog::demo_log(&room(), Some(1), false, true),
                ],
            ),
            (
                "demo_log_opts",
                vec![
                    testlog::demo_log_opts(&room(), None, true, true, false),
                    testlog::demo_log_opts(&room(), Some(9), true, true, false),
                ],
            ),
            (
                "demo_log_with",
                vec![
                    testlog::demo_log_with(&room(), exact),
                    testlog::demo_log_with(&room(), nonfinal),
                    testlog::demo_log_with(
                        &room(),
                        testlog::DemoOpts {
                            with_command_end: false,
                            ..exact
                        },
                    ),
                ],
            ),
            (
                "zstd_copy",
                vec![
                    testlog::zstd_copy(&whole, true),
                    testlog::zstd_copy(&whole, false),
                ],
            ),
            ("rewrite", {
                // a log whose records were written anew, with its last record lost
                let log = testlog::demo_log(&room(), Some(1), true, true);
                testlog::rewrite(&log, |records| {
                    records.pop();
                });
                vec![log]
            }),
            (
                "structural_log",
                [
                    StructureCase::Complete,
                    StructureCase::NoTouch,
                    StructureCase::MissingChunk,
                    StructureCase::AliasCycle,
                    StructureCase::Incomplete,
                    StructureCase::ContradictoryDefinition,
                    StructureCase::InputsOmitted,
                ]
                .map(|case| testlog::structural_log(&room(), case))
                .to_vec(),
            ),
            (
                "activity_log",
                [false, true]
                    .map(|empty| testlog::activity_log(&room(), empty))
                    .to_vec(),
            ),
            ("cache_hit_log", vec![testlog::cache_hit_log(&room())]),
            (
                "local_cache_stage_log",
                vec![testlog::local_cache_stage_log(&room())],
            ),
            (
                "cache_stage_log",
                [false, true]
                    .map(|timings| testlog::cache_stage_log(&room(), timings))
                    .to_vec(),
            ),
            (
                "cached_execution_log",
                [
                    (1, false, false),
                    (2, false, false),
                    (2, true, false),
                    (3, true, true),
                    (3, false, true),
                ]
                .map(|(kind, hit, local)| testlog::cached_execution_log(&room(), kind, hit, local))
                .to_vec(),
            ),
            (
                "wait_state_log",
                [
                    WaitStateCase::LocalWinner { download_end: true },
                    WaitStateCase::LocalWinner {
                        download_end: false,
                    },
                    WaitStateCase::RemoteRetry,
                ]
                .map(|case| testlog::wait_state_log(&room(), case))
                .to_vec(),
            ),
            ("reorder_log", vec![testlog::reorder_log(&room())]),
            ("many_actions_log", vec![testlog::many_actions_log(&room())]),
            ("cyclic_log", vec![testlog::cyclic_log(&room())]),
            ("many_tsets_log", vec![testlog::many_tsets_log(&room())]),
            (
                "torn_log_with_start_stamp",
                [1, 9]
                    .map(|schema| testlog::torn_log_with_start_stamp(&room(), schema))
                    .to_vec(),
            ),
            (
                "command_profile_log",
                vec![testlog::command_profile_log(&room())],
            ),
        ]
    }

    #[test]
    fn the_fixtures_read_both_ways_are_all_the_fixtures_there_are() {
        // every function of testlog.rs that writes or changes a log
        let source = include_str!("testlog.rs");
        let written: Vec<&str> = source
            .lines()
            .filter_map(|line| {
                let line = line.trim_start();
                let named = line
                    .strip_prefix("pub fn ")
                    .or_else(|| line.strip_prefix("pub(super) fn "))?;
                let name = named.split(['(', '<']).next()?;
                (name.contains("_log") || ["rewrite", "zstd_copy"].contains(&name)).then_some(name)
            })
            .collect();
        assert!(written.len() >= 19, "found too few: {written:?}");
        let dir = scratch("unwritten-every-fixture");
        let read: Vec<&str> = fixtures(&dir).into_iter().map(|(name, _)| name).collect();
        for name in &written {
            assert!(
                read.contains(name),
                "{name} writes a log that is not read both ways"
            );
        }
        std::fs::remove_dir_all(dir).expect("should remove the scratch directory");
    }

    /// What a load gave, with what may differ between the two ways put aside.
    #[derive(Debug, PartialEq)]
    struct Gave {
        refused: Option<String>,
        notes: Vec<Note>,
        run: Option<String>,
        trace: String,
        graph: Option<crate::graph::Graph>,
        table: String,
        json: String,
        stats: String,
    }

    const BUILD: &str = "<the build>";
    const STORE_WAS_WRITTEN: &str = "recorded command/output evidence";
    const REUSED: &str = "retrace: reusing cached conversion";

    /// Loads `log`, in one pass or by way of a cache in `dir`. The names of the build's
    /// files, or of the log where there are none, are replaced by [`BUILD`].
    fn gave(log: &Path, dir: &Path, one_pass: bool, phases: bool, limits: &LoadOpts) -> Gave {
        gave_with(log, dir, one_pass, phases, limits, GraphFrom::Beside)
    }

    fn gave_with(
        log: &Path,
        dir: &Path,
        one_pass: bool,
        phases: bool,
        limits: &LoadOpts,
        graph: GraphFrom<'_>,
    ) -> Gave {
        let source = Source::Path(log.to_owned());
        // a cache that no other log is converted into
        let name = log
            .file_name()
            .expect("the log has a name")
            .to_string_lossy();
        let cache = log.with_file_name(format!("cache-{phases}-of-{name}"));
        let request = loading::Request {
            input: if one_pass {
                Input::LogInOnePass {
                    source: &source,
                    from: dir,
                    phases,
                    keep: None,
                }
            } else {
                Input::Log {
                    source: &source,
                    from: dir,
                    cache: &cache,
                    phases,
                    cache_limit: None,
                }
            },
            graph,
            extras: true,
            run: None,
            repair_cycles: false,
            limits,
            cancel: None,
        };
        let mut notes = Vec::new();
        let result = loading::load(&request, &mut |note| notes.push(note));
        // the files of the cache, longest name first, and the log
        let mut places: Vec<String> = std::fs::read_dir(&cache)
            .map(|entries| {
                entries
                    .filter_map(|entry| Some(entry.ok()?.path().display().to_string()))
                    .collect()
            })
            .unwrap_or_default();
        places.sort_by_key(|place| std::cmp::Reverse(place.len()));
        places.push(log.display().to_string());
        let plain = |text: &str| {
            places.iter().fold(text.to_owned(), |text, place| {
                // also as JSON and `{:?}` write it, with each `\` of a Windows path doubled
                let quoted = format!("{place:?}");
                text.replace(&quoted[1..quoted.len() - 1], BUILD)
                    .replace(place, BUILD)
            })
        };
        let notes = notes
            .into_iter()
            // One pass makes no record of what each action ran, so has none to speak of,
            // and a cache says so if it is asked for the same log again.
            .filter(|note| {
                !matches!(note, Note::Status(line)
                    if line.contains(STORE_WAS_WRITTEN) || line.starts_with(REUSED))
            })
            .map(|note| match note {
                Note::Status(line) => Note::Status(plain(&line)),
                Note::Warning(line) => Note::Warning(plain(&line)),
            })
            .collect();
        let loaded = match result {
            Ok(loaded) => loaded,
            Err(refused) => {
                return Gave {
                    refused: Some(plain(&match refused {
                        LoadError::Cancelled => "cancelled".to_owned(),
                        LoadError::Refused(error) => format!("{error:#}"),
                    })),
                    notes,
                    run: None,
                    trace: String::new(),
                    graph: None,
                    table: String::new(),
                    json: String::new(),
                    stats: String::new(),
                };
            }
        };
        let Loaded {
            mut trace,
            mut graph,
            mut extras,
            run,
            ..
        } = loaded;
        let facts = analyses::Facts::for_run(&trace, &extras, run.as_deref())
            .expect("should select the run that the load settled");
        let mut json = export::export(
            &trace,
            &facts,
            graph.as_ref(),
            run.as_deref(),
            &[],
            20,
            &export::TopicArgs::default(),
        );
        // how long the read took
        json["health"]["data"]["parse_ms"].take();
        json["health"]["data"]["index_ms"].take();
        let json = plain(&serde_json::to_string_pretty(&json).expect("should print the JSON"));
        let stats = plain(&export::stats_text(
            &trace,
            &facts,
            graph.as_ref(),
            run.as_deref(),
        ));
        drop(facts);

        // What may differ: where the rows can be read again, how long it took, and the
        // record of what each action ran, which one pass does not make.
        trace.path = BUILD.to_owned();
        trace.source = TraceSource::kept(Vec::new());
        (trace.parse_ms, trace.index_ms) = (0, 0);
        for act in &mut trace.acts {
            (act.off, act.len) = (0, 0);
        }
        for run in &mut trace.runs {
            run.execution_store = None;
        }
        for row in &mut extras.meta {
            if let Some(header) = row.args.as_object_mut() {
                header.remove("execution_store");
            }
        }
        if let Some(graph) = &mut graph {
            graph.path = BUILD.to_owned();
            graph.load_ms = 0;
        }
        let table = format!(
            "{:#?}",
            (
                &extras.args,
                &extras.srcs,
                &extras.labels,
                &extras.ty,
                &extras.meta,
                extras.unmatched,
                extras.rejected_fields,
                &extras.source_error,
            )
        );
        Gave {
            refused: None,
            notes,
            run,
            // a graph that was left out says why in the trace, by the name of its file
            trace: plain(&format!("{trace:#?}")),
            graph,
            table,
            json,
            stats,
        }
    }

    /// The first lines in which the two differ, as they are printed.
    fn first_difference(once: &Gave, cached: &Gave) -> String {
        let (once, cached) = (format!("{once:#?}"), format!("{cached:#?}"));
        let unescaped = |text: &str| text.replace("\\n", "\n");
        let (once, cached) = (unescaped(&once), unescaped(&cached));
        let (mut once, mut cached) = (once.lines(), cached.lines());
        let mut before = Vec::new();
        loop {
            match (once.next(), cached.next()) {
                (Some(a), Some(b)) if a == b => before.push(a),
                (a, b) => {
                    let context = before[before.len().saturating_sub(4)..].join("\n");
                    let once: Vec<&str> = a.into_iter().chain(once.take(6)).collect();
                    let cached: Vec<&str> = b.into_iter().chain(cached.take(6)).collect();
                    return format!(
                        "{context}\n--- one pass:\n{}\n--- the cache:\n{}",
                        once.join("\n"),
                        cached.join("\n")
                    );
                }
            }
        }
    }

    #[test]
    fn every_fixture_gives_the_same_build_in_one_pass_as_by_way_of_the_cache() {
        let dir = scratch("unwritten-both-ways");
        let usual = LoadOpts::default();
        // every row a piece of its own, and no thread but the caller's
        let row_by_row = LoadOpts {
            threads: 1,
            min_chunk_bytes: 1,
            ..LoadOpts::default()
        };
        // every row a piece of its own, made by workers
        let small_pieces = LoadOpts {
            threads: 3,
            min_chunk_bytes: 1,
            ..LoadOpts::default()
        };
        // A size for the pieces that is far over the usual one is the usual one: nothing of
        // that size is ever asked for.
        let huge_pieces = LoadOpts {
            threads: 1,
            min_chunk_bytes: usize::MAX,
            ..LoadOpts::default()
        };
        // the usual pieces, by three workers
        let three_workers = LoadOpts {
            threads: 3,
            ..LoadOpts::default()
        };
        let (mut loaded, mut refused) = (0, 0);
        for (name, logs) in fixtures(&dir) {
            for (nth, log) in logs.iter().enumerate() {
                for phases in [false, true] {
                    let cached = gave(log, &dir, false, phases, &usual);
                    for (how, limits) in [
                        ("as usual", &usual),
                        ("row by row", &row_by_row),
                        ("in small pieces", &small_pieces),
                        ("in pieces of a huge size", &huge_pieces),
                        ("by three workers", &three_workers),
                    ] {
                        let once = gave(log, &dir, true, phases, limits);
                        assert!(
                            once == cached,
                            "{name} #{nth}, phases {phases}, {how}: one pass and the cache \
                             differ, first here:\n{}",
                            first_difference(&once, &cached)
                        );
                    }
                    // With no graph asked for, the graph is still worked out as far as a
                    // conversion refuses it or warns of it.
                    let cached = gave_with(log, &dir, false, phases, &usual, GraphFrom::Nowhere);
                    let once = gave_with(log, &dir, true, phases, &usual, GraphFrom::Nowhere);
                    assert!(
                        once == cached,
                        "{name} #{nth}, phases {phases}, no graph asked for: one pass and the \
                         cache differ, first here:\n{}",
                        first_difference(&once, &cached)
                    );
                    assert!(once.graph.is_none());
                    match cached.refused {
                        Some(_) => refused += 1,
                        None => loaded += 1,
                    }
                }
            }
        }
        // the fixtures are of both kinds, so both a build and a refusal were held equal
        assert!(loaded >= 40, "only {loaded} loaded");
        assert!(refused >= 2, "only {refused} were refused");
        std::fs::remove_dir_all(dir).expect("should remove the scratch directory");
    }

    /// What the readers of a trace file make of `text`, and what one pass makes of the same
    /// text given to it `lines` lines at a time: each a trace and its table, printed with
    /// what tells a file from kept rows put aside.
    fn file_and_pieces(text: &[u8], lines: usize, dir: &Path) -> [String; 2] {
        let printed = |mut trace: Trace, table: Extras| {
            trace.path = BUILD.to_owned();
            trace.source = TraceSource::kept(Vec::new());
            (trace.parse_ms, trace.index_ms) = (0, 0);
            for act in &mut trace.acts {
                (act.off, act.len) = (0, 0);
            }
            format!(
                "{trace:#?}\n{:#?}",
                (
                    &table.args,
                    &table.srcs,
                    &table.labels,
                    &table.ty,
                    &table.meta,
                    table.unmatched,
                    table.rejected_fields,
                    table.source_error.map(|error| error.replace(BUILD, "")),
                )
            )
        };
        let path = dir.join("trace.json");
        std::fs::write(&path, text).expect("should write the trace");
        let from_file = crate::parse::parse(&path.to_string_lossy()).expect("should read it");
        let table = analyses::load_extras(&from_file);
        let actions = from_file.acts.len();
        let from_file = printed(from_file, table);

        let want = Want {
            table: true,
            graph: false,
            keep: None,
            threads: 0,
            chunk_bytes: 0,
        };
        let mut memory = InMemory::new(BUILD, want, 0);
        memory.expect(actions);
        let rows: Vec<&[u8]> = text.split_inclusive(|byte| *byte == b'\n').collect();
        for piece in rows.chunks(lines) {
            memory
                .take(want.read(piece.concat()))
                .expect("no limit was set");
        }
        memory.rows_end(&|| Ok(())).expect("should make the trace");
        let (trace, table) = memory.built.expect("the trace was made");
        [
            from_file,
            printed(trace, table.expect("the table was asked for")),
        ]
    }

    #[test]
    fn rows_read_in_pieces_are_the_rows_that_the_file_of_them_gives() {
        let dir = scratch("unwritten-pieces");
        let mut texts: Vec<(String, Vec<u8>)> = [
            "smoke-trace.json",
            "chain-trace.json",
            "activity-trace.json",
            "partial-trace.json",
            "review-trace.json",
            "command-only-trace.json",
            "torn-trace.txt",
        ]
        .into_iter()
        .map(|name| {
            let text = std::fs::read(crate::testdata(name)).expect("should read the fixture");
            (name.to_owned(), text)
        })
        .collect();
        // Rows that share names across pieces and meet them in another order, a row that
        // is not UTF-8, one whose arguments have to be repaired, and one that is not a row.
        let row = |name: &str, ts: u32, args: &str| {
            format!(
                r#"{{"ph":"X","cat":"recipe","name":"{name}","ts":{ts},"dur":10,"pid":1,"tid":0,"args":{args}}},"#
            )
        };
        let mixed = [
            "[".to_owned(),
            r#"{"ph":"M","cat":"run","name":"run_start","ts":1000,"pid":1,"args":{"v":1,"run":"r-1","tool":"buck2"}},"#.to_owned(),
            row("a (compile)", 1100, r#"{"target":"//x:a","src":"remote","attempts":[{"status":"lost","dur_us":3},{"status":"ok","dur_us":4}]}"#),
            row("b (compile)", 1200, r#"{"target":"//x:b","src":"local"}"#),
            "this line is not a row".to_owned(),
            row("c (link)", 1300, r#"{"target":"//x:a","src":"local","attempts":[{"status":"ok","dur_us":5}]}"#),
            row("d (link)", 1250, r#"{"target":"//x:c","src":"remote","attempts":[{"status":"lost","dur_us":5}]}"#),
            row("e (odd)", 1400, r#"{"target":"//x:e","src":"cache","re":"not an object"}"#),
            row("a (compile)", 1500, r#"{"target":"//x:b","src":"cache"}"#),
            r#"{"ph":"M","cat":"run","name":"run_end","ts":2000,"pid":1,"args":{"run":"r-1","rc":0}}"#.to_owned(),
            "]".to_owned(),
        ]
        .join("\n");
        let mut not_utf8 = mixed.clone().into_bytes();
        let at = mixed.find("b (compile)").expect("the row is there");
        not_utf8[at] = 0xff;
        texts.push((
            "rows that share names".to_owned(),
            mixed.clone().into_bytes(),
        ));
        texts.push(("a row that is not UTF-8".to_owned(), not_utf8));
        // counters that add up, across pieces, to more than the analyses' arithmetic holds
        let huge = i64::MAX / 1000 / 2 + 1;
        let counted = format!(r#"{{"target":"//x:a","src":"local","cpu_us":{huge}}}"#);
        let over = [
            "[".to_owned(),
            row("a (compile)", 1100, &counted),
            row("b (compile)", 1200, &counted),
            row("c (compile)", 1300, &counted),
            "]".to_owned(),
        ]
        .join("\n");
        texts.push(("counters out of range".to_owned(), over.into_bytes()));

        let mut out_of_range = 0;
        for (name, text) in &texts {
            for lines in [1, 2, 3, 1000] {
                let [from_file, in_pieces] = file_and_pieces(text, lines, &dir);
                assert!(
                    from_file == in_pieces,
                    "{name}, {lines} lines at a time: the pieces gave\n{in_pieces}\nand the \
                     file gave\n{from_file}"
                );
                out_of_range += usize::from(from_file.contains("exceed the supported"));
            }
        }
        assert_eq!(out_of_range, 4, "the counters were refused each time");
        std::fs::remove_dir_all(dir).expect("should remove the scratch directory");
    }

    /// The trace file that a conversion of `log` into a cache of its own writes.
    fn converted_trace(log: &Path, dir: &Path) -> PathBuf {
        let cache = dir.join("converted");
        let out = super::super::run(&Source::Path(log.to_owned()), &cache, dir, false)
            .expect("should convert the log");
        out.trace_path
    }

    #[test]
    fn a_limit_on_input_that_refuses_the_converted_trace_refuses_the_rows_too() {
        let dir = scratch("unwritten-limit");
        let log = testlog::many_actions_log(&dir);
        let log_bytes = std::fs::metadata(&log).expect("should read the log").len();
        let trace_bytes = std::fs::metadata(converted_trace(&log, &dir))
            .expect("should read the trace")
            .len();
        // the case that matters: a limit that the log is under and its trace is over
        assert!(
            log_bytes + 1 < trace_bytes * 3 / 4,
            "{log_bytes} and {trace_bytes}"
        );
        let both_ways = |limit: u64| {
            let limits = LoadOpts {
                max_input_bytes: limit,
                ..LoadOpts::default()
            };
            [false, true]
                .map(|one_pass| gave_with(&log, &dir, one_pass, false, &limits, GraphFrom::Nowhere))
        };

        // the size of the converted trace lets the build through both ways, the same
        let [cached, once] = both_ways(trace_bytes);
        assert_eq!(cached.refused, None);
        assert!(once == cached, "{}", first_difference(&once, &cached));

        // a limit just over the log, and one at three quarters of the trace: both refuse
        for limit in [log_bytes + 1, trace_bytes * 3 / 4] {
            let [cached, once] = both_ways(limit);
            let cached = cached.refused.expect("the file is over the limit");
            let once = once.refused.expect("the rows are over the limit");
            assert_eq!(
                cached,
                format!(
                    "{BUILD} is {trace_bytes} bytes, over the {limit} byte input cap; pass \
                     --max-input-bytes=N (0 = uncapped) if this is really the file you mean"
                )
            );
            assert_eq!(
                once,
                format!(
                    "{BUILD}: the trace is over the {limit} byte input cap; pass \
                     --max-input-bytes=N (0 = uncapped) if this is really the build you mean"
                )
            );
        }

        // a log that is itself over the limit is refused before it is read, by its size
        let [_, once] = both_ways(log_bytes - 1);
        let once = once.refused.expect("the log is over the limit");
        assert!(
            once.starts_with(&format!("{BUILD} is {log_bytes} bytes, over the")),
            "{once}"
        );
        std::fs::remove_dir_all(dir).expect("should remove the scratch directory");
    }

    #[test]
    fn rows_are_refused_at_the_first_byte_over_the_limit_and_not_before() {
        let text = std::fs::read(crate::testdata("chain-trace.json")).expect("a fixture");
        let want = Want {
            table: false,
            graph: false,
            keep: None,
            threads: 0,
            chunk_bytes: 0,
        };
        let rows: Vec<&[u8]> = text.split_inclusive(|byte| *byte == b'\n').collect();
        assert!(rows.len() > 4);
        // how many of the rows are taken under a limit, one row at a time
        let taken = |limit: u64| {
            let mut memory = InMemory::new(BUILD, want, limit);
            for (at, row) in rows.iter().enumerate() {
                if let Err(error) = memory.take(want.read(row.to_vec())) {
                    return (at, error.to_string());
                }
            }
            (rows.len(), String::new())
        };
        let all = text.len() as u64;
        assert_eq!(taken(0), (rows.len(), String::new()), "no limit");
        assert_eq!(
            taken(all),
            (rows.len(), String::new()),
            "exactly at the limit"
        );
        let (at, why) = taken(all - 1);
        assert_eq!(at, rows.len() - 1, "the last row is the one that passes it");
        assert_eq!(
            why,
            format!(
                "{BUILD}: the trace is over the {} byte input cap; pass --max-input-bytes=N \
                 (0 = uncapped) if this is really the build you mean",
                all - 1
            )
        );
        // a limit that the second row passes stops there
        let two = (rows[0].len() + rows[1].len()) as u64;
        assert_eq!(taken(two - 1).0, 1);
        assert_eq!(taken(two).0, 2);
    }

    #[test]
    fn a_table_whose_rows_are_not_the_traces_is_refused_and_the_walk_ends() {
        let text = std::fs::read(crate::testdata("chain-trace.json")).expect("a fixture");
        let want = Want {
            table: true,
            graph: false,
            keep: None,
            threads: 0,
            chunk_bytes: 0,
        };
        let made = |tamper: &dyn Fn(&mut Trace)| {
            let read = want.read(text.clone());
            let mut table = ExtrasFromChunks::new(read.chunk.acts().len());
            let mut rows = parse::RowsRead::default();
            table.take(read.for_table.expect("the table was asked for"));
            rows.take(&[], 0, vec![read.chunk]);
            let mut trace = parse::trace_of_unwritten_rows(BUILD, rows, Vec::new(), 0, &|| Ok(()))
                .expect("should make the trace");
            tamper(&mut trace);
            table.finish(&trace)
        };
        let whole = made(&|_| {});
        assert_eq!(whole.source_error, None);
        assert!(whole.args.len() > 2 && whole.unmatched == 0);

        // Two actions that say they are the same row: no walk from one to the other comes
        // back to where it began.
        let twice = made(&|trace| trace.acts[1].seq = trace.acts[0].seq);
        let why = twice.source_error.expect("should refuse");
        assert_eq!(
            why,
            "the rows read for the analyses are not the rows of the trace"
        );
        assert_eq!(twice.unmatched, twice.args.len());
        // and one that says it is a row the trace does not have
        let beyond = made(&|trace| trace.acts[0].seq = trace.acts.len() as u32);
        assert!(beyond.source_error.is_some());
    }

    #[test]
    fn a_scratch_directory_is_this_processs_own_and_goes_with_all_that_is_in_it() {
        let dir = scratch("unwritten-scratch");
        let first = Scratch::new_in(&dir).expect("should make a scratch directory");
        let second = Scratch::new_in(&dir).expect("should make another");
        assert_ne!(first.path, second.path, "no two are the same directory");
        assert!(first.path.is_dir() && first.path.parent() == Some(&dir));
        let name = first
            .path
            .file_name()
            .expect("it has a name")
            .to_string_lossy();
        assert!(name.starts_with("retrace-log-"), "{name}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&first.path)
                .expect("should read the directory")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o700, "nobody else can look into it");
        }
        std::fs::create_dir(first.path.join("inside")).expect("should make a directory in it");
        std::fs::write(first.path.join("inside").join("log.pb.zst"), b"a log")
            .expect("should write a file in it");
        let (was, other) = (first.path.clone(), second.path.clone());
        drop(first);
        assert!(!was.exists(), "gone, with what was in it");
        assert!(other.is_dir(), "the other is still there");

        // A name that is taken is refused, and what has it is left as it was.
        let taken = Scratch::make(other.clone()).err().expect("should refuse");
        assert!(
            taken.to_string().starts_with(&*other.to_string_lossy()),
            "{taken:#}"
        );
        assert!(other.join(Scratch::IN_USE).is_file());
        drop(second);
        assert!(!other.exists());
        std::fs::remove_dir_all(dir).expect("should remove the directory");
    }

    #[test]
    fn a_lock_that_was_not_taken_is_held_by_another_or_failed_and_says_which() {
        let path = Path::new("retrace-log-1-2-0");
        let held = not_locked(path, std::fs::TryLockError::WouldBlock);
        assert_eq!(
            held.to_string(),
            "retrace-log-1-2-0: another process has this new directory"
        );
        // a file system that has no locks is not another process
        let no_locks = std::io::Error::new(std::io::ErrorKind::Unsupported, "no locks here");
        let failed = not_locked(path, std::fs::TryLockError::Error(no_locks));
        assert_eq!(failed.to_string(), "retrace-log-1-2-0: no locks here");
    }

    #[test]
    fn what_a_killed_retrace_left_goes_with_the_next_download_and_a_living_ones_stays() {
        let dir = scratch("unwritten-sweep");
        // a directory that a living retrace holds
        let living = Scratch::new_in(&dir).expect("should make a directory");
        // What a process that was killed leaves: its directory, the lock in it that nobody
        // holds any more, and what it had downloaded.
        let left = dir.join("retrace-log-1-2-0");
        std::fs::create_dir_all(left.join("inside")).expect("should make the leftover");
        std::fs::write(left.join(Scratch::IN_USE), b"").expect("should write its lock");
        std::fs::write(
            left.join("inside").join("log.pb.zst.partial"),
            b"half a log",
        )
        .expect("should write what was downloaded");

        // What is never removed: a directory of another name, one with no lock in it, one
        // whose process has not locked it yet, a file of the name, and what a link of
        // the name points to.
        let other_name = dir.join("someone-elses");
        let no_lock = dir.join("retrace-log-no-lock");
        let not_yet = dir.join("retrace-log-starting");
        let a_file = dir.join("retrace-log-a-file");
        for made in [&other_name, &no_lock, &not_yet] {
            std::fs::create_dir(made).expect("should make a directory");
        }
        std::fs::write(other_name.join(Scratch::IN_USE), b"").expect("should write a lock");
        std::fs::write(not_yet.join(Scratch::NOT_YET_LOCKED), b"").expect("should write");
        std::fs::write(&a_file, b"not a directory").expect("should write a file");
        #[cfg(unix)]
        let link = {
            let link = dir.join("retrace-log-a-link");
            std::os::unix::fs::symlink(&other_name, &link).expect("should make a link");
            link
        };

        let next = Scratch::new_in(&dir).expect("should make a directory");
        assert!(!left.exists(), "the leftover is gone, with what was in it");
        assert!(
            living.path.join(Scratch::IN_USE).is_file(),
            "the living one stays"
        );
        assert!(other_name.join(Scratch::IN_USE).is_file());
        assert!(no_lock.is_dir() && not_yet.join(Scratch::NOT_YET_LOCKED).is_file());
        assert!(a_file.is_file());
        #[cfg(unix)]
        assert!(
            link.is_symlink(),
            "a link of the name is not a directory of the name"
        );

        // once its process lets go of it, the living one's lock can be taken
        let was = living.path.clone();
        drop(living);
        assert!(!was.exists());
        drop(next);
        std::fs::remove_dir_all(dir).expect("should remove the directory");
    }

    #[test]
    fn a_log_on_this_machine_is_read_where_it_is_and_called_what_it_was_named() {
        let dir = scratch("unwritten-fetch");
        let log = testlog::demo_log(&dir, Some(1), true, true);
        // named by a path that is not the log's own full path
        let named = dir
            .join(".")
            .join(log.file_name().expect("the log has a name"));
        let fetched = fetch(&Source::Path(named.clone()), &dir, None).expect("should find it");
        assert_eq!(fetched.label, named.display().to_string());
        assert!(fetched.scratch.is_none(), "nothing was downloaded");
        assert!(fetch(&Source::Path(dir.join("no-such.pb.zst")), &dir, None).is_err());
        std::fs::remove_dir_all(dir).expect("should remove the directory");
    }

    #[test]
    fn a_command_with_no_log_on_this_machine_is_fetched_as_a_conversion_fetches_it() {
        // a directory in no checkout: no command has a log here
        let dir = scratch("unwritten-no-local-log");
        let fetches = || super::super::FETCHES.with(std::cell::Cell::get);
        let before = fetches();
        let error = fetch(&Source::TraceId(testlog::RUN_ID.to_owned()), &dir, None)
            .err()
            .expect("should have no log to read");
        // A test fetches nothing: it is told so, and what it would have fetched is counted.
        assert_eq!(fetches() - before, 1);
        assert!(
            format!("{error:#}").contains("a test fetches none"),
            "{error:#}"
        );
        std::fs::remove_dir_all(dir).expect("should remove the directory");
    }
}
