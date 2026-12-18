/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! The tests of a `buck2 test` command: its test listings and its test processes.
//!
//! buck2 records each as a span, `TestDiscovery` or `TestRun`, that ends with the report of
//! the command it ran. The executor's stages are children of that span as they are of an
//! action's span, so the scanner files them the same way. What the test framework said of
//! each test case comes apart from the spans, in `TestResult` events that name no span:
//! [`Collector::result`] says how each finds the process that ran its test case.
//!
//! A span that is torn is dropped, never completed by a guess: an end with no start, a
//! start with no end, a start that was cancelled, and an end that gives no duration.

use std::borrow::Cow;
use std::collections::BTreeMap;

use buck2_data::command_execution_kind::Command;
use fxhash::FxHashMap;

use super::normalized;
use super::scan::ActionRec;
use super::scan::LastCmd;
use super::scan::StageRec;

/// Which of the two a test's span is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum What {
    /// Asking a test target which test cases it has.
    Listing,
    /// One process that ran test cases.
    Run,
}

/// How one test case ended, as the test framework reported it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CaseResult {
    /// buck2's number for the status: see [`status_name`].
    pub status: i32,
    /// The test case's own duration, where the result has one.
    pub dur_us: Option<i64>,
}

/// A test case that a test process was asked to run.
#[derive(Debug, PartialEq, Eq)]
pub struct Case {
    pub name: String,
    pub result: Option<CaseResult>,
}

impl Case {
    /// Whether the test case failed: it ended as failed or fatal, or it timed out.
    pub(super) fn failed(&self) -> bool {
        use buck2_data::TestStatus;
        let status = self
            .result
            .map(|result| TestStatus::try_from(result.status));
        matches!(
            status,
            Some(Ok(TestStatus::Fail
                | TestStatus::Fatal
                | TestStatus::Timeout))
        )
    }

    /// Whether the test case passed.
    pub(super) fn passed(&self) -> bool {
        let pass = buck2_data::TestStatus::Pass as i32;
        self.result.is_some_and(|result| result.status == pass)
    }
}

/// One test listing or one test process.
pub struct TestRec {
    /// The span in the shape of an action's record, so that its row is made as an action's
    /// row is. Its `cfg` and `category` index nothing: the row takes them from this record.
    pub rec: ActionRec,
    /// The executor's stages under the span.
    pub stages: Vec<StageRec>,
    pub what: What,
    /// The target as the log names it for its tests: its label, cell included.
    pub suite: String,
    /// The target's configuration, or nothing where the log does not say.
    pub cfg: String,
    /// The test cases the process was asked to run, in the log's order, each with what the
    /// test framework said of it. A listing has none.
    pub cases: Vec<Case>,
    /// How many instructions the process ran in user space and in the kernel.
    pub instructions_user: Option<u64>,
    pub instructions_kernel: Option<u64>,
}

/// The tests of a scanned log.
#[derive(Default)]
pub struct Tests {
    /// The listings and the processes, in the order their spans ended.
    pub rows: Vec<TestRec>,
    /// What the test session is called, which is usually a link to it, and its id.
    pub session: Option<String>,
    pub session_id: Option<String>,
    /// The exit code the test runner ended with.
    pub exit_code: Option<i32>,
    /// Results of test cases that found no test process: no process of the log names the
    /// case, each that does has a result for it already, or the process was dropped.
    pub unattributed: u64,
    /// How many of those results say each status, by the status's name.
    pub unattributed_statuses: BTreeMap<Cow<'static, str>, u64>,
    /// Results that are of a whole listing or of a whole process, not of a test case.
    pub whole: u64,
    /// How many of those results say each status, by the status's name.
    pub whole_statuses: BTreeMap<Cow<'static, str>, u64>,
    /// Spans that were dropped.
    pub torn: u64,
}

impl Tests {
    /// Counts a result that found no test process, and says that its test case ended as
    /// `status`.
    fn found_no_process(&mut self, status: i32) {
        self.unattributed += 1;
        *self
            .unattributed_statuses
            .entry(status_name(status))
            .or_default() += 1;
    }
}

/// The name of a `TestStatus` number, as the rows of a trace carry it.
pub(super) fn status_name(status: i32) -> Cow<'static, str> {
    use buck2_data::TestStatus;
    Cow::Borrowed(match TestStatus::try_from(status) {
        Ok(TestStatus::NotSetTestStatus) => "not_set",
        Ok(TestStatus::Pass) => "pass",
        Ok(TestStatus::Fail) => "fail",
        Ok(TestStatus::Skip) => "skip",
        Ok(TestStatus::Omitted) => "omitted",
        Ok(TestStatus::Fatal) => "fatal",
        Ok(TestStatus::Timeout) => "timeout",
        Ok(TestStatus::Unknown) => "unknown",
        Ok(TestStatus::Rerun) => "rerun",
        Ok(TestStatus::ListingSuccess) => "listing_success",
        Ok(TestStatus::ListingFailed) => "listing_failed",
        Ok(TestStatus::InfraFailure) => "infra_failure",
        Err(_) => return Cow::Owned(format!("status_{status}")),
    })
}

