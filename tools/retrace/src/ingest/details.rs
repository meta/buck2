/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! What each action ran, on its way from the scan to the execution store.
//!
//! The scan meets the store's records in the order of the log, and that is the order the
//! store holds them in: a record is where those before it end. Rendering them is a good
//! part of the work of the scan's one thread, and all that the scan needs back of an
//! action's records is where its manifest is, and the argv of its last report.
//!
//! So the scan hands each record on in order ([`Details::observed`], [`Details::action`])
//! and takes back, later and in the order of the actions, what it keeps of each
//! ([`Written`]). Where the log is decoded by a pool, a thread of its own renders and
//! writes what is handed on, a batch of the log at a time, while the scan goes on with the
//! next batch. Where the scan decodes the log itself, it writes each record there and then.
//!
//! The queue of batches is bounded: the scan waits for the store where the store is the
//! slower of the two. What comes back is taken at every batch, so no more of it waits
//! than the batches that were in the queue hold.

use std::sync::mpsc;
use std::thread::Scope;
use std::thread::ScopedJoinHandle;

use super::normalized::PendingAttempt;
use crate::execution::ActionManifest;
use crate::execution::DetailRef;
use crate::execution::DetailWriter;
use crate::execution::Record;

/// How many batches of the log can wait to be written before the scan waits for the store.
const BATCHES_WAITING: usize = 4;

/// A command that a stage observed, by its place among all that were observed: what the
/// scan keeps of one until its action ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Observed(u32);

/// What the scan keeps of an action whose records are written.
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
pub(super) struct Written {
    /// Where the action's manifest is in the store.
    pub(super) reference: DetailRef,
    /// The argv of the action's last report, where that report has a command. The store
    /// needed it first; the action's row is then made of it, with no copy between.
    pub(super) argv: Option<Vec<String>>,
}

enum Job {
    /// The record of a command that a stage observed, as the text the store holds.
    Observed(String),
    /// The reports of an action that ended, and the commands that were observed for it.
    Action {
        span: u64,
        reports: Vec<PendingAttempt>,
        observed: Vec<Observed>,
    },
}

/// Writes records to a store in the order they are given.
struct Scribe<'a> {
    writer: &'a mut DetailWriter,
    /// Where each observed command is, by its place among them.
    observed: Vec<DetailRef>,
}

impl Scribe<'_> {
    /// Writes what `job` holds. An action's job gives what the scan keeps of the action.
    fn write(&mut self, job: Job) -> anyhow::Result<Option<Written>> {
        let (span, mut reports, observed) = match job {
            Job::Observed(text) => {
                self.observed.push(self.writer.append_text(&text)?);
                return Ok(None);
            }
            Job::Action {
                span,
                reports,
                observed,
            } => (span, reports, observed),
        };
        let mut written = Vec::with_capacity(reports.len());
        for (index, pending) in reports.iter_mut().enumerate() {
            pending.report.index = u32::try_from(index)
                .map_err(|_| anyhow::anyhow!("too many command reports in action {span}"))?;
            if let Some(text) = pending.stdout.take() {
                pending.report.stdout.content = Some(self.writer.append_text(&text)?);
            }
            if let Some(text) = pending.stderr.take() {
                pending.report.stderr.content = Some(self.writer.append_text(&text)?);
            }
            // The report is lent to the record that is written and taken back: the argv of
            // the last one goes on to the scan.
            let record = Record::Attempt(std::mem::take(&mut pending.report));
            written.push(self.writer.append(&record)?);
            let Record::Attempt(report) = record else {
                unreachable!()
            };
            pending.report = report;
        }
        let observations = observed
            .iter()
            .map(|Observed(nth)| self.observed.get(*nth as usize).copied())
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| anyhow::anyhow!("action {span} has a command that is not written"))?;
        let reference = self.writer.append(&Record::Action(ActionManifest {
            span_id: span,
            reports: written,
            observations,
        }))?;
        let last = reports.pop().and_then(|pending| pending.report.command);
        Ok(Some(Written {
            reference,
            argv: last.map(|command| command.argv),
        }))
    }
}

/// The records of what each action ran, handed on by the scan in the order of the log.
pub(super) struct Details<'a> {
    to: To<'a>,
    /// How many commands were observed so far.
    observed: u32,
}

