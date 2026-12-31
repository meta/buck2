/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! Build-log ingestion: a buck2 event log (or just its trace id) in, the
//! conversion file `<Command ID>.retrace` on disk out (`crate::conversion`).
//!
//! This replaces the external converter step (`buck2 log show |
//! trace-buck.py`): the log is decoded natively via `buck2_event_log`
//! and the writer/reader pair now lives in one diff stack, so an
//! encoding change is a co-edit instead of a cross-repo skew (the
//! failure mode that motivated this module).  Writing a durable file
//! to disk is deliberate — buck2's own logs expire
//! within days (locally only the newest few are kept; the uploaded
//! copy has a TTL), while the conversion is the long-term record a
//! later analysis or batch tool reads. Explicit ingestion always exports;
//! viewer auto-open can reuse a completed conversion after validating its
//! invocation header, source identity and options against the file.
//!
//! Publication: the file is written under a uniquely named staging name
//! beside its final name, and gets that name by one rename once it is
//! whole. A refusal before that removes what was staged, and leaves an
//! earlier conversion of the command as it was. Writers of the same command
//! hold one cross-process lock through publication.

mod cache;
mod compact;
mod decode_pool;
mod details;
pub mod emit;
pub(crate) mod guard;
mod normalized;
mod profile;
pub mod scan;
mod stamp;
pub mod store;
pub mod testlog;
mod testrun;
pub(crate) mod unwritten;

use std::path::Path;
use std::path::PathBuf;
use std::str::FromStr as _;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use anyhow::Context as _;
use buck2_common::invocation_roots::find_invocation_roots;
use buck2_event_log::read::EventLogPathBuf;
use buck2_fs::paths::abs_norm_path::AbsNormPathBuf;
use buck2_fs::working_dir::AbsWorkingDir;

use self::unwritten::InMemory;
use self::unwritten::Want;
use crate::conversion::Build;
use crate::conversion::Conversion;
use crate::conversion::Note;
use crate::conversion::Of;
use crate::conversion::Writer;
use crate::graph::Graph;
use crate::graph::GraphLoadOpts;
use crate::graph::UnwrittenRows;

/// A new file that only its owner can read: where a log that is fetched is put.
#[cfg(any(fbcode_build, all(test, unix)))]
fn private_file(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options.open(path)
}

fn create_output_dir(path: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(path)
}

/// The file remains in place: unlinking a lock file would let later writers
/// acquire another inode while an earlier process still owns the first lock.
struct WriterLock(std::fs::File);

impl WriterLock {
    fn acquire(
        out_dir: &Path,
        id: &str,
        purpose: &str,
        cancel: Option<&AtomicBool>,
    ) -> anyhow::Result<Self> {
        let file = Self::open(out_dir, id, purpose)?;
        let mut told = false;
        loop {
            check_cancel(cancel)?;
            match file.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) => {
                    // The window shows its own progress; the CLI would otherwise look hung.
                    if cancel.is_none() && !told {
                        eprintln!(
                            "retrace: waiting for another retrace to finish with {id} ({purpose})"
                        );
                        told = true;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50))
                }
                Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
            }
        }
        Ok(Self(file))
    }

    /// Like [`Self::acquire`], but `None` at once if another process holds the lock.
    fn try_acquire(out_dir: &Path, id: &str, purpose: &str) -> Option<Self> {
        let file = Self::open(out_dir, id, purpose).ok()?;
        file.try_lock().ok()?;
        Some(Self(file))
    }

    fn open(out_dir: &Path, id: &str, purpose: &str) -> anyhow::Result<std::fs::File> {
        anyhow::ensure!(is_uuid(id), "invalid command UUID");
        create_output_dir(out_dir).map_err(|e| anyhow::anyhow!("{}: {e}", out_dir.display()))?;
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        Ok(options.open(out_dir.join(format!("{}-{purpose}.lock", id.to_ascii_lowercase())))?)
    }
}

pub(super) fn check_cancel(cancel: Option<&AtomicBool>) -> anyhow::Result<()> {
    anyhow::ensure!(
        !cancel.is_some_and(|c| c.load(Ordering::Relaxed)),
        "ingestion cancelled"
    );
    Ok(())
}

impl Drop for WriterLock {
    fn drop(&mut self) {
        drop(self.0.unlock());
    }
}

/// Removes the staging files of builds no running retrace holds, once per process. Otherwise the
/// half-written download or conversion of a build stays until that build is opened again, and a
/// half-downloaded log can be gigabytes.
fn sweep_abandoned_staging(out_dir: &Path) {
    static SWEPT: std::sync::Once = std::sync::Once::new();
    SWEPT.call_once(|| sweep_abandoned_staging_now(out_dir));
}

fn sweep_abandoned_staging_now(out_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(out_dir) else {
        return;
    };
    let ids: std::collections::BTreeSet<String> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let id = name.strip_suffix(".partial").and(name.get(..36))?;
            is_uuid(id).then(|| id.to_ascii_lowercase())
        })
        .collect();
    for id in ids {
        let (Some(_ingest), Some(_download)) = (
            WriterLock::try_acquire(out_dir, &id, "ingest"),
            WriterLock::try_acquire(out_dir, &id, "download"),
        ) else {
            continue;
        };
        remove_orphaned_staging(out_dir, &id);
        sweep_staging(out_dir, &download_staging_prefixes(&id));
    }
}

fn download_staging_prefixes(id: &str) -> [String; 2] {
    [format!("{id}.pb.zst."), format!("{id}-download.stderr.")]
}

/// What the files of a conversion were called, after the Command ID, while a conversion was
/// four files. An earlier retrace may have left them behind, whole or half written.
const EARLIER_NAMES: [&str; 4] = [
    "-trace.json",
    "-graph.json",
    "-execution.bin",
    "-ingest-cache.json",
];

fn remove_orphaned_staging(out_dir: &Path, id: &str) {
    // a conversion file, the chunks of its per-action table until they are in it, and what
    // an earlier retrace wrote in their place
    let prefixes: Vec<String> = [".retrace", ".retrace-table"]
        .iter()
        .chain(&EARLIER_NAMES)
        .map(|name| format!("{id}{name}."))
        .collect();
    sweep_staging(out_dir, &prefixes);
}

fn sweep_staging(out_dir: &Path, prefixes: &[String]) {
    let Ok(entries) = std::fs::read_dir(out_dir) else {
        return;
    };
    let mut removed = 0u64;
    let mut bytes = 0u64;
    // The per-key writer lock excludes live conversions for these exact
    // artifact names. Never traverse subdirectories or remove other files.
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.ends_with(".partial")
            && prefixes.iter().any(|prefix| name.starts_with(prefix))
            && entry.file_type().is_ok_and(|kind| kind.is_file())
        {
            let size = entry.metadata().map_or(0, |m| m.len());
            if std::fs::remove_file(entry.path()).is_ok() {
                removed += 1;
                bytes = bytes.saturating_add(size);
            }
        }
    }
    if removed != 0 {
        eprintln!(
            "retrace: removed {removed} abandoned staging file(s), {bytes} bytes; generated partial artifacts are not recoverable"
        );
    }
}

static STAGING_SEQ: AtomicU64 = AtomicU64::new(0);
static PROCESS_START_NANOS: OnceLock<u128> = OnceLock::new();

/// An output written beside where it will be published.  Dropped
/// unpublished (any early return, a refusal included), it removes what
/// was written.  The staging name carries the process id, the process
/// start time and a per-process sequence number, so two invocations in
/// one process, two processes, and a reused pid against a leftover
/// file never share a name.
pub(crate) struct Staged {
    pub(crate) write_to: PathBuf,
    pub(crate) publish_at: PathBuf,
    published: bool,
}

impl Staged {
    pub(crate) fn beside(publish_at: PathBuf) -> Staged {
        let start = PROCESS_START_NANOS.get_or_init(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        });
        let seq = STAGING_SEQ.fetch_add(1, Ordering::Relaxed);
        let name = publish_at
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let write_to = publish_at.with_file_name(format!(
            "{name}.{}-{start}-{seq}.partial",
            std::process::id()
        ));
        Staged {
            write_to,
            publish_at,
            published: false,
        }
    }

    /// Moves the finished file to its final name (one rename).
    pub(crate) fn publish(mut self) -> anyhow::Result<PathBuf> {
        std::fs::rename(&self.write_to, &self.publish_at)
            .map_err(|e| anyhow::anyhow!("{}: {e}", self.publish_at.display()))?;
        self.published = true;
        Ok(self.publish_at.clone())
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        if !self.published {
            std::fs::remove_file(&self.write_to).ok();
        }
    }
}

/// Where the log comes from.
pub enum Source {
    /// An event-log file (`.pb.zst` and friends, per buck2's own
    /// extension inference).
    Path(PathBuf),
    /// A build's trace id (the UUID buck2 prints); resolved against
    /// the local log dir first, then downloaded.
    TraceId(String),
    /// The newest log in the local log dir.
    Last,
}

/// Whether opening a command may fetch its log when this machine has none.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fetch {
    Allowed,
    /// The command is opened from what is on this machine, or not at all. This is how a
    /// window opens a command for a program that drives it: reaching another machine is a
    /// person's to cause.
    LocalOnly,
}

/// Recognize an argument that names a log rather than a trace file:
/// a UUID, a link with a UUID in it, or an existing file with a known
/// event-log extension.
pub fn classify_source(arg: &str) -> Option<Source> {
    if is_uuid(arg) {
        return Some(Source::TraceId(arg.to_owned()));
    }
    if let Some(id) = linked_id(arg) {
        return Some(Source::TraceId(id.to_owned()));
    }
    let p = Path::new(arg);
    let name = p.file_name()?.to_str()?;
    const LOG_EXTENSIONS: [&str; 6] = [
        ".pb.zst",
        ".pb.gz",
        ".pb",
        ".proto",
        ".json-lines.zst",
        ".json-lines.gz",
    ];
    if LOG_EXTENSIONS.iter().any(|e| name.ends_with(e)) || name.ends_with(".json-lines") {
        return Some(Source::Path(p.to_owned()));
    }
    None
}

fn is_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 36
        && b.iter().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => *c == b'-',
            _ => c.is_ascii_hexdigit(),
        })
}

/// The Command ID in a link to a command, as copied from a page about it. Only a web address is
/// searched: a file name can hold an ID too, and there it is part of the name of a file.
fn linked_id(arg: &str) -> Option<&str> {
    if !(arg.starts_with("https://") || arg.starts_with("http://")) {
        return None;
    }
    (0..arg.len().saturating_sub(35))
        .filter_map(|start| arg.get(start..start + 36))
        .find(|candidate| is_uuid(candidate))
}

/// A conversion, and what to tell the user of it.
#[derive(Debug)]
pub struct IngestOutput {
    /// The conversion file.
    pub path: PathBuf,
    pub status_lines: Vec<String>,
    pub warnings: Vec<String>,
    pub outcome: crate::types::Outcome,
    pub dep_capture: crate::types::CaptureState,
    /// The hold on the command, when the output is in the local cache. It is taken before the
    /// conversion lets go of its own lock, so that nothing can remove the command between its
    /// conversion and its use. Dropping it lets the command go.
    pub viewing: Option<store::Viewing>,
    /// The graph's rows as the text that a graph file of them holds, where this call
    /// converted the log and the log holds a graph.
    #[cfg(test)]
    pub(crate) graph_text: Option<Vec<u8>>,
}

/// `out` with the hold on its command, taken under the conversion's own lock. A removal needs
/// that lock first, so it cannot come between the conversion, or the check that an earlier
/// one can be reused, and the hold. The lock is asked for so that no caller can be without it.
fn held(mut out: IngestOutput, _locked: &WriterLock) -> IngestOutput {
    out.viewing = store::Viewing::of_conversion(&out.path);
    out
}

/// Opens the conversion file at `path`, which this converter made: one of another version of
/// the converter, or one that is not the file that was written, is refused with a sentence
/// that says which.
pub(crate) fn kept(path: &Path) -> anyhow::Result<Arc<Conversion>> {
    Ok(Arc::new(Conversion::open(path, cache::CONVERSION_VERSION)?))
}

/// Resolve the source, decode, and write `<trace_id>.retrace` under `out_dir`.
///
/// `from` is where the search for this checkout's logs starts, and it is
/// an argument rather than the process's working directory because the
/// two are only the same thing for a command line. See [`project_root`].
pub fn run(
    source: &Source,
    out_dir: &Path,
    from: &Path,
    phases: bool,
) -> anyhow::Result<IngestOutput> {
    let alone = Want::TRACE_ALONE;
    run_keeping(
        source,
        out_dir,
        from,
        phases,
        false,
        Fetch::Allowed,
        alone,
        None,
    )
    .map(|(out, _build)| out)
}

/// Viewer auto-open: inspect only the invocation header before looking for
/// an unchanged, previously completed conversion. Explicit `run` remains a
/// force-export, which a later open then finds.
///
/// The build comes back beside what the conversion has to say, as `want` asks for it. A
/// log that is converted here is put together in memory by the conversion that writes its
/// file, and nothing of its trace or its graph is read back. A conversion that is found
/// is read from its file there and then: one that does not give its build is not found.
/// One whose rows are over `want`'s limit on the size of an input is found and not read:
/// why not comes back in place of its build.
/// `fetch` says whether a command with no log on this machine may have its log fetched,
/// and `cancel` stops the conversion.
pub(crate) fn run_cached_keeping(
    source: &Source,
    out_dir: &Path,
    from: &Path,
    phases: bool,
    fetch: Fetch,
    want: Want<'_>,
    cancel: Option<&AtomicBool>,
) -> anyhow::Result<(IngestOutput, anyhow::Result<Build>)> {
    run_keeping(source, out_dir, from, phases, true, fetch, want, cancel)
}

/// Converts the log that `source` names into `out_dir`, unless `reuse` allows the use of a
/// conversion that is found there. `want` is what comes back of the build beside what the
/// conversion has to say.
fn run_keeping(
    source: &Source,
    out_dir: &Path,
    from: &Path,
    phases: bool,
    reuse: bool,
    fetch: Fetch,
    want: Want<'_>,
    cancel: Option<&AtomicBool>,
) -> anyhow::Result<(IngestOutput, anyhow::Result<Build>)> {
    check_cancel(cancel)?;
    sweep_abandoned_staging(out_dir);
    // A command named by its ID is locked before anything of it is read, and stays locked
    // until this returns: the reuse of an earlier conversion below is under the lock too.
    let early_lock = match source {
        Source::TraceId(id) => Some(WriterLock::acquire(out_dir, id, "ingest", cancel)?),
        _ => None,
    };
    if let Source::TraceId(id) = source {
        remove_orphaned_staging(out_dir, &id.to_ascii_lowercase());
    }
    if reuse
        && let Source::TraceId(id) = source
        && let Some(lock) = &early_lock
    {
        let cached = cache::lookup_id(id, out_dir, phases, want, cancel);
        check_cancel(cancel)?;
        if let Some((out, build)) = cached.ok().flatten() {
            return Ok((held(out, lock), build));
        }
    }
    let log = resolve(source, out_dir, from, fetch, cancel)?;
    // A failed cache probe must not prevent normal ingestion. In particular,
    // a conversion from an older version is not proof of an equivalent
    // capture merely because its name is the same build UUID.
    let id = command_of(&log, source)?;
    let writer_lock = match early_lock {
        Some(lock) => lock,
        None => WriterLock::acquire(out_dir, &id, "ingest", cancel)?,
    };
    // Re-read identities after acquiring the cross-process lock.
    let request = cache::Request::read_for_locked_run(&log, &id, cancel)?;
    remove_orphaned_staging(out_dir, &id);
    let cache_miss = if reuse && !cache::kept_for_reuse(out_dir, &id) {
        eprintln!(
            "retrace: converting {} (first time this log has been opened)",
            log.path().display(),
        );
        None
    } else if reuse {
        let cached = request
            .as_ref()
            .map(|r| cache::lookup(r, out_dir, phases, want, cancel));
        check_cancel(cancel)?;
        let reason = match cached {
            Some(Ok(Some((out, build)))) => return Ok((held(out, &writer_lock), build)),
            Some(Err(error)) => format!("{error:#}"),
            _ => "source identity unavailable or no reusable conversion".to_owned(),
        };
        eprintln!(
            "retrace: converting {} (cache miss: {reason})",
            log.path().display(),
        );
        Some(reason)
    } else {
        None
    };
    // The lock, staging names, scan identity and publication must refer to
    // the same command even when the optional cache probe fails.
    let source_run = id;
    let log_read = stamp::Log::read(log.path(), cancel)
        .map_err(|e| anyhow::anyhow!("{}: {e:#}", log.path().display()))?;
    let mut file = Writer::create(&cache::path(out_dir, &source_run))?;
    let mut execution_writer = file.store()?;
    let scanned = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(scan::scan_with_details_cancellable(
            &log,
            phases,
            &mut execution_writer,
            cancel,
        ))?;
    anyhow::ensure!(
        scanned.trace_id == source_run,
        "event log was replaced during conversion"
    );
    let execution_info = execution_writer.finish()?;
    file.stored(&execution_info)?;
    // The scan reopens the path after the lightweight header probe. A
    // replacement in between must not return another build to a UUID caller.
    if let Source::TraceId(id) = source {
        anyhow::ensure!(
            scanned.trace_id.eq_ignore_ascii_case(id),
            "requested build {id}, but the event log contains build {}",
            scanned.trace_id
        );
    }

    // A paused writer must not turn a partial read into a permanent cache
    // hit. A failed build with a complete Result is still cacheable.
    let cacheable = scanned.incomplete.is_none() && scanned.command_result_seen;
    let incomplete = scanned.incomplete.clone();
    let command_line = scanned.argv.clone();
    check_cancel(cancel)?;
    // The scan has read the log to its end: what is known of the log now is what was
    // converted.
    let emitted_capture = log_read.stamp(phases);
    // the build is called by the file that it is also written to
    let label = file.publish_at().display().to_string();
    let mut memory = InMemory::beside(file, &label, want);
    let summary = emit::emit_with_execution(
        scanned,
        &mut memory,
        phases,
        &emitted_capture,
        Some(&execution_info),
        cancel,
    )?;
    check_cancel(cancel)?;
    let (built, file) = memory.into_built()?;
    let mut file = file.context("the rows of the trace went to no file")?;
    let mut status_lines = summary.status_lines;
    let mut warnings = summary.warnings;
    let graph = match built.graph {
        Some(rows) => keep_graph(rows, &mut file, cancel, &mut warnings)?,
        None => None,
    };
    status_lines.push(format!(
        "{label}: recorded command/output evidence ({} bytes; read on demand)",
        execution_info.bytes
    ));
    say_of_the_log(
        incomplete,
        &summary.dep_capture,
        summary.outcome,
        &mut status_lines,
        &mut warnings,
    );
    // A conversion that a later open may find says which log it is of. A log that changed
    // while it was converted is not said to be that log.
    let (log_of, log_changed) = match request.filter(|r| cacheable && r.trace_id == source_run) {
        Some(request) if still_the_log(request.unchanged_cancellable(cancel), cancel)? => {
            (serde_json::to_value(&request)?, false)
        }
        Some(_) => (serde_json::Value::Null, true),
        None => (serde_json::Value::Null, false),
    };
    let of = Of {
        conversion_version: cache::CONVERSION_VERSION,
        run: source_run,
        capture: emitted_capture,
        phases,
    };
    let note = Note {
        log: log_of,
        command_line,
        status_lines: status_lines.clone(),
        warnings: warnings.clone(),
        outcome: summary.outcome.as_str().to_owned(),
        dep_capture: summary.dep_capture.to_json(),
    };
    let path = file.publish(&of, &note)?;
    store::settle_earlier_conversions(out_dir, &of.run, &writer_lock);
    if log_changed {
        // The conversion succeeded. That a later open cannot find it is not a refusal.
        warnings.push(
            "could not record reusable conversion; next open may reconvert: source changed \
             before cache publication"
                .to_owned(),
        );
    }
    // A cache miss describes this open, not the capture. Keep it visible to
    // callers (including the GUI), but out of the file's note so a later
    // cache hit cannot replay an obsolete conversion reason.
    if let Some(reason) = cache_miss {
        status_lines.insert(
            0,
            format!("retrace: generated fresh artifacts (cache miss: {reason})"),
        );
    }
    let out = IngestOutput {
        path,
        status_lines,
        warnings,
        outcome: summary.outcome,
        dep_capture: summary.dep_capture,
        viewing: None,
        #[cfg(test)]
        graph_text: graph.is_some().then_some(built.graph_text),
    };
    // The file is opened under the lock that it was written under: no other conversion of
    // the command can have put another in its place. The build's rows are read again from
    // it, and so is the per-action table, now that the conversion has let go of what it
    // held.
    let file = kept(&out.path)?;
    let mut trace = built.trace;
    trace.source = file.rows_source()?;
    let table = match want.table {
        true => Some(file.table(&trace, &|| check_cancel(cancel).is_err())?),
        false => None,
    };
    let build = Build {
        trace,
        graph: graph.filter(|_| want.graph),
        table,
    };
    Ok((held(out, &writer_lock), Ok(build)))
}

