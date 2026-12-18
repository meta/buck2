/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! Reuse completed conversions without decoding the event stream again.
//!
//! A build UUID is only a lookup key: growing/torn copies of one build can
//! carry different captures. A conversion file says which event log it is the
//! conversion of: its note has the log's path and file identity, and its header
//! the converter's version and options. Fast validation uses stat identity on
//! Unix; platforms without change-time identity conservatively hash the source.
//! A conversion that is found is read there and then, under the command's
//! lock: a file that does not give the build it was written with is a miss
//! like any other, and the log is converted again.
//!
//! Writers hold a per-key cross-process lock through publication. A file gets
//! its name once it is whole; a crash before that is a miss.

#[cfg(not(unix))]
use std::fs::File;
#[cfg(any(not(unix), test))]
use std::io::Read;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::SystemTime;

use buck2_event_log::read::EventLogPathBuf;
use serde::Deserialize;
use serde::Serialize;

use super::IngestOutput;
use super::unwritten::Want;
use crate::conversion;
use crate::conversion::Build;
use crate::conversion::Conversion;
use crate::conversion::Note;
use crate::types::CaptureState;
use crate::types::Outcome;

/// Bump when scan/emission semantics change, even if the wire format does
/// not. This is deliberately independent of GUI-only binary rebuilds.
/// Version 22 has a row for each step of the command itself: a wait for another command, a
/// sync of the file watcher, the sending of a file to a device.
pub(super) const CONVERSION_VERSION: u32 = 22;

#[cfg(not(unix))]
fn content_digest(path: &Path, cancel: Option<&AtomicBool>) -> anyhow::Result<[u8; 20]> {
    super::check_cancel(cancel)?;
    let before = FileIdentity::read(path)?;
    let mut file = File::open(path)?;
    let digest = digest_reader(&mut file, cancel)?;
    anyhow::ensure!(
        FileIdentity::read(path)? == before,
        "file changed during cache validation"
    );
    Ok(digest)
}

#[cfg(any(not(unix), test))]
fn digest_reader(reader: &mut impl Read, cancel: Option<&AtomicBool>) -> anyhow::Result<[u8; 20]> {
    use sha1::Digest as _;

    let mut hash = sha1::Sha1::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        super::check_cancel(cancel)?;
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hash.update(&buffer[..read]);
    }
    super::check_cancel(cancel)?;
    Ok(hash.finalize().into())
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(super) struct FileIdentity {
    bytes: u64,
    modified: SystemTime,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(unix)]
    changed_seconds: i64,
    #[cfg(unix)]
    changed_nanos: i64,
}

impl FileIdentity {
    pub(super) fn read(path: &Path) -> anyhow::Result<Self> {
        let m = std::fs::metadata(path)?;
        anyhow::ensure!(m.is_file(), "{} is not a regular file", path.display());
        Ok(Self {
            bytes: m.len(),
            modified: m.modified()?,
            #[cfg(unix)]
            device: m.dev(),
            #[cfg(unix)]
            inode: m.ino(),
            #[cfg(unix)]
            changed_seconds: m.ctime(),
            #[cfg(unix)]
            changed_nanos: m.ctime_nsec(),
        })
    }
}

/// An event log as a conversion is asked of it: where it is, which command it is of, and
/// which file it is. On platforms without change-time/inode metadata, length and mtime do
/// not detect a same-sized replacement copied with preserved timestamps, so the log's
/// contents are hashed there. Unix keeps the cheap metadata path.
#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(super) struct Request {
    pub(super) trace_id: String,
    source: PathBuf,
    identity: FileIdentity,
    #[cfg(not(unix))]
    source_digest: [u8; 20],
}

impl Request {
    /// Called after the header's per-command lock is held. A source may have
    /// been replaced while waiting for that lock; never use another command's
    /// conversion or publish its file under the first command's lock.
    pub(super) fn read_for_locked_run(
        log: &EventLogPathBuf,
        locked_run: &str,
        cancel: Option<&AtomicBool>,
    ) -> anyhow::Result<Option<Self>> {
        // Cache bookkeeping is optional. If identity probing fails, native
        // scanning still validates against the original locked command ID.
        let request = Self::read_cancellable(log, cancel).ok();
        super::check_cancel(cancel)?;
        if let Some(request) = &request {
            anyhow::ensure!(
                request.trace_id == locked_run,
                "event log was replaced while acquiring its writer lock: locked command \
                 {locked_run}, but its current header names {}",
                request.trace_id
            );
        }
        Ok(request)
    }

    #[cfg(test)]
    fn read(log: &EventLogPathBuf) -> anyhow::Result<Self> {
        Self::read_cancellable(log, None)
    }

    fn read_cancellable(
        log: &EventLogPathBuf,
        cancel: Option<&AtomicBool>,
    ) -> anyhow::Result<Self> {
        super::check_cancel(cancel)?;
        let source = std::fs::canonicalize(log.path().as_path())?;
        let identity = FileIdentity::read(&source)?;
        #[cfg(not(unix))]
        let source_digest = content_digest(&source, cancel)?;
        let trace_id = super::trace_id(log)?;
        super::check_cancel(cancel)?;
        anyhow::ensure!(super::is_uuid(&trace_id), "invalid build UUID");
        let request = Self {
            trace_id,
            source,
            identity,
            #[cfg(not(unix))]
            source_digest,
        };
        anyhow::ensure!(
            FileIdentity::read(&request.source)? == request.identity,
            "event log changed while reading its header"
        );
        Ok(request)
    }