/// A test's span from its start to the end of the scan: results come after the span ends.
struct Span {
    start_ts: i64,
    what: What,
    /// The package and the name of the target, where the start has its label.
    label: Option<(String, String)>,
    cfg: String,
    suite: String,
    cases: Vec<Case>,
    state: State,
}

enum State {
    Open,
    /// The span ended, at `end_ts`: `row` is all of its row but the test cases.
    Ended {
        end_ts: i64,
        row: Box<TestRec>,
    },
    Torn,
}

/// The spans of tests as the scanner meets them, and the results that are told of them.
#[derive(Default)]
pub(super) struct Collector {
    spans: Vec<Span>,
    /// The spans that have started and not ended, by span id.
    open: FxHashMap<u64, u32>,
    /// The spans that ended, in that order.
    ended: Vec<u32>,
    /// The test processes of each target, by the test cases they name: the process, and the
    /// place of the case among its cases.
    cases: FxHashMap<String, FxHashMap<String, Vec<(u32, u32)>>>,
    tests: Tests,
}

impl Collector {
    /// Whether `sid` is the span of a test that has started and not ended: it then owns the
    /// executor stages under it, as the span of an action does.
    pub(super) fn is_open(&self, sid: u64) -> bool {
        self.open.contains_key(&sid)
    }

    /// The start of a test process, at `ts`.
    pub(super) fn start_run(&mut self, sid: u64, ts: i64, start: buck2_data::TestRunStart) {
        self.start(sid, ts, What::Run, start.suite.unwrap_or_default());
    }

    /// The start of a test listing, at `ts`.
    pub(super) fn start_listing(
        &mut self,
        sid: u64,
        ts: i64,
        start: buck2_data::TestDiscoveryStart,
    ) {
        let suite = buck2_data::TestSuite {
            suite_name: start.suite_name,
            test_names: Vec::new(),
            target_label: start.target_label,
        };
        self.start(sid, ts, What::Listing, suite);
    }

    /// The start, at `ts`, of the span `sid` of a test of `suite`: its target, and the test
    /// cases that a process is to run.
    fn start(&mut self, sid: u64, ts: i64, what: What, suite: buck2_data::TestSuite) {
        let buck2_data::TestSuite {
            suite_name: suite,
            test_names: names,
            target_label: label,
        } = suite;
        let Ok(index) = u32::try_from(self.spans.len()) else {
            self.tests.torn += 1;
            return;
        };
        // A second start of one span leaves the first with no end: it is dropped with the
        // spans that never end.
        self.open.insert(sid, index);
        if what == What::Run {
            let by_case = self.cases.entry(suite.clone()).or_default();
            for (place, name) in names.iter().enumerate() {
                by_case
                    .entry(name.clone())
                    .or_default()
                    .push((index, place as u32));
            }
        }
        let cfg = label
            .as_ref()
            .and_then(|label| label.configuration.as_ref())
            .map(|configuration| configuration.full_name.clone())
            .unwrap_or_default();
        self.spans.push(Span {
            start_ts: ts,
            what,
            label: label
                .and_then(|label| label.label)
                .map(|label| (label.package, label.name)),
            cfg,
            suite,
            cases: names
                .into_iter()
                .map(|name| Case { name, result: None })
                .collect(),
            state: State::Open,
        });
    }

    /// The end of the span `sid`, at `ts`, with the duration it gives and the report of the
    /// command that the test ran. The stages that were filed under the span leave `stages`
    /// for the test's record. The end of a span that did not start as a `what` is dropped,
    /// and so is one whose duration is more than a trace holds: its row would be dropped as
    /// the trace is read, and the test would be counted and not shown.
    pub(super) fn end(
        &mut self,
        sid: u64,
        what: What,
        ts: i64,
        recorded_dur: Option<i64>,
        report: Option<buck2_data::CommandExecution>,
        stages: &mut FxHashMap<u64, Vec<StageRec>>,
    ) {
        let Some(index) = self.open.remove(&sid) else {
            self.tests.torn += 1;
            return;
        };
        let stages = stages.remove(&sid).unwrap_or_default();
        let span = &mut self.spans[index as usize];
        let dur = super::scan::observed_duration(span.start_ts, ts, recorded_dur);
        let fits = |dur: &i64| span.what == what && *dur <= crate::parse::MAX_DURATION_US;
        let Some(dur) = dur.filter(fits) else {
            span.state = State::Torn;
            return;
        };
        span.state = State::Ended {
            end_ts: ts,
            row: Box::new(row(span, sid, dur, report, stages)),
        };
        self.ended.push(index);
    }

    /// The span `sid` was cancelled: where it is a test's, the test is dropped, and no
    /// later result is given to it.
    pub(super) fn cancelled(&mut self, sid: u64) {
        if let Some(index) = self.open.remove(&sid) {
            self.spans[index as usize].state = State::Torn;
        }
    }