/// Makes the graph of the rows that a conversion handed over, and writes its tables to
/// `file`. The file keeps the graph with its cycles, where it has any: whether to refuse
/// them is for each load to say. Rows that make no graph leave the file without one, and
/// `warnings` says why, in the words of a load that leaves a graph out. A stop is no such
/// reason: it stops the conversion.
fn keep_graph(
    rows: UnwrittenRows,
    file: &mut Writer,
    cancel: Option<&AtomicBool>,
    warnings: &mut Vec<String>,
) -> anyhow::Result<Option<Graph>> {
    let header = rows.header().to_vec();
    let with_cycles = GraphLoadOpts {
        repair_cycles: true,
    };
    match rows.into_graph(with_cycles, &|| check_cancel(cancel)) {
        Ok(graph) => {
            file.graph(&header, &graph)?;
            Ok(Some(graph))
        }
        Err(error) => {
            check_cancel(cancel)?;
            warnings.push(format!("ignoring the dependency graph: {error:#}"));
            Ok(None)
        }
    }
}

/// Whether the log of a conversion that is made is still the file it was, where looking
/// gave `looked`. A look that failed is taken for a log that changed, unless `cancel` is
/// what failed it: that a later open cannot find the conversion is no reason to refuse it.
fn still_the_log(
    looked: anyhow::Result<bool>,
    cancel: Option<&AtomicBool>,
) -> anyhow::Result<bool> {
    looked.or_else(|_| check_cancel(cancel).map(|()| false))
}

/// What a conversion says of its log beyond what the emission said: that the log is short
/// of the whole build, what its dependency capture lacks, and that it does not say how the
/// command ended.
fn say_of_the_log(
    incomplete: Option<scan::Incomplete>,
    dep_capture: &crate::types::CaptureState,
    outcome: crate::types::Outcome,
    status_lines: &mut Vec<String>,
    warnings: &mut Vec<String>,
) {
    match incomplete {
        None => {}
        Some(scan::Incomplete::NoResult) => status_lines.push(
            "note: the log ends early (cancelled or still-running build); \
             counts cover what was recorded"
                .to_owned(),
        ),
        Some(scan::Incomplete::Undecodable { records, error }) => {
            warnings.push(format!(
                "the log stopped decoding {records} records in: {error}"
            ));
            warnings.push(
                "Only the readable prefix is shown. A writer interrupted within a record, \
                 damaged bytes, or an unsupported encoding can produce this error; the \
                 log alone does not establish which occurred."
                    .to_owned(),
            );
        }
    }
    // the console says what the artifacts record
    for p in dep_capture.problems() {
        status_lines.push(format!("capture: {p}"));
    }
    if outcome == crate::types::Outcome::Unknown {
        status_lines.push(
            "command outcome: unknown (the retained completion evidence does not establish \
             success or failure)"
                .to_owned(),
        );
    }
}

/// The Command ID in the header of `log`, which has to be the one `source` asks for where
/// it asks for one.
fn command_of(log: &EventLogPathBuf, source: &Source) -> anyhow::Result<String> {
    let id = trace_id(log).map_err(|e| {
        anyhow::anyhow!(
            "{}: cannot read the invocation header; the log may be truncated before its \
         first complete record or use an unsupported encoding: {e:#}",
            log.path().display()
        )
    })?;
    if let Source::TraceId(requested) = source {
        anyhow::ensure!(
            id.eq_ignore_ascii_case(requested),
            "requested build {requested}, but the event log contains build {id}"
        );
    }
    Ok(id)
}

/// Read only the Invocation frame, before the event stream is decoded.
fn invocation(log: &EventLogPathBuf) -> anyhow::Result<buck2_event_log::utils::Invocation> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let (invocation, _events) = log
                .unpack_stream()
                .await
                .map_err(|e| anyhow::anyhow!("{e:#}"))?;
            Ok(invocation)
        })
}

/// Both execution-store naming and the later cache fast path use this identity.
fn trace_id(log: &EventLogPathBuf) -> anyhow::Result<String> {
    Ok(invocation(log)?.trace_id.to_string())
}

/// How the command a log recorded was started, as the start of its log has it.
#[derive(Clone, Debug)]
pub struct Invoked {
    /// The arguments as typed, without the program name: `build`, `//foo:bar`.
    pub args: Vec<String>,
    /// `args` as one line that can be pasted into a shell: an argument with a space is quoted.
    pub command_line: String,
    /// The directory the command was started in.
    pub working_dir: String,
    /// When the command was started. Logs from before buck2 recorded it have none.
    pub started: Option<std::time::SystemTime>,
    /// Who ran the command. Only the logs of a build of buck2 that records it have it.
    pub user: Option<String>,
}

/// How many of a log's first records are read for the event that starts its command. buck2
/// writes that event among the first few.
const START_WITHIN: usize = 64;

/// How `log`'s command was started. It comes from the invocation header and the log's first few
/// records, so a large log costs no more than a small one.
pub fn invoked(log: &Path) -> anyhow::Result<Invoked> {
    use buck2_data::buck_event::Data;
    use buck2_data::span_start_event::Data as Start;
    use buck2_event_log::stream_value::StreamValue;
    use futures::StreamExt as _;

    let log = infer(log)?;
    let (invocation, user) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let (invocation, records) = log
                .unpack_stream()
                .await
                .map_err(|e| anyhow::anyhow!("{e:#}"))?;
            let mut records = std::pin::pin!(records.take(START_WITHIN));
            // A record that cannot be read ends the search: the header before it is still good.
            while let Some(Ok(record)) = records.next().await {
                let StreamValue::Event(event) = &record else {
                    continue;
                };
                if let Some(Data::SpanStart(start)) = &event.data
                    && let Some(Start::Command(command)) = &start.data
                {
                    // among what buck2 collects about the machine when a command starts
                    let user = command.metadata.get("username").cloned();
                    return anyhow::Ok((invocation, user.filter(|user| !user.is_empty())));
                }
            }
            Ok((invocation, None))
        })?;
    Ok(Invoked {
        command_line: invocation.display_args(),
        args: invocation.command_line_args.into_iter().skip(1).collect(),
        working_dir: invocation.working_dir,
        started: invocation.start_time,
        user,
    })
}

/// A record of an event log, with only the part that says how the command ended. An event
/// decoded as this is skipped, not unpacked, so reading a whole log this way costs little more
/// than decompressing it.
#[derive(Clone, prost::Message)]
struct ResultRecord {
    /// `CommandProgress.result`, by its field number.
    #[prost(message, optional, tag = "2")]
    result: Option<buck2_cli_proto::CommandResult>,
}

/// How the command `log` recorded ended, going by the result buck2 writes to the log when a
/// command finishes. `Unknown` for a log with none, which is what a command that is still
/// running, or was cut short, leaves.
///
/// Converting the log reads more than this does: with no result, it also takes the word of the
/// event that ends the command.
pub fn outcome(log: &Path, cancel: &AtomicBool) -> anyhow::Result<crate::types::Outcome> {
    use buck2_event_log::stream_value::StreamValue;
    use futures::StreamExt as _;
    use prost::Message as _;

    let log = infer(log)?;
    let mut ending = profile::Collector::new(None, String::new());
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let (_invocation, mut records) = log
                .unpack_protobuf_frames()
                .await
                .map_err(|e| anyhow::anyhow!("{e:#}"))?;
            // A record that cannot be read ends the log here, as it does for the conversion:
            // what came before it still counts.
            while let Some(Ok(record)) = records.next().await {
                anyhow::ensure!(!cancel.load(Ordering::Relaxed), "canceled");
                let Ok(record) = ResultRecord::decode_length_delimited(record) else {
                    break;
                };
                if let Some(result) = record.result {
                    ending.result(&StreamValue::Result(Box::new(result)));
                }
            }
            anyhow::Ok(())
        })?;
    Ok(crate::types::Outcome::from_recorded_result(ending.result_outcome()).unwrap_or_default())
}

/// The log that `source` names. Where it is not on this machine it is fetched into
/// `out_dir`, if `fetch` allows that.
fn resolve(
    source: &Source,
    out_dir: &Path,
    from: &Path,
    fetch: Fetch,
    cancel: Option<&AtomicBool>,
) -> anyhow::Result<EventLogPathBuf> {
    match local_log(source, from)? {
        Local::Here(log) => Ok(log),
        Local::Nowhere(id) => match fetch {
            Fetch::Allowed => fetch_log(&id, out_dir, &none_here(from), cancel),
            Fetch::LocalOnly => {
                // what an earlier fetch left in the cache is on this machine
                let fetched = out_dir.join(format!("{id}.pb.zst"));
                anyhow::ensure!(
                    fetched.is_file(),
                    "Command ID {id} has no event log on this machine. {}",
                    crate::drive::Refused(crate::drive::Outside::FetchLog)
                );
                infer(&fetched)
            }
        },
    }
}

/// Whether the log of a command is on this machine.
enum Local {
    Here(EventLogPathBuf),
    /// A command named by this ID has no log in the checkout: its log has to be downloaded.
    Nowhere(String),
}

fn local_log(source: &Source, from: &Path) -> anyhow::Result<Local> {
    match source {
        Source::Path(p) => infer(p).map(Local::Here),
        Source::Last => {
            let dir = local_log_dir(from)?;
            let logs = buck2_event_log::file_names::get_local_logs(&dir)
                .map_err(|e| anyhow::anyhow!("{e:#}"))?;
            let last = logs.into_iter().next_back().ok_or_else(|| {
                anyhow::anyhow!("no event logs under {dir}; run a build first, or pass a path")
            })?;
            Ok(Local::Here(last))
        }
        Source::TraceId(id) => {
            let trace_id = buck2_wrapper_common::invocation_id::TraceId::from_str(id)
                .map_err(|e| anyhow::anyhow!("{id}: not a trace id ({e:#})"))?;
            // A command that was run with `--isolation-dir` has its log beside that
            // directory's outputs, so every isolation directory of the checkout is looked in.
            let here = local_log_dirs(from).into_iter().find_map(|dir| {
                buck2_event_log::file_names::find_log_by_trace_id(&dir, &trace_id)
                    .ok()
                    .flatten()
            });
            Ok(here.map_or_else(|| Local::Nowhere(trace_id.to_string()), Local::Here))
        }
    }
}

#[cfg(test)]
thread_local! {
    /// How often this thread set about fetching a log, for a test of when an open does.
    pub(crate) static FETCHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Fetches the log of command `id`, which has none on this machine. `none_here` is the
/// sentence that says where one was looked for, for the error of a log that cannot be
/// fetched either. A test fetches nothing: it is told that there is no log, and can count how
/// often it would have fetched one.
fn fetch_log(
    id: &str,
    out_dir: &Path,
    none_here: &str,
    cancel: Option<&AtomicBool>,
) -> anyhow::Result<EventLogPathBuf> {
    #[cfg(test)]
    FETCHES.with(|fetches| fetches.set(fetches.get() + 1));
    anyhow::ensure!(
        !cfg!(test),
        "Command ID {id} has no local event log, and a test fetches none. {none_here}"
    );
    download(id, out_dir, none_here, cancel)
}

fn infer(p: &Path) -> anyhow::Result<EventLogPathBuf> {
    let abs = std::fs::canonicalize(p).map_err(|e| anyhow::anyhow!("{}: {e}", p.display()))?;
    let abs =
        buck2_fs::paths::abs_path::AbsPathBuf::new(abs).map_err(|e| anyhow::anyhow!("{e:#}"))?;
    EventLogPathBuf::infer(abs).map_err(|e| anyhow::anyhow!("{e:#}"))
}

/// The checkout that `from` is in, or `None` if it is in none: the directory that buck2
/// takes for the root of the project there, and keeps `buck-out` in.
///
/// buck2 is asked for it, so that logs are looked for where buck2 wrote them. Of the
/// directories at and above `from` that hold a `.buckconfig`, it is the one furthest up: a
/// cell of a checkout holds one too, and has no `buck-out`. A path that is not absolute, or
/// that has `.` or `..` in it, is in no checkout.
///
/// The starting directory is always the caller's to name. A command line
/// is run inside the checkout it is asking about, so the process's
/// working directory is the right answer there; a window is as likely to
/// have been opened from a desktop icon, where the working directory is
/// neither chosen by nor visible to the person clicking.
pub fn project_root(from: &Path) -> Option<PathBuf> {
    let from = AbsNormPathBuf::new(from.to_owned()).ok()?;
    let roots = find_invocation_roots(&AbsWorkingDir::unchecked_new(from)).ok()?;
    Some(roots.project_root.root().as_path().to_owned())
}

/// `buck-out/v2/log` under the project enclosing `from`.
fn local_log_dir(from: &Path) -> anyhow::Result<AbsNormPathBuf> {
    let root = project_root(from).ok_or_else(|| {
        anyhow::anyhow!(
            "not inside a buck project (no .buckconfig above {}); pass a log path instead",
            from.display()
        )
    })?;
    AbsNormPathBuf::new(root.join("buck-out/v2/log")).map_err(|e| anyhow::anyhow!("{e:#}"))
}

/// Where the event logs of the project enclosing `from` are, the likeliest first:
/// `buck-out/v2/log`, where buck2 writes them unasked, and then the `log` directory of every
/// other directory under `buck-out`, by name. A command that was run with `--isolation-dir`
/// has its log in one of those. Empty if `from` is in no project.
fn local_log_dirs(from: &Path) -> Vec<AbsNormPathBuf> {
    let Some(buck_out) = project_root(from).map(|root| root.join("buck-out")) else {
        return Vec::new();
    };
    let mut others: Vec<PathBuf> = std::fs::read_dir(&buck_out)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|dir| !dir.ends_with("v2"))
        .collect();
    others.sort();
    std::iter::once(buck_out.join("v2"))
        .chain(others)
        .map(|dir| dir.join("log"))
        .filter(|logs| logs.is_dir())
        .filter_map(|logs| AbsNormPathBuf::new(logs).ok())
        .collect()
}

