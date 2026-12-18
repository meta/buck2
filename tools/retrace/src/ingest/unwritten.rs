/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! The loaded build of an event log, put together where the log's rows are made.
//!
//! The rows of the trace are made as a conversion makes them. The row of an
//! action is then read, by the worker that made it, straight off the value it
//! was made as, into what the readers of a trace file make of the row's text
//! (`parse::ChunkOut::take_value`, `analyses::ValuesForAnalyses`): it is never
//! text that is read. The few rows that are not of actions are read from their
//! text (`InMemory::take_text`). The rows of the graph go as they are to the
//! second half of the loader of a graph file. So there is one way to make a row,
//! and one set of rules for what is kept of one, whether it is read from a file
//! or where it is made: only the text and the file between the two are left out.
//!
//! A conversion into a cache puts the build together this way while it writes
//! its file (`super::run_cached_keeping`): the tables of the trace that the file
//! keeps are those of the build, and a log's first open reads nothing back.
//! [`run`] reads a log in one pass and writes nothing: no conversion file, no
//! record of what each action ran and no lock in a cache, and no cache is looked
//! at. A log that it has to download goes to a directory of its own
//! ([`Scratch`]), which is removed once the log has been scanned.

use std::ops::Range;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::thread::JoinHandle;
use std::time::Instant;

use anyhow::Context as _;
use buck2_event_log::read::EventLogPathBuf;
use serde_json::Value;

use super::Local;
use super::Source;
use super::emit;
use super::scan;
use super::stamp;
use crate::analyses;
use crate::analyses::ChunkForAnalyses;
use crate::analyses::Extras;
use crate::analyses::ExtrasFromChunks;
use crate::analyses::ValuesForAnalyses;
use crate::conversion;
use crate::conversion::Writer;
use crate::graph::UnwrittenRows;
use crate::parse;
use crate::parse::ChunkOut;
use crate::parse::KeptRow;
use crate::types::F_NOT_RECIPE;
use crate::types::Trace;

/// What is to be made of the log beside the trace.
#[derive(Clone, Copy)]
pub(crate) struct Want<'a> {
    /// The per-action table that the analyses read (`analyses::Extras`). A conversion that
    /// is kept in a file reads it from there once the file is whole; made beside the rows,
    /// it would be held through the working out of the graph, where a conversion holds the
    /// most.
    pub(crate) table: bool,
    /// The dependency graph. Left out, the graph is still worked out as far as a
    /// conversion refuses or warns of it, and as far as a conversion file keeps it.
    pub(crate) graph: bool,
    /// The exact name of an action whose whole row is kept as text, to be read again
    /// later, where the rows go to no file. No other row can be.
    pub(crate) keep: Option<&'a str>,
    /// The most threads that make and read rows; 0 leaves it to the machine.
    pub(crate) threads: usize,
    /// The most rows a thread makes and reads at a time, where that is fewer than the
    /// usual number; 0 for the usual number.
    pub(crate) chunk_rows: usize,
    /// The limit on the size of an input; 0 for none. One pass holds the log to it. A
    /// conversion that is found is held to it by the length of its rows, before its
    /// tables are read.
    pub(crate) max_input_bytes: u64,
    /// Told `true` once a conversion that was kept of the log is found and is about to be
    /// read: nothing is converted from then on. Told `false` if that conversion cannot be
    /// read after all, and the log is converted. Not told of a log with no conversion.
    pub(crate) found: Option<&'a (dyn Fn(bool) + Sync)>,
}

impl Want<'_> {
    /// Nothing but the trace: no table, no graph, no row kept as text.
    pub(crate) const TRACE_ALONE: Self = Want {
        table: false,
        graph: false,
        keep: None,
        threads: 0,
        chunk_rows: 0,
        max_input_bytes: 0,
        found: None,
    };
}

/// A build as it was put together where its rows were made.
pub(crate) struct Built {
    pub(crate) trace: Trace,
    /// The table, where it was wanted and the rows went to no file.
    pub(crate) table: Option<Extras>,
    /// The graph's rows, where the log holds a graph, and the graph was wanted or the rows
    /// went to a file.
    pub(crate) graph: Option<UnwrittenRows>,
    /// The graph's rows as the text that a graph file of them holds. Empty where the log
    /// holds no graph.
    #[cfg(test)]
    pub(crate) graph_text: Vec<u8>,
}

/// What one pass over an event log made.
pub(crate) struct Unwritten {
    pub(crate) build: Built,
    pub(crate) status_lines: Vec<String>,
    pub(crate) warnings: Vec<String>,
}