enum To<'a> {
    /// Written where they are handed on, by the scan's own thread.
    Here {
        scribe: Scribe<'a>,
        written: Vec<Written>,
    },
    /// Written by a thread of its own, a batch of the log at a time.
    Apart {
        batch: Vec<Job>,
        /// Gone once the last batch is handed on.
        jobs: Option<mpsc::SyncSender<Vec<Job>>>,
        written: mpsc::Receiver<Vec<Written>>,
        thread: ScopedJoinHandle<'a, anyhow::Result<()>>,
    },
}

impl<'a> Details<'a> {
    /// Records that the caller's thread writes to `writer` as they are handed on.
    pub(super) fn here(writer: &'a mut DetailWriter) -> Self {
        let scribe = Scribe {
            writer,
            observed: Vec::new(),
        };
        let written = Vec::new();
        Self {
            to: To::Here { scribe, written },
            observed: 0,
        }
    }

    /// Records that a thread of its own writes to `writer`. The thread ends with `scope`
    /// at the latest: [`Self::finish`] waits for it.
    pub(super) fn apart(
        scope: &'a Scope<'a, '_>,
        writer: &'a mut DetailWriter,
    ) -> anyhow::Result<Self> {
        let mut scribe = Scribe {
            writer,
            observed: Vec::new(),
        };
        Self::apart_by(scope, move |job| scribe.write(job))
    }

    /// [`Self::apart`], with `write` in the place of a store's writer.
    fn apart_by(
        scope: &'a Scope<'a, '_>,
        mut write: impl FnMut(Job) -> anyhow::Result<Option<Written>> + Send + 'a,
    ) -> anyhow::Result<Self> {
        let (jobs, batches) = mpsc::sync_channel::<Vec<Job>>(BATCHES_WAITING);
        // Not bounded by itself: the scan takes what is here whenever it hands on a batch,
        // so this holds no more than the batches that the other queue and the thread held.
        let (done, written) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("retrace-details".to_owned())
            .spawn_scoped(scope, move || {
                for batch in batches {
                    let mut kept = Vec::new();
                    for job in batch {
                        kept.extend(write(job)?);
                    }
                    // A scan that failed has stopped listening. What it handed on is still
                    // written: a record that cannot be written is what failed first.
                    drop(done.send(kept));
                }
                Ok(())
            })?;
        Ok(Self {
            to: To::Apart {
                batch: Vec::new(),
                jobs: Some(jobs),
                written,
                thread,
            },
            observed: 0,
        })
    }

    fn hand_on(&mut self, job: Job) -> anyhow::Result<()> {
        match &mut self.to {
            To::Here { scribe, written } => written.extend(scribe.write(job)?),
            To::Apart { batch, .. } => batch.push(job),
        }
        Ok(())
    }