/// The sentence of an error that says where on this machine the log of a command was looked
/// for, when it has none here. As [`local_log_dirs`] does, it takes a checkout only by its
/// whole path.
fn none_here(from: &Path) -> String {
    if !from.is_absolute() {
        return "No checkout on this machine was looked in.".to_owned();
    }
    match project_root(from) {
        Some(root) => format!(
            "This machine has none under {}.",
            root.join("buck-out").display()
        ),
        None => format!(
            "No checkout on this machine was looked in: {} is in none.",
            from.display()
        ),
    }
}

/// Of what the tool that fetches a log wrote, the line that says what went wrong: the last
/// one that speaks of an error, or else the last one. What the tool logged on the way there
/// is left out, and so is a progress bar, which it draws over and over on one line.
#[cfg(any(fbcode_build, test))]
fn what_went_wrong(wrote: &str) -> &str {
    let lines = || {
        wrote
            .split(['\n', '\r'])
            .map(str::trim)
            .filter(|line| !line.is_empty())
    };
    let of_an_error = |line: &&str| {
        let line = line.to_ascii_lowercase();
        line.contains("error") || line.contains("exception")
    };
    lines()
        .rfind(of_an_error)
        .or_else(|| lines().next_back())
        .unwrap_or_default()
}

/// What an open says of a command whose log is not on this machine and could not be fetched.
/// `none_here` is the sentence of where one was looked for here, and `said` is what the log
/// store answered.
#[cfg(any(fbcode_build, test))]
fn not_fetched(id: &str, none_here: &str, said: &str) -> String {
    format!(
        "Command ID {id} has no event log to open. {none_here} It could not be fetched from the \
         log store either: if the store has none, Buck did not upload it, or it is past its \
         retention. If you have its log as a file, open that by its path. The log store said: \
         {said}"
    )
}

/// Where an ingest puts artifacts when nobody named a directory: a
/// per-user cache directory, never the working directory.
///
/// Both callers that have no `--out=` to honour resolve a log inside a
/// buck project, so their working directory is a repo, and a gigabyte of
/// trace JSON must not land there as a side effect of *viewing* a build.
/// `retrace ingest` is the exception and passes `.` explicitly: an
/// export asked for by name exports where it was invoked.
pub fn default_out_dir() -> PathBuf {
    if let Ok(x) = std::env::var("XDG_CACHE_HOME") {
        if Path::new(&x).is_absolute() {
            return Path::new(&x).join("retrace");
        }
    }
    if let Ok(h) = std::env::var("HOME") {
        if Path::new(&h).is_absolute() {
            return Path::new(&h).join(".cache").join("retrace");
        }
    }
    // no XDG_CACHE_HOME and no HOME: a temp dir still honors "never the
    // working directory"
    dirs::cache_dir()
        .filter(|p| p.is_absolute())
        .map(|p| p.join("retrace"))
        .unwrap_or_else(|| std::env::temp_dir().join(format!("retrace-{}", std::process::id())))
}

/// One local event log, as [`recent_logs`] lists them.
#[derive(Clone, Debug)]
pub struct RecentLog {
    pub path: PathBuf,
    /// The build's trace id, taken from the file name; empty when the
    /// name does not follow buck2's convention.
    pub trace_id: String,
    /// The buck2 subcommand the log was recorded for (`build`, `test`,
    /// ...); empty alongside an empty `trace_id`.
    pub command: String,
    /// Last write time and size on disk. Both absent if the log was
    /// rotated away between the listing and the stat.
    pub modified: Option<std::time::SystemTime>,
    pub bytes: u64,
}

/// The local event logs, newest first — the same set `buck2 log path
/// --all` reports.
///
/// Read straight off the log directory rather than asked of the daemon:
/// buck2 keeps only a handful of local logs, so the listing is short,
/// and a viewer must not have to start a build daemon to offer a menu.
///
/// `from` is where the search for the checkout starts; see
/// [`project_root`] for why that is the caller's to say.
pub fn recent_logs(limit: usize, from: &Path) -> anyhow::Result<Vec<RecentLog>> {
    let dir = local_log_dir(from)?;
    let logs =
        buck2_event_log::file_names::get_local_logs(&dir).map_err(|e| anyhow::anyhow!("{e:#}"))?;
    Ok(logs
        .iter()
        .rev()
        .take(limit)
        .map(|log| {
            let path = log.path().as_path().to_owned();
            // `<stamp>_<command>_<uuid>_events.<ext>`; anything else
            // still lists, just without the two parsed fields
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            let mut parts = name.split('_');
            let (command, trace_id) = match (parts.next(), parts.next(), parts.next()) {
                (Some(_), Some(cmd), Some(id)) if is_uuid(id) => (cmd.to_owned(), id.to_owned()),
                _ => (String::new(), String::new()),
            };
            let meta = std::fs::metadata(&path).ok();
            RecentLog {
                trace_id,
                command,
                modified: meta.as_ref().and_then(|m| m.modified().ok()),
                bytes: meta.as_ref().map_or(0, |m| m.len()),
                path,
            }
        })
        .collect())
}

/// Fetch an uploaded log by trace id (the same store `buck2 log show
/// --trace-id` uses).  Kept as a subprocess on purpose: the manifold
/// CLI owns auth, and linking buck2's client context for twenty lines
/// is not worth the dependency.
#[cfg(not(fbcode_build))]
fn download(
    id: &str,
    _out_dir: &Path,
    none_here: &str,
    _cancel: Option<&AtomicBool>,
) -> anyhow::Result<EventLogPathBuf> {
    anyhow::bail!(
        "Command ID {id} has no local event log. {none_here} Remote log retrieval is available only in Meta builds; pass an event-log path instead."
    )
}

#[cfg(any(fbcode_build, all(test, unix)))]
struct DownloadLimits {
    duration: std::time::Duration,
    bytes: u64,
    diagnostics: u64,
}

/// Own and reap the entire child lifetime. Bounds are checked before and after
/// reaping, so a child that exits between polls cannot bypass its output limit.
#[cfg(any(fbcode_build, all(test, unix)))]
fn wait_download(
    mut command: std::process::Command,
    destination: &Path,
    diagnostic: &Path,
    cancel: Option<&AtomicBool>,
    limits: DownloadLimits,
) -> anyhow::Result<std::process::ExitStatus> {
    use std::time::Duration;
    use std::time::Instant;

    use anyhow::Context as _;

    check_cancel(cancel)?;
    let mut child = crate::interrupt::ChildProcess::in_group(&mut command)
        .context("starting event-log downloader")?;
    let started = Instant::now();
    let check_bounds = || -> anyhow::Result<()> {
        check_cancel(cancel)?;
        anyhow::ensure!(
            started.elapsed() < limits.duration,
            "log download exceeded its time limit ({:?})",
            limits.duration
        );
        anyhow::ensure!(
            std::fs::metadata(destination)?.len() <= limits.bytes,
            "log download exceeded its {} byte limit; download it manually and pass its path",
            limits.bytes
        );
        anyhow::ensure!(
            std::fs::metadata(diagnostic)?.len() <= limits.diagnostics,
            "log downloader exceeded its diagnostic-output limit"
        );
        Ok(())
    };
    let status = child.wait(Duration::from_millis(50), |_| check_bounds().map(|()| true))?;
    check_bounds()?;
    Ok(status)
}

#[cfg(fbcode_build)]
fn download(
    id: &str,
    out_dir: &Path,
    none_here: &str,
    cancel: Option<&AtomicBool>,
) -> anyhow::Result<EventLogPathBuf> {
    use std::io::Read as _;
    use std::process::Command;
    use std::process::Stdio;
    use std::time::Duration;

    const MAX_LOG_BYTES: u64 = 32 * 1024 * 1024 * 1024;
    const MAX_DIAGNOSTIC_BYTES: u64 = 256 * 1024;
    let _download_lock = WriterLock::acquire(out_dir, id, "download", cancel)?;
    sweep_staging(out_dir, &download_staging_prefixes(id));
    let dst = out_dir.join(format!("{id}.pb.zst"));
    if !dst.exists() {
        // Download to a staging name and rename only on success: an
        // interrupted fetch (Ctrl-C, kill) must not leave a torn file
        // at the final path, where every later `retrace <id>` would
        // silently ingest it as a "truncated" log forever.  The manifold
        // CLI opens the destination itself. A separate per-command lock
        // prevents another downloader from publishing concurrently.
        let tmp = Staged::beside(dst.clone());
        let diagnostic = Staged::beside(out_dir.join(format!("{id}-download.stderr")));
        let stderr = private_file(&diagnostic.write_to)?;
        let destination = std::fs::canonicalize(out_dir)?.join(tmp.write_to.file_name().unwrap());
        // Preserve private permissions even for an explicitly named shared
        // output directory. Manifold truncates this existing destination.
        drop(private_file(&destination)?);
        let mut command = Command::new("manifold");
        command
            .args([
                "get",
                "--overwrite_local_path",
                "--",
                &format!("buck2_logs/flat/{id}.pb.zst"),
            ])
            .arg(&destination)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(stderr);
        let status = wait_download(
            command,
            &destination,
            &diagnostic.write_to,
            cancel,
            DownloadLimits {
                duration: Duration::from_secs(20 * 60),
                bytes: MAX_LOG_BYTES,
                diagnostics: MAX_DIAGNOSTIC_BYTES,
            },
        )?;
        let mut error = String::new();
        std::fs::File::open(&diagnostic.write_to)?
            .take(MAX_DIAGNOSTIC_BYTES)
            .read_to_string(&mut error)?;
        if !status.success() {
            anyhow::bail!(not_fetched(id, none_here, what_went_wrong(&error)));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&destination, std::fs::Permissions::from_mode(0o600))?;
        }
        tmp.publish()?;
    }
    infer(&dst)
}

/// What a conversion gave, for a test to read.
#[cfg(test)]
impl IngestOutput {
    /// The conversion file, opened.
    pub(crate) fn file(&self) -> Arc<Conversion> {
        kept(&self.path).expect("should open the conversion file")
    }

    /// The rows of the trace, as the text of a trace file.
    pub(crate) fn rows_text(&self) -> String {
        testlog::rows_text(&self.path)
    }

    /// The trace, as a load of the file gives it.
    pub(crate) fn trace(&self) -> crate::types::Trace {
        self.file().trace().expect("should read the trace")
    }

    /// The graph, as a load of the file that repairs no cycle gives it.
    pub(crate) fn graph(&self) -> anyhow::Result<crate::graph::Graph> {
        let graph = self.file().graph()?;
        graph
            .context("the conversion has no graph")?
            .cycles_allowed(false)
    }

    /// The rows of the graph, as the text of a graph file. `None` where the log gave no
    /// graph, and where this output is of a conversion that was found.
    pub(crate) fn graph_rows_text(&self) -> Option<&str> {
        let text = self.graph_text.as_deref()?;
        Some(std::str::from_utf8(text).expect("the graph's rows should be text"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest::testlog::DemoOpts;
    use crate::ingest::testlog::FooterSpec;
    use crate::ingest::testlog::RUN_ID;
    use crate::ingest::testlog::cache_hit_log;
    use crate::ingest::testlog::demo_log;
    use crate::ingest::testlog::demo_log_with;
    use crate::ingest::testlog::many_tsets_log;
    use crate::ingest::testlog::reorder_log;
    use crate::ingest::testlog::torn_log_with_start_stamp;
    use crate::types::CaptureState;
    use crate::types::Finality;
    use crate::types::Outcome;

    /// The walk starts at the directory it is handed, never at the
    /// process's. A window's working directory is not the checkout it is
    /// showing, so a search that used one for the other is right only by
    /// luck.
    #[test]
    fn the_project_root_walk_starts_at_the_directory_it_is_given() {
        let (base, _scratch) = crate::scratch_dir();
        let repo = base.join("repo");
        let deep = repo.join("a").join("b");
        let outside = base.join("elsewhere");
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        testlog::checkout(&repo);

        assert_eq!(project_root(&deep).as_deref(), Some(repo.as_path()));
        assert_eq!(project_root(&repo).as_deref(), Some(repo.as_path()));
        assert_ne!(project_root(&outside).as_deref(), Some(repo.as_path()));
    }

    /// A cell of a checkout holds a `.buckconfig` of its own, and buck2 keeps `buck-out` at
    /// the top of the checkout all the same. So that is where logs are looked for, from
    /// any directory of the checkout.
    #[test]
    fn the_checkout_is_the_one_that_buck2_keeps_buck_out_in() {
        let (top, _scratch) = crate::scratch_dir();
        testlog::checkout(&top);
        let cell = top.join("cell");
        let deep = cell.join("deep/er");
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(cell.join(".buckconfig"), b"").unwrap();
        for from in [&top, &cell, &deep] {
            assert_eq!(
                project_root(from).as_deref(),
                Some(top.as_path()),
                "{from:?}"
            );
        }

        for dir in ["v2/log", "isolated/log"] {
            std::fs::create_dir_all(top.join("buck-out").join(dir)).unwrap();
        }
        let logs = top.join("buck-out/v2/log");
        assert_eq!(local_log_dir(&deep).unwrap().as_path(), logs);
        let all: Vec<PathBuf> = local_log_dirs(&deep)
            .iter()
            .map(|logs| logs.as_path().to_owned())
            .collect();
        assert_eq!(all, [logs, top.join("buck-out/isolated/log")]);
        assert_eq!(
            none_here(&deep),
            format!(
                "This machine has none under {}.",
                top.join("buck-out").display()
            )
        );

        // The search ends at a `.buckroot`: what is above it is another project.
        let inner = deep.join("inner");
        std::fs::create_dir_all(inner.join("src")).unwrap();
        testlog::checkout(&inner);
        assert_eq!(
            project_root(&inner.join("src")).as_deref(),
            Some(inner.as_path())
        );
        // A path is in a checkout only as a whole path. A part of one is not looked for
        // under the directory that the process happens to be in.
        assert_eq!(project_root(Path::new("cell/deep")), None);
        assert_eq!(project_root(&deep.join("..")), None);
    }

    /// Who ran a command is in its log, and the conversion keeps it: the build report says
    /// who ran a command from what the conversion kept.
    #[test]
    fn a_converted_log_says_who_ran_its_command() {
        let ran_by = |user: Option<&str>| {
            let (dir, _scratch) = crate::scratch_dir();
            let log = dir.join("finished_events.pb");
            let started = testlog::Start {
                args: &["buck2", "build", "fbcode//demo:lib"],
                working_dir: "/repo",
                at: std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_757_000_000),
                user,
            };
            let end = testlog::End {
                succeeded: true,
                bytes: 4 << 10,
            };
            testlog::finished_log(&log, RUN_ID, &started, &end);
            let out = run(&Source::Path(log), &dir, &dir, false).unwrap();
            let trace = out.trace();
            trace.runs[0].user.clone()
        };
        assert_eq!(ran_by(Some("someone")).as_deref(), Some("someone"));
        assert_eq!(ran_by(None), None, "a log that does not say who ran it");
        assert_eq!(ran_by(Some("")), None);
        // The report prints the name on a line of its own. A name that is not one short line
        // could pass for other lines of the report, so it is not kept.
        assert_eq!(
            ran_by(Some("someone\nResult             success")),
            None,
            "a name with a line break in it"
        );
        assert_eq!(ran_by(Some("some\u{1b}[2Jone")), None);
        let longest = "n".repeat(64);
        assert_eq!(
            ran_by(Some(&longest)).as_deref(),
            Some(longest.as_str()),
            "a name of 64 characters is short enough"
        );
        assert_eq!(ran_by(Some(&"n".repeat(65))), None);
    }

    #[test]
    fn a_logs_outcome_is_what_its_recorded_result_says() {
        let (dir, _scratch) = crate::scratch_dir();
        let log = dir.join("finished_events.pb");
        let started = testlog::Start {
            args: &["buck2", "build", "fbcode//demo:lib"],
            working_dir: "/repo",
            at: std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_757_000_000),
            user: None,
        };
        let never = AtomicBool::new(false);
        for (succeeded, expected) in [(true, Outcome::Success), (false, Outcome::Failed)] {
            let end = testlog::End {
                succeeded,
                bytes: 64 << 10,
            };
            testlog::finished_log(&log, RUN_ID, &started, &end);
            assert_eq!(outcome(&log, &never).unwrap(), expected);
            let size = std::fs::metadata(&log).unwrap().len();
            assert!(
                (end.bytes - 4..=end.bytes).contains(&size),
                "the log should be padded to the {} bytes asked for, not {size}",
                end.bytes
            );
            assert_eq!(
                invoked(&log).unwrap().args,
                ["build", "fbcode//demo:lib"],
                "the header of a finished log still reads"
            );
        }
        assert!(
            outcome(&log, &AtomicBool::new(true)).is_err(),
            "a canceled read should stop at the first record"
        );

        testlog::invocation_only_log(&log, RUN_ID, &started);
        assert_eq!(
            outcome(&log, &never).unwrap(),
            Outcome::Unknown,
            "a log with no result does not say how its command ended"
        );
    }

    #[test]
    fn the_quick_outcome_agrees_with_the_conversion() {
        use testlog::CommandOnlyResult as R;
        let never = AtomicBool::new(false);
        for result in [
            R::Success,
            R::Error,
            R::TestFailure,
            R::Missing,
            R::Unrecognized,
            R::Truncated,
        ] {
            let (dir, _scratch) = crate::scratch_dir();
            let log = testlog::command_only_log(&dir, result, false);
            let quick = outcome(&log, &never).unwrap();
            let converted = run(&Source::Path(log), &dir, &dir, false).unwrap().outcome;
            assert_eq!(quick, converted, "{result:?}");
        }
    }

    #[test]
    fn a_result_record_reads_the_result_and_skips_an_event() {
        use buck2_cli_proto::command_progress::Progress;
        use prost::Message as _;
        let decoded = |progress| {
            let record = buck2_cli_proto::CommandProgress {
                progress: Some(progress),
            };
            ResultRecord::decode(record.encode_to_vec().as_slice())
                .expect("should decode")
                .result
        };
        assert!(decoded(Progress::Result(Box::default())).is_some());
        assert!(decoded(Progress::Event(Box::default())).is_none());
        assert!(decoded(Progress::PartialResult(Box::default())).is_none());
    }

    #[test]
    fn how_a_command_was_started_comes_from_the_start_of_its_log() {
        let (dir, _scratch) = crate::scratch_dir();
        let log = dir.join("header_events.pb");
        let at = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_757_000_000);
        let start = testlog::Start {
            args: &[
                "/usr/local/bin/buck2",
                "build",
                "fbcode//demo:lib",
                "--config",
                "a.b=c d",
            ],
            working_dir: "/repo/fbcode",
            at,
            user: Some("someone"),
        };
        testlog::invocation_only_log(&log, RUN_ID, &start);
        let started = invoked(&log).expect("should read the header");
        assert_eq!(
            started.user.as_deref(),
            Some("someone"),
            "the event that starts the command says who ran it"
        );
        testlog::invocation_only_log(
            &log,
            RUN_ID,
            &testlog::Start {
                user: None,
                ..start
            },
        );
        let started = invoked(&log).expect("should read the header");
        assert_eq!(
            started.user, None,
            "a log with no such event does not say who ran its command"
        );
        assert_eq!(
            started.args,
            ["build", "fbcode//demo:lib", "--config", "a.b=c d"],
            "the program name is not one of the arguments"
        );
        assert_eq!(
            started.command_line, "build fbcode//demo:lib --config 'a.b=c d'",
            "an argument with a space is quoted, so the line can be pasted into a shell"
        );
        assert_eq!(started.working_dir, "/repo/fbcode");
        assert_eq!(started.started, Some(at));

        std::fs::write(&log, b"").unwrap();
        assert!(
            invoked(&log).is_err(),
            "an empty file has no header to read"
        );
    }

