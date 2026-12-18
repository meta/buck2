/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! Discard decoded payload the ordered scanner never reads.
//!
//! This runs AFTER the ordinary decoder has validated the entire record and
//! BEFORE cross-thread handoff. It does not avoid prost's initial allocation,
//! skip wire validation, filter records, or change error ordering. Its purpose
//! is to free unused allocations on the decoding thread and avoid transferring
//! them to the reducer.
//!
//! Instant retention and consumer dispatch share `InstantKind`; adding a kind
//! requires an explicit decision in each exhaustive scanner/profile match.
//! Unknown SpanStarts must remain SpanStarts for ancestry; recognized SpanEnd
//! kinds must never become the scanner's generic phase-ending fallback. All
//! action payloads and consumed instant payloads are deliberately unmodified
//! here, but for what a test printed: the scanner reads how a test process and
//! a test case ended, never their output. ActionKey identity must not be
//! field-trimmed.

use buck2_event_log::stream_value::StreamValue;

/// The sole instant-payload selection table. Consumers match this enum without
/// wildcards, so a new kind cannot be consumed while compaction silently drops it.
/// This discriminator neither owns payloads nor changes timestamp requirements.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum InstantKind {
    ReSession,
    SystemInfo,
    Snapshot,
    BuildGraphInfo,
    TransitiveSetProjectionDef,
    ActionGraphStructureDef,
    ActionGraphAlias,
    ActionGraphLambdaInputs,
    ActionGraphStart,
    ActionGraphFooter,
    ConcurrentCommands,
    InstallFinished,
    VersionControlRevision,
    /// What the test framework said of one test case, or of a whole test process.
    TestResult,
    /// What the test session is called. The other `TestDiscovery` instant, the test cases
    /// found in a target, is not read: each test process names the cases it runs.
    TestSession,
    EndOfTestResults,
    /// What Buck2's memory-pressure scheduler read or decided: see [`super::guard`].
    ResourceControl,
    Ignored,
}

pub(super) fn instant_kind(data: Option<&buck2_data::instant_event::Data>) -> InstantKind {
    use buck2_data::instant_event::Data;
    match data {
        Some(Data::ReSession(_)) => InstantKind::ReSession,
        Some(Data::SystemInfo(_)) => InstantKind::SystemInfo,
        Some(Data::Snapshot(_)) => InstantKind::Snapshot,
        Some(Data::BuildGraphInfo(_)) => InstantKind::BuildGraphInfo,
        Some(Data::TransitiveSetProjectionDef(_)) => InstantKind::TransitiveSetProjectionDef,
        Some(Data::ActionGraphStructureDef(_)) => InstantKind::ActionGraphStructureDef,
        Some(Data::ActionGraphAlias(_)) => InstantKind::ActionGraphAlias,
        Some(Data::ActionGraphLambdaInputs(_)) => InstantKind::ActionGraphLambdaInputs,
        Some(Data::ActionGraphStart(_)) => InstantKind::ActionGraphStart,
        Some(Data::ActionGraphFooter(_)) => InstantKind::ActionGraphFooter,
        Some(Data::ConcurrentCommands(_)) => InstantKind::ConcurrentCommands,
        Some(Data::InstallFinished(_)) => InstantKind::InstallFinished,
        Some(Data::VersionControlRevision(_)) => InstantKind::VersionControlRevision,
        Some(Data::TestResult(_)) => InstantKind::TestResult,
        Some(Data::TestDiscovery(buck2_data::TestDiscovery {
            data: Some(buck2_data::test_discovery::Data::Session(_)),
        })) => InstantKind::TestSession,
        Some(Data::EndOfTestResults(_)) => InstantKind::EndOfTestResults,
        Some(Data::ResourceControlEvent(_)) => InstantKind::ResourceControl,
        _ => InstantKind::Ignored,
    }
}