    /// Hands on `record`, the record of a command that a stage observed. What comes back
    /// stands for the record where its action's reports are handed on.
    pub(super) fn observed(&mut self, record: &Record) -> anyhow::Result<Observed> {
        let nth = Observed(self.observed);
        self.observed = self
            .observed
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("too many observed commands"))?;
        self.hand_on(Job::Observed(serde_json::to_string(record)?))?;
        Ok(nth)
    }

    /// Hands on the reports of the action of the span `span`, which ended, with the
    /// commands that were observed for it. What the scan keeps of the action comes back
    /// from [`Self::written`], in the order of the actions handed on.
    pub(super) fn action(
        &mut self,
        span: u64,
        reports: Vec<PendingAttempt>,
        observed: Vec<Observed>,
    ) -> anyhow::Result<()> {
        self.hand_on(Job::Action {
            span,
            reports,
            observed,
        })
    }

    /// Sends the batch that was gathered to the thread. The caller waits here where as
    /// many batches as may wait are waiting.
    fn send_batch(&mut self) -> anyhow::Result<()> {
        if let To::Apart { batch, jobs, .. } = &mut self.to
            && !batch.is_empty()
        {
            let sent = jobs
                .as_ref()
                .is_some_and(|jobs| jobs.send(std::mem::take(batch)).is_ok());
            anyhow::ensure!(
                sent,
                "the thread that writes what each action ran has stopped"
            );
        }
        Ok(())
    }

    /// Ends a batch of the log: what was handed on since the last one is the thread's to
    /// write. Gives what the scan keeps of the actions that were written since this was
    /// last asked: those that follow the ones given so far.
    pub(super) fn written(&mut self) -> anyhow::Result<Vec<Written>> {
        self.send_batch()?;
        Ok(match &mut self.to {
            To::Here { written, .. } => std::mem::take(written),
            To::Apart { written, .. } => written.try_iter().flatten().collect(),
        })
    }

    /// Ends the log: nothing is handed on after this. Waits until all that was handed on
    /// is written, and gives what the scan keeps of the actions not given so far. They
    /// are fewer than were handed on where a record could not be written:
    /// [`Self::finish`] says why.
    pub(super) fn written_to_the_end(&mut self) -> anyhow::Result<Vec<Written>> {
        self.send_batch()?;
        Ok(match &mut self.to {
            To::Here { written, .. } => std::mem::take(written),
            To::Apart { jobs, written, .. } => {
                drop(jobs.take());
                written.iter().flatten().collect()
            }
        })
    }

    /// Waits for the thread, where there is one, and says whether all that was handed on
    /// is written. A scan that failed asks this before it says so: the records come
    /// before what the scan found in the log, and one that could not be written is what
    /// failed first.
    pub(super) fn finish(mut self) -> anyhow::Result<()> {
        // What a failed scan had gathered is written too. A thread that has stopped
        // takes nothing more, and says why below.
        drop(self.send_batch());
        match self.to {
            To::Here { .. } => Ok(()),
            To::Apart {
                jobs,
                written,
                thread,
                ..
            } => {
                drop(jobs);
                drop(written);
                thread.join().map_err(|_| {
                    anyhow::anyhow!("the thread that writes what each action ran panicked")
                })?
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::execution::Attempt;
    use crate::execution::Command;
    use crate::execution::CommandObservation;

    fn report(status: &str, argv: &[&str], stdout: Option<&str>) -> PendingAttempt {
        let command = Command {
            argv: argv.iter().map(|arg| (*arg).to_owned()).collect(),
            ..Default::default()
        };
        PendingAttempt {
            report: Attempt {
                status: status.to_owned(),
                executor: "local".to_owned(),
                command: (!argv.is_empty()).then_some(command),
                ..Default::default()
            },
            stdout: stdout.map(str::to_owned),
            stderr: None,
        }
    }

    /// The reports of the `nth` action of a made-up log: none, one, or two, with a command
    /// in the last of them or without.
    fn reports(nth: usize) -> Vec<PendingAttempt> {
        match nth % 4 {
            0 => vec![],
            1 => vec![report("Success", &["cc", "-c"], Some("compiled\n"))],
            2 => vec![
                report("Failure", &["first"], None),
                report("Success", &[], None),
            ],
            _ => vec![
                report("Failure", &[], Some("failed\n")),
                report("Success", &["last", &nth.to_string()], None),
            ],
        }
    }

    /// Hands on what a scan of a made-up log of `actions` actions would, in batches of
    /// `per_batch` actions, and gives all that came back in the order it came. Every third
    /// action has a command that a stage observed before it ended.
    fn hand_on_a_log(
        details: &mut Details<'_>,
        actions: usize,
        per_batch: usize,
    ) -> anyhow::Result<Vec<Written>> {
        let mut came_back = Vec::new();
        for nth in 0..actions {
            let span = 100 + nth as u64;
            let mut observed = Vec::new();
            if nth % 3 == 0 {
                let record = Record::Command(CommandObservation {
                    span_id: span + 1000,
                    executor: "local".to_owned(),
                    ..Default::default()
                });
                observed.push(details.observed(&record)?);
            }
            details.action(span, reports(nth), observed)?;
            if (nth + 1) % per_batch == 0 {
                came_back.extend(details.written()?);
            }
        }
        came_back.extend(details.written_to_the_end()?);
        Ok(came_back)
    }

    /// The store that a made-up log of `actions` actions is written as, and what came back
    /// of its actions: by the caller's own thread, or by a thread apart.
    fn store_of(
        dir: &Path,
        apart: bool,
        actions: usize,
        per_batch: usize,
    ) -> (Vec<u8>, Vec<Written>) {
        let path = dir.join(format!("store-{apart}-{actions}-{per_batch}"));
        let mut writer = DetailWriter::in_part(std::fs::File::create(&path).unwrap()).unwrap();
        let came_back = std::thread::scope(|scope| {
            let mut details = match apart {
                true => Details::apart(scope, &mut writer).unwrap(),
                false => Details::here(&mut writer),
            };
            let came_back = hand_on_a_log(&mut details, actions, per_batch).unwrap();
            details.finish().unwrap();
            came_back
        });
        writer.finish().unwrap();
        (std::fs::read(&path).unwrap(), came_back)
    }

    #[test]
    fn a_thread_of_its_own_writes_the_store_that_the_scan_would_write_itself() {
        let (dir, _scratch) = crate::scratch_dir();
        let (store, came_back) = store_of(&dir, false, 41, 1);
        let record = |at: DetailRef| -> Record {
            let text = &store[at.offset as usize..(at.offset + at.len) as usize];
            serde_json::from_slice(text).expect("should be a record of the store")
        };
        // Of each action in turn: where its manifest is, and the argv of its last report.
        // The manifest names the action's reports in their order, and the command that
        // was observed for it.
        assert_eq!(came_back.len(), 41);
        for (nth, written) in came_back.iter().enumerate() {
            let Record::Action(manifest) = record(written.reference) else {
                panic!("action {nth} has no manifest where it is said to be");
            };
            let handed_on = reports(nth);
            assert_eq!(manifest.span_id, 100 + nth as u64);
            assert_eq!(manifest.reports.len(), handed_on.len(), "action {nth}");
            for (index, (at, pending)) in manifest.reports.iter().zip(&handed_on).enumerate() {
                let Record::Attempt(report) = record(*at) else {
                    panic!("action {nth} has no report where one is said to be");
                };
                let expected = (
                    index as u32,
                    &pending.report.status,
                    &pending.report.command,
                );
                assert_eq!((report.index, &report.status, &report.command), expected);
                let stdout = report.stdout.content.map(|at| {
                    let text = &store[at.offset as usize..(at.offset + at.len) as usize];
                    String::from_utf8(text.to_vec()).expect("should be text")
                });
                assert_eq!(stdout, pending.stdout, "action {nth}, report {index}");
            }
            let observed: Vec<u64> = manifest
                .observations
                .iter()
                .map(|at| match record(*at) {
                    Record::Command(observed) => observed.span_id,
                    _ => panic!("action {nth} has no command where one is said to be"),
                })
                .collect();
            let expected = if nth % 3 == 0 {
                vec![1100 + nth as u64]
            } else {
                vec![]
            };
            assert_eq!(observed, expected, "action {nth}");
            let last = handed_on
                .last()
                .and_then(|last| last.report.command.as_ref());
            assert_eq!(written.argv.as_ref(), last.map(|command| &command.argv));
        }
        let cc = ["cc".to_owned(), "-c".to_owned()];
        assert_eq!(came_back[1].argv.as_deref(), Some(&cc[..]));
        assert_eq!(came_back[2].argv, None, "the last report has no command");
        // the same bytes and the same answers, however the log falls into batches
        for (apart, per_batch) in [(false, 7), (true, 1), (true, 7), (true, 1000)] {
            let which = format!("apart {apart}, {per_batch} to a batch");
            let (other, other_came_back) = store_of(&dir, apart, 41, per_batch);
            assert!(other == store, "{which}: the store differs");
            assert_eq!(other_came_back, came_back, "{which}");
        }
    }

    #[test]
    fn what_a_report_printed_is_in_the_store_before_its_errors_and_both_before_the_report() {
        let (dir, _scratch) = crate::scratch_dir();
        for apart in [false, true] {
            let path = dir.join(format!("printed-{apart}"));
            let mut writer = DetailWriter::in_part(std::fs::File::create(&path).unwrap()).unwrap();
            let came_back = std::thread::scope(|scope| {
                let mut details = match apart {
                    true => Details::apart(scope, &mut writer).unwrap(),
                    false => Details::here(&mut writer),
                };
                let printed = PendingAttempt {
                    stderr: Some("to the errors\n".to_owned()),
                    ..report("Failure", &["cc"], Some("to the output\n"))
                };
                details.action(7, vec![printed], Vec::new()).unwrap();
                let came_back = details.written_to_the_end().unwrap();
                details.finish().unwrap();
                came_back
            });
            writer.finish().unwrap();
            let store = std::fs::read(&path).unwrap();
            let text = |at: DetailRef| &store[at.offset as usize..(at.offset + at.len) as usize];
            let [Written { reference, .. }] = &came_back[..] else {
                panic!(
                    "one action was handed on, and {} came back",
                    came_back.len()
                );
            };
            let Ok(Record::Action(manifest)) = serde_json::from_slice(text(*reference)) else {
                panic!("the action has no manifest where it is said to be");
            };
            let [reported] = manifest.reports[..] else {
                panic!("the action has {} reports", manifest.reports.len());
            };
            let Ok(Record::Attempt(report)) = serde_json::from_slice(text(reported)) else {
                panic!("the action has no report where one is said to be");
            };
            let stdout = report.stdout.content.expect("should name what was printed");
            let stderr = report.stderr.content.expect("should name the errors");
            assert_eq!(text(stdout), b"to the output\n");
            assert_eq!(text(stderr), b"to the errors\n");
            // One after the other from where the store's header ends: what was printed,
            // the errors, the report that names both, and the manifest that names the report.
            let ends = |at: DetailRef| at.offset + at.len;
            let starts = [stdout, stderr, reported, *reference].map(|at| at.offset);
            let follow = [
                crate::execution::HEADER_BYTES,
                ends(stdout),
                ends(stderr),
                ends(reported),
            ];
            assert_eq!(starts, follow, "apart: {apart}");
            assert_eq!(store.len() as u64, ends(*reference));
        }
    }

    #[test]
    fn four_batches_wait_for_the_store_and_one_more_finds_no_room() {
        std::thread::scope(|scope| {
            // a store that says so once it has its first record, and writes it once it is
            // told to
            let (began, has_begun) = mpsc::channel();
            let (go, held) = mpsc::channel::<()>();
            let mut wrote = 0;
            let write = move |_: Job| {
                if wrote == 0 {
                    began.send(())?;
                    held.recv()?;
                }
                wrote += 1;
                let reference = DetailRef {
                    offset: wrote,
                    len: 0,
                };
                anyhow::Ok(Some(Written {
                    reference,
                    argv: None,
                }))
            };
            let mut details = Details::apart_by(scope, write).unwrap();
            details.action(1, Vec::new(), Vec::new()).unwrap();
            assert_eq!(details.written().unwrap(), []);
            has_begun.recv().unwrap();
            // The store is busy with the first batch, so batches that come now wait for
            // it. Four have room to wait, and that is where the scan waits for the store:
            // a queue that took more would hold more of the log wherever the store is the
            // slower of the two. The number is said here, and not taken from the queue.
            let To::Apart {
                jobs: Some(queue), ..
            } = &details.to
            else {
                panic!("should be written by a thread");
            };
            let mut waiting = 0;
            while queue.try_send(Vec::new()).is_ok() {
                waiting += 1;
            }
            assert_eq!(waiting, 4);
            let no_room = queue.try_send(Vec::new());
            assert!(matches!(no_room, Err(mpsc::TrySendError::Full(_))));
            // Once the store goes on, so does the scan: what it hands on now is written
            // after all that waited.
            go.send(()).unwrap();
            details.action(2, Vec::new(), Vec::new()).unwrap();
            let all = details.written_to_the_end().unwrap();
            let order: Vec<u64> = all.iter().map(|written| written.reference.offset).collect();
            assert_eq!(order, [1, 2]);
            details.finish().unwrap();
        });
    }

    #[test]
    fn what_comes_back_is_of_written_actions_only_and_in_their_order() {
        let (go, wait) = mpsc::channel::<()>();
        std::thread::scope(|scope| {
            // a writer that writes nothing until it is told to, and then numbers what it wrote
            let mut wrote = 0;
            let scan = std::thread::current().id();
            let write = move |_: Job| {
                anyhow::ensure!(std::thread::current().id() != scan, "on the scan's thread");
                wait.recv()?;
                wrote += 1;
                let reference = DetailRef {
                    offset: wrote,
                    len: 0,
                };
                anyhow::Ok(Some(Written {
                    reference,
                    argv: None,
                }))
            };
            let mut details = Details::apart_by(scope, write).unwrap();
            for span in 0..3 {
                details.action(span, Vec::new(), Vec::new()).unwrap();
                let none = details.written().unwrap();
                assert_eq!(none, [], "nothing is written yet, so nothing comes back");
            }
            for _ in 0..3 {
                go.send(()).unwrap();
            }
            let all = details.written_to_the_end().unwrap();
            let order: Vec<u64> = all.iter().map(|written| written.reference.offset).collect();
            assert_eq!(order, [1, 2, 3]);
            details.finish().unwrap();
        });
    }

    #[test]
    fn a_record_that_cannot_be_written_is_what_failed() {
        let (dir, _scratch) = crate::scratch_dir();
        let injected = "injected execution store write failure";
        for apart in [false, true] {
            let path = dir.join(format!("failing-{apart}"));
            let mut writer = DetailWriter::in_part(std::fs::File::create(&path).unwrap()).unwrap();
            // room for the first few records only
            writer.fail_writes_after(300);
            std::thread::scope(|scope| {
                let mut details = match apart {
                    true => Details::apart(scope, &mut writer).unwrap(),
                    false => Details::here(&mut writer),
                };
                let came_back = hand_on_a_log(&mut details, 200, 3);
                let finished = details.finish().map_err(|error| error.to_string());
                match (apart, came_back) {
                    // the caller's own thread is refused where it hands the record on
                    (false, came_back) => {
                        assert_eq!(came_back.unwrap_err().to_string(), injected);
                        assert_eq!(finished, Ok(()));
                    }
                    // The scan learns sooner or later that something is wrong: nothing
                    // more is taken from it, or fewer answers come back than it has
                    // actions. Why is the store's to say.
                    (true, Ok(came_back)) => {
                        assert!(came_back.len() < 200);
                        assert_eq!(finished, Err(injected.to_owned()));
                    }
                    (true, Err(refused)) => {
                        let stopped = "the thread that writes what each action ran has stopped";
                        assert_eq!(refused.to_string(), stopped);
                        assert_eq!(finished, Err(injected.to_owned()));
                    }
                }
            });
        }
    }

    #[test]
    fn what_a_scan_that_failed_had_handed_on_is_still_written() {
        let (dir, _scratch) = crate::scratch_dir();
        let store = |apart: bool| {
            let path = dir.join(format!("given-up-{apart}"));
            let mut writer = DetailWriter::in_part(std::fs::File::create(&path).unwrap()).unwrap();
            std::thread::scope(|scope| {
                let mut details = match apart {
                    true => Details::apart(scope, &mut writer).unwrap(),
                    false => Details::here(&mut writer),
                };
                for nth in 0..5 {
                    let span = 100 + nth as u64;
                    details.action(span, reports(nth), Vec::new()).unwrap();
                }
                // the scan fails here: it never ends its batch, and asks for nothing back
                details.finish().unwrap();
            });
            writer.finish().unwrap();
            std::fs::read(&path).unwrap()
        };
        let written_at_once = store(false);
        assert!(written_at_once.len() > 600, "five actions' records");
        assert!(store(true) == written_at_once);
    }

    // An aborting panic profile ends the whole test process: this needs unwinding.
    #[cfg(panic = "unwind")]
    #[test]
    fn a_writer_that_panicked_refuses_the_scan() {
        std::thread::scope(|scope| {
            let write = |_: Job| -> anyhow::Result<Option<Written>> { panic!("test panic") };
            let mut details = Details::apart_by(scope, write).unwrap();
            details.action(1, Vec::new(), Vec::new()).unwrap();
            let came_back = details.written_to_the_end().unwrap();
            assert_eq!(came_back, [], "nothing was written");
            let error = details.finish().unwrap_err().to_string();
            assert_eq!(
                error,
                "the thread that writes what each action ran panicked"
            );
        });
    }
}