    /// What the test framework said, at `ts`, of a test case.
    ///
    /// A result names no span. It is of the test process that names its test case: among
    /// the processes of its target that name the case and have no result for it yet, the
    /// one that ended most recently before `ts`, or else the one that started most recently
    /// before `ts`. A result that is of no test case is of a whole listing or process, and
    /// is only counted: its name is the target alone, or its case is `main` and no process
    /// of the target names such a case. Any other result that finds no process is counted
    /// too.
    pub(super) fn result(&mut self, ts: i64, result: buck2_data::TestResult) {
        let name = result.name.as_str();
        let spans = &mut self.spans;
        // The target's name comes first, then " - ", then the case's: a case's own name
        // may hold " - " too.
        let named = name.match_indices(" - ").find_map(|(at, between)| {
            let by_case = self.cases.get(&name[..at])?;
            Some(by_case.get(&name[at + between.len()..])?.as_slice())
        });
        let chosen = named
            .unwrap_or_default()
            .iter()
            .filter(|(span, case)| spans[*span as usize].cases[*case as usize].result.is_none())
            .filter_map(|&(span, case)| {
                let found = &spans[span as usize];
                // a process that ended comes before one that is still running
                let when = match found.state {
                    State::Torn => None,
                    State::Ended { end_ts, .. } if end_ts <= ts => Some((true, end_ts)),
                    _ if found.start_ts <= ts => Some((false, found.start_ts)),
                    _ => None,
                }?;
                Some((when, span, case))
            })
            .max_by_key(|(when, _, _)| *when);
        match chosen {
            Some((_, span, case)) => {
                spans[span as usize].cases[case as usize].result = Some(CaseResult {
                    status: result.status,
                    dur_us: result
                        .duration
                        .as_ref()
                        .map(super::scan::dur_us)
                        .filter(|dur| *dur >= 0),
                });
            }
            None if named.is_none() && (!name.contains(" - ") || name.ends_with(" - main")) => {
                self.tests.whole += 1;
                *self
                    .tests
                    .whole_statuses
                    .entry(status_name(result.status))
                    .or_default() += 1;
            }
            None => self.tests.found_no_process(result.status),
        }
    }

    /// A result that the log gives no time: it can be given to no test process.
    pub(super) fn untimed_result(&mut self, result: &buck2_data::TestResult) {
        self.tests.found_no_process(result.status);
    }

    /// What the test session is called. The first that the log names is kept.
    pub(super) fn session(&mut self, session: buck2_data::TestSessionInfo) {
        if self.tests.session.is_none() && self.tests.session_id.is_none() {
            self.tests.session = normalized::nonempty(session.info);
            self.tests.session_id = session.test_session_id.and_then(normalized::nonempty);
        }
    }

    /// The exit code that the test runner ended with.
    pub(super) fn end_of_results(&mut self, exit_code: i32) {
        self.tests.exit_code = Some(exit_code);
    }

    /// The tests of the log, once it is read to its end. A span that is still open is
    /// dropped. What was said of the test cases of a dropped span found no process.
    pub(super) fn finish(self) -> Tests {
        let mut tests = self.tests;
        let mut rows: Vec<Option<TestRec>> = self
            .spans
            .into_iter()
            .map(|span| match span.state {
                State::Ended { mut row, .. } => {
                    // a process that exits with 0 has failed too where a test case of it did
                    row.rec.failed |= span.cases.iter().any(Case::failed);
                    Some(TestRec {
                        cases: span.cases,
                        ..*row
                    })
                }
                State::Open | State::Torn => {
                    tests.torn += 1;
                    for result in span.cases.iter().filter_map(|case| case.result) {
                        tests.found_no_process(result.status);
                    }
                    None
                }
            })
            .collect();
        tests.rows = self
            .ended
            .into_iter()
            .filter_map(|index| rows[index as usize].take())
            .collect();
        tests
    }
}

/// Where a test's command ran, as buck2's number for where an action ran. The end of an
/// action's span says it; a test's span has only the report of its command.
fn execution_kind(command: Option<&Command>) -> i32 {
    use buck2_data::ActionExecutionKind as Kind;
    use buck2_data::RemoteCommandOrigin as Origin;
    let kind = match command {
        Some(Command::LocalCommand(_) | Command::OmittedLocalCommand(_)) => Kind::Local,
        Some(Command::WorkerCommand(_) | Command::WorkerInitCommand(_)) => Kind::LocalWorker,
        Some(Command::RemoteCommand(remote)) => match Origin::try_from(remote.cache_hit_type) {
            Ok(Origin::RemoteDepFileCache) => Kind::RemoteDepFileCache,
            Ok(Origin::Executed) => Kind::Remote,
            Ok(Origin::ReServedFromCache) => Kind::RemoteServedFromCache,
            Ok(Origin::ReDeduplicated) => Kind::RemoteDeduplicated,
            // A log with no origin reads as the action cache, so only the flag says that a
            // cache gave the result.
            Ok(Origin::ActionCache) | Err(_) if remote.cache_hit => Kind::ActionCache,
            Ok(Origin::ActionCache) | Err(_) => Kind::Remote,
        },
        None => Kind::NotSet,
    };
    kind as i32
}