    #[cfg(test)]
    fn unchanged(&self) -> bool {
        self.unchanged_cancellable(None).unwrap_or(false)
    }

    pub(super) fn unchanged_cancellable(
        &self,
        cancel: Option<&AtomicBool>,
    ) -> anyhow::Result<bool> {
        super::check_cancel(cancel)?;
        if FileIdentity::read(&self.source).ok().as_ref() != Some(&self.identity) {
            return Ok(false);
        }
        #[cfg(not(unix))]
        {
            // Windows has no stable std API for change-time. Validate bytes
            // conservatively instead of trusting only size/mtime. This avoids
            // decompression and conversion, but does perform a sequential read.
            if content_digest(&self.source, cancel)? != self.source_digest {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// Where the conversion of the command `trace_id` is kept in `out_dir`.
pub(super) fn path(out_dir: &Path, trace_id: &str) -> PathBuf {
    out_dir.join(format!("{trace_id}.retrace"))
}

/// The conversion file of the command `trace_id` in `out_dir`, with its note.
fn open(out_dir: &Path, trace_id: &str) -> anyhow::Result<(Conversion, Note)> {
    let file = Conversion::open(&path(out_dir, trace_id), CONVERSION_VERSION)?;
    let note = file.note()?;
    Ok((file, note))
}

/// Whether `out_dir` holds a conversion of this build that was kept for a later open to
/// find, whether or not it can still be read. One that says of no log that it is its
/// conversion was not: the log was short of the whole build, or changed on the way.
pub(super) fn kept_for_reuse(out_dir: &Path, trace_id: &str) -> bool {
    match open(out_dir, trace_id) {
        Ok((_, note)) => !note.log.is_null(),
        Err(_) => path(out_dir, trace_id).exists(),
    }
}

/// An explicit build ID may reuse a previously converted arbitrary local
/// source without downloading another copy. Still require that exact source
/// to exist unchanged: a UUID alone cannot establish capture identity.
pub(super) fn lookup_id(
    id: &str,
    out_dir: &Path,
    phases: bool,
    want: Want<'_>,
    cancel: Option<&AtomicBool>,
) -> anyhow::Result<Option<(IngestOutput, anyhow::Result<Build>)>> {
    super::check_cancel(cancel)?;
    let id = id.to_ascii_lowercase();
    anyhow::ensure!(super::is_uuid(&id), "invalid build UUID");
    let (file, note) = open(out_dir, &id)?;
    let of_log: Request = serde_json::from_value(note.log.clone())?;
    if file.of().phases != phases
        || of_log.trace_id != id
        || FileIdentity::read(&of_log.source).ok().as_ref() != Some(&of_log.identity)
    {
        return Ok(None);
    }
    // read_cancellable validates source contents on non-Unix platforms. Do
    // not perform the same full hash once here and again while reading it.
    let request = Request::read_cancellable(&super::infer(&of_log.source)?, cancel)?;
    anyhow::ensure!(request.trace_id == id, "cached source build UUID mismatch");
    found(&request, file, note, phases, want, cancel)
}

/// The conversion of the log `request` that is kept in `out_dir`, with its build as `want`
/// asks for it, or with why it is not read: its rows are over `want`'s limit on the size
/// of an input. An error says why the conversion that is there is not to be used.
pub(super) fn lookup(
    request: &Request,
    out_dir: &Path,
    phases: bool,
    want: Want<'_>,
    cancel: Option<&AtomicBool>,
) -> anyhow::Result<Option<(IngestOutput, anyhow::Result<Build>)>> {
    super::check_cancel(cancel)?;
    let (file, note) = open(out_dir, &request.trace_id)?;
    found(request, file, note, phases, want, cancel)
}

/// Holds `file`, whose note is `note`, to the log `request` and to the options asked for,
/// and reads its build.
fn found(
    request: &Request,
    file: Conversion,
    note: Note,
    phases: bool,
    want: Want<'_>,
    cancel: Option<&AtomicBool>,
) -> anyhow::Result<Option<(IngestOutput, anyhow::Result<Build>)>> {
    let of_log: Request = serde_json::from_value(note.log)?;
    anyhow::ensure!(of_log == *request, "source file identity changed");
    anyhow::ensure!(file.of().phases == phases, "phase-export option changed");
    anyhow::ensure!(file.of().run == request.trace_id, "build UUID mismatch");
    // what each action ran is there, and is this conversion's
    file.store()?;
    let dep_capture = CaptureState::from_json(&note.dep_capture)
        .ok_or_else(|| anyhow::anyhow!("invalid cached capture state"))?;
    let outcome = match note.outcome.as_str() {
        "success" => Outcome::Success,
        "failed" => Outcome::Failed,
        "unknown" => Outcome::Unknown,
        _ => return Ok(None),
    };
    super::check_cancel(cancel)?;
    let mut status_lines = vec![format!(
        "retrace: reusing cached conversion for {} (event stream not decoded)",
        request.trace_id
    )];
    status_lines.extend(note.status_lines);
    let out = IngestOutput {
        path: PathBuf::from(file.path()),
        status_lines,
        warnings: note.warnings,
        outcome,
        dep_capture,
        viewing: None,
        #[cfg(test)]
        graph_text: None,
    };
    // It is this log's conversion. Rows that are over the limit on the size of an input
    // are not read, and neither are the file's tables. That is no reason to convert the
    // log again: its rows would be as long.
    if let Err(over) = conversion::check_rows_bytes(&file, want.max_input_bytes) {
        return Ok(Some((out, Err(over))));
    }
    // Whoever waits is told that what is left is to read it, and told again if it cannot
    // be read.
    let reading = |now: bool| {
        if let Some(told) = want.found {
            told(now);
        }
    };
    reading(true);
    let file = Arc::new(file);
    let build = file
        .build(want.graph, want.table, &|| {
            super::check_cancel(cancel).is_err()
        })
        .inspect_err(|_| reading(false))?;
    if !request.unchanged_cancellable(cancel)? {
        reading(false);
        anyhow::bail!("source changed during cache validation");
    }
    Ok(Some((out, Ok(build))))
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::io::Write as _;

    use super::*;
    use crate::ingest::Fetch;
    use crate::ingest::Source;
    use crate::ingest::run;
    use crate::ingest::run_cached_keeping;
    use crate::ingest::testlog;

    /// The whole build: what a load that reads everything asks for.
    const ALL: Want<'static> = Want {
        table: true,
        graph: true,
        ..Want::TRACE_ALONE
    };

    /// Converts the log, unless its conversion is found, and gives the whole build back.
    fn run_cached_whole(
        source: &Source,
        out_dir: &Path,
        from: &Path,
        phases: bool,
    ) -> anyhow::Result<(IngestOutput, Build)> {
        let (out, build) =
            run_cached_keeping(source, out_dir, from, phases, Fetch::Allowed, ALL, None)?;
        Ok((out, build?))
    }

    /// Converts the log, unless its conversion is found.
    fn run_cached(
        source: &Source,
        out_dir: &Path,
        from: &Path,
        phases: bool,
    ) -> anyhow::Result<IngestOutput> {
        run_cached_whole(source, out_dir, from, phases).map(|(out, _)| out)
    }

    /// The header of the conversion file at `path`.
    fn header_of(path: &Path) -> serde_json::Value {
        let bytes = std::fs::read(path).unwrap();
        serde_json::from_slice(&bytes[..1024]).unwrap()
    }

    /// Writes the header of the conversion file at `path` again as `change` leaves it.
    fn rewrite_header(path: &Path, change: impl FnOnce(&mut serde_json::Value)) {
        let mut header = header_of(path);
        change(&mut header);
        let mut raw = serde_json::to_vec(&header).unwrap();
        assert!(raw.len() < 1024, "the header should fit the room it has");
        raw.resize(1024, b' ');
        let mut bytes = std::fs::read(path).unwrap();
        bytes[..1024].copy_from_slice(&raw);
        std::fs::write(path, bytes).unwrap();
    }

    /// Changes one byte in the middle of the part `part` of the conversion file at `path`,
    /// and leaves the file as long as it was.
    fn change_a_byte_of(path: &Path, part: &str) {
        let part = &header_of(path)[part];
        let at = part["at"].as_u64().unwrap() + part["len"].as_u64().unwrap() / 2;
        let mut bytes = std::fs::read(path).unwrap();
        bytes[at as usize] ^= 1;
        std::fs::write(path, bytes).unwrap();
    }

    /// The reason that `out` gives for having converted a log whose conversion was there.
    fn miss(out: &IngestOutput) -> &str {
        out.status_lines
            .iter()
            .find_map(|line| line.strip_prefix("retrace: generated fresh artifacts (cache miss: "))
            .and_then(|reason| reason.strip_suffix(')'))
            .unwrap_or_else(|| panic!("no cache miss in {:?}", out.status_lines))
    }

    fn reused(out: &IngestOutput) -> bool {
        out.status_lines
            .iter()
            .any(|s| s.contains("reusing cached conversion"))
    }

    #[test]
    fn content_hash_checks_cancellation_between_bounded_reads() {
        use std::sync::atomic::Ordering;

        struct CancelAfterRead<'a> {
            cancel: &'a AtomicBool,
            reads: usize,
        }

        impl Read for CancelAfterRead<'_> {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                assert!(buffer.len() <= 1024 * 1024);
                self.reads += 1;
                buffer.fill(7);
                self.cancel.store(true, Ordering::Relaxed);
                Ok(buffer.len())
            }
        }

        let cancel = AtomicBool::new(false);
        let mut reader = CancelAfterRead {
            cancel: &cancel,
            reads: 0,
        };
        let error = digest_reader(&mut reader, Some(&cancel)).unwrap_err();
        assert!(error.to_string().contains("cancelled"));
        assert_eq!(
            reader.reads, 1,
            "do not continue reading after cancellation"
        );
        assert!(digest_reader(&mut reader, Some(&cancel)).is_err());
        assert_eq!(
            reader.reads, 1,
            "an already cancelled request reads nothing"
        );

        let expected = [
            0xa9, 0x99, 0x3e, 0x36, 0x47, 0x06, 0x81, 0x6a, 0xba, 0x3e, 0x25, 0x71, 0x78, 0x50,
            0xc2, 0x6c, 0x9c, 0xd0, 0xd8, 0x9d,
        ];
        assert_eq!(digest_reader(&mut &b"abc"[..], None).unwrap(), expected);
    }