    #[test]
    fn startup_sweep_removes_only_partials_no_retrace_holds() {
        let (dir, _scratch) = crate::scratch_dir();
        let held = "11111111-1111-4111-8111-111111111111";
        let free = "22222222-2222-4222-8222-222222222222";
        // of a conversion, of the chunks of its table, of a download, and of the trace file
        // that an earlier retrace was writing
        let partials = |id: &str| {
            [
                dir.join(format!("{id}.retrace.1-2-3.partial")),
                dir.join(format!("{id}.retrace-table.1-2-4.partial")),
                dir.join(format!("{id}.pb.zst.1-2-3.partial")),
                dir.join(format!("{id}-trace.json.1-2-3.partial")),
            ]
        };
        for path in partials(held).iter().chain(&partials(free)) {
            std::fs::write(path, b"x").unwrap();
        }
        let published = dir.join(format!("{free}.retrace"));
        std::fs::write(&published, b"x").unwrap();
        let _held = WriterLock::acquire(&dir, held, "ingest", None).unwrap();
        sweep_abandoned_staging_now(&dir);
        assert!(
            partials(held).iter().all(|p| p.exists()),
            "a live writer's partials stay"
        );
        assert!(
            partials(free).iter().all(|p| !p.exists()),
            "abandoned partials go"
        );
        assert!(published.exists(), "published files are never swept");
    }

    #[test]
    fn output_directory_errors_name_the_path() {
        let (dir, _scratch) = crate::scratch_dir();
        let blocked = dir.join("not-a-directory");
        std::fs::write(&blocked, b"existing file").expect("should create a blocking file");
        let output = blocked.join("output");
        let error = WriterLock::acquire(&output, RUN_ID, "ingest", None)
            .err()
            .expect("a file cannot be the output directory's parent");
        assert!(error.to_string().contains(&output.display().to_string()));
    }

    #[cfg(not(fbcode_build))]
    #[test]
    fn oss_remote_lookup_is_explicitly_unavailable_without_running_a_child() {
        let (dir, _scratch) = crate::scratch_dir();
        let looked = none_here(&dir);
        let error = download(RUN_ID, &dir, &looked, None)
            .err()
            .expect("OSS remote download must be unavailable")
            .to_string();
        assert!(error.contains("available only in Meta builds"), "{error}");
        assert!(error.contains("event-log path"), "{error}");
        assert!(error.contains(&looked), "{error}");
        assert_eq!(std::fs::read_dir(dir).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn downloader_harness_bounds_completion_output_timeout_and_cancellation() {
        use std::process::Command;
        use std::process::Stdio;
        use std::time::Duration;
        use std::time::Instant;

        for (name, script, expected) in [
            ("success", "printf ok", None),
            ("bytes", "printf 123456789", Some("byte limit")),
            (
                "diagnostics",
                "printf 123456789 >&2",
                Some("diagnostic-output limit"),
            ),
            ("timeout", "sleep 30", Some("time limit")),
        ] {
            let (dir, _scratch) = crate::scratch_dir();
            let destination = dir.join("log");
            let diagnostic = dir.join("stderr");
            let mut command = Command::new("sh");
            command
                .args(["-c", script])
                .stdin(Stdio::null())
                .stdout(private_file(&destination).unwrap())
                .stderr(private_file(&diagnostic).unwrap());
            let started = Instant::now();
            let result = wait_download(
                command,
                &destination,
                &diagnostic,
                None,
                DownloadLimits {
                    duration: if name == "timeout" {
                        Duration::from_millis(20)
                    } else {
                        Duration::from_secs(10)
                    },
                    bytes: 8,
                    diagnostics: 8,
                },
            );
            match expected {
                Some(message) => assert!(result.unwrap_err().to_string().contains(message)),
                None => assert!(result.unwrap().success()),
            }
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "the limits stopped the 30 s child early"
            );
        }
        let (dir, _scratch) = crate::scratch_dir();
        let cancel = AtomicBool::new(true);
        let result = wait_download(
            Command::new("retrace-nonexistent-test-child"),
            &dir.join("absent"),
            &dir.join("absent-stderr"),
            Some(&cancel),
            DownloadLimits {
                duration: Duration::from_secs(1),
                bytes: 1,
                diagnostics: 1,
            },
        );
        assert!(result.unwrap_err().to_string().contains("cancelled"));
    }

    #[test]
    fn orphan_sweep_removes_only_the_locked_keys_regular_staging_files() {
        let (dir, _scratch) = crate::scratch_dir();
        let _lock = WriterLock::acquire(&dir, RUN_ID, "ingest", None).unwrap();
        // what a conversion leaves half written, and what an earlier retrace left
        let stale = [
            format!("{RUN_ID}.retrace.dead.partial"),
            format!("{RUN_ID}.retrace-table.dead.partial"),
            format!("{RUN_ID}-trace.json.dead.partial"),
            format!("{RUN_ID}-graph.json.dead.partial"),
            format!("{RUN_ID}-execution.bin.dead.partial"),
            format!("{RUN_ID}-ingest-cache.json.dead.partial"),
        ]
        .map(|name| dir.join(name));
        let other = dir.join("00000000-0000-0000-0000-000000000000.retrace.dead.partial");
        let published = dir.join(format!("{RUN_ID}.retrace"));
        let download = dir.join(format!("{RUN_ID}.pb.zst.dead.partial"));
        let nested = dir.join(format!("{RUN_ID}.retrace.directory.partial"));
        for path in stale.iter().chain([&other, &published, &download]) {
            std::fs::write(path, b"test").unwrap();
        }
        std::fs::create_dir(&nested).unwrap();
        remove_orphaned_staging(&dir, RUN_ID);
        for path in &stale {
            assert!(!path.exists(), "{}", path.display());
        }
        assert!(other.exists() && published.exists() && nested.is_dir());
        assert!(download.exists(), "a download is its own lock's to sweep");
    }

    #[test]
    fn the_log_directories_of_a_checkout_are_v2_first_and_then_the_others_by_name() {
        let (d, _scratch) = crate::scratch_dir();
        assert!(local_log_dirs(&d).is_empty(), "in no checkout");
        testlog::checkout(&d);
        assert!(local_log_dirs(&d).is_empty(), "nothing was built there");
        // one directory that holds no logs, and a file where a directory would be
        for dir in ["zz/log", "v2/log", "aa/log", "no-logs/gen"] {
            std::fs::create_dir_all(d.join("buck-out").join(dir)).unwrap();
        }
        std::fs::write(d.join("buck-out/a-file"), b"").unwrap();
        let found: Vec<PathBuf> = local_log_dirs(&d.join("some/where/inside"))
            .iter()
            .map(|logs| logs.as_path().to_owned())
            .collect();
        let expected = ["v2", "aa", "zz"].map(|dir| d.join("buck-out").join(dir).join("log"));
        assert_eq!(found, expected);
    }

    /// A command that was run with `--isolation-dir` has its log under that directory, and is
    /// opened from there by its Command ID. Before it has one, the error says where a log was
    /// looked for.
    #[test]
    fn a_command_is_found_in_any_isolation_directory_of_its_checkout() {
        let (d, _scratch) = crate::scratch_dir();
        testlog::checkout(&d);
        std::fs::create_dir_all(d.join("buck-out/v2/log")).unwrap();
        let by_id = || run(&Source::TraceId(RUN_ID.to_owned()), &d, &d, false);
        let fetches = || FETCHES.with(std::cell::Cell::get);
        let before = fetches();
        let error = by_id().unwrap_err().to_string();
        let looked = format!(
            "This machine has none under {}.",
            d.join("buck-out").display()
        );
        assert!(error.ends_with(&looked), "{error}");
        assert_eq!(
            fetches(),
            before + 1,
            "it was not here, so it was to be fetched"
        );

        let logs = d.join("buck-out/other.noindex/log");
        std::fs::create_dir_all(&logs).unwrap();
        let log = demo_log(&d, Some(1), true, true);
        std::fs::rename(log, logs.join(format!("stamp_build_{RUN_ID}_events.pb"))).unwrap();
        let out = by_id().unwrap();
        assert!(out.path.is_file());
        assert_eq!(fetches(), before + 1, "a log that is here is not fetched");
    }

    #[test]
    fn an_open_that_finds_no_log_says_where_it_looked_and_what_to_do() {
        let (d, _scratch) = crate::scratch_dir();
        // a path that is not whole names no checkout, wherever the test runs
        for part in ["", ".", "some/where"] {
            assert_eq!(
                none_here(Path::new(part)),
                "No checkout on this machine was looked in."
            );
            assert!(local_log_dirs(Path::new(part)).is_empty());
        }
        assert_eq!(
            none_here(&d),
            format!(
                "No checkout on this machine was looked in: {} is in none.",
                d.display()
            )
        );
        testlog::checkout(&d);
        let here = none_here(&d.join("inside"));
        assert_eq!(
            here,
            format!(
                "This machine has none under {}.",
                d.join("buck-out").display()
            )
        );
        let said = not_fetched("the-id", &here, "Path not found");
        assert!(
            said.starts_with(
                "Command ID the-id has no event log to open. This machine has none under "
            ),
            "{said}"
        );
        assert!(
            said.contains("If you have its log as a file, open that by its path."),
            "{said}"
        );
        assert!(
            said.ends_with("The log store said: Path not found"),
            "{said}"
        );
        // Of all that the tool wrote, the error has the line that says what went wrong: the
        // last that speaks of an error, whatever the tool logged before it and drew after it.
        let wrote = "ERROR the first try failed\nWARNING no flag\n\r0.00B [00:00, ?B/s]INFO a file\n\
                     ERROR Path not found \r0.00B [00:00, ?B/s]\n\n";
        assert_eq!(what_went_wrong(wrote), "ERROR Path not found");
        // a tool that names no error is taken at its last word
        assert_eq!(
            what_went_wrong("no such bucket\n\n  it is gone  \n"),
            "it is gone"
        );
        assert_eq!(what_went_wrong(" \n"), "");
    }

    #[test]
    fn a_mismatched_command_id_does_not_sweep_another_writers_staging() {
        let (d, _scratch) = crate::scratch_dir();
        testlog::checkout(&d);
        let logs = d.join("buck-out/v2/log");
        std::fs::create_dir_all(&logs).unwrap();
        let log = demo_log(&d, Some(1), true, true);
        let requested = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        std::fs::copy(log, logs.join(format!("stamp_build_{requested}_events.pb"))).unwrap();
        let _other_writer = WriterLock::acquire(&d, RUN_ID, "ingest", None).unwrap();
        let live_staging = d.join(format!("{RUN_ID}-trace.json.live.partial"));
        std::fs::write(&live_staging, b"another writer's in-progress trace").unwrap();

        let error = run(&Source::TraceId(requested.to_owned()), &d, &d, false).unwrap_err();
        assert!(error.to_string().contains("requested build"), "{error:#}");
        assert_eq!(
            std::fs::read(&live_staging).unwrap(),
            b"another writer's in-progress trace"
        );
        assert!(!d.join(format!("{requested}-trace.json")).exists());
        assert!(!d.join(format!("{RUN_ID}-trace.json")).exists());
    }

    /// Put the demo's stages below all four display-only phase kinds. The
    /// cancelled child closes normally as evidence; the open child must not
    /// acquire an invented end when its phase ancestors or action finish.
    fn phase_ancestor_log(d: &Path) -> PathBuf {
        use buck2_cli_proto::command_progress::Progress;
        use buck2_data::buck_event::Data;
        use buck2_data::span_end_event::Data as End;
        use buck2_data::span_start_event::Data as Start;
        use prost::Message as _;

        use crate::ingest::testlog::event;
        use crate::ingest::testlog::span_end as end;
        use crate::ingest::testlog::span_start as start;

        let log = demo_log(d, Some(1), true, true);
        let input = std::fs::read(&log).unwrap();
        let mut input = input.as_slice();
        let mut output = buck2_data::Invocation::decode_length_delimited(&mut input)
            .unwrap()
            .encode_length_delimited_to_vec();
        while !input.is_empty() {
            let mut frame =
                buck2_cli_proto::CommandProgress::decode_length_delimited(&mut input).unwrap();
            let mut action_start = false;
            let mut action_end = false;
            if let Some(Progress::Event(e)) = &mut frame.progress {
                if e.span_id == 20 {
                    action_start = matches!(&e.data, Some(Data::SpanStart(_)));
                    action_end = matches!(&e.data, Some(Data::SpanEnd(_)));
                } else if e.parent_id == 20 {
                    e.parent_id = 33;
                }
            }
            if action_end {
                for e in [
                    event(
                        140_000,
                        34,
                        33,
                        start(Start::ExecutorStage(buck2_data::ExecutorStageStart {
                            stage: Some(buck2_data::executor_stage_start::Stage::Re(
                                buck2_data::ReStage {
                                    stage: Some(buck2_data::re_stage::Stage::WorkerDownload(
                                        Default::default(),
                                    )),
                                },
                            )),
                        })),
                    ),
                    event(
                        150_000,
                        34,
                        33,
                        end(10_000, End::SpanCancelled(Default::default())),
                    ),
                    event(151_000, 35, 33, start(Start::ReSubmit(Default::default()))),
                    event(
                        200_000,
                        33,
                        32,
                        end(94_996, End::SpanCancelled(Default::default())),
                    ),
                    event(
                        201_000,
                        32,
                        31,
                        end(95_997, End::Analysis(Default::default())),
                    ),
                    event(
                        202_000,
                        31,
                        30,
                        end(96_998, End::LoadPackage(Default::default())),
                    ),
                    event(203_000, 30, 20, end(97_999, End::Load(Default::default()))),
                ] {
                    output.extend(e);
                }
            }
            frame.encode_length_delimited(&mut output).unwrap();
            if action_start {
                for e in [
                    event(
                        105_001,
                        30,
                        20,
                        start(Start::Load(buck2_data::LoadBuildFileStart {
                            module_id: "fbcode//demo/BUCK".to_owned(),
                            ..Default::default()
                        })),
                    ),
                    event(
                        105_002,
                        31,
                        30,
                        start(Start::LoadPackage(buck2_data::LoadPackageStart {
                            path: "fbcode//demo".to_owned(),
                        })),
                    ),
                    event(
                        105_003,
                        32,
                        31,
                        start(Start::Analysis(buck2_data::AnalysisStart {
                            rule: "demo_rule".to_owned(),
                            target: Some(buck2_data::analysis_start::Target::StandardTarget(
                                buck2_data::ConfiguredTargetLabel {
                                    label: Some(buck2_data::TargetLabel {
                                        package: "fbcode//demo".to_owned(),
                                        name: "t2".to_owned(),
                                    }),
                                    ..Default::default()
                                },
                            )),
                        })),
                    ),
                    event(
                        105_004,
                        33,
                        32,
                        start(Start::Materialization(buck2_data::MaterializationStart {
                            action_digest: Some("abc:123".to_owned()),
                        })),
                    ),
                ] {
                    output.extend(e);
                }
            }
        }
        std::fs::write(&log, output).unwrap();
        log
    }

    #[test]
    fn optional_phase_projection_preserves_ancestry_and_exact_emission() {
        let (d, _scratch) = crate::scratch_dir();
        let log = phase_ancestor_log(&d);
        let path = infer(&log).unwrap();
        let runtime = testlog::runtime();
        let full = runtime.block_on(scan::scan(&path)).unwrap();
        let lean = runtime
            .block_on(scan::scan_with_phases(&path, false))
            .unwrap();
        assert_eq!(full.phases.len(), 4, "public scan keeps all phase kinds");
        assert!(lean.phases.is_empty());
        assert_eq!(full.capture_state(), lean.capture_state());
        assert_eq!(full.actions.len(), lean.actions.len());
        assert_eq!(full.snapshots.len(), lean.snapshots.len());
        assert_eq!(full.tset_def_events_seen, lean.tset_def_events_seen);
        for scanned in [&full, &lean] {
            let stages = &scanned.stages[&20];
            assert_eq!(stages.len(), 3, "the open ReSubmit has no invented end");
            assert_eq!(stages[0].name, "Re.Queue");
            assert_eq!(stages[1].name, "ReUpload");
            assert!(matches!(
                stages[1].details,
                Some(scan::StageDetails::Upload(_))
            ));
            assert_eq!(stages[2].name, "Re.WorkerDownload");
            assert_eq!(stages[2].dur, 10_000);
            assert!(stages[2].cancelled);
            assert!(stages[2].details.is_none());
        }
        let reference = testlog::emitted(full, &d, false);
        assert!(reference.1.is_some(), "a graph is written");
        assert_eq!(reference, testlog::emitted(lean, &d, false));
        // Public scan/emit intentionally support callers without an execution
        // store. Keep their exact parity oracle above, then compare production
        // against the full protocol of a conversion file rather than stripping new
        // references, fingerprints, or graph content from either output: the rows of
        // the trace, the rows of the graph, and the store.
        let emit_with_details = |scan_phases, emit_phases, tag: &str| {
            let mut file = Writer::create(&d.join(format!("{tag}.retrace"))).unwrap();
            let mut writer = file.store().unwrap();
            let scanned = runtime
                .block_on(scan::scan_with_details(&path, scan_phases, &mut writer))
                .unwrap();
            let run = scanned.trace_id.clone();
            let info = writer.finish().unwrap();
            file.stored(&info).unwrap();
            let capture = stamp::Log::read(path.path(), None)
                .unwrap()
                .stamp(emit_phases);
            let label = file.publish_at().display().to_string();
            let mut memory = InMemory::beside(file, &label, Want::TRACE_ALONE);
            let details = Some(&info);
            emit::emit_with_execution(scanned, &mut memory, emit_phases, &capture, details, None)
                .unwrap();
            let (built, file) = memory.into_built().unwrap();
            let of = Of {
                conversion_version: cache::CONVERSION_VERSION,
                run,
                capture,
                phases: emit_phases,
            };
            let published = file.unwrap().publish(&of, &Note::default()).unwrap();
            let file = kept(&published).unwrap();
            (
                file.rows_text().unwrap(),
                built.graph_text,
                file.store_bytes(),
            )
        };
        let converted = |out: &IngestOutput| {
            let file = out.file();
            (
                file.rows_text().unwrap(),
                out.graph_text.clone().unwrap(),
                file.store_bytes(),
            )
        };
        let production_reference = emit_with_details(true, false, "full-details-no-phases");
        assert!(production_reference == emit_with_details(false, false, "lean-details-no-phases"));
        let out = run(&Source::Path(log.clone()), &d, &d, false).unwrap();
        assert!(production_reference == converted(&out));

        let with_phases = testlog::emitted(runtime.block_on(scan::scan(&path)).unwrap(), &d, true);
        let explicit = runtime
            .block_on(scan::scan_with_phases(&path, true))
            .unwrap();
        assert_eq!(with_phases, testlog::emitted(explicit, &d, true));
        assert_ne!(reference.0, with_phases.0);
        let production_with_phases = emit_with_details(true, true, "full-details-phases");
        let out = run(&Source::Path(log), &d, &d, true).unwrap();
        assert!(production_with_phases == converted(&out));
    }

    #[test]
    fn optional_phase_projection_preserves_incomplete_and_schema_evidence() {
        let (d, _scratch) = crate::scratch_dir();
        let runtime = testlog::runtime();
        for with_result in [false, true] {
            let log = demo_log(&d, Some(1), true, with_result);
            if with_result {
                let mut bytes = std::fs::read(&log).unwrap();
                bytes.extend_from_slice(&[0x01, 0x0e]);
                std::fs::write(&log, bytes).unwrap();
            }
            let path = infer(&log).unwrap();
            let full = runtime.block_on(scan::scan(&path)).unwrap();
            let lean = runtime
                .block_on(scan::scan_with_phases(&path, false))
                .unwrap();
            assert!(full.incomplete.is_some());
            assert_eq!(full.capture_state(), lean.capture_state());
            assert_eq!(
                format!("{:?}", full.incomplete),
                format!("{:?}", lean.incomplete)
            );
            assert_eq!(full.command_result_seen, lean.command_result_seen);
        }
        let path = infer(&demo_log(&d, Some(9), true, true)).unwrap();
        let full = runtime.block_on(scan::scan(&path)).err().unwrap();
        let lean = runtime
            .block_on(scan::scan_with_phases(&path, false))
            .err()
            .unwrap();
        assert_eq!(full.to_string(), lean.to_string());
        assert!(lean.to_string().contains("schema 9"));
    }

    #[test]
    fn round_trips_through_the_readers() {
        let (d, _scratch) = crate::scratch_dir();
        let log = demo_log(&d, Some(1), true, true);
        let out = run(&Source::Path(log), &d, &d, false).unwrap();

        let tr = out.trace();
        assert!(tr.health.warnings.is_empty(), "{:?}", tr.health.warnings);
        assert_eq!(tr.acts.len(), 2);
        assert_eq!(tr.n_hits, 0);
        assert_eq!(tr.runs.len(), 1);
        assert_eq!(tr.runs[0].run, RUN_ID);
        assert_eq!(tr.runs[0].result, Some(0));
        assert_eq!(tr.runs[0].outcome, Outcome::Success);
        assert_eq!(
            tr.runs[0]
                .dep_capture
                .as_ref()
                .and_then(|c| c.is_complete()),
            Some(true),
            "{:?}",
            tr.runs[0].dep_capture
        );
        assert_eq!(out.outcome, Outcome::Success);
        // the authoritative naming path end to end: CommandEnd's
        // unresolved patterns -> emitted `targets` -> the parsed run
        // (the fixture's argv is bare `buck2 build`, so recovery
        // cannot be what supplied this)
        assert_eq!(tr.run_targets(None), ["fbcode//demo/..."]);

        let g = out.graph().unwrap();
        assert_eq!(g.meta.enc, Some(2));
        assert_eq!(g.undefined_joins, 0);
        assert_eq!(g.undefined_deps, 0);
        // nothing staged is left behind, and the pair carries one stamp
        assert!(std::fs::read_dir(&d).unwrap().all(|e| {
            !e.unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".partial")
        }));
        assert!(tr.runs[0].capture.is_some());
        assert_eq!(tr.runs[0].capture, g.meta.capture);
        crate::graph::check_pair(&tr.runs[0], &g.meta).unwrap();
        let cov = g.meta.coverage.as_ref().unwrap();
        assert_eq!(cov.nodes, Some(3)); // 2 actions + 1 join row
        assert_eq!(cov.edges, Some(3)); // t2->t1, t2->tset, tset->t1
        assert_eq!(cov.dangling_deps, Some(0));
        assert_eq!((cov.action_rows, cov.join_rows), (Some(2), Some(1)));
        // both halves carry the same capture state
        assert_eq!(cov.dep_capture, tr.runs[0].dep_capture);
        if let Some(CaptureState::Started(c)) = &tr.runs[0].dep_capture {
            assert_eq!(c.schema, Some(1));
            assert_eq!(c.declared.tset_def_events, Some(1));
            assert_eq!(c.observed.tset_def_events, Some(1));
            assert!(c.is_complete(), "{:?}", c.problems());
        } else {
            panic!("fixture enables capture");
        }

        // The race loser is recorded as an attempt, not a separate row,
        // and both it and the winner carry their client-clock start.
        let raw = out.rows_text();
        assert!(raw.contains("\"attempt_status\":[\"Cancelled\"]"));
        assert!(raw.contains("\"tries\":2"));
        assert!(raw.contains("\"elastic\":true"));
        assert!(raw.contains("\"worker_bytes_in\":4096"), "{raw}");
        assert!(raw.contains("\"worker_bytes_out\":512"), "{raw}");
        assert!(raw.contains("\"client_start\":"), "{raw}");
        assert!(raw.contains("\"winner\":{\"client_start\":"), "{raw}");
        {
            let x = crate::analyses::load_extras(&tr);
            let retried = x.args.iter().find(|a| a.tries == Some(2)).unwrap();
            assert_eq!(retried.wall_time_us, Some(200_000));
            assert_eq!(
                (retried.worker_bytes_in, retried.worker_bytes_out),
                (Some(4096), Some(512))
            );
            assert_eq!(retried.winner_dur_us, Some(100_000));
            let f = crate::analyses::Facts::for_run(&tr, &x, None).unwrap();
            let c = crate::analyses::retry_census(&f, 10).expect("one retried action");
            // the loser's 30 ms and the winner's 100 ms fit inside the
            // 200 ms action together, so only the exact rule can place them
            assert_eq!((c.concurrent, c.rerun, c.unknown), (1, 0, 0));
            assert_eq!(c.exact_fates, 1);
        }
        assert!(raw.contains("\"iu_digests_queried\":0"));
        // a measured zero batch size is kept: suppressed, it would fall
        // back to the declared-size proxy and price a transfer that
        // never happened
        assert!(raw.contains("\"iu_bytes_uploaded\":0"));
        // zero timings are suppressed on the wire...
        assert!(!raw.contains("\"iu_sem_wait_us\""));
        // ...and the reader still recognises the row as instrumented,
        // with measured zeros rather than an absent breakdown
        let x = crate::analyses::load_extras(&tr);
        let uploads: Vec<_> = x.args.iter().filter_map(|a| a.iu.as_ref()).collect();
        assert_eq!(uploads.len(), 1, "one instrumented upload in the fixture");
        assert_eq!(uploads[0].sem_wait_us, 0);
        assert_eq!(uploads[0].cas_call_us, 0);
        let with_bytes: Vec<_> = x
            .args
            .iter()
            .filter(|a| a.iu.is_some())
            .map(|a| a.iu_bytes_uploaded)
            .collect();
        assert_eq!(
            with_bytes,
            [Some(0)],
            "the recorded zero batch size survives"
        );
    }