/// The row of the span `sid`, which ended after `dur`, but for its test cases: `report` is
/// read as the report of an action's last command is.
fn row(
    span: &Span,
    sid: u64,
    dur: i64,
    report: Option<buck2_data::CommandExecution>,
    stages: Vec<StageRec>,
) -> TestRec {
    use buck2_data::command_execution::Status;

    let ran = match (span.what, span.cases.as_slice()) {
        (What::Listing, _) => "test listing".to_owned(),
        (What::Run, []) => "test".to_owned(),
        (What::Run, [only]) => format!("test: {}", only.name),
        (What::Run, cases) => format!("test: {} cases", cases.len()),
    };
    // As an action's name: the target, then what was run for it. The row is called by the
    // part after the package.
    let (full_target, short_at) = match &span.label {
        Some((package, name)) => (
            format!("{package}:{name} ({ran})"),
            u32::try_from(package.len() + 1).unwrap_or(0),
        ),
        None => (format!("{} ({ran})", span.suite), 0),
    };
    let mut cmds = Vec::new();
    let mut last = LastCmd::default();
    let mut digest = None;
    let mut failed = false;
    let mut kind = execution_kind(None);
    let (mut instructions_user, mut instructions_kernel) = (None, None);
    if let Some(mut report) = report {
        cmds.push(normalized::project_cmd(&report));
        last = normalized::project_last(&report);
        digest = normalized::action_digest(&report);
        failed = matches!(
            report.status,
            Some(
                Status::Failure(_)
                    | Status::Timeout(_)
                    | Status::Error(_)
                    | Status::WorkerFailure(_)
            )
        );
        if let Some(details) = &mut report.details {
            let stats = details
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.execution_stats.as_ref());
            instructions_user = stats.and_then(|stats| stats.cpu_instructions_user);
            instructions_kernel = stats.and_then(|stats| stats.cpu_instructions_kernel);
            let command = details
                .command_kind
                .as_mut()
                .and_then(|kind| kind.command.as_mut());
            kind = execution_kind(command.as_deref());
            // the command line, as an action's record takes it from its last report
            let argv = match command {
                Some(Command::LocalCommand(command)) => std::mem::take(&mut command.argv),
                Some(Command::WorkerCommand(command)) => std::mem::take(&mut command.argv),
                Some(Command::WorkerInitCommand(command)) => std::mem::take(&mut command.argv),
                _ => Vec::new(),
            };
            if !argv.is_empty() {
                last.argv = Some(argv);
            }
        }
    }
    TestRec {
        rec: ActionRec {
            sid,
            ts: span.start_ts,
            dur,
            full_target,
            short_at,
            cfg: 0,
            category: 0,
            key_hash: None,
            kind: 0,
            failed,
            // A process may be failed for a test case of it alone, which `finish` sees: no
            // command failed then, and the row names no kind of error.
            error_kind: if failed {
                "command_execution_error"
            } else {
                ""
            },
            execution_kind: kind,
            cache_upload_result: 0,
            dep_file_cache_upload_result: 0,
            wall_time_us: None,
            prepare_us: None,
            finish_us: None,
            output_size: 0,
            input_files_bytes: None,
            invalidated: false,
            cmds,
            last,
            digest,
            execution: None,
            dep_span_ids: Vec::new(),
            dep_action_keys: Vec::new(),
            dep_tset_ids: Vec::new(),
        },
        stages,
        what: span.what,
        suite: span.suite.clone(),
        cfg: span.cfg.clone(),
        cases: Vec::new(),
        instructions_user,
        instructions_kernel,
    }
}

#[cfg(test)]
mod tests {
    use buck2_data::TestStatus;

    use super::*;

    const ALPHA: &str = "cell//demo:alpha";

    fn label(name: &str) -> buck2_data::ConfiguredTargetLabel {
        buck2_data::ConfiguredTargetLabel {
            label: Some(buck2_data::TargetLabel {
                package: "cell//demo".to_owned(),
                name: name.to_owned(),
            }),
            configuration: Some(buck2_data::Configuration {
                full_name: "cfg:demo".to_owned(),
            }),
            ..Default::default()
        }
    }

    /// A test process of `suite` starts as the span `sid`, at `at`, to run `names`.
    fn run(tests: &mut Collector, sid: u64, at: i64, suite: &str, names: &[&str]) {
        let suite = buck2_data::TestSuite {
            suite_name: suite.to_owned(),
            test_names: names.iter().map(|name| (*name).to_owned()).collect(),
            target_label: Some(label("alpha")),
        };
        tests.start_run(sid, at, buck2_data::TestRunStart { suite: Some(suite) });
    }

    /// The test process `sid` ends at `at`, with no report of its command.
    fn ends(tests: &mut Collector, sid: u64, at: i64) {
        tests.end(sid, What::Run, at, None, None, &mut FxHashMap::default());
    }

    /// The test framework says at `at` that the test case, or the whole process, `name` ended
    /// as `status` says.
    fn said(tests: &mut Collector, at: i64, name: &str, status: TestStatus) {
        tests.result(
            at,
            buck2_data::TestResult {
                name: name.to_owned(),
                status: status as i32,
                duration: Some(prost_types::Duration {
                    seconds: 0,
                    nanos: 7_000,
                }),
                ..Default::default()
            },
        );
    }