    fn complete_no_graph_log(dir: &Path) -> PathBuf {
        use prost::Message as _;
        let path = testlog::cache_hit_log(dir);
        // The shared cache-hit fixture intentionally has only CommandEnd;
        // automatic reuse requires a decoded client Result as well.
        let result = buck2_cli_proto::CommandProgress {
            progress: Some(buck2_cli_proto::command_progress::Progress::Result(
                Box::new(buck2_cli_proto::CommandResult {
                    result: Some(buck2_cli_proto::command_result::Result::BuildResponse(
                        buck2_cli_proto::BuildResponse::default(),
                    )),
                    ..Default::default()
                }),
            )),
        }
        .encode_length_delimited_to_vec();
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(&result)
            .unwrap();
        path
    }

    #[test]
    fn first_open_is_not_reported_as_a_cache_miss() {
        let (d, _scratch) = crate::scratch_dir();
        let source = Source::Path(testlog::demo_log(&d, Some(1), true, true));
        let first = run_cached(&source, &d, &d, false).unwrap();
        assert!(!reused(&first));
        assert!(
            !first
                .status_lines
                .iter()
                .any(|line| line.contains("cache miss") || line.contains("os error")),
            "a log converted for the first time is not a cache miss: {:?}",
            first.status_lines
        );
    }