/// Reads the log that `source` names, in one pass. `from` is where the search for the
/// checkout's own logs starts, and `phases` keeps the build's phases as rows.
///
/// Unless `want`'s limit on the size of an input is 0, a log of more bytes than that is
/// refused. The log is all that the limit is held against: the rows are never text, so
/// they have no size to hold to it.
pub(crate) fn run(
    source: &Source,
    from: &Path,
    phases: bool,
    want: Want<'_>,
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
    parse::check_input_bytes(&label, bytes, want.max_input_bytes)?;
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
    let mut memory = InMemory::new(&label, want);
    let summary = emit::emit_with_execution(scanned, &mut memory, phases, &capture, None, cancel)?;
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
    let (build, _no_file) = memory.into_built()?;
    Ok(Unwritten {
        build,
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

/// Rows of actions and phases as they are read where they are made.
pub(super) struct ChunkRead {
    chunk: ChunkOut,
    /// What the per-action table keeps of the rows, where the table is made beside them.
    for_table: Option<ChunkForAnalyses>,
    /// The same as a conversion file keeps it, where the rows go to one.
    for_the_file: Option<Vec<u8>>,
    /// The rows to keep as text, each with its place among the chunk's action rows.
    kept: Vec<(u32, Vec<u8>)>,
}

impl Want<'_> {
    /// Reads `rows`, rows of actions and phases, each straight off the value it was made
    /// as and then dropped. A row that goes to a file comes with the place of its line in
    /// the text that these rows were rendered into, and any other with an empty place.
    /// Of those, only a row that is to be kept becomes text: the line it is in a trace
    /// file. For rows that go `to_a_file`, what the per-action table keeps of them is
    /// made ready for the file, and not kept as it is: less the rows that the trace drops,
    /// which a reader of the file meets as text among the rows that are not rows of
    /// actions, and counts there. This is the work of the thread that makes the rows.
    pub(super) fn read(
        &self,
        rows: impl Iterator<Item = anyhow::Result<(Value, Range<usize>)>>,
        to_a_file: bool,
    ) -> anyhow::Result<ChunkRead> {
        let mut chunk = ChunkOut::new();
        let mut for_table = (self.table || to_a_file).then(ValuesForAnalyses::default);
        let mut kept = Vec::new();
        for row in rows {
            let (row, line) = row?;
            let taken = chunk.take_value(&row, line.start as u64, line.len());
            if let Some(for_table) = &mut for_table
                && (taken || !to_a_file)
            {
                for_table.take(&row, taken);
            }
            if taken
                && let (Some(name), Some(act)) = (self.keep, chunk.acts().last())
                && act.flags & F_NOT_RECIPE == 0
                && chunk.name(act) == name
            {
                let mut line = serde_json::to_vec(&row)?;
                line.extend_from_slice(emit::ROW_SEPARATOR);
                kept.push((chunk.acts().len() as u32 - 1, line));
            }
        }
        let for_table = for_table.map(ValuesForAnalyses::finish);
        let for_the_file = match &for_table {
            Some(for_table) if to_a_file => Some(conversion::chunk_bytes(for_table)?),
            _ => None,
        };
        Ok(ChunkRead {
            chunk,
            for_table: for_table.filter(|_| !to_a_file),
            for_the_file,
            kept,
        })
    }
}

/// The build as it is put together while its rows are made, and the conversion file that
/// the rows are written to on the way, where there is one.
pub(super) struct InMemory<'a> {
    label: &'a str,
    want: Want<'a>,
    /// The file, until its rows have ended.
    file: Option<Writer>,
    to_a_file: bool,
    started: Instant,
    rows: parse::RowsRead,
    table: Option<ExtrasFromChunks>,
    kept: Vec<KeptRow>,
    made: Option<Made>,
    graph: Option<UnwrittenRows>,
    #[cfg(test)]
    graph_text: Vec<u8>,
}

/// The trace, once the last row is taken.
enum Made {
    /// By the caller, there and then, with its table where that was wanted.
    Here(Box<(Trace, Option<Extras>)>),
    /// By a thread of its own, which is waited for: it writes the trace's tables to the
    /// file, and gives the file back. The flag tells it to give up.
    Apart(JoinHandle<anyhow::Result<(Trace, Writer)>>, Arc<AtomicBool>),
}

impl<'a> InMemory<'a> {
    /// A build whose rows go to no file. `label` is what the trace is called where the
    /// path of a file would stand.
    pub(super) fn new(label: &'a str, want: Want<'a>) -> Self {
        Self::with(None, label, want)
    }

    /// A build whose rows go to `file` as they are made. `label` is what the trace is
    /// called: the path of the file once it is published.
    pub(super) fn beside(file: Writer, label: &'a str, want: Want<'a>) -> Self {
        Self::with(Some(file), label, want)
    }

    fn with(file: Option<Writer>, label: &'a str, want: Want<'a>) -> Self {
        Self {
            label,
            want,
            to_a_file: file.is_some(),
            file,
            started: Instant::now(),
            rows: parse::RowsRead::default(),
            table: None,
            kept: Vec::new(),
            made: None,
            graph: None,
            #[cfg(test)]
            graph_text: Vec::new(),
        }
    }

    /// Whether the rows go to a file as they are made.
    pub(super) fn to_a_file(&self) -> bool {
        self.to_a_file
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
        let beside_the_rows = self.want.table && !self.to_a_file;
        self.table = beside_the_rows.then(|| ExtrasFromChunks::new(actions));
    }

    /// Takes the rows of actions and phases that follow those taken so far. `text` is
    /// what they were rendered into for a file: it goes to the file, and each row's place
    /// in it becomes the row's place among the file's rows.
    pub(super) fn take(&mut self, mut read: ChunkRead, text: &[u8]) -> anyhow::Result<()> {
        if let Some(file) = &mut self.file {
            read.chunk.begins_at(file.rows(text)?);
            if let Some(chunk) = &read.for_the_file {
                file.table_chunk(chunk)?;
            }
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
        self.rows.take(&[], 0, vec![read.chunk]);
        Ok(())
    }

    /// Takes `text`, the rows of a trace that are not of actions or phases: those that
    /// come before them (the header of the run and its command profile) or those that come
    /// after (the counters and the footer of the run). They go to the file as they are, and
    /// are read as text, as the readers of a trace file read them, which is what their
    /// limits are held against.
    pub(super) fn take_text(&mut self, text: &[u8]) -> anyhow::Result<()> {
        if let Some(file) = &mut self.file {
            file.rows(text)?;
        }
        if let Some(table) = &mut self.table {
            table.take(analyses::chunk_for_analyses(text));
        }
        self.rows.take(text, 0, vec![parse::rows_of(text)]);
        Ok(())
    }

    /// The last row is taken: the trace and its table are made of the rows.
    ///
    /// Rows that went to no file are put together here, by the caller, which `check` can
    /// stop, before the graph is worked out. One pass holds the most memory about here,
    /// and would hold more with the graph's tables growing beside the trace's.
    ///
    /// Rows that went to a file are put together by a thread of its own while the graph
    /// is worked out: a conversion into a file holds the most memory as its first rows
    /// are made. The same thread then writes the table's chunks and the trace's tables to
    /// the file, which nothing else writes to until the graph is worked out.
    /// [`Self::into_built`] waits for that thread. Where the emission is stopped or fails,
    /// the thread is told to give up and is waited for as this is dropped: the file is the
    /// thread's until then, and is gone once the thread is.
    pub(super) fn rows_end(
        &mut self,
        check: &dyn Fn() -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let rows = std::mem::take(&mut self.rows);
        let kept = std::mem::take(&mut self.kept);
        let table = self.table.take();
        let made_ms = self.started.elapsed().as_millis();
        let Some(mut file) = self.file.take() else {
            let trace = parse::trace_of_unwritten_rows(self.label, rows, kept, made_ms, check)?;
            let table = table.map(|table| table.finish(&trace));
            self.made = Some(Made::Here(Box::new((trace, table))));
            return Ok(());
        };
        let label = self.label.to_owned();
        let give_up = Arc::new(AtomicBool::new(false));
        let told = give_up.clone();
        let apart = std::thread::Builder::new().name("retrace-trace".to_owned());
        let making = apart.spawn(move || {
            let go_on = || super::check_cancel(Some(&told));
            let mut trace = parse::trace_of_unwritten_rows(&label, rows, kept, made_ms, &go_on)?;
            // Each name was allocated by the thread that read its row, among all that the
            // row was made of. With that gone, the name is left alone in memory that
            // cannot be given back while the name is there: 1.2 GiB for a build of four
            // million actions, for as long as the build is kept. So the names are copied
            // to memory of their own, all of them before the first of the old ones is
            // freed: a copy made after that would only take the place another name has
            // just left. One pass is over soon after its build is whole, and makes none.
            trace.names = trace
                .names
                .iter()
                .map(|name| String::from(name.as_str()))
                .collect();
            go_on()?;
            file.trace(&trace)?;
            Ok((trace, file))
        })?;
        self.made = Some(Made::Apart(making, give_up));
        Ok(())
    }

    /// Where the graph's rows go: to the loader, if the graph is wanted or is kept in a
    /// file.
    pub(super) fn graph(&mut self) -> emit::GraphRowsTo<'_> {
        let wanted = self.want.graph || self.to_a_file;
        emit::GraphRowsTo {
            memory: wanted.then_some((self.label, &mut self.graph)),
            #[cfg(test)]
            text: Some(&mut self.graph_text),
        }
    }

    /// The build, once the emission that filled this has ended, and the file that its rows
    /// went to, where they went to one: the file then has the tables of its trace, and is
    /// still without those of its graph.
    pub(super) fn into_built(mut self) -> anyhow::Result<(Built, Option<Writer>)> {
        let made = self
            .made
            .take()
            .context("the rows of the trace were not read to their end")?;
        let (trace, table, file) = match made {
            Made::Here(made) => {
                let (trace, table) = *made;
                (trace, table, None)
            }
            Made::Apart(making, _) => {
                let (trace, file) = making.join().map_err(|_| {
                    anyhow::anyhow!("the thread that put the trace together panicked")
                })??;
                (trace, None, Some(file))
            }
        };
        let built = Built {
            trace,
            table,
            graph: self.graph.take(),
            #[cfg(test)]
            graph_text: std::mem::take(&mut self.graph_text),
        };
        Ok((built, file))
    }
}

impl Drop for InMemory<'_> {
    /// A build that is given up, by a refusal or a stop, leaves no thread behind with its
    /// file: the staging file is removed before whoever converts the log lets go of its
    /// lock, and before the program can end with the file half written.
    fn drop(&mut self) {
        if let Some(Made::Apart(making, give_up)) = self.made.take() {
            give_up.store(true, Ordering::Relaxed);
            drop(making.join());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;
    use std::time::SystemTime;

    use super::super::Fetch;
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
            (
                "test_command_log_without",
                vec![testlog::test_command_log_without(
                    &room(),
                    testlog::TestCommand::default(),
                    testlog::Without {
                        reported_path: true,
                        reports: true,
                    },
                )],
            ),
            (
                "test_command_log",
                vec![
                    testlog::test_command_log(&room(), testlog::TestCommand::default()),
                    testlog::test_command_log(
                        &room(),
                        testlog::TestCommand {
                            actions: true,
                            torn: true,
                        },
                    ),
                ],
            ),
            (
                "memory_pressure_log",
                vec![testlog::memory_pressure_log(&room())],
            ),
            (
                "command_steps_log",
                vec![
                    testlog::command_steps_log(&room(), testlog::CommandSteps::Waited),
                    testlog::command_steps_log(&room(), testlog::CommandSteps::Installed),
                    testlog::command_steps_log(&room(), testlog::CommandSteps::SetUp),
                ],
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
        let (dir, _scratch) = crate::scratch_dir();
        let read: Vec<&str> = fixtures(&dir).into_iter().map(|(name, _)| name).collect();
        for name in &written {
            assert!(
                read.contains(name),
                "{name} writes a log that is not read both ways"
            );
        }
    }

    /// What a load gave, with what may differ between one pass and a cache put aside.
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

    /// What a load gave that only the file of a conversion has, and one pass has no like
    /// of.
    #[derive(Debug, Default, PartialEq)]
    struct OfFiles {
        /// The trace, the graph and the table with nothing put aside but how long things
        /// took: each row's place among the file's rows is here, and what the trace says
        /// of the record of what each action ran.
        whole: String,
        /// Every action's whole row, read again by its place.
        rows: Vec<u8>,
    }

    /// How a fixture is loaded.
    #[derive(Clone, Copy)]
    enum By<'a> {
        OnePass,
        /// By way of a cache of the log's own, which this names: the log is converted into
        /// it, unless its conversion is found there.
        Cache(&'a str),
        /// From the file that a conversion into the cache of this name wrote, by its path.
        Files(&'a str),
    }

    /// A load of a fixture.
    struct Load {
        gave: Gave,
        of_files: OfFiles,
        /// The load found the log's conversion in the cache, and read its file.
        found: bool,
    }

    const BUILD: &str = "<the build>";
    const STORE_WAS_WRITTEN: &str = "recorded command/output evidence";
    const REUSED: &str = "retrace: reusing cached conversion";

    /// Every action's whole row, read again by its place: of a trace whose rows are in a
    /// file, all of them one after another in the order of the actions.
    fn rows_again(trace: &Trace) -> Vec<u8> {
        use std::io::Read as _;
        use std::io::Seek as _;
        let mut rows = Vec::new();
        if trace.rows_are_in_a_file() {
            let mut reader = trace.source_reader().expect("should read the rows again");
            for act in &trace.acts {
                let from = rows.len();
                rows.resize(from + act.len as usize, 0);
                reader
                    .seek(std::io::SeekFrom::Start(act.off))
                    .expect("should find the row");
                reader
                    .read_exact(&mut rows[from..])
                    .expect("should read the row");
            }
        }
        rows
    }

    /// The table, printed, less how long it took to read.
    fn printed_table(table: &Extras) -> String {
        format!(
            "{:#?}",
            (
                &table.args,
                &table.srcs,
                &table.labels,
                &table.ty,
                &table.meta,
                table.unmatched,
                table.rejected_fields,
                &table.source_error,
            )
        )
    }

    /// The cache called `tag` that `log` alone is converted into, with its phases or without.
    fn cache_of(log: &Path, tag: &str, phases: bool) -> PathBuf {
        let name = log
            .file_name()
            .expect("the log has a name")
            .to_string_lossy();
        log.with_file_name(format!("cache-{tag}-{phases}-of-{name}"))
    }

    /// Loads `log`, by one of the three ways, with the table and the graph of the log.
    fn loaded(log: &Path, dir: &Path, by: By<'_>, phases: bool, limits: &LoadOpts) -> Load {
        loaded_with(log, dir, by, phases, limits, GraphFrom::Beside)
    }

    /// Loads `log`. The name of the build's file, or of the log where there is none, is
    /// replaced by [`BUILD`].
    fn loaded_with(
        log: &Path,
        dir: &Path,
        by: By<'_>,
        phases: bool,
        limits: &LoadOpts,
        graph: GraphFrom,
    ) -> Load {
        let source = Source::Path(log.to_owned());
        let cache = match by {
            By::OnePass => cache_of(log, "of-no-use", phases),
            By::Cache(tag) | By::Files(tag) => cache_of(log, tag, phases),
        };
        // the files of the cache, longest name first
        let files = || {
            let mut files: Vec<String> = std::fs::read_dir(&cache)
                .map(|entries| {
                    entries
                        .filter_map(|entry| Some(entry.ok()?.path().display().to_string()))
                        .collect()
                })
                .unwrap_or_default();
            files.sort_by_key(|file| std::cmp::Reverse(file.len()));
            files
        };
        let conversion_file = files().into_iter().find(|file| file.ends_with(".retrace"));
        let request = loading::Request {
            input: match by {
                By::OnePass => Input::LogInOnePass {
                    source: &source,
                    from: dir,
                    phases,
                    keep: None,
                },
                By::Cache(_) => Input::Log {
                    source: &source,
                    from: dir,
                    cache: &cache,
                    phases,
                    cache_limit: None,
                    fetch: Fetch::Allowed,
                },
                By::Files(_) => Input::Trace(
                    conversion_file
                        .as_deref()
                        .expect("a conversion was written"),
                ),
            },
            graph,
            extras: true,
            run: None,
            repair_cycles: false,
            limits,
            cancel: None,
            found: None,
        };
        let mut notes = Vec::new();
        let result = loading::load(&request, &mut |note| notes.push(note));
        let mut places = files();
        places.push(log.display().to_string());
        let plain = |text: &str| {
            places.iter().fold(text.to_owned(), |text, place| {
                // also as JSON and `{:?}` write it, with each `\` of a Windows path doubled
                let quoted = format!("{place:?}");
                text.replace(&quoted[1..quoted.len() - 1], BUILD)
                    .replace(place, BUILD)
            })
        };
        let found = notes
            .iter()
            .any(|note| matches!(note, Note::Status(line) if line.starts_with(REUSED)));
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
                let gave = Gave {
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
                return Load {
                    gave,
                    of_files: OfFiles::default(),
                    found,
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

        // What may differ between any two loads: how long it took. The open file that the
        // rows are read again from is put aside once they have been.
        let rows = rows_again(&trace);
        trace.source = TraceSource::kept(Vec::new());
        (trace.parse_ms, trace.index_ms) = (0, 0);
        if let Some(graph) = &mut graph {
            graph.load_ms = 0;
            // what a test build keeps of the rows as they were read is not kept in a file
            graph.rows = crate::graph::Rows::default();
            (graph.succ_off, graph.succs) = (Vec::new(), Vec::new());
        }
        let whole = plain(&format!(
            "{trace:#?}\n{graph:#?}\n{}",
            printed_table(&extras)
        ));

        // What may differ between one pass and a cache besides: where the rows can be read
        // again, and the record of what each action ran, which one pass does not make.
        trace.path = BUILD.to_owned();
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
        }
        let gave = Gave {
            refused: None,
            notes,
            run,
            // a graph that was left out says why in the trace, by the name of its file
            trace: plain(&format!("{trace:#?}")),
            graph,
            table: printed_table(&extras),
            json,
            stats,
        };
        Load {
            gave,
            of_files: OfFiles { whole, rows },
            found,
        }
    }

    /// The first lines in which the two differ, as they are printed.
    fn first_difference<T: std::fmt::Debug>(one: &T, other: &T) -> String {
        let (one, other) = (format!("{one:#?}"), format!("{other:#?}"));
        let unescaped = |text: &str| text.replace("\\n", "\n");
        let (one, other) = (unescaped(&one), unescaped(&other));
        let (mut one, mut other) = (one.lines(), other.lines());
        let mut before = Vec::new();
        loop {
            match (one.next(), other.next()) {
                (Some(a), Some(b)) if a == b => before.push(a),
                (a, b) => {
                    let context = before[before.len().saturating_sub(4)..].join("\n");
                    let one: Vec<&str> = a.into_iter().chain(one.take(6)).collect();
                    let other: Vec<&str> = b.into_iter().chain(other.take(6)).collect();
                    return format!(
                        "{context}\n--- the one:\n{}\n--- the other:\n{}",
                        one.join("\n"),
                        other.join("\n")
                    );
                }
            }
        }
    }

    #[test]
    fn every_fixture_gives_the_same_build_handed_over_read_from_its_file_and_in_one_pass() {
        let (dir, _scratch) = crate::scratch_dir();
        let usual = LoadOpts::default();
        // every row a piece of its own, and no thread but the caller's
        let row_by_row = LoadOpts {
            threads: 1,
            chunk_rows: 1,
            ..LoadOpts::default()
        };
        // every row a piece of its own, made by workers
        let small_pieces = LoadOpts {
            threads: 3,
            chunk_rows: 1,
            ..LoadOpts::default()
        };
        // A size for the pieces that is far over the usual one is the usual one: nothing of
        // that size is ever asked for.
        let huge_pieces = LoadOpts {
            threads: 1,
            chunk_rows: usize::MAX,
            ..LoadOpts::default()
        };
        // the usual pieces, by three workers
        let three_workers = LoadOpts {
            threads: 3,
            ..LoadOpts::default()
        };
        let (mut loaded_whole, mut refused, mut found_again) = (0, 0, 0);
        for (name, logs) in fixtures(&dir) {
            for (nth, log) in logs.iter().enumerate() {
                for phases in [false, true] {
                    let which = format!("{name} #{nth}, phases {phases}");
                    // The first open converts the log, and gives the build as the
                    // conversion has it in memory.
                    let first = loaded(log, &dir, By::Cache("first"), phases, &usual);
                    assert!(!first.found, "{which}: nothing was converted before");
                    // The second finds the conversion, where one is kept for a second
                    // open, and reads its file: the tables of the trace and of the graph,
                    // and the per-action table from its chunks.
                    let again = loaded(log, &dir, By::Cache("first"), phases, &usual);
                    assert!(
                        again.gave == first.gave,
                        "{which}: the first open and the second differ, first here:\n{}",
                        first_difference(&first.gave, &again.gave)
                    );
                    assert!(
                        again.of_files == first.of_files,
                        "{which}: the first open and the second differ in what only the \
                         file has, first here:\n{}",
                        first_difference(&first.of_files, &again.of_files)
                    );
                    found_again += usize::from(again.found);
                    // The file gives the same read by its path, which is how it is read
                    // whether or not the conversion is kept for a second open. What is
                    // said of the conversion is not said again of its file.
                    if first.gave.refused.is_none() {
                        let files = loaded(log, &dir, By::Files("first"), phases, &usual);
                        let said_of_the_conversion = Gave {
                            notes: Vec::new(),
                            ..first.gave
                        };
                        let said_of_the_files = Gave {
                            notes: Vec::new(),
                            ..files.gave
                        };
                        assert!(
                            said_of_the_files == said_of_the_conversion,
                            "{which}: the first open and the file differ, first here:\n{}",
                            first_difference(&said_of_the_conversion, &said_of_the_files)
                        );
                        assert!(
                            files.of_files == first.of_files,
                            "{which}: the first open and the file differ in what only \
                             the file has, first here:\n{}",
                            first_difference(&first.of_files, &files.of_files)
                        );
                    }
                    // a first open whose every row is a piece of its own
                    let first = loaded(log, &dir, By::Cache("pieces"), phases, &small_pieces);
                    assert!(
                        !first.found,
                        "{which}: nothing was converted in pieces before"
                    );
                    assert!(
                        first.gave == again.gave && first.of_files == again.of_files,
                        "{which}: a first open in small pieces and the file differ, first \
                         here:\n{}\n{}",
                        first_difference(&first.gave, &again.gave),
                        first_difference(&first.of_files, &again.of_files)
                    );
                    for (how, limits) in [
                        ("as usual", &usual),
                        ("row by row", &row_by_row),
                        ("in small pieces", &small_pieces),
                        ("in pieces of a huge size", &huge_pieces),
                        ("by three workers", &three_workers),
                    ] {
                        let once = loaded(log, &dir, By::OnePass, phases, limits);
                        assert!(
                            once.gave == first.gave,
                            "{which}, {how}: one pass and the cache differ, first here:\n{}",
                            first_difference(&once.gave, &first.gave)
                        );
                    }
                    // With no graph asked for, the graph is still worked out as far as a
                    // conversion refuses it or warns of it.
                    let no_graph =
                        |by| loaded_with(log, &dir, by, phases, &usual, GraphFrom::Nowhere).gave;
                    let first = no_graph(By::Cache("no-graph"));
                    let again = no_graph(By::Cache("no-graph"));
                    let once = no_graph(By::OnePass);
                    assert!(
                        again == first,
                        "{which}, no graph asked for: the first open and the second differ, \
                         first here:\n{}",
                        first_difference(&first, &again)
                    );
                    assert!(
                        once == first,
                        "{which}, no graph asked for: one pass and the cache differ, first \
                         here:\n{}",
                        first_difference(&once, &first)
                    );
                    assert!(once.graph.is_none());
                    match first.refused {
                        Some(_) => refused += 1,
                        None => loaded_whole += 1,
                    }
                }
            }
        }
        // The fixtures are of both kinds, so both a build and a refusal were held equal,
        // and most conversions are kept: those were read from their file the second time.
        assert!(loaded_whole >= 40, "only {loaded_whole} loaded");
        assert!(refused >= 2, "only {refused} were refused");
        assert!(found_again >= 30, "only {found_again} were found again");
    }

    /// The row of an action or a phase that `line` of a trace's text holds, as a value.
    fn action_row(line: &[u8]) -> Option<Value> {
        let line = line.trim_ascii();
        let row: Value = serde_json::from_slice(line.strip_suffix(b",").unwrap_or(line)).ok()?;
        (row["ph"] == "X").then_some(row)
    }

    /// What the readers of a trace file make of `text`, and what one pass makes of the same
    /// rows given to it `lines` lines at a time: each a trace and its table, printed with
    /// what tells a file from kept rows put aside. One pass is given what a conversion
    /// gives it: the row of an action or a phase as a value, and any other line as text.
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
            ..Want::TRACE_ALONE
        };
        let mut memory = InMemory::new(BUILD, want);
        memory.expect(actions);
        let rows: Vec<&[u8]> = text.split_inclusive(|byte| *byte == b'\n').collect();
        for piece in rows.chunks(lines) {
            // the rows of actions that follow one another are read together
            let mut values = Vec::new();
            let read_values = |values: &mut Vec<Value>, memory: &mut InMemory<'_>| {
                if !values.is_empty() {
                    let read = want.read(values.drain(..).map(|row| Ok((row, 0..0))), false);
                    let read = read.expect("should read the rows");
                    memory.take(read, &[]).expect("should take the rows");
                }
            };
            for line in piece {
                match action_row(line) {
                    Some(row) => values.push(row),
                    None => {
                        read_values(&mut values, &mut memory);
                        memory.take_text(line).expect("should take the line");
                    }
                }
            }
            read_values(&mut values, &mut memory);
        }
        memory.rows_end(&|| Ok(())).expect("should make the trace");
        let (built, _no_file) = memory.into_built().expect("the trace was made");
        [
            from_file,
            printed(built.trace, built.table.expect("the table was asked for")),
        ]
    }

    #[test]
    fn rows_read_in_pieces_are_the_rows_that_the_file_of_them_gives() {
        let (dir, _scratch) = crate::scratch_dir();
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
        // is not UTF-8, one whose arguments have to be repaired for the table, one whose
        // time and arguments have to be repaired for the trace too, one that the trace
        // drops for want of a duration, one whose name is no name, and one that is not a
        // row.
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
            r#"{"ph":"X","cat":"recipe","name":"f (odd)","ts":1450.0,"dur":10,"pid":1,"tid":0,"args":{"target":"//x:f","src":"local","exit":"none","kind":7,"maxrss":"much","re":{"submit_us":"soon"}}},"#.to_owned(),
            r#"{"ph":"X","cat":"recipe","name":"g (short)","ts":1460,"pid":1,"tid":0,"args":{"target":"//x:g","src":"local","cpu_us":7}},"#.to_owned(),
            r#"{"ph":"X","cat":"recipe","name":7,"ts":1470,"dur":10,"pid":1,"tid":0,"args":{"target":"//x:h","src":"local"}},"#.to_owned(),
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
    }

    /// How long the rows are that a conversion of `log` into a cache of its own writes.
    fn converted_rows_bytes(log: &Path, dir: &Path) -> u64 {
        let cache = dir.join("converted");
        let out = super::super::run(&Source::Path(log.to_owned()), &cache, dir, false)
            .expect("should convert the log");
        out.file().rows_bytes()
    }

    #[test]
    fn a_limit_on_input_is_held_against_the_log_and_not_against_its_rows() {
        let (dir, _scratch) = crate::scratch_dir();
        let log = testlog::many_actions_log(&dir);
        let log_bytes = std::fs::metadata(&log).expect("should read the log").len();
        let trace_bytes = converted_rows_bytes(&log, &dir);
        // the case that matters: a limit that the log is under and its rows are over
        assert!(log_bytes + 1 < trace_bytes, "{log_bytes} and {trace_bytes}");
        let both_ways = |limit: u64| {
            let limits = LoadOpts {
                max_input_bytes: limit,
                ..LoadOpts::default()
            };
            [By::Cache("kept"), By::OnePass]
                .map(|by| loaded_with(&log, &dir, by, false, &limits, GraphFrom::Nowhere).gave)
        };

        // the size of the converted rows lets the build through both ways, the same
        let [cached, once] = both_ways(trace_bytes);
        assert_eq!(cached.refused, None);
        assert!(once == cached, "{}", first_difference(&once, &cached));

        // A limit just over the log refuses the converted rows, text that is over it. One
        // pass has no such text, its rows are never text: it gives the build.
        let limit = log_bytes + 1;
        let [refused, once] = both_ways(limit);
        assert_eq!(
            refused.refused.expect("the rows are over the limit"),
            format!(
                "{BUILD}: the rows of this conversion are {trace_bytes} bytes, over the {limit} \
                 byte input cap; pass --max-input-bytes=N (0 = uncapped) if this is really the \
                 file you mean"
            )
        );
        assert!(once == cached, "{}", first_difference(&once, &cached));

        // a log that is itself over the limit is refused before it is read, by its size
        let [_, once] = both_ways(log_bytes - 1);
        let once = once.refused.expect("the log is over the limit");
        assert!(
            once.starts_with(&format!("{BUILD} is {log_bytes} bytes, over the")),
            "{once}"
        );
    }

    #[test]
    fn the_first_open_holds_the_rows_it_writes_to_the_limit_on_input_as_a_later_open_does() {
        let (dir, _scratch) = crate::scratch_dir();
        let room = |name: &str| {
            let room = dir.join(name);
            std::fs::create_dir_all(&room).expect("should make a directory for a log");
            room
        };
        // a log whose graph is small beside its rows, and one whose graph is the larger:
        // each of its actions depends on the forty before it
        let logs = [
            testlog::many_actions_log(&room("few-edges")),
            testlog::many_actions_log(&room("many-edges")),
        ];
        testlog::rewrite_action_ends(&logs[1], |span, action| {
            action.graph_producers = Some(buck2_data::ActionGraphProducers {
                span_ids: (100..span).rev().take(40).collect(),
                ..Default::default()
            });
        });
        let (mut refused, mut whole) = (0, 0);
        for log in &logs {
            // Converted with no limit, and kept: the length of its rows is what a limit is
            // held against, by the open that writes them and by any after it.
            let any_size = LoadOpts {
                max_input_bytes: 0,
                ..LoadOpts::default()
            };
            let kept = loaded(log, &dir, By::Cache("kept"), false, &any_size);
            assert_eq!(kept.gave.refused, None);
            let rows_bytes = converted_rows_bytes(log, &room("sized"));
            for (nth, limit) in [rows_bytes - 1, rows_bytes].into_iter().enumerate() {
                let limits = LoadOpts {
                    max_input_bytes: limit,
                    ..LoadOpts::default()
                };
                let first = loaded(
                    log,
                    &dir,
                    By::Cache(&format!("first-{nth}")),
                    false,
                    &limits,
                );
                let later = loaded(log, &dir, By::Cache("kept"), false, &limits);
                assert!(!first.found && later.found, "limit {limit}");
                assert!(
                    first.gave == later.gave,
                    "limit {limit}: the first open and a later one differ, first here:\n{}",
                    first_difference(&first.gave, &later.gave)
                );
                let over = |note: &Note| matches!(note, Note::Warning(said) if said.contains("byte input cap"));
                match &first.gave {
                    Gave {
                        refused: Some(why), ..
                    } => {
                        assert!(why.contains("byte input cap"), "{why}");
                        refused += 1;
                    }
                    // the graph has no text, and is of any size
                    Gave { graph, notes, .. } => {
                        assert!(graph.is_some() && !notes.iter().any(over), "{notes:?}");
                        whole += 1;
                    }
                }
            }
        }
        // rows over the limit refuse the build, and rows that are just under it do not
        assert_eq!((refused, whole), (2, 2));
    }

    #[test]
    fn a_conversion_keeps_the_build_that_its_file_gives_however_its_rows_are_made() {
        let (dir, _scratch) = crate::scratch_dir();
        // more rows than a job holds
        let source = Source::Path(testlog::many_actions_log(&dir));
        let printed = |build: conversion::Build| {
            let conversion::Build {
                mut trace,
                graph,
                table,
            } = build;
            let rows = rows_again(&trace);
            trace.source = TraceSource::kept(Vec::new());
            (trace.parse_ms, trace.index_ms) = (0, 0);
            let mut graph = graph.expect("the log holds a graph");
            graph.load_ms = 0;
            // what a test build keeps of the rows as they were read is not kept in a file
            graph.rows = crate::graph::Rows::default();
            (graph.succ_off, graph.succs) = (Vec::new(), Vec::new());
            let table = table.expect("the table was asked for");
            (
                format!("{trace:#?}\n{graph:#?}\n{}", printed_table(&table)),
                rows,
            )
        };
        let mut written = None;
        // by the caller alone and by workers, a row at a time and in the usual jobs
        for (nth, (threads, chunk_rows)) in [(1, 1), (1, 0), (3, 1), (3, 7), (0, 0)]
            .into_iter()
            .enumerate()
        {
            let which = format!("{threads} threads, {chunk_rows} rows to a job");
            let want = Want {
                table: true,
                graph: true,
                threads,
                chunk_rows,
                ..Want::TRACE_ALONE
            };
            let cache = dir.join(format!("cache-{nth}"));
            let convert = || {
                let fetch = Fetch::Allowed;
                let (out, build) = super::super::run_cached_keeping(
                    &source, &cache, &dir, false, fetch, want, None,
                )
                .expect("should open the log");
                (out, build.expect("should read the build"))
            };
            let (out, built) = convert();
            assert!(!out.status_lines[0].starts_with(REUSED), "{which}");
            let kept = printed(built);

            // The file holds the same rows, the same record of what each action ran and
            // the same graph however the rows were made. The table's chunks are as the
            // rows were made, so their bytes are not: what they give is held below.
            let file = out.file();
            let parts = (
                file.rows_text().expect("should read the rows"),
                file.store_bytes(),
                out.graph_text.clone().expect("the log holds a graph"),
            );
            testlog::assert_same(&mut written, parts, &which);
            // and it gives the build that was handed over, each row at the place it was
            // given
            let read = printed(file.build(true, true, &|| false).expect("should read it"));
            assert!(!read.1.is_empty(), "{which}: the rows were read again");
            assert!(
                kept == read,
                "{which}: the build that was handed over and the file differ, first here:\n{}",
                first_difference(&kept, &read)
            );

            // a conversion that is found gives the same build
            let (again, found) = convert();
            assert!(again.status_lines[0].starts_with(REUSED), "{which}");
            let found = printed(found);
            assert!(
                kept == found,
                "{which}: the build that was handed over and the one found differ, first \
                 here:\n{}",
                first_difference(&kept, &found)
            );
        }
    }

    #[test]
    fn a_trace_that_cannot_be_put_together_is_refused_and_nothing_is_kept_of_it() {
        let (dir, _scratch) = crate::scratch_dir();
        // A thousand actions that each ran for a year: more time than the arithmetic of a
        // trace holds. The rows are made of them all the same, and no trace is made of
        // the rows, so there are no tables for a file to keep.
        let log = testlog::many_actions_log(&dir);
        testlog::rewrite_events(&log, |event| {
            if let Some(buck2_data::buck_event::Data::SpanEnd(end)) = &mut event.data
                && let Some(buck2_data::span_end_event::Data::ActionExecution(_)) = &end.data
            {
                end.duration = Some(testlog::dur(parse::MAX_DURATION_US));
            }
        });
        let usual = LoadOpts::default();
        let why = "aggregate action durations exceed the supported arithmetic range";
        let first = loaded(&log, &dir, By::Cache("first"), false, &usual);
        assert_eq!(first.gave.refused.as_deref(), Some(why));
        // Nothing is left of the conversion but the lock it was made under: the next open
        // converts the log again, and refuses it the same way.
        let left: Vec<String> = std::fs::read_dir(cache_of(&log, "first", false))
            .expect("should list the cache")
            .map(|entry| entry.expect("should read the entry").file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .collect();
        assert!(
            left.len() == 1 && left[0].ends_with("-ingest.lock"),
            "{left:?}"
        );
        let again = loaded(&log, &dir, By::Cache("first"), false, &usual);
        assert!(!first.found && !again.found);
        assert!(
            again.gave == first.gave,
            "{}",
            first_difference(&first.gave, &again.gave)
        );
        // one pass refuses with the same words
        let once = loaded(&log, &dir, By::OnePass, false, &usual);
        assert!(
            once.gave == first.gave,
            "{}",
            first_difference(&once.gave, &first.gave)
        );
    }

    #[test]
    fn what_a_row_that_the_trace_drops_holds_is_counted_once_however_the_log_is_opened() {
        let (dir, _scratch) = crate::scratch_dir();
        // The first action ran for longer than a trace holds: its row is made, and the trace
        // drops it. Two counters of that row are below zero, and are rejected. A third is
        // counted, and counted twice it is more than the arithmetic of the analyses holds.
        let log = testlog::demo_log(&dir, Some(1), true, true);
        let mut ended = 0;
        testlog::rewrite_events(&log, |event| {
            if let Some(buck2_data::buck_event::Data::SpanEnd(end)) = &mut event.data
                && let Some(buck2_data::span_end_event::Data::ActionExecution(action)) =
                    &mut end.data
            {
                ended += 1;
                if ended == 1 {
                    end.duration = Some(testlog::dur(parse::MAX_DURATION_US + 1));
                    let details = action.commands[0].details.as_mut();
                    let ran = details.and_then(|details| details.metadata.as_mut());
                    let ran = ran.expect("the action says how its command ran");
                    ran.execution_time = Some(testlog::dur(-5));
                    ran.wall_time = Some(testlog::dur(i64::MAX / 1000 / 2 + 1));
                }
            }
        });
        let usual = LoadOpts::default();
        let first = loaded(&log, &dir, By::Cache("kept"), false, &usual);
        let again = loaded(&log, &dir, By::Cache("kept"), false, &usual);
        let once = loaded(&log, &dir, By::OnePass, false, &usual);
        assert!(!first.found && again.found);
        assert_eq!(first.gave.refused, None, "the counter was counted once");
        assert!(
            first.gave.trace.contains("dropped: 1,"),
            "the row is dropped"
        );
        assert!(
            first.gave.table.ends_with("    0,\n    2,\n    None,\n)"),
            "no action without its entry, two rejected fields, and no refusal: {}",
            first.gave.table
        );
        assert!(
            again.gave == first.gave,
            "the first open and the second differ, first here:\n{}",
            first_difference(&first.gave, &again.gave)
        );
        assert!(
            once.gave == first.gave,
            "one pass and the cache differ, first here:\n{}",
            first_difference(&once.gave, &first.gave)
        );
    }

    #[test]
    fn a_table_whose_rows_are_not_the_traces_is_refused_and_the_walk_ends() {
        let text = std::fs::read(crate::testdata("chain-trace.json")).expect("a fixture");
        let actions: Vec<Value> = text
            .split(|byte| *byte == b'\n')
            .filter_map(action_row)
            .collect();
        let want = Want {
            table: true,
            ..Want::TRACE_ALONE
        };
        let made = |tamper: &dyn Fn(&mut Trace)| {
            let read = want.read(actions.iter().cloned().map(|row| Ok((row, 0..0))), false);
            let read = read.expect("should read the rows");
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
        let (dir, _scratch) = crate::scratch_dir();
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
        let (dir, _scratch) = crate::scratch_dir();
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
    }

    #[test]
    fn a_log_on_this_machine_is_read_where_it_is_and_called_what_it_was_named() {
        let (dir, _scratch) = crate::scratch_dir();
        let log = testlog::demo_log(&dir, Some(1), true, true);
        // named by a path that is not the log's own full path
        let named = dir
            .join(".")
            .join(log.file_name().expect("the log has a name"));
        let fetched = fetch(&Source::Path(named.clone()), &dir, None).expect("should find it");
        assert_eq!(fetched.label, named.display().to_string());
        assert!(fetched.scratch.is_none(), "nothing was downloaded");
        assert!(fetch(&Source::Path(dir.join("no-such.pb.zst")), &dir, None).is_err());
    }

    #[test]
    fn a_command_with_no_log_on_this_machine_is_fetched_as_a_conversion_fetches_it() {
        // a directory in no checkout: no command has a log here
        let (dir, _scratch) = crate::scratch_dir();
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
    }
}