    /// The span of each row and how each of its test cases ended, by the status's name.
    fn results(tests: &Tests) -> Vec<(u64, Vec<(&str, Option<String>)>)> {
        tests
            .rows
            .iter()
            .map(|row| {
                let cases = row
                    .cases
                    .iter()
                    .map(|case| {
                        let status = case.result.map(|r| status_name(r.status).into_owned());
                        (case.name.as_str(), status)
                    })
                    .collect();
                (row.rec.sid, cases)
            })
            .collect()
    }

    fn of(status: &str) -> Option<String> {
        Some(status.to_owned())
    }

    #[test]
    fn a_result_is_of_the_process_that_names_its_case_and_ended_last_before_it() {
        let mut tests = Collector::default();
        run(&mut tests, 1, 10, ALPHA, &["x"]);
        run(&mut tests, 2, 20, ALPHA, &["x"]);
        run(&mut tests, 3, 30, ALPHA, &["y"]);
        run(&mut tests, 4, 40, "cell//demo:beta", &["x"]);
        for (sid, at) in [(1, 100), (2, 200), (3, 300), (4, 400)] {
            ends(&mut tests, sid, at);
        }
        // Of the two processes of the target that name `x`, the one that ended last has the
        // first result and the other has the second. The third finds none left.
        said(&mut tests, 500, &format!("{ALPHA} - x"), TestStatus::Pass);
        said(&mut tests, 510, &format!("{ALPHA} - x"), TestStatus::Fail);
        said(&mut tests, 520, &format!("{ALPHA} - x"), TestStatus::Skip);
        let tests = tests.finish();
        assert_eq!(
            results(&tests),
            [
                (1, vec![("x", of("fail"))]),
                (2, vec![("x", of("pass"))]),
                (3, vec![("y", None)]),
                (4, vec![("x", None)]),
            ]
        );
        assert_eq!((tests.unattributed, tests.whole, tests.torn), (1, 0, 0));
        assert_eq!(
            tests.rows[1].cases[0].result,
            Some(CaseResult {
                status: TestStatus::Pass as i32,
                dur_us: Some(7),
            }),
            "a result keeps the test case's own duration"
        );
    }

    #[test]
    fn a_process_that_ended_comes_before_one_that_runs_and_then_the_one_that_started_last() {
        let mut tests = Collector::default();
        run(&mut tests, 1, 10, ALPHA, &["x", "y", "z"]);
        run(&mut tests, 2, 20, ALPHA, &["x", "y", "z"]);
        // neither has ended: the one that started last
        said(&mut tests, 30, &format!("{ALPHA} - x"), TestStatus::Pass);
        ends(&mut tests, 1, 50);
        // one has ended, and the other started after it: the one that ended
        said(&mut tests, 70, &format!("{ALPHA} - y"), TestStatus::Pass);
        // The first ended after this result's own time, so it is taken by its start, as
        // the one that is still running is.
        said(&mut tests, 40, &format!("{ALPHA} - z"), TestStatus::Pass);
        // a process that started after a result's time did not give it
        run(&mut tests, 3, 100, ALPHA, &["w"]);
        said(&mut tests, 90, &format!("{ALPHA} - w"), TestStatus::Pass);
        ends(&mut tests, 2, 200);
        ends(&mut tests, 3, 300);
        let tests = tests.finish();
        assert_eq!(
            results(&tests),
            [
                (1, vec![("x", None), ("y", of("pass")), ("z", None)]),
                (2, vec![("x", of("pass")), ("y", None), ("z", of("pass"))]),
                (3, vec![("w", None)]),
            ]
        );
        assert_eq!(tests.unattributed, 1);
    }

    #[test]
    fn a_result_of_no_test_case_is_counted_as_of_a_whole_listing_or_process() {
        let mut tests = Collector::default();
        run(&mut tests, 1, 10, ALPHA, &["x", "with - a dash"]);
        run(&mut tests, 2, 20, "cell//demo:simple", &["main"]);
        ends(&mut tests, 1, 100);
        ends(&mut tests, 2, 100);
        // the target alone, and `main` where no process names such a test case
        said(&mut tests, 110, ALPHA, TestStatus::ListingSuccess);
        said(
            &mut tests,
            120,
            &format!("{ALPHA} - main"),
            TestStatus::Pass,
        );
        said(
            &mut tests,
            125,
            "cell//demo:unknown - main",
            TestStatus::Pass,
        );
        // `main` is a test case where a process names it: a second result of it finds no
        // process, and is not of the whole process either
        said(
            &mut tests,
            130,
            "cell//demo:simple - main",
            TestStatus::Fail,
        );
        said(
            &mut tests,
            135,
            "cell//demo:simple - main",
            TestStatus::Pass,
        );
        // a test case's own name may hold what parts the target from the case
        said(
            &mut tests,
            140,
            &format!("{ALPHA} - with - a dash"),
            TestStatus::Pass,
        );
        // no process names the case, and no process is of the target
        said(
            &mut tests,
            150,
            &format!("{ALPHA} - gone"),
            TestStatus::Omitted,
        );
        said(&mut tests, 160, "cell//demo:unknown - x", TestStatus::Pass);
        let tests = tests.finish();
        assert_eq!(
            results(&tests),
            [
                (1, vec![("x", None), ("with - a dash", of("pass"))]),
                (2, vec![("main", of("fail"))]),
            ]
        );
        assert_eq!((tests.whole, tests.unattributed), (3, 3));
    }