    #[test]
    fn cache_miss_reason_is_returned_once_not_replayed_from_the_note() {
        let (d, _scratch) = crate::scratch_dir();
        let source = Source::Path(testlog::demo_log(&d, Some(1), true, true));
        let forced = run(&source, &d, &d, false).unwrap();
        assert!(
            !forced
                .status_lines
                .iter()
                .any(|line| line.contains("cache miss:"))
        );

        let changed = run_cached(&source, &d, &d, true).unwrap();
        assert!(!reused(&changed));
        assert_eq!(
            changed
                .status_lines
                .iter()
                .filter(|line| line.contains("cache miss: phase-export option changed"))
                .count(),
            1,
            "GUI callers need the same specific cache-miss reason as the console"
        );
        let cached = run_cached(&source, &d, &d, true).unwrap();
        assert!(reused(&cached));
        assert!(
            !cached
                .status_lines
                .iter()
                .any(|line| line.contains("cache miss:"))
        );
    }

    #[test]
    fn completed_unknown_outcome_reuses_without_claiming_success() {
        use buck2_cli_proto::command_progress::Progress;
        use buck2_data::buck_event::Data;
        let (d, _scratch) = crate::scratch_dir();
        let path = testlog::demo_log(&d, Some(1), true, true);
        testlog::rewrite(&path, |records| {
            records.retain(|record| {
                !matches!(&record.progress, Some(Progress::Event(event))
                if matches!(&event.data, Some(Data::SpanEnd(end))
                if matches!(&end.data, Some(buck2_data::span_end_event::Data::Command(_)))))
            });
            for record in records {
                if let Some(Progress::Result(result)) = &mut record.progress {
                    result.result = Some(buck2_cli_proto::command_result::Result::PingResponse(
                        Default::default(),
                    ));
                }
            }
        });
        let source = Source::Path(path);
        let first = run_cached(&source, &d, &d, false).unwrap();
        assert_eq!(first.outcome, Outcome::Unknown);
        let second = run_cached(&source, &d, &d, false).unwrap();
        assert_eq!(second.outcome, Outcome::Unknown);
        assert!(reused(&second));
    }

    #[test]
    fn waiting_for_another_writer_can_be_cancelled_without_touching_its_files() {
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;
        use std::sync::atomic::Ordering;
        use std::time::Duration;
        let (d, _scratch) = crate::scratch_dir();
        let held = super::super::WriterLock::acquire(&d, testlog::RUN_ID, "ingest", None).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let signal = cancel.clone();
        let directory = d.clone();
        let worker = std::thread::spawn(move || {
            super::super::WriterLock::acquire(&directory, testlog::RUN_ID, "ingest", Some(&signal))
                .err()
                .unwrap()
                .to_string()
        });
        std::thread::sleep(Duration::from_millis(100));
        cancel.store(true, Ordering::Relaxed);
        assert!(worker.join().unwrap().contains("cancelled"));
        drop(held);
        assert!(super::super::WriterLock::acquire(&d, testlog::RUN_ID, "ingest", None).is_ok());
    }

    #[test]
    fn lock_child_probe() {
        let Some(path) = std::env::var_os("RETRACE_TEST_LOCK_PATH") else {
            return;
        };
        let file = File::options().read(true).write(true).open(path).unwrap();
        assert!(matches!(
            file.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
    }

    #[test]
    fn writer_lock_excludes_another_process() {
        let (d, _scratch) = crate::scratch_dir();
        let _held = super::super::WriterLock::acquire(&d, testlog::RUN_ID, "ingest", None).unwrap();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "ingest::cache::tests::lock_child_probe",
                "--nocapture",
            ])
            .env(
                "RETRACE_TEST_LOCK_PATH",
                d.join(format!("{}-ingest.lock", testlog::RUN_ID)),
            )
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(
            String::from_utf8_lossy(&result.stdout).contains("1 passed"),
            "the child must actually run the lock probe: {}",
            String::from_utf8_lossy(&result.stdout)
        );
    }