/// Preserve one successful decoded record, removing only data currently unused
/// by `scan_with_phases(log, phases)`. Timestamp presence, IDs and duration
/// presence/value are unchanged, including malformed and zero values.
pub fn clean(mut value: StreamValue, _phases: bool) -> StreamValue {
    use buck2_data::buck_event::Data as Event;
    use buck2_data::span_end_event::Data as End;
    use buck2_data::span_start_event::Data as Start;

    match &mut value {
        StreamValue::Event(event) => {
            // `clear()` would retain the old allocation.
            // Invocation, not per-event trace_id, supplies the output run ID.
            event.trace_id = String::new();
            // Keep consumed kinds even without timestamps: the profile must
            // count malformed profile records, and capture schemas/identity
            // remain meaningful without positioned evidence. The reducer owns
            // the timestamp decision, not this allocation-only compaction.
            match &mut event.data {
                Some(Event::SpanStart(start)) => match &mut start.data {
                    Some(Start::ActionExecution(_))
                    | Some(Start::ExecutorStage(_))
                    | Some(Start::MatchDepFiles(_))
                    | Some(Start::TestRun(_))
                    | Some(Start::TestDiscovery(_)) => {}
                    // Only the start discriminator is used for these two
                    // stages. Their END payloads are retained separately.
                    Some(Start::ReUpload(payload)) => *payload = Default::default(),
                    Some(Start::ReSubmit(payload)) => *payload = Default::default(),
                    Some(data) if super::profile::start_kind_kept(data) => {}
                    _ => start.data = None,
                },
                Some(Event::SpanEnd(end)) => {
                    end.stats = None;
                    // Of the end of a test's span only the report of its command is read,
                    // and of that report not what the command printed. The test cases are
                    // those its start named.
                    match &mut end.data {
                        Some(End::TestRun(test)) => {
                            test.suite = None;
                            test.command_host_sharing_requirements = None;
                            free_output(test.command_report.as_mut());
                        }
                        Some(End::TestDiscovery(test)) => {
                            test.command_host_sharing_requirements = None;
                            free_output(test.command_report.as_mut());
                        }
                        _ => {}
                    }
                    // These are distinct scanner branches even when their
                    // payload happens to be empty. For example, converting
                    // ExecutorStage into None could wrongly close a phase
                    // that happens to reuse the same span ID.
                    if !end.data.as_ref().is_some_and(super::profile::end_kind_kept)
                        && !matches!(
                            &end.data,
                            Some(
                                End::ActionExecution(_)
                                    | End::Command(_)
                                    | End::FileWatcher(_)
                                    | End::ReUpload(_)
                                    | End::ReSubmit(_)
                                    | End::ExecutorStage(_)
                                    | End::MatchDepFiles(_)
                                    | End::SpanCancelled(_)
                                    | End::TestRun(_)
                                    | End::TestDiscovery(_)
                            )
                        )
                    {
                        // Every other end takes the same phase fallback,
                        // including None, for both values of `phases`.
                        end.data = None;
                    }
                }
                Some(Event::Instant(instant)) => {
                    if instant_kind(instant.data.as_ref()) == InstantKind::Ignored {
                        instant.data = None;
                    }
                    match &mut instant.data {
                        // Of a test's result its name, how it ended and how long it took
                        // are read.
                        Some(buck2_data::instant_event::Data::TestResult(result)) => {
                            result.details = String::new();
                            result.msg = None;
                            result.target_label = None;
                        }
                        // Every event of the scheduler repeats what is known of the machine
                        // and the daemon, which is not read: but for the tag that says that
                        // the scheduler is switched off.
                        Some(buck2_data::instant_event::Data::ResourceControlEvent(event)) => {
                            event.metadata = Default::default();
                            event
                                .tags
                                .retain(|tag| tag == crate::ingest::guard::SWITCHED_OFF);
                            event.tags.shrink_to_fit();
                        }
                        _ => {}
                    }
                }
                _ => event.data = None,
            }
        }
        // Preserve terminal response variants so the collector owns their
        // interpretation; unclassified responses retain unknown outcome.
        StreamValue::Result(_) => {}
        StreamValue::PartialResult(result) => {
            // PartialResult still contributes to the successful-record count.
            result.partial_result = None;
        }
    }
    value
}

