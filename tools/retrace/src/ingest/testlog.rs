/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! Synthetic event-log builder for tests: encodes a small but
//! representative build (a local action, a hybrid local-vs-RE race
//! with a cancelled loser, ReUpload/ReSubmit-era stages, an
//! integer-id tset projection, the schema footer and the client
//! result) as real length-delimited protobuf frames.  Used by the
//! in-crate ingest tests and the CLI acceptance suite; not part of
//! the tool's API.  What the in-crate tests alone share is here too,
//! under `#[cfg(test)]`.
#![doc(hidden)]

use std::path::Path;
use std::path::PathBuf;

use prost::Message as _;

pub const RUN_ID: &str = "11111111-2222-3333-4444-555555555555";

/// Makes `dir` the top of a checkout, as buck2 finds one: it holds a `.buckconfig`. The
/// `.buckroot` beside it ends buck2's search there, so that a test finds the checkout it
/// made wherever its temporary directory is, be that inside a real checkout.
pub fn checkout(dir: &Path) {
    for name in [".buckconfig", ".buckroot"] {
        std::fs::write(dir.join(name), b"").unwrap();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandOnlyResult {
    Success,
    Error,
    TestFailure,
    Missing,
    Unrecognized,
    Truncated,
}

/// Real protobuf frames with command evidence but no action rows or graph.
pub fn command_only_log(dir: &Path, result: CommandOnlyResult, phases: bool) -> PathBuf {
    use buck2_cli_proto::command_result::Result as R;
    use buck2_data::span_end_event::Data as E;
    use buck2_data::span_start_event::Data as S;
    let (name, kind) = match result {
        CommandOnlyResult::Error => (
            "uquery",
            buck2_data::command_start::Data::Query(Default::default()),
        ),
        CommandOnlyResult::TestFailure => (
            "test",
            buck2_data::command_start::Data::Test(Default::default()),
        ),
        _ => (
            "aquery",
            buck2_data::command_start::Data::Aquery(Default::default()),
        ),
    };
    let mut frames = vec![header(&["buck2", name, "fbcode//demo:t"])];
    frames.push(event(
        1000,
        1,
        0,
        span_start(S::Command(buck2_data::CommandStart {
            data: Some(kind),
            ..Default::default()
        })),
    ));
    if phases {
        frames.push(event(
            2000,
            2,
            1,
            span_start(S::Analysis(Default::default())),
        ));
        frames.push(event(
            42000,
            2,
            1,
            span_end(40000, E::Analysis(Default::default())),
        ));
        frames.push(event(
            45000,
            0,
            0,
            instant(buck2_data::instant_event::Data::BuildGraphInfo(
                buck2_data::BuildGraphExecutionInfo {
                    critical_path2: vec![buck2_data::CriticalPathEntry2 {
                        entry: Some(buck2_data::critical_path_entry2::Entry::Analysis(
                            Default::default(),
                        )),
                        duration: Some(dur(40000)),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            )),
        ));
    }
    if result != CommandOnlyResult::Truncated {
        frames.push(event(
            51000,
            1,
            0,
            span_end(50000, E::Command(Default::default())),
        ));
    }
    let response = match result {
        CommandOnlyResult::Success => Some(R::AqueryResponse(Default::default())),
        CommandOnlyResult::Error => Some(R::Error(buck2_data::ErrorReport {
            message: "Query args supplied without any `%s` placeholder in the query".to_owned(),
            ..Default::default()
        })),
        CommandOnlyResult::TestFailure => Some(R::TestResponse(buck2_cli_proto::TestResponse {
            executor_exit_code: 42,
            ..Default::default()
        })),
        CommandOnlyResult::Unrecognized => Some(R::NewGenericResponseMessage(Default::default())),
        CommandOnlyResult::Missing | CommandOnlyResult::Truncated => None,
    };
    frames.extend(response.map(command_result));
    let path = dir.join(format!("command-only-{result:?}-{phases}.pb"));
    std::fs::write(&path, frames.concat()).unwrap();
    path
}

const T0: i64 = 1_700_000_000; // seconds

/// How the command of an [`invocation_only_log`] was started.
pub struct Start<'a> {
    /// The command line, program name first.
    pub args: &'a [&'a str],
    pub working_dir: &'a str,
    pub at: std::time::SystemTime,
    /// Who the log says ran the command, in the event that starts it. A log that does not say
    /// has no such event.
    pub user: Option<&'a str>,
}

/// The first record of a log: how its command was started.
fn invocation(
    trace_id: &str,
    args: &[&str],
    working_dir: &str,
    at: ::prost_types::Timestamp,
) -> Vec<u8> {
    buck2_data::Invocation {
        command_line_args: args.iter().map(|arg| (*arg).to_owned()).collect(),
        working_dir: working_dir.to_owned(),
        trace_id: Some(trace_id.to_owned()),
        start_time: Some(at),
        ..Default::default()
    }
    .encode_length_delimited_to_vec()
}

/// The first record of a log of the run [`RUN_ID`]: `args`, run in `/repo` at the time that the
/// offsets of the log's events are from.
fn header(args: &[&str]) -> Vec<u8> {
    invocation(RUN_ID, args, "/repo", ts(0))
}

/// The start of a log: its invocation header, and the event that starts its command when the
/// log says who ran it.
fn started(trace_id: &str, start: &Start<'_>) -> Vec<u8> {
    use buck2_cli_proto::command_progress::Progress;
    let mut log = invocation(trace_id, start.args, start.working_dir, start.at.into());
    if let Some(user) = start.user {
        let command = buck2_data::CommandStart {
            metadata: [("username".to_owned(), user.to_owned())].into(),
            ..Default::default()
        };
        log.extend(frame(Progress::Event(Box::new(buck2_data::BuckEvent {
            timestamp: Some(start.at.into()),
            trace_id: trace_id.to_owned(),
            span_id: 1,
            data: Some(span_start(buck2_data::span_start_event::Data::Command(
                command,
            ))),
            ..Default::default()
        }))));
    }
    log
}

/// An event log that holds only its start, as the log of a command that has only just started
/// does: its invocation header, and the event that starts the command when `start` says who ran
/// it. Enough for what reads how a command was started.
pub fn invocation_only_log(path: &Path, trace_id: &str, start: &Start<'_>) {
    std::fs::write(path, started(trace_id, start)).expect("test fixture dir must be writable");
}

/// How the command of a [`finished_log`] ended, and how big its log is.
pub struct End {
    pub succeeded: bool,
    /// The size of the log, to within a few bytes. Output the command is taken to have printed
    /// fills the room the other records leave.
    pub bytes: u64,
}

/// An event log of a command that ran to its end and did nothing on the way: its invocation
/// header, what it printed, and its result. Enough for what reads how a command was started and
/// how it ended.
pub fn finished_log(path: &Path, trace_id: &str, start: &Start<'_>, end: &End) {
    use buck2_cli_proto::command_result::Result as R;
    let header = started(trace_id, start);
    let result = command_result(if end.succeeded {
        R::BuildResponse(Default::default())
    } else {
        R::Error(buck2_data::ErrorReport {
            message: "the build failed".to_owned(),
            ..Default::default()
        })
    });
    let room = (end.bytes as usize).saturating_sub(header.len() + result.len());
    std::fs::write(path, [header, printed(room), result].concat())
        .expect("test fixture dir must be writable");
}

/// A record of at most `room` bytes: output the command printed.
fn printed(room: usize) -> Vec<u8> {
    use buck2_cli_proto::command_progress::Progress;
    use buck2_cli_proto::partial_result::PartialResult as P;
    let record = |bytes: usize| {
        frame(Progress::PartialResult(Box::new(
            buck2_cli_proto::PartialResult {
                partial_result: Some(P::StdoutBytes(buck2_cli_proto::StdoutBytes {
                    data: vec![0; bytes],
                })),
            },
        )))
    };
    // the record's own framing takes a few bytes of the room
    let framing = record(room).len() - room;
    record(room.saturating_sub(framing))
}

/// The time `off_us` microseconds after the start of a log built here.
pub(super) fn ts(off_us: i64) -> ::prost_types::Timestamp {
    ::prost_types::Timestamp {
        seconds: T0 + off_us / 1_000_000,
        nanos: i32::try_from((off_us % 1_000_000) * 1_000).unwrap(),
    }
}

pub(super) fn dur(us: i64) -> ::prost_types::Duration {
    ::prost_types::Duration {
        seconds: us / 1_000_000,
        nanos: i32::try_from((us % 1_000_000) * 1_000).unwrap(),
    }
}

/// One record of a log, as the log holds it.
pub(super) fn frame(progress: buck2_cli_proto::command_progress::Progress) -> Vec<u8> {
    buck2_cli_proto::CommandProgress {
        progress: Some(progress),
    }
    .encode_length_delimited_to_vec()
}

/// The record of an event of the run [`RUN_ID`], `off_us` microseconds after the log starts.
pub(super) fn event(
    off_us: i64,
    span_id: u64,
    parent_id: u64,
    data: buck2_data::buck_event::Data,
) -> Vec<u8> {
    frame(buck2_cli_proto::command_progress::Progress::Event(
        Box::new(buck2_data::BuckEvent {
            timestamp: Some(ts(off_us)),
            trace_id: RUN_ID.to_owned(),
            span_id,
            parent_id,
            data: Some(data),
        }),
    ))
}

pub(super) fn span_start(data: buck2_data::span_start_event::Data) -> buck2_data::buck_event::Data {
    buck2_data::buck_event::Data::SpanStart(buck2_data::SpanStartEvent { data: Some(data) })
}

pub(super) fn span_end(
    dur_us_: i64,
    data: buck2_data::span_end_event::Data,
) -> buck2_data::buck_event::Data {
    buck2_data::buck_event::Data::SpanEnd(buck2_data::SpanEndEvent {
        duration: Some(dur(dur_us_)),
        data: Some(data),
        ..Default::default()
    })
}

pub(super) fn instant(data: buck2_data::instant_event::Data) -> buck2_data::buck_event::Data {
    buck2_data::buck_event::Data::Instant(buck2_data::InstantEvent { data: Some(data) })
}

fn action_key(n: u8) -> buck2_data::ActionKey {
    buck2_data::ActionKey {
        id: vec![n],
        owner: Some(buck2_data::action_key::Owner::TargetLabel(
            buck2_data::ConfiguredTargetLabel {
                label: Some(buck2_data::TargetLabel {
                    package: "fbcode//demo".to_owned(),
                    name: format!("t{n}"),
                }),
                configuration: Some(buck2_data::Configuration {
                    full_name: "cfg:demo".to_owned(),
                }),
                ..Default::default()
            },
        )),
        key: format!("k{n}"),
    }
}

fn action_start(n: u8, category: &str) -> buck2_data::span_start_event::Data {
    buck2_data::span_start_event::Data::ActionExecution(buck2_data::ActionExecutionStart {
        key: Some(action_key(n)),
        kind: 3, // Run
        name: Some(buck2_data::ActionName {
            category: category.to_owned(),
            ..Default::default()
        }),
    })
}

/// How action `n` ended: a `run` action that was executed as `execution_kind` says (buck2's
/// number: 1 is local, 2 remote, 3 the action cache) by `commands`. With a `category` the end
/// names the action again, as its start does.
fn action_end(
    n: u8,
    category: Option<&str>,
    execution_kind: i32,
    commands: Vec<buck2_data::CommandExecution>,
) -> buck2_data::ActionExecutionEnd {
    buck2_data::ActionExecutionEnd {
        key: Some(action_key(n)),
        kind: 3, // Run
        name: category.map(|category| buck2_data::ActionName {
            category: category.to_owned(),
            ..Default::default()
        }),
        execution_kind,
        commands,
        ..Default::default()
    }
}

/// What the event that ends an action's span holds.
fn ended(end: buck2_data::ActionExecutionEnd) -> buck2_data::span_end_event::Data {
    buck2_data::span_end_event::Data::ActionExecution(Box::new(end))
}

/// The record of the result that the client was given: the last of a log that is whole.
fn command_result(result: buck2_cli_proto::command_result::Result) -> Vec<u8> {
    frame(buck2_cli_proto::command_progress::Progress::Result(
        Box::new(buck2_cli_proto::CommandResult {
            result: Some(result),
            ..Default::default()
        }),
    ))
}

fn local_success(argv: &[&str], exec_us: i64) -> buck2_data::CommandExecution {
    buck2_data::CommandExecution {
        details: Some(buck2_data::CommandExecutionDetails {
            signed_exit_code: Some(0),
            command_kind: Some(buck2_data::CommandExecutionKind {
                command: Some(buck2_data::command_execution_kind::Command::LocalCommand(
                    buck2_data::LocalCommand {
                        argv: argv.iter().map(|s| (*s).to_owned()).collect(),
                        ..Default::default()
                    },
                )),
            }),
            metadata: Some(buck2_data::CommandExecutionMetadata {
                wall_time: Some(dur(exec_us)),
                execution_time: Some(dur(exec_us)),
                ..Default::default()
            }),
            ..Default::default()
        }),
        status: Some(buck2_data::command_execution::Status::Success(
            Default::default(),
        )),
        ..Default::default()
    }
}

/// Two actions: `t1` runs locally; `t2` wins on RE after a
/// cancelled local attempt, depends on `t1` by span id and on a
/// tset projection by integer id.  Complete log.
pub fn demo_log(
    dir: &Path,
    footer_schema: Option<u32>,
    define_tset: bool,
    with_result: bool,
) -> PathBuf {
    demo_log_opts(dir, footer_schema, define_tset, with_result, true)
}

/// [`demo_log`] with the start stamp controllable: a stampless log
/// with a foreign FOOTER exercises the end-of-scan refusal on its own
/// (old recorders wrote footers before the start stamp existed).
pub fn demo_log_opts(
    dir: &Path,
    footer_schema: Option<u32>,
    define_tset: bool,
    with_result: bool,
    with_start_stamp: bool,
) -> PathBuf {
    demo_log_with(
        dir,
        DemoOpts {
            footer: footer_schema.map(|schema| FooterSpec::exact(schema, define_tset)),
            define_tset,
            with_result,
            with_start_stamp,
            with_command_end: true,
        },
    )
}

/// The action-graph footer a demo log declares.
#[derive(Clone, Copy, Debug)]
pub struct FooterSpec {
    pub schema: u32,
    pub action_ends: u64,
    pub tset_def_events: u64,
    pub structure_defs: u64,
    pub aliases: u64,
    /// Declare the graph incomplete, as for a failed build.
    pub nonfinal: bool,
    /// Declare that the definitions walk could not finish.
    pub unfinished_walk: bool,
}

impl FooterSpec {
    /// A footer that vouches for what [`demo_log`] records: two action ends, and one
    /// definition when `define_tset`.
    pub fn exact(schema: u32, define_tset: bool) -> FooterSpec {
        FooterSpec {
            schema,
            action_ends: 2,
            tset_def_events: u64::from(define_tset),
            structure_defs: 0,
            aliases: 0,
            nonfinal: false,
            unfinished_walk: false,
        }
    }
}

/// Everything [`demo_log`] lets a test vary.
#[derive(Clone, Copy, Debug)]
pub struct DemoOpts {
    pub footer: Option<FooterSpec>,
    pub define_tset: bool,
    pub with_result: bool,
    pub with_start_stamp: bool,
    pub with_command_end: bool,
}

pub fn demo_log_with(dir: &Path, o: DemoOpts) -> PathBuf {
    let DemoOpts {
        footer,
        define_tset,
        with_result,
        with_start_stamp,
        with_command_end,
    } = o;
    let mut frames = vec![header(&["buck2", "build"])];
    frames.push(event(
        0,
        1,
        0,
        span_start(buck2_data::span_start_event::Data::Command(
            buck2_data::CommandStart {
                data: Some(buck2_data::command_start::Data::Build(Default::default())),
                ..Default::default()
            },
        )),
    ));
    // The start stamp mirrors the footer's declaration, the way the
    // recorder emits it at command start.
    if let Some(spec) = footer.filter(|_| with_start_stamp) {
        frames.push(event(
            500,
            0,
            0,
            instant(buck2_data::instant_event::Data::ActionGraphStart(
                buck2_data::ActionGraphStart {
                    schema: spec.schema,
                },
            )),
        ));
    }
    // t1: local action, 100ms.
    frames.push(event(1_000, 10, 1, span_start(action_start(1, "rustc"))));
    let rustc = local_success(&["rustc", "lib.rs"], 90_000);
    let t1 = buck2_data::ActionExecutionEnd {
        output_size: 4096,
        ..action_end(1, Some("rustc"), 1, vec![rustc])
    };
    frames.push(event(101_000, 10, 1, span_end(100_000, ended(t1))));
    // The first projection has ID zero, matching the producer's dense allocator.
    if define_tset {
        frames.push(event(
            2_000,
            0,
            0,
            instant(buck2_data::instant_event::Data::TransitiveSetProjectionDef(
                buck2_data::TransitiveSetProjectionDef {
                    tset_id: 0,
                    producers: Some(buck2_data::ActionGraphProducers {
                        span_ids: vec![10],
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )),
        ));
    }
    // t2: hybrid race, local loser + remote winner, with stages.
    frames.push(event(105_000, 20, 1, span_start(action_start(2, "link"))));
    frames.push(event(
        110_000,
        21,
        20,
        span_start(buck2_data::span_start_event::Data::ExecutorStage(
            buck2_data::ExecutorStageStart {
                stage: Some(buck2_data::executor_stage_start::Stage::Re(
                    buck2_data::ReStage {
                        stage: Some(buck2_data::re_stage::Stage::Queue(
                            buck2_data::ReQueue::default(),
                        )),
                    },
                )),
            },
        )),
    ));
    frames.push(event(
        130_000,
        21,
        20,
        span_end(
            20_000,
            buck2_data::span_end_event::Data::ExecutorStage(
                buck2_data::ExecutorStageEnd::default(),
            ),
        ),
    ));
    frames.push(event(
        106_000,
        22,
        20,
        span_start(buck2_data::span_start_event::Data::ReUpload(
            buck2_data::ReUploadStart::default(),
        )),
    ));
    frames.push(event(
        108_000,
        22,
        20,
        span_end(
            2_000,
            // An upload with nothing to send: every phase measured as zero.
            buck2_data::span_end_event::Data::ReUpload(buck2_data::ReUploadEnd {
                stats: Some(buck2_data::ReUploadStats::default()),
                bytes_uploaded: Some(0),
                ..Default::default()
            }),
        ),
    ));
    let remote_details = buck2_data::CommandExecutionDetails {
        signed_exit_code: Some(0),
        command_kind: Some(buck2_data::CommandExecutionKind {
            command: Some(buck2_data::command_execution_kind::Command::RemoteCommand(
                buck2_data::RemoteCommand {
                    action_digest: "abc:123".to_owned(),
                    queue_time: Some(dur(25_000)),
                    re_worker: Some(Box::new(buck2_data::ReWorkerDetails {
                        elastic_capacity: true,
                        cpu_time_user_us: Some(60_000),
                        cpu_time_system_us: Some(10_000),
                        input_download_bytes: Some(4096),
                        output_upload_bytes: Some(512),
                        ..Default::default()
                    })),
                    ..Default::default()
                },
            )),
        }),
        // The two client spans (30 ms and 100 ms) fit inside the 200 ms
        // action together, so only their client starts can show that
        // they overlapped.
        metadata: Some(buck2_data::CommandExecutionMetadata {
            wall_time: Some(dur(100_000)),
            client_attempt: Some(buck2_data::ClientAttempt {
                start_time: Some(ts(110_000)),
            }),
            execution_time: Some(dur(80_000)),
            execution_stats: Some(buck2_data::CommandExecutionStats {
                memory_peak: Some(1 << 20),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    let cancelled_local = buck2_data::CommandExecution {
        details: Some(buck2_data::CommandExecutionDetails {
            metadata: Some(buck2_data::CommandExecutionMetadata {
                wall_time: Some(dur(30_000)),
                start_time: Some(ts(120_000)),
                client_attempt: Some(buck2_data::ClientAttempt {
                    start_time: Some(ts(120_000)),
                }),
                ..Default::default()
            }),
            ..Default::default()
        }),
        status: Some(buck2_data::command_execution::Status::Cancelled(
            Default::default(),
        )),
        ..Default::default()
    };
    let remote = buck2_data::CommandExecution {
        details: Some(remote_details),
        status: Some(buck2_data::command_execution::Status::Success(
            Default::default(),
        )),
        ..Default::default()
    };
    let t2 = buck2_data::ActionExecutionEnd {
        wall_time: Some(dur(200_000)),
        output_size: 1 << 16,
        input_files_bytes: Some(1 << 22),
        graph_producers: Some(buck2_data::ActionGraphProducers {
            span_ids: vec![10],
            tset_ids: vec![0],
            ..Default::default()
        }),
        ..action_end(2, Some("link"), 2, vec![cancelled_local, remote])
    };
    frames.push(event(305_000, 20, 1, span_end(200_000, ended(t2))));
    frames.push(event(
        306_000,
        0,
        0,
        instant(buck2_data::instant_event::Data::Snapshot(Box::new(
            buck2_data::Snapshot {
                buck2_max_rss: 1 << 30,
                ..Default::default()
            },
        ))),
    ));
    if let Some(spec) = footer {
        frames.push(event(
            307_000,
            0,
            0,
            instant(buck2_data::instant_event::Data::ActionGraphFooter(
                buck2_data::ActionGraphFooter {
                    schema: spec.schema,
                    incomplete: if spec.unfinished_walk {
                        Some(buck2_data::action_graph_footer::Incomplete::UnfinishedWalk as i32)
                    } else {
                        spec.nonfinal.then_some(
                            buck2_data::action_graph_footer::Incomplete::BuildFailed as i32,
                        )
                    },
                    action_ends: spec.action_ends,
                    tset_def_events: spec.tset_def_events,
                    structure_defs: spec.structure_defs,
                    aliases: spec.aliases,
                    ..Default::default()
                },
            )),
        ));
    }
    if with_command_end {
        frames.push(event(
            308_000,
            1,
            0,
            span_end(
                308_000,
                buck2_data::span_end_event::Data::Command(buck2_data::CommandEnd {
                    build_result: Some(buck2_data::BuildResult {
                        build_completed: true,
                    }),
                    data: Some(buck2_data::command_end::Data::Build(
                        buck2_data::BuildCommandEnd {
                            unresolved_target_patterns: vec![buck2_data::TargetPattern {
                                value: "fbcode//demo/...".to_owned(),
                            }],
                        },
                    )),
                    ..Default::default()
                }),
            ),
        ));
    }
    if with_result {
        frames.push(command_result(
            buck2_cli_proto::command_result::Result::BuildResponse(
                buck2_cli_proto::BuildResponse {
                    build_targets: vec![buck2_cli_proto::BuildTarget {
                        target: "fbcode//demo:t2".to_owned(),
                        ..Default::default()
                    }],
                    project_root: "/repo".to_owned(),
                    ..Default::default()
                },
            ),
        ));
    }
    let path = dir.join("demo_events.pb");
    std::fs::write(&path, frames.concat()).expect("test fixture dir must be writable");
    path
}

/// Takes the start time of the command out of the header of the log at `log`: a log from
/// before buck2 wrote that time in the header has none.
pub fn drop_start_time(log: &Path) {
    set_start_time(log, None);
}

/// Makes the header of the log at `log` say that its command started at `at`, or say
/// nothing of when it started.
pub(super) fn set_start_time(log: &Path, at: Option<::prost_types::Timestamp>) {
    let input = std::fs::read(log).expect("should read the log");
    let mut rest = input.as_slice();
    let mut invocation = buck2_data::Invocation::decode_length_delimited(&mut rest)
        .expect("should read the header of the log");
    invocation.start_time = at;
    let mut output = invocation.encode_length_delimited_to_vec();
    output.extend_from_slice(rest);
    std::fs::write(log, output).expect("should write the log");
}

/// Mutate producer records, not the projected Scan: regression tests must
/// exercise both compaction and ordered reduction of the same wire evidence.
#[cfg(test)]
pub(super) fn rewrite(
    path: &Path,
    change: impl FnOnce(&mut Vec<buck2_cli_proto::CommandProgress>),
) {
    let input = std::fs::read(path).unwrap();
    let mut input = input.as_slice();
    let invocation = buck2_data::Invocation::decode_length_delimited(&mut input).unwrap();
    let mut records = Vec::new();
    while !input.is_empty() {
        records
            .push(buck2_cli_proto::CommandProgress::decode_length_delimited(&mut input).unwrap());
    }
    change(&mut records);
    let mut output = invocation.encode_length_delimited_to_vec();
    for record in records {
        record.encode_length_delimited(&mut output).unwrap();
    }
    std::fs::write(path, output).unwrap();
}

/// [`rewrite`] for a change to the events of a log: `change` is given each of them in turn.
#[cfg(test)]
pub(super) fn rewrite_events(path: &Path, mut change: impl FnMut(&mut buck2_data::BuckEvent)) {
    rewrite(path, |records| {
        for record in records {
            if let Some(buck2_cli_proto::command_progress::Progress::Event(event)) =
                &mut record.progress
            {
                change(event);
            }
        }
    });
}

/// [`rewrite`] for a change to how actions ended: `change` is given the span of each action
/// that the log sees end, and its end.
#[cfg(test)]
pub(super) fn rewrite_action_ends(
    path: &Path,
    mut change: impl FnMut(u64, &mut buck2_data::ActionExecutionEnd),
) {
    rewrite_events(path, |event| {
        if let Some(buck2_data::buck_event::Data::SpanEnd(end)) = &mut event.data
            && let Some(buck2_data::span_end_event::Data::ActionExecution(action)) = &mut end.data
        {
            change(event.span_id, action);
        }
    });
}

/// The rows of the trace that the conversion file at `conversion` holds, as the text of a
/// trace file: for a test that reads what a conversion wrote.
pub fn rows_text(conversion: &Path) -> String {
    let file = super::kept(conversion).expect("should open the conversion file");
    let text = file.rows_text().expect("should read the rows");
    String::from_utf8(text).expect("the rows should be text")
}

/// A conversion file as a cache keeps it, `<id>.retrace` in `dir`, of a build of no actions
/// whose note says that its command line was `command_line`. It is `bytes` bytes long,
/// where a file of such a build can be: no shorter than it has to be. For a test of what is
/// read of a conversion without its rows.
pub fn conversion_file(dir: &Path, id: &str, command_line: &[&str], bytes: u64) -> PathBuf {
    use crate::conversion::Note;
    use crate::conversion::Of;
    use crate::conversion::Writer;
    use crate::parse;

    let path = dir.join(format!("{id}.retrace"));
    let no_rows = || parse::RowsRead::default();
    let trace = parse::trace_of_unwritten_rows("", no_rows(), Vec::new(), 0, &|| Ok(()))
        .expect("should make a trace of no rows");
    let of = Of {
        conversion_version: super::cache::CONVERSION_VERSION,
        run: id.to_owned(),
        capture: String::new(),
        phases: false,
    };
    let note = Note {
        command_line: command_line.iter().map(|word| (*word).to_owned()).collect(),
        outcome: "unknown".to_owned(),
        ..Note::default()
    };
    // written once to see how long it is with no rows to speak of, and then with rows
    // that make up the difference: white space between the brackets of an empty trace
    let mut padding = 0;
    for _ in 0..2 {
        let mut file = Writer::create(&path).expect("should start the conversion file");
        let mut rows = b"[\n".to_vec();
        rows.resize(rows.len() + padding, b' ');
        rows.extend_from_slice(b"]\n");
        file.rows(&rows).expect("should write the rows");
        file.trace(&trace).expect("should write the trace's tables");
        file.publish(&of, &note).expect("should publish the file");
        let written = std::fs::metadata(&path).expect("should be there").len();
        padding = usize::try_from(bytes.saturating_sub(written)).expect("should fit");
        if padding == 0 {
            break;
        }
    }
    path
}

/// The conversion file, at `to`, of a build that is in files as the fixtures of `testdata/`
/// are, for a test that gives such a build to what opens conversions.
///
/// Its rows are the text of the trace JSON at `trace`, so that every row is where the reader
/// of that trace found it. Its tables are what the readers of the fixtures make of the trace
/// and, where `graph` names one, of the graph JSON, which is kept with all that its reader
/// found wrong with it: lines that are not JSON, rows of the wrong shape, names that no row
/// defines, cycles. `store` names the record of what each action ran, in a file of its own
/// as [`crate::execution::DetailWriter::in_part`] writes one. The file says that it is the
/// conversion of the trace's first run.
pub fn conversion_of(
    trace: &Path,
    graph: Option<&Path>,
    store: Option<&Path>,
    to: &Path,
) -> PathBuf {
    use std::io::Write as _;

    use crate::conversion::Note;
    use crate::conversion::Of;
    use crate::conversion::Writer;
    use crate::graph::GraphLoadOpts;

    let read = crate::parse::parse(&trace.to_string_lossy()).expect("should read the trace");
    let table = crate::analyses::load_extras(&read);
    let mut file = Writer::create(to).expect("should start the conversion file");
    if let Some(store) = store {
        let store = std::fs::read(store).expect("should read the store");
        let mut body = file.store().expect("should start the store");
        // less the room that a store in a file of its own leaves for its header
        body.write_all(&store[crate::execution::HEADER_BYTES as usize..])
            .expect("should write the store");
        let stored = body.finish().expect("should end the store");
        file.stored(&stored).expect("should take the store");
    }
    let rows = std::fs::read(trace).expect("should read the text of the trace");
    file.rows(&rows).expect("should write the rows");
    file.table(&table, &read).expect("should write the table");
    file.trace(&read)
        .expect("should write the tables of the trace");
    if let Some(graph) = graph {
        let text = std::fs::read(graph).expect("should read the text of the graph");
        // the line that the reader of a graph takes for its header
        let header = text
            .split(|byte| *byte == b'\n')
            .find(|line| {
                serde_json::from_slice::<serde_json::Value>(line)
                    .is_ok_and(|line| line.get("graph").is_some())
            })
            .expect("a graph has a header line");
        // With its cycles, as a conversion keeps a graph: whether they are refused is for
        // the load to say.
        let opts = GraphLoadOpts {
            repair_cycles: true,
        };
        let read = crate::graph::load_graph_opts(&graph.to_string_lossy(), &opts)
            .expect("should read the graph");
        file.graph(header, &read)
            .expect("should write the tables of the graph");
    }
    let run = read.runs.first();
    let of = Of {
        conversion_version: super::cache::CONVERSION_VERSION,
        run: run.map(|run| run.run.clone()).unwrap_or_default(),
        capture: run.and_then(|run| run.capture.clone()).unwrap_or_default(),
        phases: false,
    };
    let note = Note {
        outcome: "unknown".to_owned(),
        ..Note::default()
    };
    file.publish(&of, &note).expect("should publish the file")
}

/// The trace of the conversion file at `conversion`, as a load of the file has it: for a
/// test that needs the trace and nothing else of the build.
pub fn trace_of(conversion: &Path) -> crate::types::Trace {
    let file = super::kept(conversion).expect("should open the conversion file");
    file.trace().expect("should read the trace")
}

/// A runtime to scan a log on, made as the conversion makes its own.
#[cfg(test)]
pub(super) fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

/// What a scan is emitted as: the rows of its trace as the text of a trace file and, where it
/// gives a graph, the rows of that as the text of a graph file. The conversion file that
/// the rows go to on the way is made in `dir` and is gone again on return.
#[cfg(test)]
pub(super) fn emitted(
    scan: super::scan::Scan,
    dir: &Path,
    phases: bool,
) -> (Vec<u8>, Option<Vec<u8>>) {
    let emitted = super::emit::emitted(scan, dir, phases).unwrap();
    (emitted.trace, emitted.graph)
}

/// Emits `scan` and writes what it is emitted as to the two files that the readers of JSON
/// read: `<name>-trace.json` in `dir` and, where the scan gives a graph, `<name>-graph.json`
/// beside it. With them, what the emission had to say.
#[cfg(test)]
pub(super) fn emitted_files(
    scan: super::scan::Scan,
    dir: &Path,
    name: &str,
    phases: bool,
) -> (PathBuf, Option<PathBuf>, Vec<String>) {
    let emitted = super::emit::emitted(scan, dir, phases).unwrap();
    let trace = dir.join(format!("{name}-trace.json"));
    std::fs::write(&trace, emitted.trace).unwrap();
    let graph = emitted.graph.map(|text| {
        let graph = dir.join(format!("{name}-graph.json"));
        std::fs::write(&graph, text).unwrap();
        graph
    });
    (trace, graph, emitted.summary.status_lines)
}

/// Asserts that `actual` is what the first call with this `expected` was given, so that a
/// loop can hold every value it makes to the first. `which` says which value this one is.
#[cfg(test)]
#[track_caller]
pub(super) fn assert_same<T: PartialEq + std::fmt::Debug>(
    expected: &mut Option<T>,
    actual: T,
    which: &str,
) {
    match expected {
        Some(expected) => assert_eq!(&actual, expected, "{which}"),
        None => *expected = Some(actual),
    }
}

/// A writer that takes `remaining` bytes, keeps them, and fails from then on.
#[cfg(test)]
#[derive(Default)]
pub(super) struct FailAfter {
    pub remaining: usize,
    pub bytes: Vec<u8>,
}

#[cfg(test)]
impl std::io::Write for FailAfter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.remaining == 0 {
            return Err(std::io::Error::other("test write failure"));
        }
        let n = self.remaining.min(bytes.len());
        self.bytes.extend_from_slice(&bytes[..n]);
        self.remaining -= n;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Standards-compliant Zstandard raw blocks, without an extra test-only
/// encoder dependency. Omit the final empty block to exercise truncated EOF
/// after every record has been delivered by the real decompressor.
#[cfg(test)]
pub(crate) fn zstd_copy(path: &Path, complete: bool) -> PathBuf {
    let input = std::fs::read(path).unwrap();
    // Frame magic, single-segment descriptor and four-byte content size.
    let mut output = vec![0x28, 0xb5, 0x2f, 0xfd, 0xa0];
    output.extend(u32::try_from(input.len()).unwrap().to_le_bytes());
    for block in input.chunks(128 * 1024) {
        let header = (u32::try_from(block.len()).unwrap() << 3).to_le_bytes();
        output.extend(&header[..3]);
        output.extend(block);
    }
    if complete {
        output.extend([1, 0, 0]);
    }
    let target = path.with_extension(if complete {
        "complete.pb.zst"
    } else {
        "truncated.pb.zst"
    });
    std::fs::write(&target, output).unwrap();
    target
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StructureCase {
    Complete,
    NoTouch,
    MissingChunk,
    AliasCycle,
    Incomplete,
    ContradictoryDefinition,
    InputsOmitted,
}

/// Current A -> reused structural B -> current C, with a tset and an
/// explicitly resolved output-key alias between C and B. B has no execution.
/// `InputsOmitted` records B by name only, as the recorder does when nothing
/// that ran lies below it.
#[cfg(test)]
pub(super) fn structural_log(dir: &Path, case: StructureCase) -> PathBuf {
    use buck2_data::buck_event::Data as Event;
    use buck2_data::instant_event::Data as Instant;
    use buck2_data::span_end_event::Data as End;
    let path = demo_log(dir, Some(1), true, true);
    rewrite(&path, |records| {
        if case == StructureCase::NoTouch {
            records.retain(|record| {
                let Some(buck2_cli_proto::command_progress::Progress::Event(event)) =
                    &record.progress
                else {
                    return true;
                };
                !matches!(
                    &event.data,
                    Some(Event::SpanStart(buck2_data::SpanStartEvent {
                        data: Some(buck2_data::span_start_event::Data::ActionExecution(_)),
                    })) | Some(Event::SpanEnd(buck2_data::SpanEndEvent {
                        data: Some(End::ActionExecution(_)),
                        ..
                    }))
                )
            });
        }
        for record in records.iter_mut() {
            let Some(buck2_cli_proto::command_progress::Progress::Event(event)) =
                &mut record.progress
            else {
                continue;
            };
            match &mut event.data {
                Some(Event::SpanEnd(end)) => {
                    if let Some(End::ActionExecution(action)) = &mut end.data
                        && action.key.as_ref() == Some(&action_key(2))
                        && let Some(producers) = &mut action.graph_producers
                    {
                        producers.span_ids.clear();
                    }
                }
                Some(Event::Instant(instant)) => match &mut instant.data {
                    Some(Instant::TransitiveSetProjectionDef(def)) => {
                        let producers = def.producers.get_or_insert_default();
                        producers.span_ids.clear();
                        producers.reused_ids = vec![4];
                    }
                    Some(Instant::ActionGraphFooter(footer)) => {
                        if case == StructureCase::NoTouch {
                            footer.action_ends = 0;
                        }
                        footer.structure_defs = match case {
                            StructureCase::AliasCycle => 0,
                            StructureCase::MissingChunk => 2,
                            _ => 1,
                        };
                        footer.aliases = if case == StructureCase::AliasCycle {
                            2
                        } else {
                            1
                        };
                        if case == StructureCase::Incomplete {
                            footer.incomplete = Some(
                                buck2_data::action_graph_footer::Incomplete::UnfinishedWalk as i32,
                            );
                        }
                    }
                    _ => {}
                },
                _ => {}
            }
        }
        let mut extra = Vec::new();
        if case != StructureCase::AliasCycle {
            extra.push(Instant::ActionGraphStructureDef(
                buck2_data::ActionGraphStructureDef {
                    reused_id: 3,
                    key: Some(action_key(
                        if case == StructureCase::ContradictoryDefinition {
                            1
                        } else {
                            3
                        },
                    )),
                    producers: Some(buck2_data::ActionGraphProducers {
                        span_ids: if matches!(
                            case,
                            StructureCase::NoTouch | StructureCase::InputsOmitted
                        ) {
                            vec![]
                        } else {
                            vec![10]
                        },
                        ..Default::default()
                    }),
                    inputs_omitted: case == StructureCase::InputsOmitted,
                    ..Default::default()
                },
            ));
        }
        extra.push(Instant::ActionGraphAlias(buck2_data::ActionGraphAlias {
            id: 4,
            key: Some(action_key(4)),
            canonical: Some(buck2_data::action_graph_alias::Canonical::ReusedId(3)),
        }));
        if case == StructureCase::AliasCycle {
            extra.push(Instant::ActionGraphAlias(buck2_data::ActionGraphAlias {
                id: 3,
                key: Some(action_key(3)),
                canonical: Some(buck2_data::action_graph_alias::Canonical::ReusedId(4)),
            }));
        }
        // Intentionally before the current producer end: these identity-only
        // records must survive missing timestamps and resolve after the scan.
        for data in extra.into_iter().rev() {
            records.insert(
                0,
                buck2_cli_proto::CommandProgress {
                    progress: Some(buck2_cli_proto::command_progress::Progress::Event(
                        Box::new(buck2_data::BuckEvent {
                            trace_id: RUN_ID.to_owned(),
                            data: Some(instant(data)),
                            ..Default::default()
                        }),
                    )),
                },
            );
        }
    });
    path
}

/// A structural capture, or with `empty` a command where nothing ran, which records no
/// definitions.
#[cfg(test)]
pub(super) fn activity_log(dir: &Path, empty: bool) -> PathBuf {
    use buck2_cli_proto::command_progress::Progress;
    use buck2_data::buck_event::Data;
    use buck2_data::instant_event::Data as Instant;
    let case = if empty {
        StructureCase::NoTouch
    } else {
        StructureCase::Complete
    };
    let path = structural_log(dir, case);
    rewrite(&path, |records| {
        records.retain_mut(|record| {
            let Some(Progress::Event(event)) = &mut record.progress else {
                return true;
            };
            let Some(Data::Instant(instant)) = &mut event.data else {
                return true;
            };
            match &mut instant.data {
                Some(Instant::ActionGraphFooter(footer)) => {
                    footer.definitions_walk_us = 123;
                    if empty {
                        footer.tset_def_events = 0;
                        footer.structure_defs = 0;
                        footer.aliases = 0;
                    }
                }
                Some(
                    Instant::TransitiveSetProjectionDef(_)
                    | Instant::ActionGraphStructureDef(_)
                    | Instant::ActionGraphAlias(_),
                ) if empty => return false,
                _ => {}
            }
            true
        });
    });
    path
}

/// Two actions of one kind that differ only in how they were served:
/// `t1` came out of the action cache, `t2` ran locally.
pub fn cache_hit_log(dir: &Path) -> PathBuf {
    let mut frames = vec![header(&["buck2", "build"])];
    for (n, execution_kind) in [(1u8, 3i32), (2, 1)] {
        let span = u64::from(n) * 10;
        let start_us = i64::from(n) * 1_000;
        frames.push(event(
            start_us,
            span,
            1,
            span_start(action_start(n, "rustc")),
        ));
        let end = buck2_data::ActionExecutionEnd {
            output_size: 4096,
            ..action_end(n, Some("rustc"), execution_kind, Vec::new())
        };
        frames.push(event(start_us + 500, span, 1, span_end(500, ended(end))));
    }
    frames.push(event(
        10_000,
        2,
        0,
        span_end(
            10_000,
            buck2_data::span_end_event::Data::Command(buck2_data::CommandEnd {
                build_result: Some(buck2_data::BuildResult {
                    build_completed: true,
                }),
                data: Some(buck2_data::command_end::Data::Build(Default::default())),
                ..Default::default()
            }),
        ),
    ));
    let path = dir.join("cache_events.pb");
    std::fs::write(&path, frames.concat()).unwrap();
    path
}

/// Local checks, remote validation, cancellation, overlap, zero, and an unknown
/// future outcome. Bad pairs and open starts must never invent observations.
#[cfg(test)]
pub fn local_cache_stage_log(dir: &Path) -> PathBuf {
    use buck2_data::span_end_event::Data as End;
    use buck2_data::span_start_event::Data as Start;
    let mut frames = vec![
        header(&["buck2", "build"]),
        event(0, 10, 1, span_start(action_start(1, "local-cache-fixture"))),
    ];
    for (sid, at, elapsed, filtered, remote, outcome) in [
        (11, 0, 30, false, false, Some(2)),
        (12, 20, 30, true, false, Some(1)),
        (13, 0, 90, true, true, Some(0)),
        (14, 80, 10, false, false, None),
        (15, 90, 10, false, false, Some(3)),
        (16, 100, 0, false, false, Some(42)),
    ] {
        frames.push(event(
            at,
            sid,
            10,
            span_start(Start::MatchDepFiles(buck2_data::MatchDepFilesStart {
                checking_filtered_inputs: filtered,
                remote_cache: remote,
            })),
        ));
        let end = if let Some(outcome) = outcome {
            End::MatchDepFiles(buck2_data::MatchDepFilesEnd {
                outcome,
                persisted_probe_us: (sid == 15).then_some(0),
                persisted_fetch_us: (sid == 15).then_some(5),
                persisted_fetches: (sid == 15).then_some(2),
            })
        } else {
            End::SpanCancelled(Default::default())
        };
        frames.push(event(at + elapsed, sid, 10, span_end(elapsed, end)));
    }
    // No matching start; wrong end consumes the start; no end at EOF.
    frames.push(event(
        60,
        17,
        10,
        span_end(10, End::MatchDepFiles(Default::default())),
    ));
    frames.push(event(
        70,
        18,
        10,
        span_start(Start::MatchDepFiles(Default::default())),
    ));
    frames.push(event(
        80,
        18,
        10,
        span_end(10, End::ExecutorStage(Default::default())),
    ));
    frames.push(event(
        90,
        18,
        10,
        span_end(20, End::MatchDepFiles(Default::default())),
    ));
    // Generic/empty ends, the normalized ActionExecution-end path, and
    // missing timestamps must consume the SID without inventing a stage.
    for (sid, timestamp, data) in [
        (20, Some(ts(80)), Some(End::Fake(Default::default()))),
        (21, Some(ts(80)), None),
        (22, Some(ts(80)), Some(End::ActionExecution(Box::default()))),
        (23, None, Some(End::MatchDepFiles(Default::default()))),
    ] {
        frames.push(event(
            70,
            sid,
            10,
            span_start(Start::MatchDepFiles(Default::default())),
        ));
        frames.push(frame(buck2_cli_proto::command_progress::Progress::Event(
            Box::new(buck2_data::BuckEvent {
                timestamp,
                trace_id: RUN_ID.to_owned(),
                span_id: sid,
                parent_id: 10,
                data: Some(buck2_data::buck_event::Data::SpanEnd(
                    buck2_data::SpanEndEvent {
                        duration: Some(dur(10)),
                        data,
                        ..Default::default()
                    },
                )),
            }),
        )));
        frames.push(event(
            90,
            sid,
            10,
            span_end(20, End::MatchDepFiles(Default::default())),
        ));
    }
    frames.push(event(
        95,
        19,
        10,
        span_start(Start::MatchDepFiles(Default::default())),
    ));
    let cached = buck2_data::ActionExecutionKind::LocalActionCache as i32;
    let end = action_end(1, None, cached, Vec::new());
    frames.push(event(100, 10, 1, span_end(100, ended(end))));
    frames.push(command_result(
        buck2_cli_proto::command_result::Result::BuildResponse(Default::default()),
    ));
    let path = dir.join("local_cache_stages.pb");
    std::fs::write(&path, frames.concat()).unwrap();
    path
}

/// An all-hit action with existing stage intervals and optional newer phase
/// payloads. The false case writes the historical ExecutorStageEnd wire shape.
#[cfg(test)]
pub fn cache_stage_log(dir: &Path, timings: bool) -> PathBuf {
    use buck2_data::executor_stage_start::Stage;
    use buck2_data::span_end_event::Data as End;
    use buck2_data::span_start_event::Data as Start;
    let path = cache_hit_log(dir);
    let query = buck2_data::ExecutorStageEnd {
        cache_query: timings.then_some(buck2_data::CacheQueryTimings {
            remote_lookup_us: 250,
            ..Default::default()
        }),
        ..Default::default()
    };
    let hit = buck2_data::ExecutorStageEnd {
        cache_hit: timings.then_some(buck2_data::CacheHitTimings {
            tree_fetch_us: Some(5),
            local_bookkeeping_us: Some(10),
            declare_us: Some(150),
            tree_count: 2,
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut stages = Vec::new();
    for (sid, at, elapsed, stage, end) in [
        (
            101,
            1_000,
            5,
            Stage::Prepare(Default::default()),
            Default::default(),
        ),
        (
            102,
            1_005,
            300,
            Stage::CacheQuery(Default::default()),
            query,
        ),
        (103, 1_305, 190, Stage::CacheHit(Default::default()), hit),
    ] {
        for bytes in [
            event(
                at,
                sid,
                10,
                span_start(Start::ExecutorStage(buck2_data::ExecutorStageStart {
                    stage: Some(stage),
                })),
            ),
            event(
                at + elapsed,
                sid,
                10,
                span_end(elapsed, End::ExecutorStage(end)),
            ),
        ] {
            stages.push(
                buck2_cli_proto::CommandProgress::decode_length_delimited(bytes.as_slice())
                    .unwrap(),
            );
        }
    }
    rewrite(&path, |records| {
        records.splice(1..1, stages);
    });
    path
}

/// A final command with 900 ms of stored execution metadata inside a
/// 100 ms action. A preceding local attempt is optional; overlapping
/// Local.Execute/WorkerExecute spans cover 30 ms, not 50 ms. Remote's
/// enum-default cache type deliberately exercises older payloads where
/// only an affirmative cache_hit bool establishes reuse.
#[cfg(test)]
pub fn cached_execution_log(
    dir: &Path,
    execution_kind: i32,
    remote_cache_hit: bool,
    with_local_attempt: bool,
) -> PathBuf {
    let mut frames = vec![
        header(&["buck2", "build"]),
        event(1_000, 10, 1, span_start(action_start(1, "rustc"))),
    ];
    let mut commands = Vec::new();
    if with_local_attempt {
        for (sid, start, elapsed, stage) in [
            (
                11,
                10_000,
                30_000,
                buck2_data::local_stage::Stage::Execute(buck2_data::LocalExecute::default()),
            ),
            (
                12,
                15_000,
                20_000,
                buck2_data::local_stage::Stage::WorkerExecute(buck2_data::WorkerExecute::default()),
            ),
        ] {
            frames.push(event(
                start,
                sid,
                10,
                span_start(buck2_data::span_start_event::Data::ExecutorStage(
                    buck2_data::ExecutorStageStart {
                        stage: Some(buck2_data::executor_stage_start::Stage::Local(
                            buck2_data::LocalStage { stage: Some(stage) },
                        )),
                    },
                )),
            ));
            frames.push(event(
                start + elapsed,
                sid,
                10,
                span_end(
                    elapsed,
                    buck2_data::span_end_event::Data::ExecutorStage(
                        buck2_data::ExecutorStageEnd::default(),
                    ),
                ),
            ));
        }
        let mut prior = local_success(&["rustc", "lib.rs"], 30_000);
        prior.status = Some(buck2_data::command_execution::Status::Cancelled(
            buck2_data::command_execution::Cancelled::default(),
        ));
        commands.push(prior);
    }
    let mut winner = local_success(&[], 900_000);
    let details = winner.details.as_mut().unwrap();
    details.command_kind = Some(buck2_data::CommandExecutionKind {
        command: Some(buck2_data::command_execution_kind::Command::RemoteCommand(
            buck2_data::RemoteCommand {
                cache_hit: remote_cache_hit,
                ..Default::default()
            },
        )),
    });
    details.metadata.as_mut().unwrap().wall_time = Some(dur(5_000));
    commands.push(winner);
    let end = action_end(1, None, execution_kind, commands);
    frames.push(event(101_000, 10, 1, span_end(100_000, ended(end))));
    frames.push(event(
        102_000,
        2,
        0,
        span_end(
            102_000,
            buck2_data::span_end_event::Data::Command(buck2_data::CommandEnd {
                build_result: Some(buck2_data::BuildResult {
                    build_completed: true,
                }),
                data: Some(buck2_data::command_end::Data::Build(Default::default())),
                ..Default::default()
            }),
        ),
    ));
    let path = dir.join("cached_execution_events.pb");
    std::fs::write(&path, frames.concat()).unwrap();
    path
}

/// The two client-state patterns observed in the September 10 isolated
/// build, reduced to one action and exact measured stage durations. No
/// worker log is synthesized: the remote retry is visible as a second
/// QUEUED/download state within one command result.
#[cfg(test)]
#[derive(Clone, Copy)]
pub enum WaitStateCase {
    LocalWinner { download_end: bool },
    RemoteRetry,
}

#[cfg(test)]
pub fn wait_state_log(dir: &Path, case: WaitStateCase) -> PathBuf {
    use buck2_data::executor_stage_start::Stage;
    use buck2_data::local_stage::Stage as L;
    use buck2_data::re_stage::Stage as R;
    use buck2_data::span_end_event::Data as End;
    use buck2_data::span_start_event::Data as Start;

    let mut frames = vec![
        header(&["buck2", "build"]),
        event(0, 10, 1, span_start(action_start(1, "wait-fixture"))),
    ];
    let mut sid = 11;
    let mut add = |start: i64, elapsed: i64, name: &str, end: Option<bool>| {
        let stage = match name {
            "Prepare" => Stage::Prepare(Default::default()),
            "CacheQuery" => Stage::CacheQuery(Default::default()),
            "Re.Queue" => Stage::Re(buck2_data::ReStage {
                stage: Some(R::Queue(Default::default())),
            }),
            "Re.WorkerDownload" => Stage::Re(buck2_data::ReStage {
                stage: Some(R::WorkerDownload(Default::default())),
            }),
            "Re.WorkerUpload" => Stage::Re(buck2_data::ReStage {
                stage: Some(R::WorkerUpload(Default::default())),
            }),
            "Local.MaterializeInputs" => Stage::Local(buck2_data::LocalStage {
                stage: Some(L::MaterializeInputs(Default::default())),
            }),
            "Local.PrepareOutputs" => Stage::Local(buck2_data::LocalStage {
                stage: Some(L::PrepareOutputs(Default::default())),
            }),
            "Local.Execute" => Stage::Local(buck2_data::LocalStage {
                stage: Some(L::Execute(Default::default())),
            }),
            "ReUpload" | "ReSubmit" => Stage::Prepare(Default::default()),
            _ => panic!("unknown fixture stage {name}"),
        };
        let start_payload = match name {
            "ReUpload" => Start::ReUpload(Default::default()),
            "ReSubmit" => Start::ReSubmit(Default::default()),
            _ => Start::ExecutorStage(buck2_data::ExecutorStageStart { stage: Some(stage) }),
        };
        frames.push(event(start, sid, 10, span_start(start_payload)));
        if let Some(cancelled) = end {
            let end_payload = if cancelled {
                End::SpanCancelled(Default::default())
            } else {
                match name {
                    "ReUpload" => End::ReUpload(Default::default()),
                    "ReSubmit" => End::ReSubmit(Default::default()),
                    _ => End::ExecutorStage(Default::default()),
                }
            };
            frames.push(event(
                start + elapsed,
                sid,
                10,
                span_end(elapsed, end_payload),
            ));
        }
        sid += 1;
    };
    let (wall, execution_kind, command, complete) = match case {
        WaitStateCase::LocalWinner { download_end } => {
            add(1_109, 15, "Prepare", Some(false));
            add(1_131, 96_313, "CacheQuery", Some(false));
            add(97_473, 518_509, "ReUpload", Some(false));
            add(616_017, 2_414_923, "ReSubmit", Some(false));
            add(3_030_953, 118_342, "Re.Queue", Some(false));
            add(
                3_149_358,
                579_439_598,
                "Re.WorkerDownload",
                download_end.then_some(true),
            );
            add(
                551_891_486,
                11_200_744,
                "Local.MaterializeInputs",
                Some(false),
            );
            add(563_092_354, 9_495_270, "Local.PrepareOutputs", Some(false));
            add(572_587_641, 2_809_091, "Local.Execute", Some(false));
            let mut command = local_success(&["rustc"], 2_809_086);
            command
                .details
                .as_mut()
                .unwrap()
                .metadata
                .as_mut()
                .unwrap()
                .input_materialization_duration = Some(dur(11_200_743));
            (582_589_770, 1, command, download_end)
        }
        WaitStateCase::RemoteRetry => {
            add(36_140_238, 94_947, "Re.Queue", Some(false));
            add(36_236_107, 1_577_896_801, "Re.WorkerDownload", Some(false));
            add(1_614_132_913, 11_788, "Re.Queue", Some(false));
            add(1_614_144_765, 850_932, "Re.WorkerDownload", Some(false));
            add(1_621_027_080, 1_208_061, "Re.WorkerUpload", Some(false));
            let mut command = local_success(&[], 6_029_947);
            let details = command.details.as_mut().unwrap();
            details.command_kind = Some(buck2_data::CommandExecutionKind {
                command: Some(buck2_data::command_execution_kind::Command::RemoteCommand(
                    buck2_data::RemoteCommand {
                        cache_hit: false,
                        cache_hit_type: buck2_data::RemoteCommandOrigin::Executed as i32,
                        queue_time: Some(dur(106_730)),
                        ..Default::default()
                    },
                )),
            });
            let metadata = details.metadata.as_mut().unwrap();
            metadata.wall_time = Some(dur(1_587_579_884));
            metadata.queue_duration = Some(dur(1_577_954_967));
            metadata.input_materialization_duration = Some(dur(850_809));
            (1_622_235_649, 2, command, true)
        }
    };
    let end = action_end(1, None, execution_kind, vec![command]);
    frames.push(event(wall, 10, 1, span_end(wall, ended(end))));
    if complete {
        frames.push(command_result(
            buck2_cli_proto::command_result::Result::BuildResponse(Default::default()),
        ));
    }
    let path = dir.join("wait_states.pb");
    std::fs::write(&path, frames.concat()).unwrap();
    path
}

/// A complete two-action log whose SCAN order differs from its
/// timestamp order: the consumer `t2` (started 150ms, dep on `t1` by
/// span id) closes its span first, the producer `t1` (started 1ms)
/// second.  The lane sort's permutation of the event list is
/// therefore not the identity — the shape that exposed the graph
/// row-name desynchronisation.  Every other log here has the two
/// orders equal, which is why they could never catch it.
pub fn reorder_log(dir: &Path) -> PathBuf {
    let mut frames = vec![header(&["buck2", "build"])];
    frames.push(event(
        500,
        0,
        0,
        instant(buck2_data::instant_event::Data::ActionGraphStart(
            buck2_data::ActionGraphStart { schema: 1 },
        )),
    ));
    frames.push(event(150_000, 20, 1, span_start(action_start(2, "link"))));
    let ld = local_success(&["ld", "t2"], 40_000);
    let t2 = buck2_data::ActionExecutionEnd {
        graph_producers: Some(buck2_data::ActionGraphProducers {
            span_ids: vec![10],
            ..Default::default()
        }),
        ..action_end(2, Some("link"), 1, vec![ld])
    };
    frames.push(event(200_000, 20, 1, span_end(50_000, ended(t2))));
    frames.push(event(1_000, 10, 1, span_start(action_start(1, "rustc"))));
    let rustc = local_success(&["rustc", "lib.rs"], 90_000);
    let t1 = action_end(1, Some("rustc"), 1, vec![rustc]);
    frames.push(event(201_000, 10, 1, span_end(200_000, ended(t1))));
    frames.push(event(
        300_000,
        0,
        0,
        instant(buck2_data::instant_event::Data::ActionGraphFooter(
            buck2_data::ActionGraphFooter {
                schema: 1,
                action_ends: 2,
                ..Default::default()
            },
        )),
    ));
    frames.push(event(
        301_000,
        2,
        0,
        span_end(
            301_000,
            buck2_data::span_end_event::Data::Command(buck2_data::CommandEnd {
                build_result: Some(buck2_data::BuildResult {
                    build_completed: true,
                }),
                data: Some(buck2_data::command_end::Data::Build(Default::default())),
                ..Default::default()
            }),
        ),
    ));
    frames.push(command_result(
        buck2_cli_proto::command_result::Result::BuildResponse(Default::default()),
    ));
    let path = dir.join("reorder_events.pb");
    std::fs::write(&path, frames.concat()).expect("test fixture dir must be writable");
    path
}

/// How many actions [`many_actions_log`] records.
pub const MANY_ACTIONS: u64 = 1000;

/// A build of [`MANY_ACTIONS`] actions: several times as many as the rows of a trace that
/// one worker is given at a time, so that what reads it reads rows that several workers
/// made. Each action depends on the one before it and on one further back. They are of
/// five categories and nine hundred targets, so a hundred of them share a name with an
/// earlier one, and they overlap in time. Complete log, footer schema 1.
pub fn many_actions_log(dir: &Path) -> PathBuf {
    let categories = ["rustc", "cxx_compile", "link", "genrule", "write"];
    let key = |n: u64| buck2_data::ActionKey {
        id: n.to_le_bytes().to_vec(),
        owner: Some(buck2_data::action_key::Owner::TargetLabel(
            buck2_data::ConfiguredTargetLabel {
                label: Some(buck2_data::TargetLabel {
                    package: "fbcode//many".to_owned(),
                    name: format!("t{}", n % 900),
                }),
                configuration: Some(buck2_data::Configuration {
                    full_name: "cfg:demo".to_owned(),
                }),
                ..Default::default()
            },
        )),
        key: format!("k{n}"),
    };
    let name = |n: u64| buck2_data::ActionName {
        category: categories[(n % 5) as usize].to_owned(),
        ..Default::default()
    };
    let span = |n: u64| 100 + n;
    let mut frames = vec![header(&["buck2", "build"])];
    frames.push(event(
        500,
        0,
        0,
        instant(buck2_data::instant_event::Data::ActionGraphStart(
            buck2_data::ActionGraphStart { schema: 1 },
        )),
    ));
    for n in 0..MANY_ACTIONS {
        let started = 1_000 + 50 * n as i64;
        let took = 200 + 100 * (n % 7) as i64;
        let start = buck2_data::ActionExecutionStart {
            key: Some(key(n)),
            kind: 3,
            name: Some(name(n)),
        };
        let start = buck2_data::span_start_event::Data::ActionExecution(start);
        frames.push(event(started, span(n), 1, span_start(start)));
        let mut producers = Vec::new();
        if n > 0 {
            producers.push(span(n - 1));
        }
        if n > 2 {
            producers.push(span(n / 2));
        }
        let argv = [categories[(n % 5) as usize], "input"];
        let end = buck2_data::ActionExecutionEnd {
            key: Some(key(n)),
            kind: 3,
            name: Some(name(n)),
            execution_kind: 1,
            commands: vec![local_success(&argv, took - 100)],
            graph_producers: Some(buck2_data::ActionGraphProducers {
                span_ids: producers,
                ..Default::default()
            }),
            ..Default::default()
        };
        let end = ended(end);
        frames.push(event(started + took, span(n), 1, span_end(took, end)));
    }
    let done = 2_000 + 50 * MANY_ACTIONS as i64;
    frames.push(event(
        done,
        0,
        0,
        instant(buck2_data::instant_event::Data::ActionGraphFooter(
            buck2_data::ActionGraphFooter {
                schema: 1,
                action_ends: MANY_ACTIONS,
                ..Default::default()
            },
        )),
    ));
    frames.push(event(
        done + 1_000,
        2,
        0,
        span_end(
            done + 1_000,
            buck2_data::span_end_event::Data::Command(buck2_data::CommandEnd {
                build_result: Some(buck2_data::BuildResult {
                    build_completed: true,
                }),
                data: Some(buck2_data::command_end::Data::Build(Default::default())),
                ..Default::default()
            }),
        ),
    ));
    frames.push(command_result(
        buck2_cli_proto::command_result::Result::BuildResponse(Default::default()),
    ));
    let path = dir.join("many_actions_events.pb");
    std::fs::write(&path, frames.concat()).expect("test fixture dir must be writable");
    path
}

/// [`reorder_log`] with each of its two actions recorded as depending on the other: a log
/// whose dependency graph has a cycle.
#[cfg(test)]
pub(crate) fn cyclic_log(dir: &Path) -> PathBuf {
    let path = reorder_log(dir);
    rewrite_action_ends(&path, |span, action| {
        if span == 10 {
            action.graph_producers = Some(buck2_data::ActionGraphProducers {
                span_ids: vec![20],
                ..Default::default()
            });
        }
    });
    path
}

/// One action over a diamond of eight tset defs.  Walking the join-row
/// worklist their children seed is where map iteration order could
/// reach the bytes of `graph.json`.  Complete log, footer schema 1.
pub fn many_tsets_log(dir: &Path) -> PathBuf {
    let mut frames = vec![header(&["buck2", "build"])];
    frames.push(event(
        500,
        0,
        0,
        instant(buck2_data::instant_event::Data::ActionGraphStart(
            buck2_data::ActionGraphStart { schema: 1 },
        )),
    ));
    frames.push(event(1_000, 10, 1, span_start(action_start(1, "rustc"))));
    let rustc = local_success(&["rustc", "lib.rs"], 90_000);
    let end = buck2_data::ActionExecutionEnd {
        graph_producers: Some(buck2_data::ActionGraphProducers {
            tset_ids: vec![0],
            ..Default::default()
        }),
        ..action_end(1, Some("rustc"), 1, vec![rustc])
    };
    frames.push(event(101_000, 10, 1, span_end(100_000, ended(end))));
    let def = |id: u64, child_ids: Vec<u64>| {
        instant(buck2_data::instant_event::Data::TransitiveSetProjectionDef(
            buck2_data::TransitiveSetProjectionDef {
                tset_id: id,
                producers: Some(buck2_data::ActionGraphProducers {
                    tset_ids: child_ids,
                    ..Default::default()
                }),
                ..Default::default()
            },
        ))
    };
    frames.push(event(2_000, 0, 0, def(0, vec![1, 3, 5, 6])));
    for (id, child) in [(1, 2), (3, 4), (6, 7)] {
        frames.push(event(2_000, 0, 0, def(id, vec![child])));
    }
    for id in [5, 2, 4, 7] {
        frames.push(event(2_000, 0, 0, def(id, vec![])));
    }
    frames.push(event(
        300_000,
        0,
        0,
        instant(buck2_data::instant_event::Data::ActionGraphFooter(
            buck2_data::ActionGraphFooter {
                schema: 1,
                action_ends: 1,
                tset_def_events: 8,
                ..Default::default()
            },
        )),
    ));
    frames.push(event(
        301_000,
        2,
        0,
        span_end(
            301_000,
            buck2_data::span_end_event::Data::Command(buck2_data::CommandEnd {
                is_success: true,
                ..Default::default()
            }),
        ),
    ));
    frames.push(command_result(
        buck2_cli_proto::command_result::Result::BuildResponse(Default::default()),
    ));
    let path = dir.join("many_tsets_events.pb");
    std::fs::write(&path, frames.concat()).expect("test fixture dir must be writable");
    path
}

/// A log torn before the footer: the invocation, the capture-start
/// stamp, one complete local action, then nothing — no footer, no
/// client `Result`.  The shape a build killed mid-flight leaves
/// behind, which is exactly what the start stamp exists for.
pub fn torn_log_with_start_stamp(dir: &Path, schema: u32) -> PathBuf {
    let mut frames = vec![header(&["buck2", "build"])];
    frames.push(event(
        500,
        0,
        0,
        instant(buck2_data::instant_event::Data::ActionGraphStart(
            buck2_data::ActionGraphStart { schema },
        )),
    ));
    frames.push(event(1_000, 10, 1, span_start(action_start(1, "rustc"))));
    let rustc = local_success(&["rustc", "lib.rs"], 90_000);
    let end = buck2_data::ActionExecutionEnd {
        output_size: 4096,
        ..action_end(1, Some("rustc"), 1, vec![rustc])
    };
    frames.push(event(101_000, 10, 1, span_end(100_000, ended(end))));
    let path = dir.join("torn_events.pb");
    std::fs::write(&path, frames.concat()).expect("test fixture dir must be writable");
    path
}

/// Install lifecycle plus overlapping analyses, one action, sampled daemon
/// counters and Buck's separately clocked critical path. Deliberately no graph
/// footer: command success must not manufacture verified graph completeness.
pub fn command_profile_log(dir: &Path) -> PathBuf {
    use buck2_data::critical_path_entry2::Entry;
    use buck2_data::instant_event::Data as Instant;
    use buck2_data::span_end_event::Data as End;
    use buck2_data::span_start_event::Data as Start;
    let mut frames = vec![header(&["buck2", "install", "fb4a"])];
    frames.push(event(
        100,
        1,
        0,
        span_start(Start::Command(buck2_data::CommandStart {
            data: Some(buck2_data::command_start::Data::Install(Default::default())),
            ..Default::default()
        })),
    ));
    frames.push(event(
        110,
        2,
        1,
        span_start(Start::FileWatcher(Default::default())),
    ));
    frames.push(event(
        150,
        0,
        0,
        instant(Instant::Snapshot(Box::new(buck2_data::Snapshot {
            buck2_rss: Some(1000),
            buck2_max_rss: 9000,
            malloc_bytes_active: Some(500),
            buck2_user_cpu_us: 10,
            buck2_system_cpu_us: 5,
            re_download_bytes: 100,
            ..Default::default()
        }))),
    ));
    frames.push(event(
        160,
        2,
        1,
        span_end(50, End::FileWatcher(Default::default())),
    ));
    frames.push(event(
        200,
        3,
        1,
        span_start(Start::Analysis(Default::default())),
    ));
    frames.push(event(
        300,
        4,
        1,
        span_start(Start::Analysis(Default::default())),
    ));
    frames.push(event(400, 10, 3, span_start(action_start(1, "compile"))));
    frames.push(event(
        450,
        11,
        10,
        span_start(Start::ExecutorStage(buck2_data::ExecutorStageStart {
            stage: Some(buck2_data::executor_stage_start::Stage::Local(
                buck2_data::LocalStage {
                    stage: Some(buck2_data::local_stage::Stage::Execute(
                        buck2_data::LocalExecute {
                            command: Some(buck2_data::LocalCommand {
                                argv: vec!["cc".to_owned()],
                                ..Default::default()
                            }),
                        },
                    )),
                },
            )),
        })),
    ));
    frames.push(event(
        490,
        11,
        10,
        span_end(40, End::ExecutorStage(Default::default())),
    ));
    let end = action_end(1, Some("compile"), 1, vec![local_success(&["cc"], 40)]);
    frames.push(event(500, 10, 3, span_end(100, ended(end))));
    frames.push(event(
        600,
        3,
        1,
        span_end(400, End::Analysis(Default::default())),
    ));
    frames.push(event(
        900,
        4,
        1,
        span_end(600, End::Analysis(Default::default())),
    ));
    frames.push(event(
        1000,
        5,
        1,
        span_start(Start::ConnectToInstaller(Default::default())),
    ));
    frames.push(event(
        1000,
        7,
        1,
        span_start(Start::Load(Default::default())),
    ));
    frames.push(event(
        1010,
        7,
        1,
        span_end(10, End::SpanCancelled(Default::default())),
    ));
    frames.push(event(
        1100,
        5,
        1,
        span_end(100, End::ConnectToInstaller(Default::default())),
    ));
    frames.push(event(
        1100,
        6,
        1,
        span_start(Start::InstallEventInfo(buck2_data::InstallEventInfoStart {
            artifact_name: "apk".to_owned(),
            file_path: "output.apk".to_owned(),
        })),
    ));
    frames.push(event(
        2000,
        6,
        1,
        span_end(900, End::InstallEventInfo(Default::default())),
    ));
    frames.push(event(
        2050,
        0,
        0,
        instant(Instant::InstallFinished(buck2_data::InstallFinished {
            duration: Some(dur(3)),
            ..Default::default()
        })),
    ));
    let entries = [
        Entry::GenericEntry(buck2_data::critical_path_entry2::GenericEntry {
            kind: "startup".to_owned(),
        }),
        Entry::Analysis(Default::default()),
        Entry::ActionExecution(Default::default()),
        Entry::FinalMaterialization(Default::default()),
        Entry::Waiting(Default::default()),
    ];
    frames.push(event(
        2051,
        0,
        0,
        instant(Instant::BuildGraphInfo(
            buck2_data::BuildGraphExecutionInfo {
                backend_name: Some("longest-path-graph".to_owned()),
                critical_path2: entries
                    .into_iter()
                    .enumerate()
                    .map(|(i, entry)| buck2_data::CriticalPathEntry2 {
                        entry: Some(entry),
                        span_ids: if i == 2 { vec![10] } else { vec![] },
                        duration: Some(dur(if i == 4 { 0 } else { 25 })),
                        start_offset_ns: Some(i as u64 * 25_000),
                        was_reused: Some(i == 4),
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            },
        )),
    ));
    frames.push(event(
        2060,
        0,
        0,
        instant(Instant::Snapshot(Box::new(buck2_data::Snapshot {
            buck2_rss: Some(1100),
            buck2_max_rss: 9000,
            malloc_bytes_active: Some(600),
            buck2_user_cpu_us: 30,
            buck2_system_cpu_us: 5,
            re_download_bytes: 200,
            ..Default::default()
        }))),
    ));
    frames.push(event(
        2100,
        1,
        0,
        span_end(
            2000,
            End::Command(buck2_data::CommandEnd {
                // Retired scalar defaults false even on a successful install.
                is_success: false,
                data: Some(buck2_data::command_end::Data::Install(
                    buck2_data::InstallCommandEnd {
                        unresolved_target_patterns: vec![buck2_data::TargetPattern {
                            value: "fb4a".to_owned(),
                        }],
                    },
                )),
                ..Default::default()
            }),
        ),
    ));
    frames.push(command_result(
        buck2_cli_proto::command_result::Result::InstallResponse(Default::default()),
    ));
    let path = dir.join("command_profile_events.pb");
    std::fs::write(&path, frames.concat()).expect("test fixture dir must be writable");
    path
}

/// Which `buck2 test` command [`test_command_log`] writes the log of.
#[derive(Clone, Copy, Debug, Default)]
pub struct TestCommand {
    /// The command also built: two actions come before its tests, one that ran here and
    /// one that the action cache served.
    pub actions: bool,
    /// The log also holds tests that are torn: a test process that starts and never ends
    /// though a result is told of its test case, an end of one that never started, one
    /// whose end gives a negative duration, one that was cancelled, and a test listing
    /// that ends as a test process does.
    pub torn: bool,
}

/// The first test target of [`test_command_log`], as the log names it for its tests.
pub const TEST_ALPHA: &str = "cell//demo:alpha_test";
/// The second test target of [`test_command_log`].
pub const TEST_BETA: &str = "cell//demo:beta_test";

/// The log of a `buck2 test` command of 100 s that tests two targets.
///
/// `alpha_test` is listed, from 10 s to 20 s, and then run by three processes. The first
/// runs the one test case `Alpha.fails` from 30 s to 46 s, after 4 s of waiting for a slot,
/// and fails: exit code 1. The second runs a bundle of three test cases from 31 s to 61 s,
/// after 9 s of waiting: `Alpha.passes` passes, `Alpha.skipped` is skipped and nothing is
/// said of `Alpha.silent`, and a result that is of the whole process, `main`, comes after
/// them. The third runs `Alpha.fails` again, from 70 s to 80 s, and it passes. `beta_test`
/// has one process, on a remote worker, from 32 s to 45 s: `Beta.only` passes, and a result
/// is told of `Beta.gone`, which no process ran. The processes' own commands run for 10 s,
/// 20 s, 8 s and 8 s, at most three of them at once, and the test cases for 25 s by the test
/// framework's own report.
///
/// Buck's critical path has three entries of tests: the listing and the bundle, each by its
/// span, and the process of `beta_test`, which names no span.
pub fn test_command_log(dir: &Path, case: TestCommand) -> PathBuf {
    test_command_log_without(dir, case, Without::default())
}

/// What [`test_command_log_without`] leaves out of the log of [`test_command_log`].
#[derive(Clone, Copy, Debug, Default)]
pub struct Without {
    /// The critical path that buck2 reports.
    pub reported_path: bool,
    /// The report of the command of each listing and of each process.
    pub reports: bool,
}

/// The log of [`test_command_log`], less what `without` says.
pub fn test_command_log_without(dir: &Path, case: TestCommand, without: Without) -> PathBuf {
    use buck2_data::critical_path_entry2::Entry;
    use buck2_data::executor_stage_start::Stage;
    use buck2_data::instant_event::Data as Instant;
    use buck2_data::local_stage::Stage as L;
    use buck2_data::re_stage::Stage as R;
    use buck2_data::span_end_event::Data as End;
    use buck2_data::span_start_event::Data as Start;

    const S: i64 = 1_000_000;
    let label = |name: &str| buck2_data::ConfiguredTargetLabel {
        label: Some(buck2_data::TargetLabel {
            package: "cell//demo".to_owned(),
            name: name.to_owned(),
        }),
        // not the configuration of the actions
        configuration: Some(buck2_data::Configuration {
            full_name: "cfg:tests".to_owned(),
        }),
        ..Default::default()
    };
    let suite = |target: &str, names: &[&str]| buck2_data::TestSuite {
        suite_name: format!("cell//demo:{target}"),
        test_names: names.iter().map(|name| (*name).to_owned()).collect(),
        target_label: Some(label(target)),
    };
    let stage = |stage| Start::ExecutorStage(buck2_data::ExecutorStageStart { stage: Some(stage) });
    let local = |stage| Stage::Local(buck2_data::LocalStage { stage: Some(stage) });
    let execute = |argv: &[&str]| {
        local(L::Execute(buck2_data::LocalExecute {
            command: Some(buck2_data::LocalCommand {
                argv: argv.iter().map(|arg| (*arg).to_owned()).collect(),
                ..Default::default()
            }),
        }))
    };
    // the report of a test's command, with what a test process printed: a command that
    // executed for longer took more memory, 1 MiB for each second
    let report = |argv: &[&str], exec_us: i64, exit: i32| {
        let mut report = local_success(argv, exec_us);
        if let Some(details) = &mut report.details {
            details.signed_exit_code = Some(exit);
            details.cmd_stdout = "printed by the test".to_owned();
            details.cmd_stderr = "warned by the test".to_owned();
            if let Some(metadata) = &mut details.metadata {
                metadata.execution_stats = Some(buck2_data::CommandExecutionStats {
                    cpu_instructions_user: Some(7_000),
                    cpu_instructions_kernel: Some(500),
                    memory_peak: Some((exec_us / S) as u64 * (1 << 20)),
                    ..Default::default()
                });
            }
        }
        if exit != 0 {
            report.status = Some(buck2_data::command_execution::Status::Failure(
                Default::default(),
            ));
        }
        report
    };
    let said = |name: String, status: buck2_data::TestStatus, took: Option<i64>| {
        instant(Instant::TestResult(buck2_data::TestResult {
            name,
            status: status as i32,
            duration: took.map(dur),
            details: "what the test case printed".to_owned(),
            ..Default::default()
        }))
    };
    let of = |target: &str, case: &str| format!("{target} - {case}");
    let run_end = |report| {
        End::TestRun(Box::new(buck2_data::TestRunEnd {
            command_report: (!without.reports).then_some(report),
            ..Default::default()
        }))
    };
    let staged = || End::ExecutorStage(Default::default());

    let mut frames = vec![header(&["buck2", "test", TEST_ALPHA, TEST_BETA])];
    let mut put =
        |at: i64, span: u64, parent: u64, data| frames.push(event(at, span, parent, data));
    put(
        100,
        1,
        0,
        span_start(Start::Command(buck2_data::CommandStart {
            data: Some(buck2_data::command_start::Data::Test(Default::default())),
            ..Default::default()
        })),
    );
    if case.actions {
        put(S, 10, 1, span_start(action_start(1, "cxx_compile")));
        put(2 * S, 11, 1, span_start(action_start(2, "cxx_link")));
        let cached = buck2_data::ActionExecutionEnd {
            output_size: 4096,
            ..action_end(2, None, 3, Vec::new())
        };
        put(2 * S + S / 2, 11, 1, span_end(S / 2, ended(cached)));
        // the compile took more memory than every test process but one
        let mut compiled = local_success(&["clang"], 3 * S);
        if let Some(metadata) = compiled.details.as_mut().and_then(|d| d.metadata.as_mut()) {
            metadata.execution_stats = Some(buck2_data::CommandExecutionStats {
                memory_peak: Some(16 << 20),
                ..Default::default()
            });
        }
        let ran = action_end(1, None, 1, vec![compiled]);
        put(5 * S, 10, 1, span_end(4 * S, ended(ran)));
    }
    put(
        6 * S,
        0,
        0,
        instant(Instant::TestDiscovery(buck2_data::TestDiscovery {
            data: Some(buck2_data::test_discovery::Data::Session(
                buck2_data::TestSessionInfo {
                    info: "https://example.com/tests/7".to_owned(),
                    test_session_id: Some("7".to_owned()),
                },
            )),
        })),
    );

    // the listing of alpha_test
    put(
        10 * S,
        20,
        0,
        span_start(Start::TestDiscovery(buck2_data::TestDiscoveryStart {
            suite_name: TEST_ALPHA.to_owned(),
            target_label: Some(label("alpha_test")),
        })),
    );
    put(
        12 * S,
        21,
        20,
        span_start(stage(execute(&["alpha_test", "--list"]))),
    );
    put(19 * S, 21, 20, span_end(7 * S, staged()));
    put(
        20 * S,
        20,
        0,
        span_end(
            10 * S,
            End::TestDiscovery(Box::new(buck2_data::TestDiscoveryEnd {
                suite_name: TEST_ALPHA.to_owned(),
                command_report: (!without.reports)
                    .then(|| report(&["alpha_test", "--list"], 7 * S, 0)),
                target_label: Some(label("alpha_test")),
                ..Default::default()
            })),
        ),
    );
    let found = [
        "Alpha.fails",
        "Alpha.passes",
        "Alpha.skipped",
        "Alpha.silent",
    ];
    put(
        20 * S + 100,
        0,
        0,
        instant(Instant::TestDiscovery(buck2_data::TestDiscovery {
            data: Some(buck2_data::test_discovery::Data::Tests(suite(
                "alpha_test",
                &found,
            ))),
        })),
    );
    let listed = buck2_data::TestStatus::ListingSuccess;
    put(
        20 * S + 200,
        0,
        0,
        said(TEST_ALPHA.to_owned(), listed, Some(7 * S)),
    );

    // the three processes that start first, and the stages of each
    let run_start = |target: &str, names: &[&str]| {
        span_start(Start::TestRun(buck2_data::TestRunStart {
            suite: Some(suite(target, names)),
        }))
    };
    put(30 * S, 30, 0, run_start("alpha_test", &["Alpha.fails"]));
    put(
        30 * S,
        31,
        30,
        span_start(stage(local(L::Queued(Default::default())))),
    );
    put(
        31 * S,
        40,
        0,
        run_start(
            "alpha_test",
            &["Alpha.passes", "Alpha.skipped", "Alpha.silent"],
        ),
    );
    put(
        31 * S,
        41,
        40,
        span_start(stage(local(L::Queued(Default::default())))),
    );
    put(32 * S, 50, 0, run_start("beta_test", &["Beta.only"]));
    put(
        32 * S,
        51,
        50,
        span_start(stage(Stage::Re(buck2_data::ReStage {
            stage: Some(R::Queue(Default::default())),
        }))),
    );
    put(34 * S, 31, 30, span_end(4 * S, staged()));
    put(
        34 * S,
        32,
        30,
        span_start(stage(local(L::MaterializeInputs(Default::default())))),
    );
    put(35 * S, 32, 30, span_end(S, staged()));
    put(
        35 * S,
        33,
        30,
        span_start(stage(execute(&["alpha_test", "Alpha.fails"]))),
    );
    put(36 * S, 51, 50, span_end(4 * S, staged()));
    put(
        36 * S,
        52,
        50,
        span_start(stage(Stage::Re(buck2_data::ReStage {
            stage: Some(R::Execute(Default::default())),
        }))),
    );
    put(40 * S, 41, 40, span_end(9 * S, staged()));
    put(
        40 * S,
        42,
        40,
        span_start(stage(execute(&["alpha_test", "the bundle"]))),
    );
    put(44 * S, 52, 50, span_end(8 * S, staged()));
    put(45 * S, 33, 30, span_end(10 * S, staged()));
    let remote = buck2_data::CommandExecution {
        details: Some(buck2_data::CommandExecutionDetails {
            signed_exit_code: Some(0),
            command_kind: Some(buck2_data::CommandExecutionKind {
                command: Some(buck2_data::command_execution_kind::Command::RemoteCommand(
                    buck2_data::RemoteCommand {
                        action_digest: "beta:1".to_owned(),
                        cache_hit_type: buck2_data::RemoteCommandOrigin::Executed as i32,
                        ..Default::default()
                    },
                )),
            }),
            metadata: Some(buck2_data::CommandExecutionMetadata {
                wall_time: Some(dur(8 * S)),
                execution_time: Some(dur(8 * S)),
                ..Default::default()
            }),
            ..Default::default()
        }),
        status: Some(buck2_data::command_execution::Status::Success(
            Default::default(),
        )),
        ..Default::default()
    };
    put(45 * S, 50, 0, span_end(13 * S, run_end(remote)));
    let passed = buck2_data::TestStatus::Pass;
    put(
        45 * S + 300,
        0,
        0,
        said(of(TEST_BETA, "Beta.only"), passed, Some(6 * S)),
    );
    let omitted = buck2_data::TestStatus::Omitted;
    put(
        45 * S + 400,
        0,
        0,
        said(of(TEST_BETA, "Beta.gone"), omitted, None),
    );
    put(
        46 * S,
        30,
        0,
        span_end(
            16 * S,
            run_end(report(&["alpha_test", "Alpha.fails"], 10 * S, 1)),
        ),
    );
    let failed = buck2_data::TestStatus::Fail;
    put(
        46 * S + 500,
        0,
        0,
        said(of(TEST_ALPHA, "Alpha.fails"), failed, Some(9 * S)),
    );
    put(60 * S, 42, 40, span_end(20 * S, staged()));
    put(
        61 * S,
        40,
        0,
        span_end(
            30 * S,
            run_end(report(&["alpha_test", "the bundle"], 20 * S, 0)),
        ),
    );
    put(
        61 * S + 200,
        0,
        0,
        said(of(TEST_ALPHA, "Alpha.passes"), passed, Some(3 * S)),
    );
    let skipped = buck2_data::TestStatus::Skip;
    put(
        61 * S + 300,
        0,
        0,
        said(of(TEST_ALPHA, "Alpha.skipped"), skipped, None),
    );
    put(
        61 * S + 400,
        0,
        0,
        said(of(TEST_ALPHA, "main"), passed, Some(20 * S)),
    );

    // the test case that failed is run again, by a later process
    put(70 * S, 60, 0, run_start("alpha_test", &["Alpha.fails"]));
    put(
        71 * S,
        61,
        60,
        span_start(stage(execute(&["alpha_test", "Alpha.fails"]))),
    );
    put(79 * S, 61, 60, span_end(8 * S, staged()));
    put(
        80 * S,
        60,
        0,
        span_end(
            10 * S,
            run_end(report(&["alpha_test", "Alpha.fails"], 8 * S, 0)),
        ),
    );
    put(
        80 * S + 400,
        0,
        0,
        said(of(TEST_ALPHA, "Alpha.fails"), passed, Some(7 * S)),
    );

    if case.torn {
        put(
            81 * S,
            70,
            0,
            run_start("alpha_test", &["Alpha.never_ends"]),
        );
        put(
            81 * S + 500,
            0,
            0,
            said(of(TEST_ALPHA, "Alpha.never_ends"), passed, Some(S)),
        );
        let no_report = || run_end(Default::default());
        put(82 * S, 71, 0, span_end(S, no_report()));
        put(83 * S, 72, 0, run_start("alpha_test", &["Alpha.backwards"]));
        put(84 * S, 72, 0, span_end(-5, no_report()));
        put(85 * S, 73, 0, run_start("alpha_test", &["Alpha.cancelled"]));
        // a stage of the cancelled process ends after the process was cancelled
        put(
            85 * S + 1,
            75,
            73,
            span_start(stage(execute(&["alpha_test"]))),
        );
        put(
            86 * S,
            73,
            0,
            span_end(S, End::SpanCancelled(Default::default())),
        );
        put(86 * S + 1, 75, 73, span_end(S, staged()));
        put(
            87 * S,
            74,
            0,
            span_start(Start::TestDiscovery(buck2_data::TestDiscoveryStart {
                suite_name: TEST_ALPHA.to_owned(),
                target_label: Some(label("alpha_test")),
            })),
        );
        put(88 * S, 74, 0, span_end(S, no_report()));
    }

    put(
        90 * S,
        0,
        0,
        instant(Instant::EndOfTestResults(buck2_data::EndOfTestResults {
            exit_code: 32,
        })),
    );
    let on_the_path =
        |entry, spans: Vec<u64>, from: i64, took: i64| buck2_data::CriticalPathEntry2 {
            entry: Some(entry),
            span_ids: spans,
            duration: Some(dur(took)),
            start_offset_ns: Some((from * 1_000) as u64),
            ..Default::default()
        };
    let execution = |target: &str| {
        Entry::TestExecution(buck2_data::critical_path_entry2::TestExecution {
            suite: target.to_owned(),
            ..Default::default()
        })
    };
    if !without.reported_path {
        put(
            91 * S,
            0,
            0,
            instant(Instant::BuildGraphInfo(
                buck2_data::BuildGraphExecutionInfo {
                    backend_name: Some("longest-path-graph".to_owned()),
                    critical_path2: vec![
                        on_the_path(
                            Entry::TestListing(buck2_data::critical_path_entry2::TestListing {
                                suite: TEST_ALPHA.to_owned(),
                                ..Default::default()
                            }),
                            vec![20],
                            10 * S,
                            10 * S,
                        ),
                        on_the_path(execution(TEST_ALPHA), vec![40], 31 * S, 30 * S),
                        on_the_path(execution(TEST_BETA), Vec::new(), 32 * S, 13 * S),
                    ],
                    ..Default::default()
                },
            )),
        );
    }
    put(
        100 * S,
        1,
        0,
        span_end(
            100 * S - 100,
            End::Command(buck2_data::CommandEnd {
                build_result: Some(buck2_data::BuildResult {
                    build_completed: true,
                }),
                data: Some(buck2_data::command_end::Data::Test(
                    buck2_data::TestCommandEnd {
                        unresolved_target_patterns: [TEST_ALPHA, TEST_BETA]
                            .into_iter()
                            .map(|pattern| buck2_data::TargetPattern {
                                value: pattern.to_owned(),
                            })
                            .collect(),
                    },
                )),
                ..Default::default()
            }),
        ),
    );
    frames.push(command_result(
        buck2_cli_proto::command_result::Result::TestResponse(buck2_cli_proto::TestResponse {
            executor_exit_code: 32,
            ..Default::default()
        }),
    ));
    let path = dir.join(format!(
        "test_command{}{}{}{}_events.pb",
        if case.actions { "_built" } else { "" },
        if case.torn { "_torn" } else { "" },
        if without.reported_path {
            "_no_path"
        } else {
            ""
        },
        if without.reports { "_no_reports" } else { "" },
    ));
    std::fs::write(&path, frames.concat()).expect("test fixture dir must be writable");
    path
}

/// The digests of the commands of [`memory_pressure_log`] that buck2 held back before they
/// started, froze, killed to run again, and killed for good.
pub const HELD: &str = "held:1";
pub const FROZEN: &str = "frozen:1";
pub const RETRIED: &str = "retried:1";
pub const KILLED: &str = "killed:1";

/// The log of a `buck2 test` command of 100 s that ran short of memory, with what buck2's
/// memory-pressure scheduler recorded: its decisions about commands, and readings of memory.
/// The log takes each of them in 70 ms after the time that the scheduler gives it.
///
/// Two actions, both run here:
/// - `t1` lasts from 1 s to 21 s. It prepares its inputs until 3 s, is let go to start at
///   11 s and runs until 20 s: it was held back for 8 s.
/// - `t2` lasts from 2 s to 32 s and runs from 4 s to 30 s. It is frozen at 10 s and runs
///   on at 22 s: of the 26 s of its run it was held for 12 s.
///
/// Five test processes of `alpha_test`, of one test case each, which passes:
/// - `Alpha.retried`, from 40 s to 90 s, runs from 42 s to 50 s. It is killed at 49.8 s,
///   while buck2 and what it ran have 48 GiB in use, and started again at 70 s. It then runs
///   until 88 s. The run of 8 s is discarded, and the process is held for 20.2 s.
/// - `Alpha.killed`, from 41 s to 60 s, runs from 43 s to 55 s and is killed at 55 s. The
///   log does not say that it started again.
/// - `Alpha.alone`, from 44 s to 52 s: the scheduler decides nothing about it.
/// - `Alpha.twin`, twice, with one command: from 61 s to 75 s and from 63 s to 77 s. A
///   decision at 64 s names their command, and so fits both.
///
/// Two more decisions are about no row: one, at 20 s, names a command that the log does not
/// have, and one names the command of `t1` at 95 s, long after it ended. One event, at
/// 80 s, is of a kind that this reader does not know, and one, at 12 s, is of another
/// command, though it names the command of `t1`. Three readings, at 5 s, 50.5 s and
/// 95.5 s, have 10 GiB, 40 GiB and 20 GiB in use.
pub fn memory_pressure_log(dir: &Path) -> PathBuf {
    use buck2_data::ResourceControlEventKind as Kind;
    use buck2_data::executor_stage_start::Stage;
    use buck2_data::instant_event::Data as Instant;
    use buck2_data::local_stage::Stage as L;
    use buck2_data::span_end_event::Data as End;
    use buck2_data::span_start_event::Data as Start;

    const S: i64 = 1_000_000;
    const GIB: u64 = 1 << 30;
    let stage = |stage| {
        span_start(Start::ExecutorStage(buck2_data::ExecutorStageStart {
            stage: Some(Stage::Local(buck2_data::LocalStage { stage: Some(stage) })),
        }))
    };
    let execute = || stage(L::Execute(Default::default()));
    let staged = |took: i64| span_end(took, End::ExecutorStage(Default::default()));
    // the report of a command that ran here, with the digest that the scheduler names
    let report = |digest: &str, exec_us: i64| {
        use buck2_data::command_execution_kind::Command;
        let mut report = local_success(&["run", digest], exec_us);
        let kind = report
            .details
            .as_mut()
            .and_then(|d| d.command_kind.as_mut());
        if let Some(Command::LocalCommand(local)) = kind.and_then(|kind| kind.command.as_mut()) {
            local.action_digest = digest.to_owned();
        }
        report
    };
    // an event of the scheduler: what it decided at `at` about the command `digest`, or a
    // reading where it names no command, with the memory that everything had in use
    let said = |run: &str, kind: i32, digest: Option<&str>, at: i64, all: u64| {
        let about = buck2_data::ResourceControlEvent {
            uuid: run.to_owned(),
            kind,
            time_event_generated: Some(ts(at)),
            time_collected: Some(ts(at - 900)),
            allprocs_memory_current: all * GIB,
            // a quarter of it is file cache
            allprocs_page_cache: all * GIB / 4,
            allprocs_memory_pressure: 72,
            actions_running_count: 5,
            actions_suspended_count: 2,
            action_kind: digest.map(|_| "TEST".to_owned()),
            action_digest: digest.map(str::to_owned),
            action_cgroup_memory_current: digest.map(|_| 3 * GIB),
            action_cgroup_memory_peak: digest.map(|_| 4 * GIB),
            metadata: [("hostname".to_owned(), "a-build-machine".to_owned())].into(),
            tags: vec!["suspension:enabled".to_owned()],
            ..Default::default()
        };
        let about = instant(Instant::ResourceControlEvent(Box::new(about)));
        (at + 70_000, event(at + 70_000, 0, 0, about))
    };
    let decided = |kind: Kind, digest: &str, at: i64, all: u64| {
        said(RUN_ID, kind as i32, Some(digest), at, all)
    };
    let label = buck2_data::ConfiguredTargetLabel {
        label: Some(buck2_data::TargetLabel {
            package: "cell//demo".to_owned(),
            name: "alpha_test".to_owned(),
        }),
        configuration: Some(buck2_data::Configuration {
            full_name: "cfg:tests".to_owned(),
        }),
        ..Default::default()
    };

    // each record with the time that the log took it in
    let mut records: Vec<(i64, Vec<u8>)> = Vec::new();
    let mut put = |at: i64, span: u64, parent: u64, data| {
        records.push((at, event(at, span, parent, data)));
    };
    put(
        100,
        1,
        0,
        span_start(Start::Command(buck2_data::CommandStart {
            data: Some(buck2_data::command_start::Data::Test(Default::default())),
            ..Default::default()
        })),
    );

    put(S, 10, 1, span_start(action_start(1, "cxx_compile")));
    put(S, 12, 10, stage(L::MaterializeInputs(Default::default())));
    put(3 * S, 12, 10, staged(2 * S));
    put(11 * S, 13, 10, execute());
    put(20 * S, 13, 10, staged(9 * S));
    let ran = action_end(1, None, 1, vec![report(HELD, 9 * S)]);
    put(21 * S, 10, 1, span_end(20 * S, ended(ran)));

    put(2 * S, 11, 1, span_start(action_start(2, "cxx_link")));
    put(4 * S, 14, 11, execute());
    put(30 * S, 14, 11, staged(26 * S));
    let ran = action_end(2, None, 1, vec![report(FROZEN, 26 * S)]);
    put(32 * S, 11, 1, span_end(30 * S, ended(ran)));

    // a test process of one test case, from `from` to `to`, with the runs of its command
    let mut process =
        |span: u64, case: &str, digest: &str, from: i64, to: i64, runs: &[(i64, i64)]| {
            let suite = buck2_data::TestSuite {
                suite_name: TEST_ALPHA.to_owned(),
                test_names: vec![case.to_owned()],
                target_label: Some(label.clone()),
            };
            let start = Start::TestRun(buck2_data::TestRunStart { suite: Some(suite) });
            put(from, span, 0, span_start(start));
            let mut last = 0;
            for (run, (start, end)) in runs.iter().enumerate() {
                put(*start, span + 1 + run as u64, span, execute());
                put(*end, span + 1 + run as u64, span, staged(end - start));
                last = end - start;
            }
            let end = End::TestRun(Box::new(buck2_data::TestRunEnd {
                command_report: Some(report(digest, last)),
                ..Default::default()
            }));
            put(to, span, 0, span_end(to - from, end));
            let result = buck2_data::TestResult {
                name: format!("{TEST_ALPHA} - {case}"),
                status: buck2_data::TestStatus::Pass as i32,
                duration: Some(dur(last)),
                ..Default::default()
            };
            put(to + 100, 0, 0, instant(Instant::TestResult(result)));
        };
    let twice = [(42 * S, 50 * S), (70 * S, 88 * S)];
    process(30, "Alpha.retried", RETRIED, 40 * S, 90 * S, &twice);
    process(
        40,
        "Alpha.killed",
        KILLED,
        41 * S,
        60 * S,
        &[(43 * S, 55 * S)],
    );
    process(
        50,
        "Alpha.alone",
        "alone:1",
        44 * S,
        52 * S,
        &[(44 * S, 52 * S)],
    );
    process(
        60,
        "Alpha.twin",
        "twin:1",
        61 * S,
        75 * S,
        &[(62 * S, 74 * S)],
    );
    process(
        62,
        "Alpha.twin",
        "twin:1",
        63 * S,
        77 * S,
        &[(64 * S + S / 2, 76 * S)],
    );
    put(
        96 * S,
        0,
        0,
        instant(Instant::EndOfTestResults(buck2_data::EndOfTestResults {
            exit_code: 0,
        })),
    );
    put(
        100 * S,
        1,
        0,
        span_end(
            100 * S - 100,
            End::Command(buck2_data::CommandEnd {
                build_result: Some(buck2_data::BuildResult {
                    build_completed: true,
                }),
                data: Some(buck2_data::command_end::Data::Test(Default::default())),
                ..Default::default()
            }),
        ),
    );

    records.extend([
        said(RUN_ID, Kind::Scheduled as i32, None, 5 * S, 10),
        decided(Kind::SuspendFreeze, FROZEN, 10 * S, 30),
        decided(Kind::WakeDelayedStart, HELD, 11 * S, 30),
        said(
            "another-command",
            Kind::WakeDelayedStart as i32,
            Some(HELD),
            12 * S,
            99,
        ),
        decided(Kind::WakeDelayedStart, "nothing:1", 20 * S, 30),
        decided(Kind::WakeUnfreeze, FROZEN, 22 * S, 30),
        decided(Kind::SuspendKill, RETRIED, 50 * S - S / 5, 48),
        said(RUN_ID, Kind::Scheduled as i32, None, 50 * S + S / 2, 40),
        decided(Kind::SuspendKill, KILLED, 55 * S, 30),
        decided(Kind::WakeDelayedStart, "twin:1", 64 * S, 30),
        decided(Kind::WakeRetry, RETRIED, 70 * S, 30),
        said(RUN_ID, 77, Some(HELD), 80 * S, 30),
        decided(Kind::WakeDelayedStart, HELD, 95 * S, 30),
        said(RUN_ID, Kind::Scheduled as i32, None, 95 * S + S / 2, 20),
    ]);
    // as a log holds them: in the order of the times at which it took them in
    records.sort_by_key(|(at, _)| *at);

    let mut frames = vec![header(&["buck2", "test", TEST_ALPHA])];
    frames.extend(records.into_iter().map(|(_, record)| record));
    frames.push(command_result(
        buck2_cli_proto::command_result::Result::TestResponse(Default::default()),
    ));
    let path = dir.join("memory_pressure_events.pb");
    std::fs::write(&path, frames.concat()).expect("test fixture dir must be writable");
    path
}

/// Which command [`command_steps_log`] writes the log of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandSteps {
    /// A `buck2 cquery` of 240 s that ran no action and no test. It waited 238.85 s for the
    /// command [`OTHER_COMMAND`] to let go of the daemon, and then built the universe of
    /// its query for 0.4 s. It took the daemon's gate in 1.2 ms, with no other command to
    /// wait for there, and its sync of the file watcher lasted 0.7 ms.
    Waited,
    /// A `buck2 install` of 45 s. It waited 10 s for the command `build`, synced the file
    /// watcher for 2 s, ran two actions (`t1` from 13 s to 17 s, `t2` from 17 s to 22 s),
    /// made the links to its outputs, connected to the installer on port 4242, and sent
    /// `app.apk` to it for 16 s and `app.txt` for half a millisecond.
    Installed,
    /// A log of 20 s with the steps that the other two have none of, which no one command
    /// has together: a sync of the file watcher, the local resources of
    /// `cell//demo:alpha_test` set up for 5 s, a BXL script that then ensured its
    /// artifacts, the local resources released, and a second sync of the file watcher that
    /// was cancelled.
    SetUp,
    /// A `buck2 bxl` of 30 s that built what its script asked for. It waited a second for
    /// the work of the last command to stop, synced the file watcher for a tenth of a
    /// second, took the file changes into its graph for 3 s, ran its script, of which the
    /// log has the function `main`, as Buck2 writes it, from 5 s to 8 s, and then built and
    /// fetched what the script asked for until 28 s:
    /// three actions (`t1` from 9 s to 15 s, `t2` from 9.5 s to 20 s, `t3` from 15 s to
    /// 27 s), of which two are there at a time.
    Scripted,
}

/// The command that the command of [`command_steps_log`] waited for.
pub const OTHER_COMMAND: &str = "99999999-8888-7777-6666-555555555555";

/// The log of a command with steps of its own: waits for another command, a sync of the
/// file watcher, the steps of an install. See [`CommandSteps`] for what each holds.
pub fn command_steps_log(dir: &Path, case: CommandSteps) -> PathBuf {
    use buck2_cli_proto::command_result::Result as R;
    use buck2_data::command_start::Data as Command;
    use buck2_data::executor_stage_start::Stage;
    use buck2_data::local_stage::Stage as L;
    use buck2_data::span_end_event::Data as End;
    use buck2_data::span_start_event::Data as Start;

    const S: i64 = 1_000_000;
    // each record with the time that the log took it in
    let mut records: Vec<(i64, Vec<u8>)> = Vec::new();
    // a span under the span `parent`, from `from` to `to`: the command's own span is 1
    let mut span = |parent: u64, id: u64, from: i64, to: i64, start: Start, end: End| {
        records.push((from, event(from, id, parent, span_start(start))));
        records.push((to, event(to, id, parent, span_end(to - from, end))));
    };
    let wait = |name: Option<&str>| {
        Start::ExclusiveCommandWait(buck2_data::ExclusiveCommandWaitStart {
            command_name: name.map(str::to_owned),
        })
    };
    let waited = || End::ExclusiveCommandWait(Default::default());
    let watch = || Start::FileWatcher(Default::default());
    let watched = || End::FileWatcher(Default::default());
    // the stage of an action whose command is executing on the build machine
    let executing = || {
        let stage = Stage::Local(buck2_data::LocalStage {
            stage: Some(L::Execute(Default::default())),
        });
        let stage = Start::ExecutorStage(buck2_data::ExecutorStageStart { stage: Some(stage) });
        (stage, End::ExecutorStage(Default::default()))
    };
    let (name, kind, took, response) = match case {
        CommandSteps::Waited => {
            span(1, 2, 17_841, 19_059, wait(None), waited());
            span(1, 3, 30_988, 31_713, watch(), watched());
            let blocked = buck2_data::DiceBlockConcurrentCommandStart {
                current_active_trace_id: OTHER_COMMAND.to_owned(),
                cmd_args: "build cell//demo:app".to_owned(),
            };
            let blocked = Start::DiceBlockConcurrentCommand(blocked);
            let unblocked = End::DiceBlockConcurrentCommand(Default::default());
            span(1, 4, 87_168, 238_938_132, blocked, unblocked);
            let universe = Start::CqueryUniverseBuild(Default::default());
            let built = End::CqueryUniverseBuild(Default::default());
            span(1, 5, 239 * S, 239 * S + 400_000, universe, built);
            (
                "cquery",
                Command::Cquery(Default::default()),
                240 * S,
                R::CqueryResponse(Default::default()),
            )
        }
        CommandSteps::Installed => {
            span(1, 2, S / 5, 10 * S + S / 5, wait(Some("build")), waited());
            span(1, 3, 10 * S + S / 2, 12 * S + S / 2, watch(), watched());
            for (n, category, from, to) in [
                (1, "cxx_compile", 13 * S, 17 * S),
                (2, "cxx_link", 17 * S, 22 * S),
            ] {
                let id = 20 + u64::from(n);
                // Its command ran from a quarter of a second after the action started. The
                // log has the end of that before the end of the action.
                let (stage, staged) = executing();
                span(id, id + 10, from + S / 4, to, stage, staged);
                let ran = action_end(n, None, 1, vec![local_success(&["run"], to - from)]);
                span(1, id, from, to, action_start(n, category), ended(ran));
            }
            let link = Start::CreateOutputSymlinks(Default::default());
            let linked = End::CreateOutputSymlinks(Default::default());
            span(1, 4, 22 * S, 22 * S + S / 2, link, linked);
            let connect =
                Start::ConnectToInstaller(buck2_data::ConnectToInstallerStart { tcp_port: 4242 });
            let connected = End::ConnectToInstaller(Default::default());
            span(1, 5, 23 * S, 24 * S, connect, connected);
            let send = |artifact: &str| {
                Start::InstallEventInfo(buck2_data::InstallEventInfoStart {
                    artifact_name: artifact.to_owned(),
                    file_path: format!("out/cell/demo/{artifact}"),
                })
            };
            let sent = || End::InstallEventInfo(Default::default());
            span(1, 6, 24 * S, 40 * S, send("app.apk"), sent());
            span(1, 7, 40 * S, 40 * S + 500, send("app.txt"), sent());
            (
                "install",
                Command::Install(Default::default()),
                45 * S,
                R::InstallResponse(Default::default()),
            )
        }
        CommandSteps::Scripted => {
            let stopped = End::DiceCleanup(Default::default());
            let cleanup = Start::DiceCleanup(Default::default());
            span(1, 2, S / 5, S + S / 5, cleanup, stopped);
            span(1, 3, S + S / 2, S + S * 6 / 10, watch(), watched());
            let update = Start::DiceStateUpdate(Default::default());
            let updated = End::DiceStateUpdate(Default::default());
            span(1, 4, S + S * 6 / 10, 4 * S + S * 6 / 10, update, updated);
            let script = Start::BxlExecution(buck2_data::BxlExecutionStart {
                name: "main".to_owned(),
            });
            let ran = End::BxlExecution(Default::default());
            span(1, 5, 5 * S, 8 * S, script, ran);
            let ensure = Start::BxlEnsureArtifacts(Default::default());
            let ensured = End::BxlEnsureArtifacts(Default::default());
            span(1, 6, 8 * S, 28 * S, ensure, ensured);
            for (n, category, from, to) in [
                (1, "cxx_compile", 9 * S, 15 * S),
                (2, "cxx_compile", 9 * S + S / 2, 20 * S),
                (3, "cxx_link", 15 * S, 27 * S),
            ] {
                let id = 20 + u64::from(n);
                let (stage, staged) = executing();
                span(id, id + 10, from + S / 4, to, stage, staged);
                let ran = action_end(n, None, 1, vec![local_success(&["run"], to - from)]);
                span(1, id, from, to, action_start(n, category), ended(ran));
            }
            (
                "bxl",
                Command::Bxl(Default::default()),
                30 * S,
                R::BxlResponse(Default::default()),
            )
        }
        CommandSteps::SetUp => {
            span(1, 2, S / 2, S + S / 2, watch(), watched());
            let target = buck2_data::ConfiguredTargetLabel {
                label: Some(buck2_data::TargetLabel {
                    package: "cell//demo".to_owned(),
                    name: "alpha_test".to_owned(),
                }),
                ..Default::default()
            };
            let set_up = Start::LocalResources(buck2_data::SetupLocalResourcesStart {
                target_label: Some(target),
            });
            span(
                1,
                3,
                2 * S,
                7 * S,
                set_up,
                End::LocalResources(Default::default()),
            );
            let script = Start::BxlExecution(buck2_data::BxlExecutionStart {
                name: "main".to_owned(),
            });
            span(
                1,
                4,
                8 * S,
                9 * S,
                script,
                End::BxlExecution(Default::default()),
            );
            let ensure = Start::BxlEnsureArtifacts(Default::default());
            let ensured = End::BxlEnsureArtifacts(Default::default());
            span(1, 5, 9 * S, 10 * S, ensure, ensured);
            let release = Start::ReleaseLocalResources(Default::default());
            let released = End::ReleaseLocalResources(Default::default());
            span(1, 6, 12 * S, 13 * S, release, released);
            let cancelled = End::SpanCancelled(Default::default());
            span(1, 7, 14 * S, 15 * S, watch(), cancelled);
            (
                "test",
                Command::Test(Default::default()),
                20 * S,
                R::TestResponse(Default::default()),
            )
        }
    };
    let command = Start::Command(buck2_data::CommandStart {
        data: Some(kind),
        ..Default::default()
    });
    records.push((100, event(100, 1, 0, span_start(command))));
    let end = span_end(took - 100, End::Command(Default::default()));
    records.push((took, event(took, 1, 0, end)));
    // as a log holds them: in the order of the times at which it took them in
    records.sort_by_key(|(at, _)| *at);

    let mut frames = vec![header(&["buck2", name, "cell//demo:app"])];
    frames.extend(records.into_iter().map(|(_, record)| record));
    frames.push(command_result(response));
    let path = dir.join(format!("command_steps_{case:?}.pb"));
    std::fs::write(&path, frames.concat()).expect("test fixture dir must be writable");
    path
}

/// A log of every kind that the functions of this file write, each in a directory of its
/// own under `dir`, with the name of the function that wrote it: for a test that is to
/// hold for whatever a conversion is of.
#[cfg(test)]
pub(crate) fn every_kind_of_log(dir: &Path) -> Vec<(&'static str, PathBuf)> {
    let mut made = 0;
    let mut room = || {
        made += 1;
        let room = dir.join(format!("log-{made}"));
        std::fs::create_dir_all(&room).expect("should make a directory for a log");
        room
    };
    let start = Start {
        args: &["buck2", "build", "//demo:lib"],
        working_dir: "/repo",
        at: std::time::UNIX_EPOCH + std::time::Duration::from_secs(T0 as u64),
        user: Some("someone"),
    };
    let id = "8f1c0e2a-4b77-4a2c-9e31-2d5f0a6c1b83";
    let named = |room: PathBuf| room.join(format!("20261120-090000_build_{id}_events.pb"));
    let only_started = named(room());
    invocation_only_log(&only_started, id, &start);
    let finished = named(room());
    let end = End {
        succeeded: true,
        bytes: 4096,
    };
    finished_log(&finished, id, &start, &end);
    let whole = demo_log(&room(), Some(1), true, true);
    // a log whose records were written anew, with its last record lost
    let torn = demo_log(&room(), Some(1), true, true);
    rewrite(&torn, |records| {
        records.pop();
    });
    let nonfinal = DemoOpts {
        footer: Some(FooterSpec {
            nonfinal: true,
            ..FooterSpec::exact(1, true)
        }),
        define_tset: true,
        with_result: true,
        with_start_stamp: true,
        with_command_end: true,
    };
    let mut logs = vec![
        (
            "command_only_log",
            command_only_log(&room(), CommandOnlyResult::Success, true),
        ),
        ("invocation_only_log", only_started),
        ("finished_log", finished),
        ("demo_log", demo_log(&room(), None, false, true)),
        (
            "demo_log_opts",
            demo_log_opts(&room(), Some(9), true, true, false),
        ),
        ("demo_log_with", demo_log_with(&room(), nonfinal)),
        ("zstd_copy", zstd_copy(&whole, true)),
        ("rewrite", torn),
        ("activity_log", activity_log(&room(), false)),
        ("activity_log", activity_log(&room(), true)),
        ("cache_hit_log", cache_hit_log(&room())),
        ("local_cache_stage_log", local_cache_stage_log(&room())),
        ("cache_stage_log", cache_stage_log(&room(), true)),
        (
            "cached_execution_log",
            cached_execution_log(&room(), 2, true, false),
        ),
        (
            "wait_state_log",
            wait_state_log(&room(), WaitStateCase::RemoteRetry),
        ),
        ("reorder_log", reorder_log(&room())),
        ("many_actions_log", many_actions_log(&room())),
        ("cyclic_log", cyclic_log(&room())),
        ("many_tsets_log", many_tsets_log(&room())),
        (
            "torn_log_with_start_stamp",
            torn_log_with_start_stamp(&room(), 1),
        ),
        ("command_profile_log", command_profile_log(&room())),
        (
            "test_command_log_without",
            test_command_log_without(
                &room(),
                TestCommand::default(),
                Without {
                    reported_path: true,
                    reports: true,
                },
            ),
        ),
        (
            "test_command_log",
            test_command_log(
                &room(),
                TestCommand {
                    actions: true,
                    torn: true,
                },
            ),
        ),
        (
            "test_command_log",
            test_command_log(&room(), TestCommand::default()),
        ),
        ("memory_pressure_log", memory_pressure_log(&room())),
        (
            "command_steps_log",
            command_steps_log(&room(), CommandSteps::Installed),
        ),
    ];
    logs.extend(
        [
            StructureCase::Complete,
            StructureCase::NoTouch,
            StructureCase::MissingChunk,
            StructureCase::AliasCycle,
            StructureCase::Incomplete,
            StructureCase::ContradictoryDefinition,
            StructureCase::InputsOmitted,
        ]
        .map(|case| ("structural_log", structural_log(&room(), case))),
    );
    logs
}