    #[test]
    fn repeated_dependencies_keep_identical_graph_bytes() {
        use buck2_data::buck_event::Data;
        use buck2_data::instant_event::Data as Instant;
        use buck2_data::span_end_event::Data as End;

        let (dir, _scratch) = crate::scratch_dir();
        let log = demo_log(&dir, Some(1), true, true);
        let original = run(&Source::Path(log.clone()), &dir, &dir, false)
            .expect("the ordinary log should ingest");
        let expected = original.graph_text.expect("the ordinary log has a graph");
        testlog::rewrite_events(&log, |event| match &mut event.data {
            Some(Data::SpanEnd(end)) if event.span_id == 20 => {
                if let Some(End::ActionExecution(action)) = &mut end.data {
                    let producers = action.graph_producers.get_or_insert_default();
                    producers.span_ids.extend([10, 10]);
                    producers.tset_ids.extend([0, 0]);
                }
            }
            Some(Data::Instant(instant)) => {
                if let Some(Instant::TransitiveSetProjectionDef(def)) = &mut instant.data {
                    def.producers
                        .get_or_insert_default()
                        .span_ids
                        .extend([10, 10]);
                }
            }
            _ => {}
        });
        let out = run(&Source::Path(log), &dir, &dir, false)
            .expect("duplicate dependencies should ingest");
        let actual = out.graph_text.expect("the log with duplicates has a graph");
        // The two logs differ, so their conversions' stamps do; nothing else may.
        let apart = |graph: &[u8]| {
            let end = graph
                .iter()
                .position(|b| *b == b'\n')
                .expect("graph has a header");
            let mut header: serde_json::Value =
                serde_json::from_slice(&graph[..end]).expect("graph header should be JSON");
            let stamp = header["graph"]["capture"].take();
            (header, graph[end..].to_vec(), stamp)
        };
        let (header, rows, stamp) = apart(&actual);
        let (ordinary_header, ordinary_rows, ordinary_stamp) = apart(&expected);
        assert_eq!(
            (&header, &rows),
            (&ordinary_header, &ordinary_rows),
            "stable dedup must preserve the entire ordinary graph"
        );
        assert_ne!(stamp, ordinary_stamp, "another log is another conversion");
        assert_eq!(header["graph"]["coverage"]["edges"], 3);
    }

    #[test]
    fn lambda_inputs_add_the_edges_direct_producers_would() {
        use buck2_cli_proto::command_progress::Progress;
        use buck2_data::buck_event::Data;
        use buck2_data::instant_event::Data as Instant;
        use buck2_data::span_end_event::Data as End;

        let (dir, _scratch) = crate::scratch_dir();
        let log = demo_log(&dir, Some(1), true, true);
        let original = run(&Source::Path(log.clone()), &dir, &dir, false)
            .expect("the ordinary log should ingest");
        let expected = original.graph_text.expect("the ordinary log has a graph");
        testlog::rewrite(&log, |records| {
            let mut moved = Vec::new();
            let mut footer_at = None;
            for (i, record) in records.iter_mut().enumerate() {
                let Some(Progress::Event(event)) = &mut record.progress else {
                    continue;
                };
                match &mut event.data {
                    Some(Data::SpanEnd(end)) if event.span_id == 20 => {
                        if let Some(End::ActionExecution(action)) = &mut end.data {
                            let producers = action.graph_producers.get_or_insert_default();
                            moved = std::mem::take(&mut producers.span_ids);
                        }
                    }
                    // Lambda inputs events are what schema 2 has.
                    Some(Data::Instant(instant)) => match &mut instant.data {
                        Some(Instant::ActionGraphStart(start)) => start.schema = 2,
                        Some(Instant::ActionGraphFooter(footer)) => {
                            footer.schema = 2;
                            footer.lambda_inputs = 2;
                            footer_at = Some(i);
                        }
                        _ => {}
                    },
                    _ => {}
                }
            }
            assert!(!moved.is_empty(), "action 20 has producers that ran");
            let footer_at = footer_at.expect("the demo log has a footer");
            let lambda_inputs = |span_id, span_ids| {
                let mut record = records[footer_at].clone();
                if let Some(Progress::Event(event)) = &mut record.progress
                    && let Some(Data::Instant(instant)) = &mut event.data
                {
                    instant.data = Some(Instant::ActionGraphLambdaInputs(
                        buck2_data::ActionGraphLambdaInputs {
                            span_id,
                            producers: Some(buck2_data::ActionGraphProducers {
                                span_ids,
                                ..Default::default()
                            }),
                        },
                    ));
                }
                record
            };
            let unknown = lambda_inputs(123_456, vec![10]);
            let known = lambda_inputs(20, moved);
            records.splice(footer_at..footer_at, [known, unknown]);
        });
        let out = run(&Source::Path(log.clone()), &dir, &dir, false)
            .expect("lambda inputs should ingest");
        let actual = out.graph_text.clone().expect("the log has a graph");
        // The header line differs: it carries the capture counts, lambda inputs events included.
        let rows = |graph: &[u8]| -> (serde_json::Value, Vec<u8>) {
            let (header, rows) = graph.split_at(
                graph
                    .iter()
                    .position(|b| *b == b'\n')
                    .expect("graph has a header"),
            );
            let header: serde_json::Value =
                serde_json::from_slice(header).expect("graph header should be JSON");
            (header["graph"]["coverage"]["edges"].clone(), rows.to_vec())
        };
        assert_eq!(
            rows(&actual),
            rows(&expected),
            "the action keeps the edges its lambda inputs gave it"
        );
        let scan = testlog::runtime()
            .block_on(super::scan::scan(&super::infer(&log).unwrap()))
            .unwrap();
        assert_eq!(
            scan.integrity.dangling_producer_spans, 1,
            "lambda inputs for an action the log doesn't have"
        );
        let CaptureState::Started(capture) = scan.capture_state() else {
            panic!("the demo log records the graph");
        };
        let structure = capture.structure.expect("a recorded capture");
        assert_eq!(structure.observed.lambda_input_events, Some(2));
        assert_eq!(structure.declared.lambda_input_events, Some(2));
        assert_eq!(scan.capture_schema, Some(2));
    }