    #[test]
    fn a_torn_span_is_dropped_with_what_was_said_of_its_test_cases() {
        let mut tests = Collector::default();
        let mut stages = FxHashMap::default();
        // A process that is whole, and that names the test cases of two that are torn: it
        // started before them, and what is said of those test cases is said of it.
        run(&mut tests, 10, 5, ALPHA, &["negative", "cancelled"]);
        // starts and never ends, though a result is told of its test case
        run(&mut tests, 1, 10, ALPHA, &["open"]);
        said(&mut tests, 15, &format!("{ALPHA} - open"), TestStatus::Pass);
        // ends and never started
        ends(&mut tests, 2, 20);
        // an end that gives a negative duration, and one before its start
        run(&mut tests, 3, 30, ALPHA, &["negative"]);
        tests.end(3, What::Run, 40, Some(-1), None, &mut stages);
        run(&mut tests, 4, 50, ALPHA, &["backwards"]);
        ends(&mut tests, 4, 45);
        // cancelled, as only a span that is open can be
        run(&mut tests, 5, 60, ALPHA, &["cancelled"]);
        tests.cancelled(5);
        assert!(!tests.is_open(5));
        tests.cancelled(99);
        said(
            &mut tests,
            65,
            &format!("{ALPHA} - cancelled"),
            TestStatus::Pass,
        );
        // a listing that ends as a process does
        tests.start_listing(6, 70, Default::default());
        ends(&mut tests, 6, 80);
        // a span that starts twice: the first start has no end of its own
        run(&mut tests, 7, 90, ALPHA, &["twice"]);
        run(&mut tests, 7, 95, ALPHA, &["twice"]);
        assert!(tests.is_open(7));
        ends(&mut tests, 7, 100);
        assert!(!tests.is_open(7), "a span that ended owns no later stage");
        said(
            &mut tests,
            110,
            &format!("{ALPHA} - twice"),
            TestStatus::Pass,
        );
        said(
            &mut tests,
            120,
            &format!("{ALPHA} - negative"),
            TestStatus::Pass,
        );

        ends(&mut tests, 10, 200);

        let tests = tests.finish();
        assert_eq!(
            results(&tests),
            [
                (7, vec![("twice", of("pass"))]),
                (
                    10,
                    vec![("negative", of("pass")), ("cancelled", of("pass"))]
                ),
            ]
        );
        assert_eq!(
            (tests.rows[0].rec.ts, tests.rows[0].rec.dur),
            (95, 5),
            "the start that the end is of is the last one"
        );
        // spans 1, 2, 3, 4, 5, 6 and the first start of 7
        assert_eq!(tests.torn, 7);
        // what was said of `open`, whose process was dropped
        assert_eq!(tests.unattributed, 1);
    }