    #[test]
    fn concurrent_cached_conversions_recheck_after_acquiring_the_lock() {
        let (d, _scratch) = crate::scratch_dir();
        let log = testlog::demo_log(&d, Some(1), true, true);
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let workers: Vec<_> = (0..2)
            .map(|_| {
                let d = d.clone();
                let log = log.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    run_cached(&Source::Path(log), &d, &d, false).unwrap()
                })
            })
            .collect();
        let results: Vec<_> = workers.into_iter().map(|w| w.join().unwrap()).collect();
        assert_eq!(results.iter().filter(|r| reused(r)).count(), 1);
        assert_eq!(results[0].dep_capture, results[1].dep_capture);
    }

    #[test]
    fn a_replaced_local_header_cannot_change_the_locked_publication_command() {
        use prost::Message as _;

        let (d, _scratch) = crate::scratch_dir();
        let log_path = testlog::demo_log(&d, Some(1), true, true);
        let log = super::super::infer(&log_path).unwrap();
        let locked_run = super::super::trace_id(&log).unwrap();
        let _writer = super::super::WriterLock::acquire(&d, &locked_run, "ingest", None).unwrap();
        let replacement_run = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        let _other_writer =
            super::super::WriterLock::acquire(&d, replacement_run, "ingest", None).unwrap();
        let live_staging = d.join(format!("{replacement_run}.retrace.live.partial"));
        std::fs::write(&live_staging, b"another active generation").unwrap();

        // Deterministically model a source replacement between the initial
        // header read and the post-lock request probe, without a timing race.
        let replacement = buck2_data::Invocation {
            trace_id: Some(replacement_run.to_owned()),
            ..Default::default()
        }
        .encode_length_delimited_to_vec();
        std::fs::write(&log_path, replacement).unwrap();
        let error = Request::read_for_locked_run(&log, &locked_run, None).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("replaced while acquiring"), "{message}");
        assert!(message.contains(&locked_run) && message.contains(replacement_run));
        assert_eq!(
            std::fs::read(&live_staging).unwrap(),
            b"another active generation"
        );
        assert!(!path(&d, &locked_run).exists());
        assert!(!path(&d, replacement_run).exists());
    }

    #[test]
    fn a_kept_conversion_reopens_without_being_written_again() {
        let (d, _scratch) = crate::scratch_dir();
        let source = Source::Path(testlog::demo_log(&d, Some(1), true, true));
        let first = run_cached(&source, &d, &d, false).unwrap();
        assert!(!reused(&first));
        assert_eq!(first.path, path(&d, testlog::RUN_ID));
        let written = FileIdentity::read(&first.path).unwrap();
        let second = run_cached(&source, &d, &d, false).unwrap();
        assert!(reused(&second), "{:?}", second.warnings);
        assert_eq!(second.path, first.path);
        assert_eq!(FileIdentity::read(&second.path).unwrap(), written);
        assert_eq!(first.dep_capture, second.dep_capture);
        assert_eq!(first.outcome, second.outcome);
        assert_eq!(
            second.status_lines[1..],
            first.status_lines[..],
            "a conversion that is found says what it said where it was made"
        );
        assert_eq!(second.warnings, first.warnings);
        // Explicit export is also the refresh operation.
        assert!(!reused(&run(&source, &d, &d, false).unwrap()));
        assert_ne!(FileIdentity::read(&first.path).unwrap(), written);
    }

    #[test]
    fn a_conversion_is_all_that_its_directory_holds_of_a_command() {
        let (d, _scratch) = crate::scratch_dir();
        let (out, _scratch) = crate::scratch_dir();
        let source = Source::Path(testlog::demo_log(&d, Some(1), true, true));
        for cached in [true, false] {
            if cached {
                run_cached(&source, &out, &d, false).unwrap();
            } else {
                run(&source, &out, &d, false).unwrap();
            }
            let mut names: Vec<String> = std::fs::read_dir(&out)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            assert_eq!(
                names,
                [
                    format!("{}-ingest.lock", testlog::RUN_ID),
                    format!("{}.retrace", testlog::RUN_ID),
                ],
                "cached {cached}: one file, and the lock it was written under"
            );
        }
    }

    #[test]
    fn a_conversion_that_is_cut_or_longer_than_it_was_is_converted_again() {
        let (d, _scratch) = crate::scratch_dir();
        let source = Source::Path(testlog::demo_log(&d, Some(1), true, true));
        let first = run_cached(&source, &d, &d, false).unwrap();
        let whole = std::fs::metadata(&first.path).unwrap().len();

        File::options()
            .write(true)
            .open(&first.path)
            .unwrap()
            .set_len(whole - 1)
            .unwrap();
        let again = run_cached(&source, &d, &d, false).unwrap();
        assert!(!reused(&again));
        assert!(
            miss(&again).contains("this conversion is cut short"),
            "{}",
            miss(&again)
        );
        assert_eq!(std::fs::metadata(&first.path).unwrap().len(), whole);
        assert!(reused(&run_cached(&source, &d, &d, false).unwrap()));

        File::options()
            .append(true)
            .open(&first.path)
            .unwrap()
            .write_all(b"changed")
            .unwrap();
        let again = run_cached(&source, &d, &d, false).unwrap();
        assert!(!reused(&again));
        assert!(
            miss(&again).contains("this conversion was changed after it was written"),
            "{}",
            miss(&again)
        );
        assert!(reused(&run_cached(&source, &d, &d, false).unwrap()));

        // A conversion that is gone is a first open again, and no miss.
        std::fs::remove_file(&first.path).unwrap();
        let again = run_cached(&source, &d, &d, false).unwrap();
        assert!(!reused(&again));
        assert!(
            !again
                .status_lines
                .iter()
                .any(|line| line.contains("cache miss")),
            "{:?}",
            again.status_lines
        );
    }

    #[test]
    fn a_conversion_with_a_changed_byte_in_a_part_that_is_decoded_is_converted_again() {
        let (d, _scratch) = crate::scratch_dir();
        let source = Source::Path(testlog::demo_log(&d, Some(1), true, true));
        let first = run_cached(&source, &d, &d, false).unwrap();
        let said = [
            ("note", "the note"),
            ("trace", "the tables of the trace"),
            ("graph", "the tables of the graph"),
            ("table", "the per-action table"),
        ];
        for (part, name) in said {
            change_a_byte_of(&first.path, part);
            let again = run_cached(&source, &d, &d, false).unwrap();
            assert!(!reused(&again), "{part}");
            let why = miss(&again);
            assert!(
                why.contains("this conversion was changed after it was written")
                    && why.contains(name),
                "{part}: {why}"
            );
            let (found, build) = run_cached_whole(&source, &d, &d, false).unwrap();
            assert!(
                reused(&found),
                "{part}: the conversion that replaced it is whole"
            );
            assert!(build.graph.is_some() && build.table.is_some());
        }
        // A part that the load does not ask for is not read, and is no reason to convert.
        change_a_byte_of(&first.path, "graph");
        change_a_byte_of(&first.path, "table");
        let trace_alone = Want::TRACE_ALONE;
        let (found, build) =
            run_cached_keeping(&source, &d, &d, false, Fetch::Allowed, trace_alone, None).unwrap();
        assert!(reused(&found));
        assert!(build.is_ok_and(|build| build.graph.is_none() && build.table.is_none()));
        assert!(!reused(&run_cached(&source, &d, &d, false).unwrap()));

        // A row that is not an action's is read at every open, and is held to a hash as
        // the parts above are. An action's row is read when it is asked for: a changed
        // byte of one is not met by an open.
        let change_a_byte_of_the_row_with = |text: &str| {
            let rows = header_of(&first.path)["rows"]["at"].as_u64().unwrap() as usize;
            let mut bytes = std::fs::read(&first.path).unwrap();
            let mut rest = bytes[rows..].windows(text.len());
            let at = rest.position(|part| part == text.as_bytes());
            bytes[rows + at.expect("the rows hold it")] ^= 1;
            std::fs::write(&first.path, bytes).unwrap();
        };
        change_a_byte_of_the_row_with("run_start");
        let again = run_cached(&source, &d, &d, false).unwrap();
        assert!(!reused(&again));
        let why = miss(&again);
        assert!(
            why.contains("this conversion was changed after it was written")
                && why.contains("the rows that are not rows of actions"),
            "{why}"
        );
        assert!(reused(&run_cached(&source, &d, &d, false).unwrap()));
        change_a_byte_of_the_row_with("t1 (rustc)");
        let found = run_cached(&source, &d, &d, false).unwrap();
        assert!(reused(&found), "an action's row is not read by an open");
    }

    #[test]
    fn what_is_read_later_of_a_kept_build_comes_from_its_file() {
        let (d, _scratch) = crate::scratch_dir();
        let source = Source::Path(testlog::demo_log(&d, Some(1), true, true));
        let out = run_cached(&source, &d, &d, false).unwrap();
        let trace = out.trace();
        // What an action ran: the store in the file is the only record of it.
        let rows: serde_json::Value = serde_json::from_str(&out.rows_text()).unwrap();
        let ran = rows
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["args"].get("execution").is_some())
            .expect("an action with a record of what it ran");
        let record = crate::execution::load(&trace, ran).unwrap();
        assert!(record.is_some(), "the record is read from the file");
        // The per-action table: from the file's chunks. With a byte of them changed it is
        // refused, where the rows, which are as they were, would still give it.
        let table = crate::analyses::load_extras(&trace);
        assert_eq!(table.source_error, None);
        assert_eq!(table.args.len(), trace.acts.len());
        change_a_byte_of(&out.path, "table");
        let table = crate::analyses::load_extras(&out.trace());
        let refused = table.source_error.expect("a changed table is not read");
        assert!(refused.contains("the per-action table"), "{refused}");
    }

    #[test]
    fn whoever_waits_is_told_that_a_conversion_is_found_and_if_it_cannot_be_read() {
        let (d, _scratch) = crate::scratch_dir();
        let source = Source::Path(testlog::demo_log(&d, Some(1), true, true));
        let told = std::sync::Mutex::new(Vec::new());
        let tell = |now: bool| told.lock().unwrap().push(now);
        let want = Want {
            found: Some(&tell),
            ..ALL
        };
        let open = || {
            let opened = run_cached_keeping(&source, &d, &d, false, Fetch::Allowed, want, None);
            let (out, _) = opened.unwrap();
            (reused(&out), std::mem::take(&mut *told.lock().unwrap()))
        };
        assert_eq!(open(), (false, vec![]), "a log with no conversion yet");
        assert_eq!(
            open(),
            (true, vec![true]),
            "its conversion is found, and read"
        );
        let conversion = path(&d, testlog::RUN_ID);
        change_a_byte_of(&conversion, "trace");
        assert_eq!(
            open(),
            (false, vec![true, false]),
            "found, and then not to be read: the log is converted after all"
        );
    }

    #[test]
    fn a_store_that_is_not_this_conversions_is_converted_again() {
        let (d, _scratch) = crate::scratch_dir();
        let source = Source::Path(testlog::demo_log(&d, Some(1), true, true));
        let first = run_cached(&source, &d, &d, false).unwrap();
        // the store says in its own header, which is where it starts, whose it is
        let store_at = header_of(&first.path)["store"]["at"].as_u64().unwrap() as usize;
        let mut bytes = std::fs::read(&first.path).unwrap();
        let run_at = bytes[store_at..]
            .windows(testlog::RUN_ID.len())
            .position(|window| window == testlog::RUN_ID.as_bytes())
            .expect("the store's header should name the command");
        bytes[store_at + run_at] ^= 1;
        std::fs::write(&first.path, bytes).unwrap();
        assert!(!reused(&run_cached(&source, &d, &d, false).unwrap()));
        assert!(reused(&run_cached(&source, &d, &d, false).unwrap()));
    }

    #[test]
    fn options_source_changes_and_converter_versions_invalidate() {
        let (d, _scratch) = crate::scratch_dir();
        let log = testlog::demo_log(&d, Some(1), true, true);
        let source = Source::Path(log.clone());
        run_cached(&source, &d, &d, false).unwrap();
        assert!(!reused(&run_cached(&source, &d, &d, true).unwrap()));
        assert!(reused(&run_cached(&source, &d, &d, true).unwrap()));
        let request = Request::read(&super::super::infer(&log).unwrap()).unwrap();
        let path = path(&d, testlog::RUN_ID);
        for version in [CONVERSION_VERSION - 1, CONVERSION_VERSION + 1] {
            rewrite_header(&path, |header| {
                header["of"]["conversion_version"] = serde_json::json!(version);
            });
            let refreshed = run_cached(&source, &d, &d, true).unwrap();
            assert!(!reused(&refreshed));
            let why = miss(&refreshed);
            assert!(
                why.contains(&format!("was made by version {version} of the converter")),
                "{why}"
            );
            assert_eq!(
                header_of(&path)["of"]["conversion_version"],
                CONVERSION_VERSION
            );
            let trace: serde_json::Value = serde_json::from_str(&refreshed.rows_text()).unwrap();
            let action = trace
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["cat"] == "recipe")
                .unwrap();
            assert_eq!(action["args"]["activity"]["version"], 1);
            assert!(action["args"]["activity"]["spans"].is_array());
            assert!(action["args"]["span_id"].as_u64().is_some());
        }
        // a file of another format is no more this converter's than one of another version
        let format = crate::conversion::FORMAT + 1;
        rewrite_header(&path, |header| {
            header["retrace_conversion"] = serde_json::json!(format);
        });
        let refreshed = run_cached(&source, &d, &d, true).unwrap();
        assert!(!reused(&refreshed));
        let why = miss(&refreshed);
        assert!(
            why.contains(&format!("is kept in format {format}")),
            "{why}"
        );
        assert!(reused(&run_cached(&source, &d, &d, true).unwrap()));
        // Unix replacement changes inode identity even with preserved mtime.
        // Elsewhere byte-identical replacement may be reused, but changed
        // bytes must invalidate independently of their size and timestamps.
        let replacement = d.join("replacement.pb");
        std::fs::copy(&log, &replacement).unwrap();
        File::options()
            .write(true)
            .open(&replacement)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(request.identity.modified))
            .unwrap();
        std::fs::rename(replacement, &log).unwrap();
        #[cfg(unix)]
        {
            assert!(!request.unchanged());
            assert!(!reused(&run_cached(&source, &d, &d, true).unwrap()));
        }
        #[cfg(not(unix))]
        {
            assert!(request.unchanged());
            assert!(reused(&run_cached(&source, &d, &d, true).unwrap()));
            let mut bytes = std::fs::read(&log).unwrap();
            *bytes.last_mut().unwrap() ^= 1;
            std::fs::write(&log, bytes).unwrap();
            File::options()
                .write(true)
                .open(&log)
                .unwrap()
                .set_times(std::fs::FileTimes::new().set_modified(request.identity.modified))
                .unwrap();
            assert!(!request.unchanged());
        }
    }

    #[test]
    fn incomplete_capture_is_not_cached_and_a_completed_replacement_is() {
        let (d, _scratch) = crate::scratch_dir();
        let log = testlog::demo_log(&d, Some(1), true, false);
        let source = Source::Path(log);
        let short = run_cached(&source, &d, &d, false).unwrap();
        assert!(!reused(&short));
        // its conversion is there, and says of no log that it is its conversion
        assert!(short.path.is_file());
        assert!(!kept_for_reuse(&d, testlog::RUN_ID));
        assert!(!reused(&run_cached(&source, &d, &d, false).unwrap()));
        let complete = Source::Path(testlog::demo_log(&d, Some(1), true, true));
        assert!(!reused(&run_cached(&complete, &d, &d, false).unwrap()));
        assert!(reused(&run_cached(&complete, &d, &d, false).unwrap()));
    }

    #[test]
    fn a_capture_with_no_graph_is_reused_with_none() {
        let (d, _scratch) = crate::scratch_dir();
        let source = Source::Path(complete_no_graph_log(&d));
        let (first, build) = run_cached_whole(&source, &d, &d, false).unwrap();
        assert!(!reused(&first));
        assert!(build.graph.is_none());
        let (second, build) = run_cached_whole(&source, &d, &d, false).unwrap();
        assert!(reused(&second));
        assert!(build.graph.is_none());
    }

    #[test]
    fn build_id_probe_does_not_decode_a_broken_event_body() {
        use prost::Message as _;
        let (d, _scratch) = crate::scratch_dir();
        let log = d.join("header-only.pb");
        let mut bytes = buck2_data::Invocation {
            trace_id: Some(testlog::RUN_ID.to_owned()),
            ..Default::default()
        }
        .encode_length_delimited_to_vec();
        bytes.extend_from_slice(&[255, 255, 255]);
        std::fs::write(&log, bytes).unwrap();
        let request = Request::read(&super::super::infer(&log).unwrap()).unwrap();
        assert_eq!(request.trace_id, testlog::RUN_ID);
    }

    #[test]
    fn build_id_reuses_a_valid_local_source_before_downloading() {
        let (d, _scratch) = crate::scratch_dir();
        let source = Source::Path(testlog::demo_log(&d, Some(1), true, true));
        run_cached(&source, &d, &d, false).unwrap();
        // d is not a Buck checkout and has no UUID.pb.zst download. The
        // note names the arbitrary local source from the first open.
        let out = run_cached(&Source::TraceId(testlog::RUN_ID.to_owned()), &d, &d, false).unwrap();
        assert!(reused(&out));
        assert!(!d.join(format!("{}.pb.zst", testlog::RUN_ID)).exists());
    }

    #[test]
    fn explicitly_requested_build_id_must_match_the_header() {
        let (d, _scratch) = crate::scratch_dir();
        std::fs::write(d.join(".buckconfig"), b"").unwrap();
        let logs = d.join("buck-out/v2/log");
        std::fs::create_dir_all(&logs).unwrap();
        let log = testlog::demo_log(&d, Some(1), true, true);
        let wrong = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        std::fs::copy(log, logs.join(format!("stamp_build_{wrong}_events.pb"))).unwrap();
        let error = run_cached(&Source::TraceId(wrong.to_owned()), &d, &d, false).unwrap_err();
        assert!(error.to_string().contains("requested build"), "{error:#}");
        assert!(!path(&d, wrong).exists());
    }

    #[test]
    fn a_note_that_names_another_log_or_command_cannot_become_a_hit() {
        let (d, _scratch) = crate::scratch_dir();
        let log = testlog::demo_log(&d, Some(1), true, true);
        let source = Source::Path(log.clone());
        let out = run_cached(&source, &d, &d, false).unwrap();
        // The same conversion under the name of another command: neither a log of that
        // command nor that command's ID finds it.
        let other = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        std::fs::copy(&out.path, path(&d, other)).unwrap();
        let by_id = lookup_id(other, &d, false, ALL, None);
        assert!(!matches!(by_id, Ok(Some(_))), "found by the wrong ID");
        let request = Request::read(&super::super::infer(&log).unwrap()).unwrap();
        let moved = Request {
            trace_id: other.to_owned(),
            ..request
        };
        let refusal = lookup(&moved, &d, false, ALL, None).err().unwrap();
        assert!(
            refusal.to_string().contains("source file identity changed"),
            "{refusal:#}"
        );
        // the conversion itself is found by its own log and its own ID
        assert!(reused(&run_cached(&source, &d, &d, false).unwrap()));
        let by_id = lookup_id(testlog::RUN_ID, &d, false, ALL, None).unwrap();
        assert!(by_id.is_some());
    }

    #[test]
    fn the_same_command_id_from_another_log_cannot_reuse() {
        let (d, _scratch) = crate::scratch_dir();
        let (other, _other_scratch) = crate::scratch_dir();
        let source = Source::Path(testlog::demo_log(&d, Some(1), true, true));
        run_cached(&source, &d, &d, false).unwrap();
        let different = Source::Path(complete_no_graph_log(&other));
        let (second, build) = run_cached_whole(&different, &d, &other, false).unwrap();
        assert!(!reused(&second));
        assert_eq!(miss(&second), "source file identity changed");
        assert!(build.graph.is_none());
        // the conversion is now the other log's, and the first log's is gone with its graph
        let (again, build) = run_cached_whole(&source, &d, &d, false).unwrap();
        assert!(!reused(&again));
        assert!(build.graph.is_some());
    }
}