    #[test]
    fn lambda_inputs_of_a_repeated_span_go_to_the_row_that_stands_for_it() {
        use buck2_cli_proto::command_progress::Progress;
        use buck2_data::buck_event::Data;
        use buck2_data::instant_event::Data as Instant;
        use buck2_data::span_end_event::Data as End;

        let runtime = testlog::runtime();
        for conflicting in [false, true] {
            let (dir, _scratch) = crate::scratch_dir();
            let log = demo_log(&dir, Some(1), true, true);
            testlog::rewrite(&log, |records| {
                let mut moved = Vec::new();
                let mut start_at = None;
                let mut end_at = None;
                let mut footer_at = None;
                for (i, record) in records.iter_mut().enumerate() {
                    let Some(Progress::Event(event)) = &mut record.progress else {
                        continue;
                    };
                    match &mut event.data {
                        Some(Data::SpanStart(_)) if event.span_id == 20 => start_at = Some(i),
                        Some(Data::SpanEnd(end)) if event.span_id == 20 => {
                            if let Some(End::ActionExecution(action)) = &mut end.data {
                                let producers = action.graph_producers.get_or_insert_default();
                                moved = std::mem::take(&mut producers.span_ids);
                                end_at = Some(i);
                            }
                        }
                        Some(Data::Instant(instant)) => {
                            if let Some(Instant::ActionGraphFooter(_)) = &instant.data {
                                footer_at = Some(i);
                            }
                        }
                        _ => {}
                    }
                }
                assert!(!moved.is_empty(), "action 20 has producers that ran");
                let start_at = start_at.expect("the demo log has action 20");
                let end_at = end_at.expect("the demo log has action 20");
                let footer_at = footer_at.expect("the demo log has a footer");
                let mut inputs = records[footer_at].clone();
                if let Some(Progress::Event(event)) = &mut inputs.progress
                    && let Some(Data::Instant(instant)) = &mut event.data
                {
                    instant.data = Some(Instant::ActionGraphLambdaInputs(
                        buck2_data::ActionGraphLambdaInputs {
                            span_id: 20,
                            producers: Some(buck2_data::ActionGraphProducers {
                                span_ids: moved,
                                ..Default::default()
                            }),
                        },
                    ));
                }
                // The span a second time: of the same action, or of another one.
                let started_again = records[start_at].clone();
                let mut again = records[end_at].clone();
                if conflicting
                    && let Some(Progress::Event(event)) = &mut again.progress
                    && let Some(Data::SpanEnd(end)) = &mut event.data
                    && let Some(End::ActionExecution(action)) = &mut end.data
                    && let Some(key) = &mut action.key
                {
                    key.key.push_str("-another");
                }
                // the later position first, so that the earlier one still holds
                records.insert(footer_at, inputs);
                records.splice(end_at + 1..end_at + 1, [started_again, again]);
            });
            let scan = runtime
                .block_on(super::scan::scan(&super::infer(&log).unwrap()))
                .unwrap();
            let rows: Vec<_> = scan.actions.iter().filter(|row| row.sid == 20).collect();
            assert_eq!(rows.len(), 2);
            assert_eq!(scan.ambiguous_spans.contains(&20), conflicting);
            if conflicting {
                assert!(
                    rows.iter().all(|row| row.dep_span_ids.is_empty()),
                    "a span that two actions claim stands for neither"
                );
            } else {
                assert!(
                    !rows[0].dep_span_ids.is_empty(),
                    "the first row is the one the graph has for the span"
                );
                assert!(rows[1].dep_span_ids.is_empty());
            }
        }
    }

    #[test]
    fn a_projection_row_is_named_after_its_wire_id() {
        // The id is the identity `dep_tset_ids` and `child_ids` join
        // on.
        let (d, _scratch) = crate::scratch_dir();
        let log = demo_log(&d, Some(1), true, true);
        let out = run(&Source::Path(log), &d, &d, false).unwrap();
        let g = out.graph_rows_text().unwrap().to_owned();
        assert!(g.contains("\"tset:0\""), "{g}");
    }

    #[test]
    fn graph_bytes_are_identical_across_repeated_ingests() {
        // The graph artifact must hash identically run to run: a
        // byte-stable file is how a rewrite of the emitter is proven
        // to have moved nothing.  The fixture's diamond of eight defs
        // drives the join-row worklist — the one place map iteration
        // order could reach the file.
        let (d, _scratch) = crate::scratch_dir();
        let log = many_tsets_log(&d);
        let mut graphs: Vec<Vec<u8>> = Vec::new();
        for _ in 0..3 {
            let (o, _scratch) = crate::scratch_dir();
            let out = run(&Source::Path(log.clone()), &o, &o, false).unwrap();
            if graphs.is_empty() {
                // pin the shape the fixture promises: t1 + the eight
                // defs, each its own row; t1->7, 7->{8,11,13,14},
                // 8->9, 11->12, 14->15
                let g = out.graph().unwrap();
                let cov = g.meta.coverage.as_ref().unwrap();
                assert_eq!(cov.nodes, Some(9));
                assert_eq!(cov.edges, Some(8));
                assert_eq!(cov.dangling_tsets, Some(0));
            }
            graphs.push(out.graph_text.unwrap());
        }
        assert_eq!(graphs[0], graphs[1]);
        assert_eq!(graphs[1], graphs[2]);
        // the stamp is part of those bytes, so it is a function of the
        // capture and never a per-run nonce
        let header = String::from_utf8_lossy(&graphs[0]);
        assert!(header.lines().next().unwrap().contains("\"capture\":"));
    }

    #[test]
    fn the_stamp_is_of_the_log_and_how_it_was_converted_not_of_what_was_written() {
        let (d, _scratch) = crate::scratch_dir();
        let log = demo_log(&d, Some(1), true, true);
        let stamp_of = |log: &Path, phases: bool| {
            let (o, _scratch) = crate::scratch_dir();
            let out = run(&Source::Path(log.to_owned()), &o, &o, phases).unwrap();
            let tr = out.trace();
            let g = out.graph().unwrap();
            let capture = tr.runs[0].capture.clone().unwrap();
            assert!(stamp::is_stamp(&capture), "{capture}");
            assert_eq!(g.meta.capture.as_ref(), Some(&capture));
            // the store in the file is this conversion's too
            out.file()
                .store_of(
                    RUN_ID,
                    &capture,
                    tr.runs[0].execution_store.as_ref().unwrap(),
                )
                .unwrap();
            (capture, out.rows_text())
        };
        let first = stamp_of(&log, false);
        assert_eq!(
            stamp_of(&log, false),
            first,
            "the same log, converted again, is the same conversion"
        );
        let copy = d.join(format!(
            "copy-{}",
            log.file_name().unwrap().to_str().unwrap()
        ));
        std::fs::copy(&log, &copy).unwrap();
        assert_eq!(
            stamp_of(&copy, false).0,
            first.0,
            "a copy of the log is the same log"
        );
        assert_ne!(
            stamp_of(&log, true).0,
            first.0,
            "an option that changes what is written"
        );
    }

    #[test]
    fn native_submit_boundary_marker_and_cache_resource_absence_survive() {
        let (d, _scratch) = crate::scratch_dir();
        let log = demo_log(&d, Some(1), true, true);
        let runtime = testlog::runtime();
        let mut scanned = runtime.block_on(scan::scan(&infer(&log).unwrap())).unwrap();
        let a = &mut scanned.actions[1];
        a.execution_kind = 3; // legacy cache result can carry old execution resources
        let sid = a.sid;
        let ts = a.ts;
        scanned.stages.entry(sid).or_default().push(scan::StageRec {
            name: "ReSubmit",
            ts,
            dur: 1000,
            cancelled: false,
            details: Some(scan::StageDetails::Submit(Box::new(
                buck2_data::ReSubmitEnd {
                    slot_wait_us: 100,
                    request_prep_us: 200,
                    rpc_open_us: 700,
                    ..Default::default()
                },
            ))),
            cache_timings_invalid: false,
        });
        let (trace, _) = testlog::emitted(scanned, &d, false);
        let rows: serde_json::Value = serde_json::from_slice(&trace).unwrap();
        let args = rows
            .as_array()
            .unwrap()
            .iter()
            .find_map(|r| {
                let a = r.get("args")?;
                (a.get("kind")?.as_str()? == "action_cache").then_some(a)
            })
            .unwrap();
        assert!(args.get("cpu_us").is_none() && args.get("elastic").is_none());
        assert_eq!(args["winner"]["dur_us"], 100_000);
    }