/// Frees what the command of `report` printed. Assigning a new string, not clearing the old
/// one, is what gives the allocation up.
fn free_output(report: Option<&mut buck2_data::CommandExecution>) {
    if let Some(details) = report.and_then(|report| report.details.as_mut()) {
        details.cmd_stdout = String::new();
        details.cmd_stderr = String::new();
    }
}

pub(super) fn clean_for_run(
    value: StreamValue,
    phases: bool,
    expected: Option<&[u8; 36]>,
) -> StreamValue {
    if let StreamValue::Event(event) = &value
        && let Some(expected) = expected
        && !event.trace_id.is_empty()
        && !event.trace_id.as_bytes().eq_ignore_ascii_case(expected)
    {
        // Preserve only the conflicting identity for the ordered reducer;
        // none of this event may join the invocation's action graph.
        let StreamValue::Event(mut event) = value else {
            unreachable!()
        };
        event.data = None;
        return StreamValue::Event(event);
    }
    clean(value, phases)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cloned(value: &StreamValue) -> StreamValue {
        serde_json::from_value(serde_json::to_value(value).unwrap()).unwrap()
    }

    fn event(data: buck2_data::buck_event::Data) -> StreamValue {
        let mut trace_id = String::with_capacity(256);
        trace_id.push_str("unused-per-event-trace-id");
        StreamValue::Event(Box::new(buck2_data::BuckEvent {
            timestamp: Some(prost_types::Timestamp {
                seconds: 1_700_000_000,
                nanos: 123_456_789,
            }),
            trace_id,
            span_id: u64::MAX,
            parent_id: 123,
            data: Some(data),
        }))
    }

    fn started(data: buck2_data::span_start_event::Data) -> StreamValue {
        event(super::super::testlog::span_start(data))
    }

    fn ended(data: buck2_data::span_end_event::Data) -> StreamValue {
        event(buck2_data::buck_event::Data::SpanEnd(
            buck2_data::SpanEndEvent {
                data: Some(data),
                duration: Some(prost_types::Duration {
                    seconds: -1,
                    nanos: 7,
                }),
                stats: Some(buck2_data::SpanStats {
                    max_poll_time_us: 123,
                    total_poll_time_us: 456,
                }),
            },
        ))
    }

    fn instant(data: buck2_data::instant_event::Data) -> StreamValue {
        event(super::super::testlog::instant(data))
    }

    fn expected_outer_cleanup(mut value: StreamValue) -> StreamValue {
        if let StreamValue::Event(event) = &mut value {
            event.trace_id = String::new();
            if let Some(buck2_data::buck_event::Data::SpanEnd(end)) = &mut event.data {
                end.stats = None;
            }
        }
        value
    }

    fn assert_kept(value: StreamValue, phases: bool) {
        let expected = expected_outer_cleanup(cloned(&value));
        assert_eq!(
            serde_json::to_value(clean(value, phases)).unwrap(),
            serde_json::to_value(expected).unwrap()
        );
    }

    #[test]
    fn ancestry_headers_survive_unused_starts_and_profile_kinds_are_always_kept() {
        use buck2_data::span_start_event::Data as Start;
        for phases in [false, true] {
            let original = started(Start::Fake(Default::default()));
            let StreamValue::Event(before) = cloned(&original) else {
                unreachable!()
            };
            let StreamValue::Event(after) = clean(original, phases) else {
                unreachable!()
            };
            assert_eq!(after.timestamp, before.timestamp);
            assert_eq!((after.span_id, after.parent_id), (u64::MAX, 123));
            assert_eq!(after.trace_id.capacity(), 0);
            let Some(buck2_data::buck_event::Data::SpanStart(start)) = after.data else {
                panic!("ancestry marker removed")
            };
            assert!(start.data.is_none());
        }
        for phase in [
            Start::Command(Default::default()),
            Start::CommandCritical(Default::default()),
            Start::FileWatcher(Default::default()),
            Start::ConnectToInstaller(Default::default()),
            Start::InstallEventInfo(Default::default()),
            Start::LocalResources(Default::default()),
            Start::ReleaseLocalResources(Default::default()),
            Start::BxlExecution(Default::default()),
            Start::BxlEnsureArtifacts(Default::default()),
            Start::CqueryUniverseBuild(Default::default()),
            Start::Load(Default::default()),
            Start::LoadPackage(Default::default()),
            Start::Analysis(Default::default()),
            Start::Materialization(Default::default()),
        ] {
            let value = started(phase);
            assert_kept(cloned(&value), true);
            assert_kept(value, false);
        }
    }

    #[test]
    fn actions_executor_starts_and_all_recognized_ends_keep_their_payloads() {
        use buck2_data::span_end_event::Data as End;
        use buck2_data::span_start_event::Data as Start;
        let action = started(Start::ActionExecution(buck2_data::ActionExecutionStart {
            key: Some(buck2_data::ActionKey {
                id: vec![1, 2, 3],
                key: "exact-key".to_owned(),
                ..Default::default()
            }),
            kind: 3,
            name: Some(buck2_data::ActionName {
                category: "rustc".to_owned(),
                identifier: "library".to_owned(),
            }),
        }));
        assert_kept(action, false);
        assert_kept(started(Start::ExecutorStage(Default::default())), false);
        for remote_cache in [false, true] {
            for checking_filtered_inputs in [false, true] {
                for phases in [false, true] {
                    assert_kept(
                        started(Start::MatchDepFiles(buck2_data::MatchDepFilesStart {
                            checking_filtered_inputs,
                            remote_cache,
                        })),
                        phases,
                    );
                }
            }
        }
        let mut action_end = End::ActionExecution(Default::default());
        if let End::ActionExecution(end) = &mut action_end {
            end.graph_producers = Some(buck2_data::ActionGraphProducers {
                span_ids: vec![91],
                tset_ids: vec![17],
                ..Default::default()
            });
            end.commands.push(buck2_data::CommandExecution {
                details: Some(buck2_data::CommandExecutionDetails {
                    // Deliberately unchanged even though the scanner does not
                    // read these: action trimming is a separate experiment.
                    cmd_stdout: "preserved stdout".repeat(100),
                    cmd_stderr: "preserved stderr".repeat(100),
                    ..Default::default()
                }),
                ..Default::default()
            });
        }
        for end in [
            action_end,
            End::Command(Default::default()),
            End::CommandCritical(Default::default()),
            End::ConnectToInstaller(Default::default()),
            End::InstallEventInfo(Default::default()),
            End::Load(Default::default()),
            End::LoadPackage(Default::default()),
            End::Analysis(Default::default()),
            End::Materialization(Default::default()),
            End::FileWatcher(Default::default()),
            End::ReUpload(Default::default()),
            End::ReSubmit(Default::default()),
            End::ExecutorStage(Default::default()),
            End::MatchDepFiles(buck2_data::MatchDepFilesEnd {
                outcome: 99,
                persisted_probe_us: Some(0),
                persisted_fetch_us: Some(u64::MAX),
                ..Default::default()
            }),
            End::SpanCancelled(Default::default()),
        ] {
            let value = ended(end);
            assert_kept(cloned(&value), false);
            assert_kept(value, true);
        }
    }

    #[test]
    fn fallback_ends_keep_duration_presence_and_do_not_become_cancellation() {
        for duration in [
            None,
            Some(prost_types::Duration {
                seconds: 0,
                nanos: 0,
            }),
            Some(prost_types::Duration {
                seconds: -1,
                nanos: 1,
            }),
        ] {
            for phases in [false, true] {
                let mut value = ended(buck2_data::span_end_event::Data::Fake(Default::default()));
                if let StreamValue::Event(event) = &mut value {
                    let Some(buck2_data::buck_event::Data::SpanEnd(end)) = &mut event.data else {
                        unreachable!()
                    };
                    end.duration = duration;
                }
                let StreamValue::Event(event) = clean(value, phases) else {
                    unreachable!()
                };
                let Some(buck2_data::buck_event::Data::SpanEnd(end)) = event.data else {
                    panic!("end marker removed")
                };
                assert_eq!(end.duration, duration);
                assert!(end.data.is_none());
                assert!(end.stats.is_none());
            }
        }
    }

    #[test]
    fn instant_classifier_preserves_payloads_and_profile_timestamp_decisions() {
        use buck2_data::buck_event::Data as Event;
        use buck2_data::instant_event::Data as Instant;

        for (kind, payload) in [
            (
                InstantKind::ReSession,
                Instant::ReSession(Default::default()),
            ),
            (
                InstantKind::SystemInfo,
                Instant::SystemInfo(Default::default()),
            ),
            (InstantKind::Snapshot, Instant::Snapshot(Default::default())),
            (
                InstantKind::VersionControlRevision,
                Instant::VersionControlRevision(Default::default()),
            ),
            (
                InstantKind::BuildGraphInfo,
                Instant::BuildGraphInfo(Default::default()),
            ),
            (
                InstantKind::TransitiveSetProjectionDef,
                Instant::TransitiveSetProjectionDef(Default::default()),
            ),
            (
                InstantKind::ActionGraphLambdaInputs,
                Instant::ActionGraphLambdaInputs(Default::default()),
            ),
            (
                InstantKind::ActionGraphStart,
                Instant::ActionGraphStart(Default::default()),
            ),
            (
                InstantKind::ActionGraphFooter,
                Instant::ActionGraphFooter(Default::default()),
            ),
            (
                InstantKind::ConcurrentCommands,
                Instant::ConcurrentCommands(Default::default()),
            ),
            (
                InstantKind::InstallFinished,
                Instant::InstallFinished(Default::default()),
            ),
            (
                InstantKind::TestResult,
                Instant::TestResult(Default::default()),
            ),
            (
                InstantKind::TestSession,
                Instant::TestDiscovery(buck2_data::TestDiscovery {
                    data: Some(buck2_data::test_discovery::Data::Session(Default::default())),
                }),
            ),
            (
                InstantKind::EndOfTestResults,
                Instant::EndOfTestResults(Default::default()),
            ),
            (
                InstantKind::ResourceControl,
                Instant::ResourceControlEvent(Default::default()),
            ),
            // the test cases found in a target are not read, and neither is a test
            // discovery that says nothing
            (
                InstantKind::Ignored,
                Instant::TestDiscovery(buck2_data::TestDiscovery {
                    data: Some(buck2_data::test_discovery::Data::Tests(Default::default())),
                }),
            ),
            (
                InstantKind::Ignored,
                Instant::TestDiscovery(Default::default()),
            ),
            (
                InstantKind::Ignored,
                Instant::UntrackedFile(Default::default()),
            ),
        ] {
            let value = instant(payload);
            for phases in [false, true] {
                for has_timestamp in [false, true] {
                    let StreamValue::Event(mut original) = cloned(&value) else {
                        unreachable!()
                    };
                    if !has_timestamp {
                        original.timestamp = None;
                    }
                    let Some(Event::Instant(before)) = &original.data else {
                        unreachable!()
                    };
                    assert_eq!(instant_kind(before.data.as_ref()), kind);
                    let mut raw = super::super::profile::Collector::new(Some(0), "run".to_owned());
                    raw.event(&original);
                    let StreamValue::Event(compacted) = clean(StreamValue::Event(original), phases)
                    else {
                        unreachable!()
                    };
                    let Some(Event::Instant(after)) = &compacted.data else {
                        panic!("instant marker removed")
                    };
                    assert_eq!(instant_kind(after.data.as_ref()), kind);
                    assert_eq!(after.data.is_some(), kind != InstantKind::Ignored);
                    let mut cleaned =
                        super::super::profile::Collector::new(Some(0), "run".to_owned());
                    cleaned.event(&compacted);
                    assert_eq!(raw.finish(false).unwrap(), cleaned.finish(false).unwrap());
                }
            }
        }
    }

    #[test]
    fn consumed_instants_are_not_validated_normalized_or_trimmed() {
        use buck2_data::instant_event::Data as Instant;
        for data in [
            Instant::ReSession(Default::default()),
            Instant::SystemInfo(Default::default()),
            Instant::Snapshot(Default::default()),
            Instant::BuildGraphInfo(Default::default()),
            Instant::InstallFinished(Default::default()),
            Instant::VersionControlRevision(buck2_data::VersionControlRevision {
                hg_revision: Some("0123456789abcdef".to_owned()),
                has_local_changes: Some(true),
                ..Default::default()
            }),
            Instant::TransitiveSetProjectionDef(Default::default()),
            Instant::ActionGraphStart(buck2_data::ActionGraphStart { schema: 999 }),
            Instant::ActionGraphFooter(Default::default()),
            Instant::TestDiscovery(buck2_data::TestDiscovery {
                data: Some(buck2_data::test_discovery::Data::Session(
                    buck2_data::TestSessionInfo {
                        info: "https://example.com/tests/7".to_owned(),
                        test_session_id: Some("7".to_owned()),
                    },
                )),
            }),
            Instant::EndOfTestResults(buck2_data::EndOfTestResults { exit_code: 32 }),
        ] {
            let value = instant(data);
            assert_kept(cloned(&value), false);
            assert_kept(value, true);
        }
        let value = instant(Instant::UntrackedFile(buck2_data::UntrackedFile {
            path: "unused".to_owned(),
            file_type: "file".to_owned(),
        }));
        let StreamValue::Event(event) = clean(value, true) else {
            unreachable!()
        };
        let Some(buck2_data::buck_event::Data::Instant(instant)) = event.data else {
            unreachable!()
        };
        assert!(instant.data.is_none());
    }

    #[test]
    fn the_records_of_a_test_keep_how_it_ran_and_lose_what_it_printed() {
        use buck2_data::buck_event::Data as Event;
        use buck2_data::instant_event::Data as Instant;
        use buck2_data::span_end_event::Data as End;
        use buck2_data::span_start_event::Data as Start;

        let suite = || buck2_data::TestSuite {
            suite_name: "cell//demo:alpha_test".to_owned(),
            test_names: vec!["Alpha.one".repeat(100), "Alpha.two".to_owned()],
            ..Default::default()
        };
        // the starts name the test and its test cases: they are kept whole
        for start in [
            Start::TestRun(buck2_data::TestRunStart {
                suite: Some(suite()),
            }),
            Start::TestDiscovery(buck2_data::TestDiscoveryStart {
                suite_name: "cell//demo:alpha_test".to_owned(),
                ..Default::default()
            }),
        ] {
            let value = started(start);
            assert_kept(cloned(&value), false);
            assert_kept(value, true);
        }

        // of an end the report of the command is kept, less what the command printed
        let report = || buck2_data::CommandExecution {
            details: Some(buck2_data::CommandExecutionDetails {
                signed_exit_code: Some(1),
                cmd_stdout: "printed".repeat(1000),
                cmd_stderr: "warned".repeat(1000),
                ..Default::default()
            }),
            ..Default::default()
        };
        for end in [
            End::TestRun(Box::new(buck2_data::TestRunEnd {
                suite: Some(suite()),
                command_report: Some(report()),
                ..Default::default()
            })),
            End::TestDiscovery(Box::new(buck2_data::TestDiscoveryEnd {
                suite_name: "cell//demo:alpha_test".to_owned(),
                command_report: Some(report()),
                ..Default::default()
            })),
        ] {
            let value = ended(end);
            let before = allocative::size_of_unique(&value);
            let cleaned = clean(value, false);
            assert!(allocative::size_of_unique(&cleaned) + 13_000 <= before);
            let StreamValue::Event(event) = cleaned else {
                unreachable!()
            };
            let Some(Event::SpanEnd(end)) = event.data else {
                panic!("end marker removed")
            };
            let report = match end.data {
                Some(End::TestRun(test)) => {
                    assert!(test.suite.is_none(), "the start names the test cases");
                    test.command_report
                }
                Some(End::TestDiscovery(test)) => {
                    assert_eq!(test.suite_name, "cell//demo:alpha_test");
                    test.command_report
                }
                _ => panic!("the end of a test became the end of something else"),
            };
            let details = report.unwrap().details.unwrap();
            assert_eq!(details.signed_exit_code, Some(1));
            assert_eq!(
                (details.cmd_stdout.capacity(), details.cmd_stderr.capacity()),
                (0, 0)
            );
        }

        // of a result its name, how the test case ended and how long it took are kept
        let result = instant(Instant::TestResult(buck2_data::TestResult {
            name: "cell//demo:alpha_test - Alpha.one".to_owned(),
            status: buck2_data::TestStatus::Fail as i32,
            duration: Some(prost_types::Duration {
                seconds: 9,
                nanos: 0,
            }),
            details: "what the test case printed".repeat(1000),
            msg: Some(buck2_data::test_result::OptionalMsg {
                msg: "why it failed".to_owned(),
            }),
            ..Default::default()
        }));
        let StreamValue::Event(event) = clean(result, true) else {
            unreachable!()
        };
        let Some(Event::Instant(buck2_data::InstantEvent {
            data: Some(Instant::TestResult(result)),
        })) = event.data
        else {
            panic!("the result was removed")
        };
        assert_eq!(result.name, "cell//demo:alpha_test - Alpha.one");
        assert_eq!(result.status, buck2_data::TestStatus::Fail as i32);
        assert_eq!(result.duration.map(|took| took.seconds), Some(9));
        assert_eq!(result.details.capacity(), 0);
        assert!(result.msg.is_none());
    }

    #[test]
    fn an_event_of_the_scheduler_keeps_what_it_decided_and_loses_what_every_event_repeats() {
        use buck2_data::buck_event::Data as Event;
        use buck2_data::instant_event::Data as Instant;

        let said = buck2_data::ResourceControlEvent {
            uuid: "this-command".to_owned(),
            kind: buck2_data::ResourceControlEventKind::SuspendKill as i32,
            time_event_generated: Some(prost_types::Timestamp {
                seconds: 7,
                nanos: 0,
            }),
            allprocs_memory_current: 100,
            allprocs_memory_pressure: 72,
            actions_running_count: 5,
            actions_suspended_count: 2,
            action_kind: Some("TEST".to_owned()),
            action_digest: Some("abc:1".to_owned()),
            action_cgroup_memory_current: Some(30),
            action_cgroup_memory_peak: Some(40),
            metadata: (0..50)
                .map(|n| (format!("key-{n}"), "of the machine".repeat(20)))
                .collect(),
            tags: vec!["suspension:enabled".repeat(20); 8],
            ..Default::default()
        };
        let kept = buck2_data::ResourceControlEvent {
            metadata: Default::default(),
            tags: Vec::new(),
            ..said.clone()
        };
        for phases in [false, true] {
            let value = instant(Instant::ResourceControlEvent(Box::new(said.clone())));
            let StreamValue::Event(event) = clean(value, phases) else {
                unreachable!()
            };
            let Some(Event::Instant(buck2_data::InstantEvent {
                data: Some(Instant::ResourceControlEvent(cleaned)),
            })) = event.data
            else {
                panic!("the event was removed")
            };
            assert_eq!(*cleaned, kept);
            assert_eq!(cleaned.metadata.capacity(), 0);
            assert_eq!(cleaned.tags.capacity(), 0);
        }

        // the one tag that is read is kept: it says that the scheduler is switched off
        let mut off = said.clone();
        off.tags = ["variant:a", "suspension:disabled", "suspension:enabled"]
            .map(str::to_owned)
            .to_vec();
        let value = instant(Instant::ResourceControlEvent(Box::new(off)));
        let StreamValue::Event(event) = clean(value, false) else {
            unreachable!()
        };
        let Some(Event::Instant(buck2_data::InstantEvent {
            data: Some(Instant::ResourceControlEvent(cleaned)),
        })) = event.data
        else {
            panic!("the event was removed")
        };
        assert_eq!(cleaned.tags, ["suspension:disabled"]);
    }

    #[test]
    fn missing_timestamp_and_result_markers_preserve_scanner_record_semantics() {
        let mut value = started(buck2_data::span_start_event::Data::ActionExecution(
            Default::default(),
        ));
        if let StreamValue::Event(event) = &mut value {
            event.timestamp = None;
        }
        let StreamValue::Event(event) = clean(value, true) else {
            unreachable!()
        };
        assert!(event.timestamp.is_none() && event.data.is_some());
        assert_eq!((event.span_id, event.parent_id), (u64::MAX, 123));

        let result = StreamValue::Result(Box::new(buck2_cli_proto::CommandResult {
            result: Some(buck2_cli_proto::command_result::Result::PingResponse(
                Default::default(),
            )),
            ..Default::default()
        }));
        let StreamValue::Result(result) = clean(result, false) else {
            panic!("Result marker removed")
        };
        assert!(matches!(
            result.result,
            Some(buck2_cli_proto::command_result::Result::PingResponse(_))
        ));
        let result = StreamValue::Result(Box::new(buck2_cli_proto::CommandResult {
            result: Some(buck2_cli_proto::command_result::Result::BuildResponse(
                Default::default(),
            )),
            ..Default::default()
        }));
        assert_kept(result, false);
        for result in [
            buck2_cli_proto::command_result::Result::InstallResponse(Default::default()),
            buck2_cli_proto::command_result::Result::Error(Default::default()),
        ] {
            assert_kept(
                StreamValue::Result(Box::new(buck2_cli_proto::CommandResult {
                    result: Some(result),
                    ..Default::default()
                })),
                false,
            );
        }

        let partial = StreamValue::PartialResult(Box::new(buck2_cli_proto::PartialResult {
            partial_result: Some(buck2_cli_proto::partial_result::PartialResult::StdoutBytes(
                buck2_cli_proto::StdoutBytes {
                    data: vec![7; 4096],
                },
            )),
        }));
        let before = allocative::size_of_unique(&partial);
        let cleaned = clean(partial, false);
        assert!(allocative::size_of_unique(&cleaned) + 4096 <= before);
        let StreamValue::PartialResult(partial) = cleaned else {
            panic!("PartialResult marker removed")
        };
        assert!(partial.partial_result.is_none());
    }

    #[test]
    fn dropped_capacities_shrink_owned_charge_and_cleaning_is_idempotent() {
        let value = started(buck2_data::span_start_event::Data::Fake(
            buck2_data::FakeStart {
                caramba: "large unused event detail".repeat(1000),
            },
        ));
        let before = allocative::size_of_unique(&value);
        let cleaned = clean(value, false);
        assert!(before > allocative::size_of_unique(&cleaned) + 20_000);
        let expected = serde_json::to_value(&cleaned).unwrap();
        assert_eq!(
            serde_json::to_value(clean(cleaned, false)).unwrap(),
            expected
        );
        for start in [
            buck2_data::span_start_event::Data::ReUpload(Default::default()),
            buck2_data::span_start_event::Data::ReSubmit(Default::default()),
        ] {
            // The payload can be discarded, but the stage type cannot.
            assert_kept(started(start), false);
        }
    }

    #[test]
    fn timestamp_less_profile_kinds_keep_rejection_classification() {
        for value in [
            started(buck2_data::span_start_event::Data::Analysis(
                Default::default(),
            )),
            ended(buck2_data::span_end_event::Data::Analysis(
                Default::default(),
            )),
            instant(buck2_data::instant_event::Data::Snapshot(Default::default())),
            started(buck2_data::span_start_event::Data::ReUpload(
                Default::default(),
            )),
        ] {
            let StreamValue::Event(mut original) = value else {
                unreachable!()
            };
            original.timestamp = None;
            let mut raw = super::super::profile::Collector::new(Some(0), "run".to_owned());
            raw.event(&original);
            let StreamValue::Event(compacted) = clean(StreamValue::Event(original), false) else {
                unreachable!()
            };
            let mut cleaned = super::super::profile::Collector::new(Some(0), "run".to_owned());
            cleaned.event(&compacted);
            assert_eq!(raw.finish(false).unwrap(), cleaned.finish(false).unwrap());
        }
    }
}