    fn report(
        command: Command,
        status: buck2_data::command_execution::Status,
    ) -> buck2_data::CommandExecution {
        buck2_data::CommandExecution {
            details: Some(buck2_data::CommandExecutionDetails {
                signed_exit_code: Some(3),
                command_kind: Some(buck2_data::CommandExecutionKind {
                    command: Some(command),
                }),
                metadata: Some(buck2_data::CommandExecutionMetadata {
                    execution_time: Some(prost_types::Duration {
                        seconds: 2,
                        nanos: 0,
                    }),
                    execution_stats: Some(buck2_data::CommandExecutionStats {
                        cpu_instructions_user: Some(900),
                        cpu_instructions_kernel: Some(80),
                        memory_peak: Some(4096),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            status: Some(status),
            ..Default::default()
        }
    }

    #[test]
    fn the_row_of_a_test_reads_the_report_of_its_command_as_an_actions_row_does() {
        use buck2_data::command_execution::Status;

        let mut tests = Collector::default();
        let mut stages = FxHashMap::default();
        stages.insert(
            1,
            vec![StageRec {
                name: "Local.Execute",
                ts: 12,
                dur: 5,
                cancelled: false,
                details: None,
                cache_timings_invalid: false,
            }],
        );
        run(&mut tests, 1, 10, ALPHA, &["x"]);
        let local = Command::LocalCommand(buck2_data::LocalCommand {
            argv: vec!["alpha".to_owned(), "x".to_owned()],
            action_digest: "digest:1".to_owned(),
            ..Default::default()
        });
        // the recorded duration is the span's, not the time between its two events
        tests.end(
            1,
            What::Run,
            30,
            Some(17),
            Some(report(local, Status::Failure(Default::default()))),
            &mut stages,
        );
        assert!(stages.is_empty(), "the stages of the span go with its row");

        let remote = |cache_hit, origin: buck2_data::RemoteCommandOrigin| {
            Command::RemoteCommand(buck2_data::RemoteCommand {
                action_digest: "digest:2".to_owned(),
                cache_hit,
                cache_hit_type: origin as i32,
                ..Default::default()
            })
        };
        use buck2_data::RemoteCommandOrigin as Origin;
        let commands = [
            Some(remote(true, Origin::ActionCache)),
            Some(remote(false, Origin::ActionCache)),
            Some(remote(false, Origin::Executed)),
            Some(remote(false, Origin::ReServedFromCache)),
            Some(Command::WorkerCommand(Default::default())),
            None,
        ];
        for (sid, command) in (2..).zip(commands) {
            run(&mut tests, sid, 40, ALPHA, &["x", "y"]);
            let report =
                command.map(|command| report(command, Status::Success(Default::default())));
            tests.end(sid, What::Run, 50, None, report, &mut stages);
        }
        tests.start_listing(
            8,
            60,
            buck2_data::TestDiscoveryStart {
                suite_name: ALPHA.to_owned(),
                target_label: Some(label("alpha")),
            },
        );
        tests.end(8, What::Listing, 70, None, None, &mut stages);
        // a process that names no test case, of a target whose label the log does not give
        tests.start_run(9, 80, Default::default());
        ends(&mut tests, 9, 90);

        let rows = tests.finish().rows;
        let first = &rows[0];
        assert_eq!((first.rec.ts, first.rec.dur), (10, 17));
        assert_eq!(first.rec.full_target, "cell//demo:alpha (test: x)");
        assert_eq!(first.rec.short(), "alpha (test: x)");
        assert_eq!(
            (first.suite.as_str(), first.cfg.as_str()),
            (ALPHA, "cfg:demo")
        );
        assert!(first.rec.failed);
        assert_eq!(first.rec.last.signed_exit_code, Some(3));
        assert_eq!(first.rec.last.exec_us, Some(2_000_000));
        assert_eq!(first.rec.last.mem_peak, Some(4096));
        assert_eq!(
            first.rec.last.argv.as_deref(),
            Some(&["alpha".to_owned(), "x".to_owned()][..])
        );
        assert_eq!(first.rec.digest.as_deref(), Some("digest:1"));
        assert_eq!(first.rec.cmds.len(), 1);
        assert_eq!(first.rec.cmds[0].status, "Failure");
        assert_eq!(
            (first.instructions_user, first.instructions_kernel),
            (Some(900), Some(80))
        );
        assert_eq!(first.stages.len(), 1);
        assert_eq!(first.stages[0].name, "Local.Execute");

        use buck2_data::ActionExecutionKind as Kind;
        let kinds: Vec<i32> = rows.iter().map(|row| row.rec.execution_kind).collect();
        assert_eq!(
            kinds,
            [
                Kind::Local,
                Kind::ActionCache,
                Kind::Remote,
                Kind::Remote,
                Kind::RemoteServedFromCache,
                Kind::LocalWorker,
                Kind::NotSet,
                Kind::NotSet,
                Kind::NotSet,
            ]
            .map(|kind| kind as i32)
        );
        assert!(rows[1].rec.last.reused, "the action cache gave the result");
        assert!(!rows[2].rec.failed && rows[6].rec.cmds.is_empty());
        assert_eq!(rows[1].rec.full_target, "cell//demo:alpha (test: 2 cases)");
        assert_eq!(rows[7].rec.full_target, "cell//demo:alpha (test listing)");
        assert_eq!(rows[7].what, What::Listing);
        assert_eq!(rows[8].rec.full_target, " (test)");
        assert_eq!(rows[8].rec.short(), " (test)");
    }

    /// The test process `sid`, which ran the one test case `x`, ends with `report`, and the
    /// test framework says that `x` ended as `status` says. Whether the process has failed.
    fn fails(report: Option<buck2_data::CommandExecution>, status: TestStatus) -> bool {
        let mut tests = Collector::default();
        run(&mut tests, 1, 10, ALPHA, &["x"]);
        tests.end(1, What::Run, 20, None, report, &mut FxHashMap::default());
        said(&mut tests, 30, &format!("{ALPHA} - x"), status);
        tests.finish().rows[0].rec.failed
    }

    #[test]
    fn a_process_has_failed_where_its_command_did_or_a_test_case_of_it_did() {
        use buck2_data::command_execution::Status;
        let ended = |status| Some(report(Command::LocalCommand(Default::default()), status));

        // by how its command ended, where every test case passed
        for (status, failed) in [
            (Status::Success(Default::default()), false),
            (Status::Cancelled(Default::default()), false),
            (Status::Failure(Default::default()), true),
            (Status::Timeout(Default::default()), true),
            (Status::Error(Default::default()), true),
            (Status::WorkerFailure(Default::default()), true),
        ] {
            let said = format!("{status:?}");
            assert_eq!(fails(ended(status), TestStatus::Pass), failed, "{said}");
        }
        // by how its test case ended, where its command ended well or left no report
        for (status, failed) in [
            (TestStatus::Pass, false),
            (TestStatus::Skip, false),
            (TestStatus::Omitted, false),
            (TestStatus::Unknown, false),
            (TestStatus::InfraFailure, false),
            (TestStatus::Fail, true),
            (TestStatus::Fatal, true),
            (TestStatus::Timeout, true),
        ] {
            let well = ended(Status::Success(Default::default()));
            assert_eq!(fails(well, status), failed, "{status:?}");
            assert_eq!(fails(None, status), failed, "{status:?}, no report");
        }
        // a test case with no result did not fail
        let mut tests = Collector::default();
        run(&mut tests, 1, 10, ALPHA, &["x"]);
        ends(&mut tests, 1, 20);
        assert!(!tests.finish().rows[0].rec.failed);
    }

    #[test]
    fn where_a_tests_command_ran_is_read_from_every_kind_of_report() {
        use buck2_data::ActionExecutionKind as Kind;
        use buck2_data::RemoteCommandOrigin as Origin;
        let remote = |origin: Origin| {
            Command::RemoteCommand(buck2_data::RemoteCommand {
                cache_hit_type: origin as i32,
                ..Default::default()
            })
        };
        for (command, kind) in [
            (remote(Origin::RemoteDepFileCache), Kind::RemoteDepFileCache),
            (remote(Origin::ReDeduplicated), Kind::RemoteDeduplicated),
            (
                Command::OmittedLocalCommand(Default::default()),
                Kind::Local,
            ),
            (
                Command::WorkerInitCommand(Default::default()),
                Kind::LocalWorker,
            ),
        ] {
            assert_eq!(execution_kind(Some(&command)), kind as i32, "{kind:?}");
        }
    }

    #[test]
    fn a_test_that_lasts_longer_than_a_trace_holds_is_dropped() {
        let longest = crate::parse::MAX_DURATION_US;
        let mut tests = Collector::default();
        let mut stages = FxHashMap::default();
        run(&mut tests, 1, 10, ALPHA, &["x"]);
        tests.end(1, What::Run, 20, Some(longest + 1), None, &mut stages);
        run(&mut tests, 2, 30, ALPHA, &["y"]);
        tests.end(2, What::Run, 40, Some(longest), None, &mut stages);
        said(&mut tests, 50, &format!("{ALPHA} - x"), TestStatus::Fail);
        let tests = tests.finish();
        assert_eq!(results(&tests), [(2, vec![("y", None)])]);
        assert_eq!(tests.rows[0].rec.dur, longest);
        // the row and the count agree: the test that was dropped is counted as torn, and
        // what was said of its test case found no process
        assert_eq!((tests.torn, tests.unattributed), (1, 1));
    }

    #[test]
    fn the_results_that_find_no_process_are_counted_by_how_they_say_the_case_ended() {
        let mut tests = Collector::default();
        run(&mut tests, 1, 10, ALPHA, &["x"]);
        ends(&mut tests, 1, 20);
        // a process that never ends, with a result of its test case
        run(&mut tests, 2, 30, ALPHA, &["open"]);
        said(
            &mut tests,
            35,
            &format!("{ALPHA} - open"),
            TestStatus::Timeout,
        );
        said(&mut tests, 40, &format!("{ALPHA} - x"), TestStatus::Pass);
        // a second result of `x`, one of a test case that no process names, and two that
        // the log gives no time
        said(&mut tests, 50, &format!("{ALPHA} - x"), TestStatus::Fail);
        said(
            &mut tests,
            60,
            &format!("{ALPHA} - gone"),
            TestStatus::Omitted,
        );
        for status in [TestStatus::Omitted, TestStatus::Skip] {
            tests.untimed_result(&buck2_data::TestResult {
                name: format!("{ALPHA} - x"),
                status: status as i32,
                ..Default::default()
            });
        }
        let tests = tests.finish();
        assert_eq!(results(&tests), [(1, vec![("x", of("pass"))])]);
        assert_eq!(tests.unattributed, 5);
        let by_status: Vec<(&str, u64)> = tests
            .unattributed_statuses
            .iter()
            .map(|(status, n)| (&**status, *n))
            .collect();
        assert_eq!(
            by_status,
            [("fail", 1), ("omitted", 2), ("skip", 1), ("timeout", 1)]
        );
    }

    #[test]
    fn a_status_is_named_and_a_number_that_is_not_known_is_kept() {
        let named: Vec<_> = (0..=12).map(status_name).collect();
        assert_eq!(
            named,
            [
                "not_set",
                "pass",
                "fail",
                "skip",
                "omitted",
                "fatal",
                "timeout",
                "unknown",
                "rerun",
                "listing_success",
                "listing_failed",
                "infra_failure",
                "status_12",
            ]
        );
    }

    #[test]
    fn the_session_that_the_log_names_first_is_kept() {
        let mut tests = Collector::default();
        let session = |info: &str, id: Option<&str>| buck2_data::TestSessionInfo {
            info: info.to_owned(),
            test_session_id: id.map(str::to_owned),
        };
        tests.session(session("", Some("")));
        tests.session(session("https://example.com/1", Some("1")));
        tests.session(session("https://example.com/2", Some("2")));
        tests.end_of_results(32);
        let tests = tests.finish();
        assert_eq!(tests.session.as_deref(), Some("https://example.com/1"));
        assert_eq!(tests.session_id.as_deref(), Some("1"));
        assert_eq!(tests.exit_code, Some(32));
    }
}