    #[test]
    fn cached_execution_metadata_is_historical_but_prior_local_spans_survive() {
        // Every cache execution kind, plus affirmative command-level
        // reuse even when the outer action kind still says Remote.
        for (kind, remote_cache_hit) in [
            (3, false),
            (7, false),
            (9, false),
            (10, false),
            (12, false),
            (2, true),
        ] {
            for with_local_attempt in [false, true] {
                let (d, _scratch) = crate::scratch_dir();
                let log =
                    testlog::cached_execution_log(&d, kind, remote_cache_hit, with_local_attempt);
                let out = run(&Source::Path(log), &d, &d, false).unwrap();
                let rows: serde_json::Value = serde_json::from_str(&out.rows_text()).unwrap();
                let args = rows
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|row| row["cat"] == "recipe")
                    .unwrap()
                    .get("args")
                    .unwrap();
                assert_eq!(args["execution_metadata"], "reused");
                assert_eq!(args["historical_execution"]["exec_us"], 900_000);
                assert!(args.get("exec_us").is_none());
                assert!(args["re"].get("exec_us").is_none());
                if with_local_attempt {
                    assert_eq!(args["stages"]["execute_us"], 30_000);
                    assert_eq!(args["stages"]["execute_source"], "client_span");
                    assert_eq!(args["attempts"][0]["dur_us"], 30_000);
                    assert_eq!(args["winner"]["dur_us"], 5_000);
                } else {
                    assert!(args["stages"].get("execute_us").is_none());
                    assert!(args["stages"].get("execute_source").is_none());
                }
                let tr = out.trace();
                let extras = crate::analyses::load_extras(&tr);
                assert_eq!(extras.args[0].exec_us, None);
                assert_eq!(
                    extras.args[0].stages.as_ref().unwrap().execute_us,
                    if with_local_attempt { 30_000 } else { 0 },
                    "the reader preserves current spans without promoting historical metadata"
                );
            }
        }
    }

    /// An action that a cache served has a `cache` bar, whichever cache it was: one of the
    /// two action caches, a dep file, or remote execution's own cache. Its bar and the count
    /// of the cache hits go by the same sign.
    #[test]
    fn the_bar_of_an_action_that_any_cache_served_is_of_the_class_cache() {
        use buck2_data::ActionExecutionKind as Kind;
        let class = |kind: Kind| {
            let (d, _scratch) = crate::scratch_dir();
            let log = testlog::cached_execution_log(&d, kind as i32, false, false);
            let tr = run(&Source::Path(log), &d, &d, false).unwrap().trace();
            let action = tr
                .acts
                .iter()
                .find(|act| act.flags & crate::types::F_NOT_RECIPE == 0)
                .expect("the log has one action");
            let hit = action.flags & crate::types::F_CACHE_HIT != 0;
            assert_eq!(tr.n_hits, usize::from(hit), "{kind:?}");
            (crate::types::CLASS_NAMES[usize::from(action.color)], hit)
        };
        for served in [
            Kind::ActionCache,
            Kind::LocalActionCache,
            Kind::LocalDepFile,
            Kind::RemoteDepFileCache,
            Kind::RemoteServedFromCache,
        ] {
            assert_eq!(class(served), ("cache", true), "{served:?}");
        }
        // one that ran is of the kind that its category says
        for ran in [Kind::Local, Kind::Remote, Kind::RemoteDeduplicated] {
            assert_eq!(class(ran), ("object", false), "{ran:?}");
        }
    }

    #[test]
    fn remote_execution_missing_new_timing_fields_does_not_prove_reuse() {
        // Older/default RemoteCommand payloads have cache_hit=false and
        // cache_hit_type=0 (ActionCache), despite not identifying a hit.
        // Missing worker/CPU fields cannot resolve that ambiguity either.
        let (d, _scratch) = crate::scratch_dir();
        let log = testlog::cached_execution_log(&d, 2, false, false);
        let out = run(&Source::Path(log), &d, &d, false).unwrap();
        let rows: serde_json::Value = serde_json::from_str(&out.rows_text()).unwrap();
        let args = rows
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["cat"] == "recipe")
            .unwrap()
            .get("args")
            .unwrap();
        assert!(args.get("execution_metadata").is_none());
        assert!(args.get("historical_execution").is_none());
        assert_eq!(args["exec_us"], 900_000);
        assert_eq!(args["stages"]["execute_us"], 900_000);
        assert!(args["stages"].get("execute_source").is_none());
    }

    #[test]
    fn staging_names_never_collide_within_a_process() {
        let (d, _scratch) = crate::scratch_dir();
        let final_path = d.join("x-trace.json");
        let a = Staged::beside(final_path.clone());
        let b = Staged::beside(final_path.clone());
        assert_ne!(a.write_to, b.write_to);
        for s in [&a, &b] {
            assert!(s.write_to.to_string_lossy().ends_with(".partial"));
            assert_eq!(s.write_to.parent(), final_path.parent());
            assert_ne!(s.write_to, final_path);
        }
        std::fs::write(&a.write_to, b"a").unwrap();
        std::fs::write(&b.write_to, b"b").unwrap();
        let a_path = a.write_to.clone();
        drop(a);
        assert!(!a_path.exists(), "an unpublished staging file is removed");
        let published = b.publish().unwrap();
        assert_eq!(published, final_path);
        assert_eq!(std::fs::read(&final_path).unwrap(), b"b");
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 1);
    }

    #[test]
    fn re_ingest_with_no_usable_graph_leaves_nothing_of_the_earlier_graph() {
        let (d, _scratch) = crate::scratch_dir();
        let first = demo_log(&d, Some(1), true, true);
        let out = run(&Source::Path(first), &d, &d, false).unwrap();
        assert!(out.file().graph().unwrap().is_some());
        // the same build id, ingested from a log with no dependency
        // channels and no BuildGraphInfo: no graph can be made
        let second = cache_hit_log(&d);
        let again = run(&Source::Path(second), &d, &d, false).unwrap();
        assert_eq!(again.path, out.path, "one file a command");
        assert!(
            again.file().graph().unwrap().is_none(),
            "the earlier conversion is gone whole, its graph with it"
        );
        again.trace();
    }

    /// A graph made from a torn copy of a build does not go with the trace
    /// of the whole log: the stamps differ, so the pair is refused.
    #[test]
    fn a_torn_and_a_whole_copy_of_one_build_do_not_pair() {
        let (d1, _scratch1) = crate::scratch_dir();
        let whole = run(
            &Source::Path(demo_log(&d1, Some(1), true, true)),
            &d1,
            &d1,
            false,
        )
        .unwrap();
        let (d2, _scratch2) = crate::scratch_dir();
        let torn = run(
            &Source::Path(demo_log(&d2, Some(1), true, false)),
            &d2,
            &d2,
            false,
        )
        .unwrap();
        let tr = whole.trace();
        let own = whole.graph().unwrap();
        crate::graph::check_pair(&tr.runs[0], &own.meta).unwrap();
        let other = torn.graph().unwrap();
        assert_ne!(own.meta.capture, other.meta.capture);
        let err = crate::graph::check_pair(&tr.runs[0], &other.meta).unwrap_err();
        assert!(format!("{err:#}").contains("different capture"), "{err:#}");
    }

    #[test]
    fn graph_rows_keep_their_own_names_when_scan_order_differs_from_time_order() {
        // The consumer (`t2`) closes its span BEFORE the producer
        // (`t1`) even though it started later, so scan order and
        // timestamp order disagree and the lane sort's permutation of
        // `evs` is not the identity.  Every other synthetic log here
        // has the two orders equal, which is exactly why the row-name
        // desynchronisation this pins down was invisible to them.
        let (d, _scratch) = crate::scratch_dir();
        let log = reorder_log(&d);

        let out = run(&Source::Path(log), &d, &d, false).unwrap();
        let raw = out.graph_rows_text().unwrap().to_owned();
        let mut dep_rows = 0;
        for line in raw.lines().skip(1) {
            let v: serde_json::Value = serde_json::from_str(line).unwrap();
            let Some(t) = v.get("t").and_then(|x| x.as_str()) else {
                continue;
            };
            let deps = v.get("d").and_then(|x| x.as_array());
            if let Some(deps) = deps.filter(|d| !d.is_empty()) {
                dep_rows += 1;
                assert!(
                    t.starts_with("t2 "),
                    "the dep-carrying row must be the consumer, got `{t}`"
                );
                assert!(
                    deps[0].as_str().unwrap_or_default().starts_with("t1 "),
                    "the consumer's dep must be the producer, got {deps:?}"
                );
            }
        }
        assert_eq!(dep_rows, 1);
    }

    #[test]
    fn unknown_action_exit_remains_null_without_changing_failure_counts() {
        for failed in [false, true] {
            let (dir, _scratch) = crate::scratch_dir();
            let log = demo_log(&dir, Some(1), true, true);
            testlog::rewrite_action_ends(&log, |span, action| {
                if span == 10 {
                    action.failed = failed;
                    for command in &mut action.commands {
                        if let Some(details) = &mut command.details {
                            details.signed_exit_code = None;
                        }
                    }
                }
            });
            let out = run(&Source::Path(log), &dir, &dir, false)
                .expect("unknown exit should not prevent ingestion");
            let rows: serde_json::Value =
                serde_json::from_str(&out.rows_text()).expect("trace should be JSON");
            let rows = rows.as_array().expect("trace should be an array");
            let action = rows
                .iter()
                .find(|r| r["cat"] == "recipe" && r["args"]["span_id"] == 10)
                .expect("action should remain visible");
            assert_eq!(action["args"]["exit"], serde_json::Value::Null);
            assert_eq!(action["args"]["sig"], serde_json::Value::Null);
            let end = rows
                .iter()
                .find(|r| r["name"] == "run_end")
                .expect("run end should exist");
            assert_eq!(end["args"]["failed"], u64::from(failed));
        }
    }

    #[test]
    fn failed_action_keeps_the_measured_successful_command_and_explicit_failure() {
        let (d, _scratch) = crate::scratch_dir();
        let log = demo_log(&d, Some(1), true, true);
        testlog::rewrite_action_ends(&log, |span, action| {
            if span == 10 {
                action.failed = true;
                action.error = Some(buck2_data::action_execution_end::Error::MissingOutputs(
                    Default::default(),
                ));
            }
        });
        let out = run(&Source::Path(log), &d, &d, false).unwrap();
        let rows: serde_json::Value = serde_json::from_str(&out.rows_text()).unwrap();
        let action = rows
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["cat"] == "recipe" && r["args"]["span_id"] == 10)
            .unwrap();
        assert_eq!(action["args"]["exit"], 0);
        assert_eq!(action["args"]["failed"], true);
        assert_eq!(action["args"]["error_kind"], "missing_outputs");
        assert_eq!(action["args"]["winner"]["status"], "Success");
        let end = rows
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["name"] == "run_end")
            .unwrap();
        assert_eq!(end["args"]["failed"], 1);
        assert!(end["args"].get("remade").is_none() && end["args"].get("uptodate").is_none());
    }

    #[test]
    fn unfinished_walk_keeps_trace_and_counts_only_dangling_tsets() {
        let (d, _scratch) = crate::scratch_dir();
        let mut footer = FooterSpec::exact(1, false);
        footer.unfinished_walk = true;
        let log = demo_log_with(
            &d,
            DemoOpts {
                footer: Some(footer),
                define_tset: false,
                with_result: true,
                with_start_stamp: true,
                with_command_end: true,
            },
        );
        let out = run(&Source::Path(log), &d, &d, false).unwrap();
        let graph = out.graph().unwrap();
        let coverage = graph.meta.coverage.unwrap();
        assert_eq!(coverage.dangling_tsets, Some(1));
        assert_eq!(coverage.dangling_deps, Some(0));
        assert_eq!(out.dep_capture.is_complete(), Some(false));
        assert!(
            out.warnings
                .iter()
                .any(|w| w.contains("unfinished definition walk")),
            "{:?}",
            out.warnings
        );
    }

    #[test]
    fn recording_presence_not_edge_count_controls_graph_publication() {
        for dangling in [false, true] {
            let (d, _scratch) = crate::scratch_dir();
            let log = demo_log(&d, Some(1), false, true);
            testlog::rewrite_action_ends(&log, |_, action| {
                action.graph_producers = Some(buck2_data::ActionGraphProducers {
                    reused_ids: if dangling { vec![0] } else { vec![] },
                    ..Default::default()
                });
            });
            let out = run(&Source::Path(log), &d, &d, false).unwrap();
            let graph = out.graph().unwrap();
            let coverage = graph.meta.coverage.unwrap();
            assert_eq!(coverage.action_rows, Some(2));
            assert_eq!(coverage.edges, Some(0));
            assert_eq!(coverage.dangling_deps, Some(if dangling { 2 } else { 0 }));
            assert!(!out.graph_rows_text().unwrap().contains("cp_chain"));
        }
    }

    #[test]
    fn conflicting_capture_records_stay_visible_and_never_replace_the_first_footer() {
        use buck2_cli_proto::command_progress::Progress;
        use buck2_data::buck_event::Data;
        use buck2_data::instant_event::Data as Instant;
        for conflict in [false, true] {
            let (d, _scratch) = crate::scratch_dir();
            let log = demo_log(&d, Some(1), true, true);
            testlog::rewrite(&log, |records| {
                let mut duplicate = records.iter().find(|record| matches!(&record.progress,
                    Some(Progress::Event(event)) if matches!(&event.data,
                    Some(Data::Instant(instant)) if matches!(&instant.data, Some(Instant::ActionGraphFooter(_)))))).unwrap().clone();
                if let Some(Progress::Event(event)) = &mut duplicate.progress
                    && let Some(Data::Instant(instant)) = &mut event.data
                    && let Some(Instant::ActionGraphFooter(footer)) = &mut instant.data
                {
                    event.timestamp = None;
                    if conflict {
                        footer.action_ends = 99;
                    }
                }
                records.push(duplicate);
            });
            let out = run(&Source::Path(log), &d, &d, false).unwrap();
            let CaptureState::Started(state) = out.dep_capture else {
                panic!("capture missing");
            };
            assert_eq!(state.declared.actions_recorded, Some(2));
            assert_eq!(state.integrity.conflicting_footers, u64::from(conflict));
            assert_eq!(state.is_complete(), !conflict);
        }
    }

    #[test]
    fn duplicate_completed_producer_ids_cannot_rebind_dependencies_or_stages() {
        use buck2_cli_proto::command_progress::Progress;
        use buck2_data::buck_event::Data;
        let (dir, _scratch) = crate::scratch_dir();
        let log = demo_log(&dir, Some(1), true, true);
        testlog::rewrite(&log, |records| {
            let mut start = records.iter().find(|r| matches!(&r.progress,
                Some(Progress::Event(e)) if matches!(&e.data, Some(Data::SpanStart(s))
                    if matches!(s.data, Some(buck2_data::span_start_event::Data::ActionExecution(_)))))).unwrap().clone();
            let Some(Progress::Event(start_event)) = &mut start.progress else {
                unreachable!()
            };
            let sid = start_event.span_id;
            let Some(Data::SpanStart(s)) = &mut start_event.data else {
                unreachable!()
            };
            let Some(buck2_data::span_start_event::Data::ActionExecution(action)) = &mut s.data
            else {
                unreachable!()
            };
            let key = action.key.as_mut().unwrap();
            key.key.push_str("-conflicting-producer");
            let new_key = key.clone();
            let mut end = records.iter().find(|r| matches!(&r.progress,
                Some(Progress::Event(e)) if e.span_id == sid && matches!(&e.data, Some(Data::SpanEnd(s))
                    if matches!(s.data, Some(buck2_data::span_end_event::Data::ActionExecution(_)))))).unwrap().clone();
            let Some(Progress::Event(end_event)) = &mut end.progress else {
                unreachable!()
            };
            let Some(Data::SpanEnd(e)) = &mut end_event.data else {
                unreachable!()
            };
            let Some(buck2_data::span_end_event::Data::ActionExecution(action)) = &mut e.data
            else {
                unreachable!()
            };
            action.key = Some(new_key);
            records.extend([start, end]);
        });
        let runtime = testlog::runtime();
        let scan = runtime.block_on(scan::scan(&infer(&log).unwrap())).unwrap();
        assert_eq!(scan.integrity.ambiguous_producer_spans, 1);
        assert_eq!(scan.ambiguous_spans.len(), 1);
        for sid in &scan.ambiguous_spans {
            assert!(!scan.stages.contains_key(sid));
        }
        let out = run(&Source::Path(log), &dir, &dir, false).unwrap();
        let CaptureState::Started(capture) = out.dep_capture else {
            unreachable!()
        };
        assert!(!capture.is_complete());
        assert_eq!(capture.integrity.ambiguous_producer_spans, 1);
    }

    #[test]
    fn file_watcher_metadata_distinguishes_producer_counts_from_retained_paths() {
        use buck2_data::buck_event::Data;
        let (dir, _scratch) = crate::scratch_dir();
        let log = testlog::command_profile_log(&dir);
        testlog::rewrite_events(&log, |event| {
            if let Some(Data::SpanEnd(end)) = &mut event.data
                && let Some(buck2_data::span_end_event::Data::FileWatcher(watcher)) = &mut end.data
            {
                watcher.stats = Some(buck2_data::FileWatcherStats {
                    fresh_instance: true,
                    events_total: 40_000,
                    events_processed: 25_000,
                    incomplete_events_reason: Some("producer path list is incomplete".to_owned()),
                    events: (0..10_005)
                        .map(|n| buck2_data::FileWatcherEvent {
                            path: format!("path-{}", n % 3),
                            ..Default::default()
                        })
                        .collect(),
                    ..Default::default()
                });
            }
        });
        let out = run(&Source::Path(log), &dir, &dir, false).unwrap();
        let rows: serde_json::Value = serde_json::from_str(&out.rows_text()).unwrap();
        let header = rows
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["name"] == "run_start")
            .unwrap();
        assert_eq!(header["args"]["file_changes_total"], 3);
        assert_eq!(header["args"]["file_changes"].as_array().unwrap().len(), 3);
        let watcher = &header["args"]["file_watcher"];
        assert_eq!(watcher["events_processed"], 25_000);
        assert_eq!(watcher["events_total"], 40_000);
        assert_eq!(watcher["fresh_instance"], true);
        assert_eq!(watcher["paths_truncated"], true);
        assert_eq!(
            watcher["incomplete_events_reasons"],
            serde_json::json!(["producer path list is incomplete"])
        );
    }

    #[test]
    fn a_converted_log_says_what_it_takes_to_run_its_command_again() {
        use buck2_cli_proto::command_progress::Progress;
        use prost::Message as _;

        const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
        let (dir, _scratch) = crate::scratch_dir();
        let log = demo_log(&dir, Some(1), true, true);
        // What was typed named an argument file, which the log also holds read out.
        let bytes = std::fs::read(&log).unwrap();
        let mut rest = bytes.as_slice();
        let mut invocation = buck2_data::Invocation::decode_length_delimited(&mut rest).unwrap();
        invocation.command_line_args = ["buck2", "build", "@mode/opt", "//demo:lib"]
            .map(str::to_owned)
            .to_vec();
        invocation.expanded_command_line_args = ["buck2", "build", "--modifier=opt", "//demo:lib"]
            .map(str::to_owned)
            .to_vec();
        invocation.working_dir = "/repo/fbcode".to_owned();
        let mut rewritten = invocation.encode_length_delimited_to_vec();
        rewritten.extend_from_slice(rest);
        std::fs::write(&log, rewritten).unwrap();
        // The commit and whether anything was left uncommitted come in events of their own.
        // Neither depends on when its event came, so one of them has no time.
        testlog::rewrite(&log, |records| {
            let said = |revision: buck2_data::VersionControlRevision, timed: bool| {
                buck2_cli_proto::CommandProgress {
                    progress: Some(Progress::Event(Box::new(buck2_data::BuckEvent {
                        timestamp: timed.then_some(prost_types::Timestamp {
                            seconds: 1_700_000_001,
                            nanos: 0,
                        }),
                        data: Some(buck2_data::buck_event::Data::Instant(
                            buck2_data::InstantEvent {
                                data: Some(
                                    buck2_data::instant_event::Data::VersionControlRevision(
                                        revision,
                                    ),
                                ),
                            },
                        )),
                        ..Default::default()
                    }))),
                }
            };
            records.insert(
                1,
                said(
                    buck2_data::VersionControlRevision {
                        has_local_changes: Some(true),
                        ..Default::default()
                    },
                    false,
                ),
            );
            records.insert(
                1,
                said(
                    buck2_data::VersionControlRevision {
                        hg_revision: Some(COMMIT.to_owned()),
                        ..Default::default()
                    },
                    true,
                ),
            );
        });

        let out = run(&Source::Path(log), &dir, &dir, false).unwrap();
        let rows: serde_json::Value = serde_json::from_str(&out.rows_text()).unwrap();
        let header = rows
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["name"] == "run_start")
            .unwrap();
        assert_eq!(
            header["args"]["argv"],
            serde_json::json!(["buck2", "build", "--modifier=opt", "//demo:lib"]),
            "the command line that is shown is still the one with its argument files read out"
        );
        assert_eq!(
            header["args"]["typed"],
            serde_json::json!(["buck2", "build", "@mode/opt", "//demo:lib"])
        );
        assert_eq!(header["args"]["vcs"], "hg");
        assert_eq!(header["args"]["commit"], COMMIT);
        assert_eq!(header["args"]["local_changes"], true);
        assert_eq!(header["args"]["project_root"], "/repo");

        // and the capture that is read back gives the commands
        let trace = out.trace();
        let again = crate::rerun::Again::of(&trace.runs[0]).unwrap();
        assert_eq!(
            again.script(false),
            format!(
                "# It ran with uncommitted changes. No log holds those: this runs the commit \
                 alone.\n\
                 sl goto {COMMIT}\n\
                 cd fbcode\n\
                 # A Buck2 daemon that has built this before leaves a run nothing to record. \
                 This stops it, and with it any other command it is running.\n\
                 buck2 --client-metadata id=retrace kill\n\
                 buck2 --client-metadata id=retrace build @mode/opt //demo:lib \
                 --log-action-graph"
            )
        );
    }

    #[test]
    fn a_log_that_names_no_commit_gives_a_run_header_without_one() {
        let (dir, _scratch) = crate::scratch_dir();
        let log = demo_log(&dir, Some(1), true, true);
        let out = run(&Source::Path(log), &dir, &dir, false).unwrap();
        let rows: serde_json::Value = serde_json::from_str(&out.rows_text()).unwrap();
        let header = rows
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["name"] == "run_start")
            .unwrap();
        for unsaid in ["commit", "vcs", "local_changes", "typed"] {
            assert!(header["args"].get(unsaid).is_none(), "{unsaid}");
        }
        let trace = out.trace();
        let again = crate::rerun::Again::of(&trace.runs[0]).unwrap();
        assert_eq!(again.commit, None);
        assert_eq!(again.local_changes, None);
    }

    #[test]
    fn missing_machine_memory_is_not_emitted_as_zero() {
        use buck2_data::buck_event::Data;
        let (dir, _scratch) = crate::scratch_dir();
        let log = demo_log(&dir, Some(1), true, true);
        testlog::rewrite_events(&log, |event| {
            if let Some(Data::Instant(instant)) = &mut event.data
                && let Some(buck2_data::instant_event::Data::SystemInfo(info)) = &mut instant.data
            {
                info.system_total_memory_bytes = None;
            }
        });
        let out = run(&Source::Path(log), &dir, &dir, false).unwrap();
        let bytes = out.rows_text();
        let rows: serde_json::Value = serde_json::from_str(&bytes).unwrap();
        let header = rows
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["name"] == "run_start")
            .unwrap();
        assert!(header["args"].get("mem").is_none());
    }

    #[test]
    fn concatenated_invocation_does_not_silently_start_another_command() {
        use prost::Message as _;
        let (dir, _scratch) = crate::scratch_dir();
        let log = demo_log(&dir, Some(1), true, true);
        let mut bytes = std::fs::read(&log).unwrap();
        bytes.extend(
            buck2_data::Invocation {
                command_line_args: vec!["buck2".to_owned(), "query".to_owned()],
                trace_id: Some("00000000-0000-0000-0000-000000000000".to_owned()),
                ..Default::default()
            }
            .encode_length_delimited_to_vec(),
        );
        std::fs::write(&log, bytes).unwrap();
        let out = run(&Source::Path(log), &dir, &dir, false).unwrap();
        let CaptureState::Started(capture) = out.dep_capture else {
            unreachable!()
        };
        assert!(capture.decode_error.is_some());
        assert!(!capture.is_complete());
        assert_eq!(
            out.outcome,
            Outcome::Success,
            "the first command Result was retained"
        );
    }

    /// A log that was recorded under a capture schema this build does not read is refused,
    /// by the number of that schema.
    #[test]
    fn a_log_of_a_foreign_capture_schema_is_refused_by_name() {
        // what the case shows, and the log
        let foreign: [(&str, fn(&Path) -> PathBuf); 3] = [
            ("a whole log", |d| demo_log(d, Some(9), true, true)),
            // pre-stamp recorders wrote only the footer; the end-of-scan
            // check must refuse on its own, not just via the start stamp
            ("a footer with no start stamp", |d| {
                testlog::demo_log_opts(d, Some(9), true, true, false)
            }),
            ("a torn log, by its start stamp", |d| {
                torn_log_with_start_stamp(d, 9)
            }),
        ];
        for (what, log) in foreign {
            let (d, _scratch) = crate::scratch_dir();
            let err = run(&Source::Path(log(&d)), &d, &d, false)
                .expect_err(what)
                .to_string();
            assert!(err.contains("schema 9"), "{what}: {err}");
            assert!(err.contains("reads schemas 1 to 2"), "{what}: {err}");
        }
    }

    #[test]
    fn a_torn_log_with_a_matching_stamp_degrades_instead_of_refusing() {
        let (d, _scratch) = crate::scratch_dir();
        let log = torn_log_with_start_stamp(&d, 1);
        let out = run(&Source::Path(log), &d, &d, false).unwrap();
        assert!(
            out.status_lines.iter().any(|s| s.contains("ends early")),
            "{:?}",
            out.status_lines
        );
    }

    /// A build killed before its result: the run_end says so instead
    /// of inventing exit 0, and every reader of the outcome agrees.
    #[test]
    fn no_result_and_no_command_end_leave_the_outcome_unknown() {
        let (d, _scratch) = crate::scratch_dir();
        let log = torn_log_with_start_stamp(&d, 1);
        let out = run(&Source::Path(log), &d, &d, false).unwrap();
        assert_eq!(out.outcome, Outcome::Unknown);
        assert!(
            out.status_lines
                .iter()
                .any(|s| s.starts_with("command outcome: unknown")),
            "{:?}",
            out.status_lines
        );
        assert!(
            out.status_lines
                .iter()
                .any(|s| s.starts_with("capture: no dependency-capture footer")),
            "{:?}",
            out.status_lines
        );
        let raw = out.rows_text();
        assert!(raw.contains("\"exit\":null"), "{raw}");
        assert!(raw.contains("\"outcome\":\"unknown\""), "{raw}");

        let tr = out.trace();
        let r = &tr.runs[0];
        assert!(r.ended);
        assert_eq!(r.result, None);
        assert_eq!(r.outcome, Outcome::Unknown);
        let Some(CaptureState::Started(c)) = &r.dep_capture else {
            panic!("{:?}", r.dep_capture);
        };
        assert!(!c.footer_present && !c.command_result_seen && !c.command_end_seen);
        assert!(!c.is_complete());
        assert!(
            tr.health
                .warnings
                .iter()
                .any(|w| w.contains("outcome is unknown")),
            "{:?}",
            tr.health.warnings
        );
        assert!(
            tr.health
                .warnings
                .iter()
                .any(|w| w.contains("no dependency-capture footer")),
            "{:?}",
            tr.health.warnings
        );

        // the overview row never calls it a success
        let x = crate::analyses::load_extras(&tr);
        let f = crate::analyses::Facts::for_run(&tr, &x, None).unwrap();
        let o = crate::analyses::overview_facts(&f);
        let rows = crate::analyses::overview_rows(&f, &o, None, &crate::analyses::fmt_when_utc);
        let result = rows
            .iter()
            .find(|r| r.key == "Result")
            .expect("a Result row");
        assert!(result.value.starts_with("unknown"), "{}", result.value);
        assert!(!result.value.contains("success"), "{}", result.value);
    }

    #[test]
    fn footer_counts_that_disagree_mark_the_capture_incomplete() {
        let (d, _scratch) = crate::scratch_dir();
        let log = demo_log_with(
            &d,
            DemoOpts {
                footer: Some(FooterSpec {
                    action_ends: 999,
                    ..FooterSpec::exact(1, true)
                }),
                define_tset: true,
                with_result: true,
                with_start_stamp: true,
                with_command_end: true,
            },
        );
        let out = run(&Source::Path(log), &d, &d, false).unwrap();
        assert_eq!(out.outcome, Outcome::Success);
        assert!(
            out.status_lines
                .iter()
                .any(|s| s.contains("declares 999 action(s), 2 were recorded")),
            "{:?}",
            out.status_lines
        );
        let tr = out.trace();
        let r = &tr.runs[0];
        assert_eq!(
            r.outcome,
            Outcome::Success,
            "outcome and completeness are independent"
        );
        assert_eq!(
            r.dep_capture.as_ref().and_then(|c| c.is_complete()),
            Some(false)
        );
        assert!(
            tr.health
                .warnings
                .iter()
                .any(|w| w.contains("999") && w.contains("2 were recorded")),
            "{:?}",
            tr.health.warnings
        );
        let g = out.graph().unwrap();
        let Some(CaptureState::Started(c)) = &g.meta.coverage.as_ref().unwrap().dep_capture else {
            panic!("{:?}", g.meta.coverage);
        };
        assert_eq!(c.declared.actions_recorded, Some(999));
        assert_eq!(c.observed.actions_recorded, Some(2));
        assert_eq!(c.finality, Finality::Final);
    }

    #[test]
    fn a_concurrent_command_leaves_a_complete_capture_partial() {
        use buck2_cli_proto::command_progress::Progress;

        let (d, _scratch) = crate::scratch_dir();
        let log = demo_log(&d, Some(1), true, true);
        let alone = run(&Source::Path(log.clone()), &d, &d, false).unwrap();
        assert_eq!(alone.dep_capture.is_complete(), Some(true));
        testlog::rewrite(&log, |records| {
            records.insert(
                1,
                buck2_cli_proto::CommandProgress {
                    progress: Some(Progress::Event(Box::new(buck2_data::BuckEvent {
                        trace_id: testlog::RUN_ID.to_owned(),
                        data: Some(buck2_data::buck_event::Data::Instant(
                            buck2_data::InstantEvent {
                                data: Some(
                                    buck2_data::ConcurrentCommands {
                                        trace_ids: vec![
                                            "other-trace".to_owned(),
                                            testlog::RUN_ID.to_owned(),
                                        ],
                                    }
                                    .into(),
                                ),
                            },
                        )),
                        ..Default::default()
                    }))),
                },
            );
        });
        let out = run(&Source::Path(log), &d, &d, false).unwrap();
        let CaptureState::Started(c) = &out.dep_capture else {
            panic!("started");
        };
        assert_eq!(
            c.concurrent_commands,
            ["other-trace"],
            "its own trace id is not another command"
        );
        assert!(!c.is_complete() && c.omission_only());
        let tr = out.trace();
        assert!(
            tr.health
                .warnings
                .iter()
                .any(|w| w.contains("ran alongside 1 other command")),
            "{:?}",
            tr.health.warnings
        );
    }

    #[test]
    fn a_nonfinal_footer_is_incomplete_even_when_every_count_agrees() {
        let nonfinal = FooterSpec {
            nonfinal: true,
            ..FooterSpec::exact(1, true)
        };
        let (d, _scratch) = crate::scratch_dir();
        let log = demo_log_with(
            &d,
            DemoOpts {
                footer: Some(nonfinal),
                define_tset: true,
                with_result: true,
                with_start_stamp: true,
                with_command_end: true,
            },
        );
        let out = run(&Source::Path(log), &d, &d, false).unwrap();
        let CaptureState::Started(c) = &out.dep_capture else {
            panic!("started");
        };
        assert_eq!(c.finality, Finality::Nonfinal);
        assert!(!c.is_complete());
        assert_eq!(c.declared.actions_recorded, c.observed.actions_recorded);
        let tr = out.trace();
        assert!(
            tr.health.warnings.iter().any(|w| w.contains("nonfinal")),
            "{:?}",
            tr.health.warnings
        );

        // an undefined definition under a nonfinal footer is an expected
        // gap, counted as dangling rather than refused
        let (d, _scratch) = crate::scratch_dir();
        let log = demo_log_with(
            &d,
            DemoOpts {
                footer: Some(FooterSpec {
                    nonfinal: true,
                    ..FooterSpec::exact(1, false)
                }),
                define_tset: false,
                with_result: true,
                with_start_stamp: true,
                with_command_end: true,
            },
        );
        let out = run(&Source::Path(log), &d, &d, false).unwrap();
        assert!(
            out.warnings
                .iter()
                .any(|w| w.contains("nonfinal capture footer")),
            "{:?}",
            out.warnings
        );
        let g = out.graph().unwrap();
        assert_eq!(g.meta.coverage.as_ref().unwrap().dangling_tsets, Some(1));
    }

    /// A build run without the recorder has no capture; that is not a
    /// gap in one and must not warn.
    #[test]
    fn a_log_without_dependency_capture_is_not_a_gap() {
        let (d, _scratch) = crate::scratch_dir();
        let log = cache_hit_log(&d);
        let out = run(&Source::Path(log), &d, &d, false).unwrap();
        assert_eq!(out.dep_capture, CaptureState::NotEnabled);
        assert!(
            out.status_lines.iter().all(|s| !s.starts_with("capture:")),
            "{:?}",
            out.status_lines
        );
        let raw = out.rows_text();
        assert!(
            raw.contains("\"dep_capture\":{\"state\":\"not-enabled\"}"),
            "{raw}"
        );
        let tr = out.trace();
        assert_eq!(tr.runs[0].dep_capture, Some(CaptureState::NotEnabled));
        assert!(
            tr.health.warnings.iter().all(|w| !w.contains("capture")),
            "{:?}",
            tr.health.warnings
        );
    }

    #[test]
    fn undefined_tset_on_a_complete_log_refuses_the_graph() {
        let (d, _scratch) = crate::scratch_dir();
        let log = demo_log(&d, Some(1), false, true);
        let err = run(&Source::Path(log), &d, &d, false)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("refusing to emit a silently-holed graph"),
            "{err}"
        );
        // a refusal publishes nothing and stages nothing behind
        let mut left: Vec<String> = std::fs::read_dir(&d)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(
            left,
            [format!("{RUN_ID}-ingest.lock"), "demo_events.pb".to_owned()],
            "the log and the lock it was converted under"
        );
    }

    #[test]
    fn the_local_cache_lists_a_converted_command_by_the_command_line_of_its_log() {
        let (d, _scratch) = crate::scratch_dir();
        let log = demo_log(&d, Some(1), true, true);
        let out = run(&Source::Path(log), &d, &d, false).unwrap();
        // as the header of the run has it, which is what the window shows of the build
        let rows: serde_json::Value = serde_json::from_str(&out.rows_text()).unwrap();
        let argv: Vec<String> = serde_json::from_value(rows[0]["args"]["argv"].clone())
            .expect("the header of the run has the command line");
        assert!(argv.len() > 1, "{argv:?}");
        let listed = store::list(&d);
        assert_eq!(listed.len(), 1);
        assert_eq!((listed[0].id.as_str(), &listed[0].args), (RUN_ID, &argv));
    }

    #[test]
    fn a_stop_while_the_graph_is_made_for_the_file_stops_the_conversion() {
        let (d, _scratch) = crate::scratch_dir();
        let path = infer(&demo_log(&d, Some(1), true, true)).unwrap();
        let handed_over = || {
            let scanned = testlog::runtime().block_on(scan::scan(&path)).unwrap();
            let file = Writer::create(&d.join("stopped.retrace")).unwrap();
            let mut memory = InMemory::beside(file, "stopped", Want::TRACE_ALONE);
            emit::emit_with_execution(scanned, &mut memory, false, "stamp", None, None).unwrap();
            let (built, file) = memory.into_built().unwrap();
            (built.graph.expect("the log has a graph"), file.unwrap())
        };
        let (rows, mut file) = handed_over();
        let stop = AtomicBool::new(true);
        let mut warnings = Vec::new();
        let stopped = keep_graph(rows, &mut file, Some(&stop), &mut warnings).unwrap_err();
        assert_eq!(stopped.to_string(), "ingestion cancelled");
        drop(file);
        assert!(
            std::fs::read_dir(&d).unwrap().all(|e| !e
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains("retrace")),
            "a conversion that is stopped leaves no file behind, whole or in part"
        );
        // the same rows, with nobody saying stop
        let (rows, mut file) = handed_over();
        stop.store(false, Ordering::Relaxed);
        let graph = keep_graph(rows, &mut file, Some(&stop), &mut warnings).unwrap();
        assert!(graph.is_some_and(|graph| graph.n_edges > 0));
        assert_eq!(warnings, Vec::<String>::new());
    }

    #[test]
    fn rows_that_make_no_graph_leave_the_conversion_without_one_and_say_why() {
        let (d, _scratch) = crate::scratch_dir();
        // A row that depends on a target that no row defines, in a graph that is whole: the
        // loader refuses it. No log gives such rows: the emission leaves out what refers to
        // nothing before it hands the rows over.
        let header = br#"{"graph":{"dir":"/repo","goals":[],"run":"r","enc":2,"kind":"full"}}"#;
        let mut rows = UnwrittenRows::new("the build", header.to_vec(), 2, (1, 1));
        let name = |number: u32| ["a", "b"][number as usize];
        rows.row(0, &[1], false, &name).unwrap();
        // a file as it is once its rows have ended
        let mut file = Writer::create(&d.join("no-graph.retrace")).unwrap();
        file.rows(b"[\n]\n").unwrap();
        let no_rows = crate::parse::RowsRead::default();
        let trace = crate::parse::trace_of_unwritten_rows("", no_rows, Vec::new(), 0, &|| Ok(()));
        file.trace(&trace.unwrap()).unwrap();

        let mut warnings = Vec::new();
        let graph = keep_graph(rows, &mut file, None, &mut warnings).unwrap();
        assert!(graph.is_none());
        let [warning] = warnings.as_slice() else {
            panic!("one warning: {warnings:?}");
        };
        assert!(
            warning.starts_with(
                "ignoring the dependency graph: the build: 0 tset join(s) and 1 dep target(s) \
                 are referenced but never defined"
            ),
            "{warning}"
        );
        // and the file is published with no graph
        let of = Of {
            conversion_version: cache::CONVERSION_VERSION,
            run: String::new(),
            capture: String::new(),
            phases: false,
        };
        let published = file.publish(&of, &Note::default()).unwrap();
        assert!(kept(&published).unwrap().graph().unwrap().is_none());
    }

    #[test]
    fn a_log_that_cannot_be_looked_at_again_is_taken_for_one_that_changed() {
        let failed = || Err(anyhow::anyhow!("file changed during cache validation"));
        assert!(still_the_log(Ok(true), None).unwrap());
        assert!(!still_the_log(Ok(false), None).unwrap());
        assert!(
            !still_the_log(failed(), None).unwrap(),
            "the conversion is made: it is kept, and not for a later open to find"
        );
        let stop = AtomicBool::new(true);
        let stopped = still_the_log(failed(), Some(&stop)).unwrap_err();
        assert_eq!(stopped.to_string(), "ingestion cancelled");
        stop.store(false, Ordering::Relaxed);
        assert!(!still_the_log(failed(), Some(&stop)).unwrap());
    }

    #[test]
    fn undefined_tset_on_a_truncated_log_degrades_to_dangling() {
        let (d, _scratch) = crate::scratch_dir();
        let log = demo_log(&d, Some(1), false, false);
        let out = run(&Source::Path(log), &d, &d, false).unwrap();
        assert!(
            out.warnings.iter().any(|w| w.contains("truncated")),
            "{:?}",
            out.warnings
        );
        let g = out.graph().unwrap();
        assert_eq!(g.meta.coverage.as_ref().unwrap().dangling_tsets, Some(1));
    }

    #[test]
    fn a_decode_failure_is_not_reported_as_a_cancelled_build() {
        // A finished build with one unreadable frame appended: wire type
        // 6 exists in no protobuf encoding, so the stream stops on an
        // error instead of at a clean end.  Both endings shorten the
        // scan by the same visible amount, and naming this one a
        // cancelled build sends the reader hunting for a build that
        // never went wrong.
        let (d, _scratch) = crate::scratch_dir();
        let log = demo_log(&d, Some(1), true, true);
        let mut bytes = std::fs::read(&log).unwrap();
        bytes.extend_from_slice(&[0x01, 0x0e]);
        std::fs::write(&log, &bytes).unwrap();

        let out = run(&Source::Path(log), &d, &d, false).unwrap();
        let reported = out
            .warnings
            .iter()
            .find(|s| s.contains("stopped decoding"))
            .unwrap_or_else(|| panic!("no decode failure reported: {:?}", out.warnings));
        assert!(
            reported.contains("invalid wire type value: 6"),
            "{reported}"
        );
        assert!(
            out.warnings
                .iter()
                .any(|s| s.contains("Only the readable prefix is shown"))
        );
        assert!(out.status_lines.iter().all(|s| !s.starts_with("error:")));
        assert!(
            out.status_lines.iter().all(|s| !s.contains("cancelled or")),
            "{:?}",
            out.status_lines
        );
        // the Result frame precedes the garbage: the outcome is known
        // while the capture is not complete
        assert_eq!(out.outcome, Outcome::Success);
        let tr = out.trace();
        let Some(CaptureState::Started(c)) = &tr.runs[0].dep_capture else {
            panic!("{:?}", tr.runs[0].dep_capture);
        };
        let error = c
            .decode_error
            .as_deref()
            .expect("decode error survives in capture metadata");
        assert!(
            reported.contains(error),
            "warning lost the recorded decoder error: {reported}"
        );
        assert!(c.records_read.is_some_and(|records| records > 0));
        assert!(!c.is_complete());
        assert_eq!(tr.runs[0].outcome, Outcome::Success);
    }

    #[test]
    fn classify_source_recognizes_ids_and_log_files() {
        assert!(matches!(classify_source(RUN_ID), Some(Source::TraceId(..))));
        assert!(matches!(
            classify_source("x/y/foo.pb.zst"),
            Some(Source::Path(..))
        ));
        assert!(classify_source("build-trace.json").is_none());
        assert!(classify_source("11111111-2222-3333-4444-55555555555z").is_none());
        assert!(matches!(
            classify_source(&format!("https://example.com/commands/{RUN_ID}?tab=timeline")),
            Some(Source::TraceId(id)) if id == RUN_ID
        ));
        assert!(
            classify_source("https://example.com/commands").is_none(),
            "a link with no ID in it names nothing"
        );
        assert!(
            classify_source(&format!("/tmp/{RUN_ID}-trace.json")).is_none(),
            "an ID in a file name is part of the name"
        );
    }

    /// The reader takes the presence of `args.cache` as the hit signal and
    /// never looks at the `hit` field inside it, so attaching the object to
    /// an action the cache did not serve would inflate every hit rate the
    /// tool reports. Pin both directions of that contract.
    #[test]
    fn only_a_cache_served_action_carries_a_cache_object() {
        let (d, _scratch) = crate::scratch_dir();
        let log = cache_hit_log(&d);

        let out = run(&Source::Path(log), &d, &d, false).unwrap();
        let raw = out.rows_text();
        assert_eq!(raw.matches("\"hit\":true").count(), 1, "{raw}");
        assert!(raw.contains("\"hits\":1"), "{raw}");
        assert!(raw.contains("\"restored_bytes\":4096"), "{raw}");

        let tr = out.trace();
        assert_eq!(tr.acts.len(), 2);
        assert_eq!(tr.n_hits, 1);
        assert_eq!(
            tr.acts
                .iter()
                .filter(|a| a.flags & crate::types::F_CACHE_HIT != 0)
                .count(),
            1
        );
    }
}
