/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

#[test]
fn interrupted_finish_event_is_a_final_interrupted_build_finished() {
    let event = interrupted_finish_event(None);
    assert!(event.last_message);
    assert!(matches!(
        event.id.as_ref().and_then(|id| id.id.as_ref()),
        Some(build_event_id::Id::BuildFinished(_))
    ));
    match event.payload {
        Some(build_event::Payload::Finished(finished)) => {
            assert!(!finished.overall_success);
            let exit = finished.exit_code.expect("exit code");
            assert_eq!((exit.name.as_str(), exit.code), ("INTERRUPTED", 8));
        }
        other => panic!("unexpected payload {other:?}"),
    }
}
use std::io::Read;

use flate2::read::GzDecoder;

use super::*;

// BuildBuddy's key for who may read an invocation (https://www.buildbuddy.io/docs/guide-metadata/).
const BUILDBUDDY_VISIBILITY_KEY: &str = "VISIBILITY";

fn trace_event(data: buck2_data::buck_event::Data) -> buck2_data::BuckEvent {
    buck2_data::BuckEvent {
        timestamp: Some(Timestamp {
            seconds: 1,
            nanos: 0,
        }),
        trace_id: "aaaaaaaa-aaaa-4aaa-aaaa-aaaaaaaaaaaa".to_owned(),
        span_id: 1,
        parent_id: 0,
        data: Some(data),
    }
}

fn trace_event_at(
    span_id: u64,
    parent_id: u64,
    micros: i64,
    data: buck2_data::buck_event::Data,
) -> buck2_data::BuckEvent {
    buck2_data::BuckEvent {
        timestamp: Some(Timestamp {
            seconds: 1 + micros / 1_000_000,
            nanos: ((micros % 1_000_000) * 1_000) as i32,
        }),
        trace_id: "aaaaaaaa-aaaa-4aaa-aaaa-aaaaaaaaaaaa".to_owned(),
        span_id,
        parent_id,
        data: Some(data),
    }
}

fn decode_profile_from_logs(logs: &bep::BuildToolLogs) -> serde_json::Value {
    let profile_contents = logs
        .log
        .iter()
        .find(|log| log.name == COMMAND_PROFILE_NAME)
        .and_then(|log| log.file.as_ref())
        .unwrap_or_else(|| panic!("expected {COMMAND_PROFILE_NAME}"));
    let profile_contents = match profile_contents {
        bep::file::File::Contents(contents) => contents,
        other => panic!("expected inline command profile, got {other:?}"),
    };
    let mut decoder = GzDecoder::new(profile_contents.as_slice());
    let mut profile = String::new();
    decoder
        .read_to_string(&mut profile)
        .expect("valid gzip profile");
    assert!(profile.contains("\"traceEvents\":[\n"));
    serde_json::from_str(&profile).expect("valid profile json")
}

fn progress_payload(events: &[bep::BuildEvent]) -> &bep::Progress {
    events
        .iter()
        .find_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::Progress(progress)) => Some(progress),
            _ => None,
        })
        .expect("progress event")
}

fn progress_payloads(events: &[bep::BuildEvent]) -> Vec<&bep::Progress> {
    events
        .iter()
        .filter_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::Progress(progress)) => Some(progress),
            _ => None,
        })
        .collect()
}

fn configured_target() -> buck2_data::ConfiguredTargetLabel {
    configured_target_with_package("pkg", "main", "cfg")
}

fn configured_target_with_package(
    package: &str,
    name: &str,
    configuration: &str,
) -> buck2_data::ConfiguredTargetLabel {
    buck2_data::ConfiguredTargetLabel {
        label: Some(buck2_data::TargetLabel {
            package: package.to_owned(),
            name: name.to_owned(),
        }),
        configuration: Some(buck2_data::Configuration {
            full_name: configuration.to_owned(),
        }),
        execution_configuration: None,
    }
}

fn struct_string_field<'a>(details: &'a Struct, field: &str) -> Option<&'a str> {
    match details.fields.get(field)?.kind.as_ref()? {
        value::Kind::StringValue(value) => Some(value.as_str()),
        _ => None,
    }
}

fn struct_number_field(details: &Struct, field: &str) -> Option<f64> {
    match details.fields.get(field)?.kind.as_ref()? {
        value::Kind::NumberValue(value) => Some(*value),
        _ => None,
    }
}

fn command_line_from_event(event: &bep::BuildEvent) -> &cl::CommandLine {
    match event.payload.as_ref() {
        Some(build_event::Payload::StructuredCommandLine(command_line)) => command_line,
        _ => panic!("expected structured command line"),
    }
}

fn chunk_values(command_line: &cl::CommandLine, section_label: &str) -> Vec<String> {
    command_line
        .sections
        .iter()
        .find_map(|section| {
            if section.section_label != section_label {
                return None;
            }
            match section.section_type.as_ref() {
                Some(cl::command_line_section::SectionType::ChunkList(chunks)) => {
                    Some(chunks.chunk.clone())
                }
                _ => None,
            }
        })
        .unwrap_or_default()
}

fn option_values(command_line: &cl::CommandLine, section_label: &str) -> Vec<String> {
    command_line
        .sections
        .iter()
        .find_map(|section| {
            if section.section_label != section_label {
                return None;
            }
            match section.section_type.as_ref() {
                Some(cl::command_line_section::SectionType::OptionList(options)) => Some(
                    options
                        .option
                        .iter()
                        .map(|option| option.combined_form.clone())
                        .collect::<Vec<_>>(),
                ),
                _ => None,
            }
        })
        .unwrap_or_default()
}

#[test]
fn command_start_emits_started_and_metadata() {
    let mut converter = BazelEventConverter::default();
    let event = trace_event(buck2_data::buck_event::Data::SpanStart(
        buck2_data::SpanStartEvent {
            data: Some(buck2_data::span_start_event::Data::Command(
                buck2_data::CommandStart {
                    cli_args: vec![
                        "buck2".to_owned(),
                        "build".to_owned(),
                        "--remote-cache=grpc://cache.example.com".to_owned(),
                        "//:main".to_owned(),
                    ],
                    metadata: IntentionallyStdHashMap::from([
                        ("username".to_owned(), "alice".to_owned()),
                        ("hostname".to_owned(), "workstation".to_owned()),
                    ]),
                    data: Some(buck2_data::command_start::Data::Build(
                        buck2_data::BuildCommandStart {},
                    )),
                    ..Default::default()
                },
            )),
        },
    ));

    let events = converter.convert(1, &event);
    let Some(build_event::Payload::Started(started)) = events[0].payload.as_ref() else {
        panic!("expected build started event");
    };
    assert_eq!(started.start_time_millis, 1_000);
    assert_eq!(started.server_pid, i64::from(std::process::id()));
    assert_eq!(started.host, "workstation");
    assert_eq!(started.user, "alice");
    assert!(
        events[0]
            .children
            .iter()
            .any(|child| child == &progress_id(0))
    );
    assert!(
        events[0]
            .children
            .iter()
            .any(|child| { child == &pattern_expanded_id(vec!["//:main".to_owned()]) })
    );
    assert!(
        events[0]
            .children
            .iter()
            .any(|child| { child == &structured_command_line_id(TOOL_COMMAND_LINE_LABEL) })
    );
    assert!(
        events[0]
            .children
            .iter()
            .any(|child| { child == &convenience_symlinks_identified_id() })
    );
    assert!(events.iter().any(|event| matches!(
        event.payload,
        Some(build_event::Payload::StructuredCommandLine(_))
    )));
    let tool = events
        .iter()
        .find_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::StructuredCommandLine(command_line))
                if event.id.as_ref()
                    == Some(&structured_command_line_id(TOOL_COMMAND_LINE_LABEL)) =>
            {
                Some(command_line)
            }
            _ => None,
        })
        .expect("tool structured command line");
    assert!(tool.command_line_label.is_empty());
    assert!(tool.sections.is_empty());
    let canonical = events
        .iter()
        .find_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::StructuredCommandLine(command_line))
                if command_line.command_line_label == CANONICAL_COMMAND_LINE_LABEL =>
            {
                Some(command_line)
            }
            _ => None,
        })
        .expect("canonical structured command line");
    let options = canonical
        .sections
        .iter()
        .flat_map(|section| match section.section_type.as_ref() {
            Some(cl::command_line_section::SectionType::OptionList(options)) => {
                options.option.as_slice()
            }
            _ => &[],
        })
        .collect::<Vec<_>>();
    assert!(options.iter().any(|option| {
        option.option_name == "remote_cache" && option.option_value == "grpc://cache.example.com"
    }));
    assert!(options.iter().any(|option| {
        option.option_name == "client_env" && option.option_value == "USER=alice"
    }));
    assert!(
        events
            .iter()
            .any(|event| matches!(event.payload, Some(build_event::Payload::OptionsParsed(_))))
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event.payload, Some(build_event::Payload::Configuration(_))))
    );
    let build_metadata = events
        .iter()
        .find_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::BuildMetadata(metadata)) => Some(metadata),
            _ => None,
        })
        .expect("build metadata");
    assert_eq!(
        build_metadata
            .metadata
            .get(BUILDBUDDY_VISIBILITY_KEY)
            .map(String::as_str),
        None,
        "VISIBILITY is the user's to set, as with Bazel's --build_metadata"
    );
    assert_eq!(
        build_metadata.metadata.get("USER").map(String::as_str),
        Some("alice")
    );
    assert_eq!(
        build_metadata.metadata.get("HOST").map(String::as_str),
        Some("workstation")
    );
    let workspace_status = events
        .iter()
        .find_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::WorkspaceStatus(status)) => Some(status),
            _ => None,
        })
        .expect("workspace status");
    let workspace_item = |key: &str| {
        workspace_status
            .item
            .iter()
            .find(|item| item.key == key)
            .map(|item| item.value.as_str())
    };
    assert_eq!(workspace_item("BUILD_TIMESTAMP"), Some("1"));
    assert_eq!(
        workspace_item("FORMATTED_DATE"),
        Some("1970 Jan 01 00 00 01 Thu")
    );

    let any = encode_bep_event(&events[0]);
    assert_eq!(any.type_url, BEP_EVENT_TYPE_URL);
    let decoded = bep::BuildEvent::decode(any.value.as_slice()).expect("valid BEP event");
    assert!(matches!(
        decoded.payload,
        Some(build_event::Payload::Started(_))
    ));
}

#[test]
fn pre_command_startup_events_wait_for_command_context() {
    let mut converter = BazelEventConverter::default();
    let startup_events = converter.convert(
        1,
        &trace_event(buck2_data::buck_event::Data::Instant(
            buck2_data::InstantEvent {
                data: Some(buck2_data::instant_event::Data::StructuredError(
                    buck2_data::StructuredError {
                        payload: "early soft error".to_owned(),
                        ..Default::default()
                    },
                )),
            },
        )),
    );
    assert!(startup_events.is_empty());

    let command_events = converter.convert(
        2,
        &trace_event(buck2_data::buck_event::Data::SpanStart(
            buck2_data::SpanStartEvent {
                data: Some(buck2_data::span_start_event::Data::Command(
                    buck2_data::CommandStart {
                        cli_args: vec![
                            "buck2".to_owned(),
                            "build".to_owned(),
                            "//:main".to_owned(),
                        ],
                        data: Some(buck2_data::command_start::Data::Build(
                            buck2_data::BuildCommandStart {},
                        )),
                        ..Default::default()
                    },
                )),
            },
        )),
    );

    let started = command_events
        .iter()
        .find_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::Started(started)) => Some(started),
            _ => None,
        })
        .expect("started event");
    assert_eq!(started.command, "build");
    assert!(command_events.iter().any(|event| matches!(
        event.payload.as_ref(),
        Some(build_event::Payload::Progress(progress))
            if progress.stderr == "early soft error"
    )));
    let original = command_events
        .iter()
        .find(|event| {
            event.id.as_ref() == Some(&structured_command_line_id(ORIGINAL_COMMAND_LINE_LABEL))
        })
        .map(command_line_from_event)
        .expect("original command line");
    assert_eq!(chunk_values(original, "command"), vec!["build"]);
}

#[test]
fn console_message_progress_uses_stderr() {
    let mut converter = BazelEventConverter::default();
    let events = converter.convert(
        1,
        &trace_event(buck2_data::buck_event::Data::Instant(
            buck2_data::InstantEvent {
                data: Some(buck2_data::instant_event::Data::ConsoleMessage(
                    buck2_data::ConsoleMessage {
                        message: "stderr chunk".to_owned(),
                    },
                )),
            },
        )),
    );

    let progress = progress_payload(&events);
    assert_eq!(progress.stdout, "");
    assert_eq!(progress.stderr, "stderr chunk");
}

#[test]
fn streaming_output_progress_uses_stdout() {
    let mut converter = BazelEventConverter::default();
    let events = converter.convert(
        1,
        &trace_event(buck2_data::buck_event::Data::Instant(
            buck2_data::InstantEvent {
                data: Some(buck2_data::instant_event::Data::StreamingOutput(
                    buck2_data::StdoutStreamingOutput {
                        message: "stdout chunk".to_owned(),
                    },
                )),
            },
        )),
    );

    let progress = progress_payload(&events);
    assert_eq!(progress.stdout, "stdout chunk");
    assert_eq!(progress.stderr, "");
}

#[test]
fn normal_build_progress_uses_stderr() {
    let mut converter = BazelEventConverter::default();
    let mut events = Vec::new();

    events.extend(converter.convert(
        1,
        &trace_event_at(
            1,
            0,
            0,
            buck2_data::buck_event::Data::SpanStart(buck2_data::SpanStartEvent {
                data: Some(buck2_data::span_start_event::Data::Command(
                    buck2_data::CommandStart {
                        cli_args: vec![
                            "buck2".to_owned(),
                            "build".to_owned(),
                            "//:main".to_owned(),
                        ],
                        data: Some(buck2_data::command_start::Data::Build(
                            buck2_data::BuildCommandStart {},
                        )),
                        ..Default::default()
                    },
                )),
            }),
        ),
    ));
    events.extend(converter.convert(
        2,
        &trace_event_at(
            2,
            1,
            1_000,
            buck2_data::buck_event::Data::SpanStart(buck2_data::SpanStartEvent {
                data: Some(buck2_data::span_start_event::Data::Load(
                    buck2_data::LoadBuildFileStart {
                        module_id: "root//pkg:BUCK".to_owned(),
                        cell: "root".to_owned(),
                    },
                )),
            }),
        ),
    ));
    events.extend(converter.convert(
        3,
        &trace_event_at(
            2,
            1,
            2_000,
            buck2_data::buck_event::Data::SpanEnd(buck2_data::SpanEndEvent {
                data: Some(buck2_data::span_end_event::Data::Load(
                    buck2_data::LoadBuildFileEnd {
                        module_id: "root//pkg:BUCK".to_owned(),
                        cell: "root".to_owned(),
                        target_count: Some(3),
                        ..Default::default()
                    },
                )),
                ..Default::default()
            }),
        ),
    ));
    events.extend(converter.convert(
        4,
        &trace_event_at(
            3,
            1,
            3_000,
            buck2_data::buck_event::Data::SpanStart(buck2_data::SpanStartEvent {
                data: Some(buck2_data::span_start_event::Data::Analysis(
                    buck2_data::AnalysisStart {
                        target: Some(buck2_data::analysis_start::Target::StandardTarget(
                            configured_target(),
                        )),
                        rule: "genrule".to_owned(),
                    },
                )),
            }),
        ),
    ));
    events.extend(converter.convert(
        5,
        &trace_event_at(
            3,
            1,
            4_000,
            buck2_data::buck_event::Data::SpanEnd(buck2_data::SpanEndEvent {
                data: Some(buck2_data::span_end_event::Data::Analysis(
                    buck2_data::AnalysisEnd {
                        target: Some(buck2_data::analysis_end::Target::StandardTarget(
                            configured_target(),
                        )),
                        rule: "genrule".to_owned(),
                        declared_actions: Some(2),
                        declared_artifacts: Some(4),
                        ..Default::default()
                    },
                )),
                ..Default::default()
            }),
        ),
    ));
    events.extend(converter.convert(
        6,
        &trace_event_at(
            4,
            1,
            5_000,
            buck2_data::buck_event::Data::SpanStart(buck2_data::SpanStartEvent {
                data: Some(buck2_data::span_start_event::Data::ActionExecution(
                    buck2_data::ActionExecutionStart {
                        kind: buck2_data::ActionKind::Run as i32,
                        name: Some(buck2_data::ActionName {
                            category: "genrule".to_owned(),
                            identifier: "main".to_owned(),
                        }),
                        ..Default::default()
                    },
                )),
            }),
        ),
    ));
    events.extend(converter.convert(
        7,
        &trace_event_at(
            4,
            1,
            6_000,
            buck2_data::buck_event::Data::SpanEnd(buck2_data::SpanEndEvent {
                data: Some(buck2_data::span_end_event::Data::ActionExecution(Box::new(
                    buck2_data::ActionExecutionEnd {
                        kind: buck2_data::ActionKind::Run as i32,
                        name: Some(buck2_data::ActionName {
                            category: "genrule".to_owned(),
                            identifier: "main".to_owned(),
                        }),
                        execution_kind: buck2_data::ActionExecutionKind::Local as i32,
                        ..Default::default()
                    },
                ))),
                ..Default::default()
            }),
        ),
    ));

    let progress = progress_payloads(&events);
    assert!(
        progress
            .iter()
            .any(|progress| progress.stderr.contains("Command: build."))
    );
    assert!(progress.iter().any(|progress| {
        progress
            .stderr
            .contains("Build ID:  aaaaaaaa-aaaa-4aaa-aaaa-aaaaaaaaaaaa")
    }));
    assert!(
        progress
            .iter()
            .any(|progress| progress.stderr.contains("Time elapsed: 0.0s"))
    );
    assert!(progress.iter().any(|progress| {
        progress
            .stderr
            .contains("Loading targets.     Remaining     1/1")
    }));
    assert!(progress.iter().any(|progress| {
        progress
            .stderr
            .contains("Analyzing targets.   Remaining     1/1")
    }));
    assert!(progress.iter().any(|progress| {
        progress
            .stderr
            .contains("Executing actions.   Remaining     1/1")
    }));
    assert!(
        progress
            .iter()
            .any(|progress| { progress.stderr.contains("2 actions, 4 artifacts declared") })
    );
    assert!(
        progress
            .iter()
            .any(|progress| progress.stderr.contains("Finished 1 local"))
    );
    assert!(progress.iter().all(|progress| progress.stdout.is_empty()));
    assert!(progress.iter().skip(1).any(|progress| {
        progress.stderr.starts_with("[")
            && progress.stderr.contains(BES_PROGRESS_CLEAR_FROM_CURSOR)
    }));
}

#[test]
fn progress_includes_network_session_and_snapshot_bytes() {
    let mut converter = BazelEventConverter::default();
    let mut events = Vec::new();

    events.extend(converter.convert(
        1,
        &trace_event_at(
            1,
            0,
            0,
            buck2_data::buck_event::Data::SpanStart(buck2_data::SpanStartEvent {
                data: Some(buck2_data::span_start_event::Data::Command(
                    buck2_data::CommandStart {
                        data: Some(buck2_data::command_start::Data::Build(
                            buck2_data::BuildCommandStart {},
                        )),
                        ..Default::default()
                    },
                )),
            }),
        ),
    ));
    events.extend(converter.convert(
        2,
        &trace_event_at(
            1,
            0,
            1_000,
            buck2_data::buck_event::Data::Instant(buck2_data::InstantEvent {
                data: Some(buck2_data::instant_event::Data::ReSession(
                    buck2_data::RemoteExecutionSessionCreated {
                        session_id: "reSessionID-123".to_owned(),
                        ..Default::default()
                    },
                )),
            }),
        ),
    ));
    events.extend(converter.convert(
        3,
        &trace_event_at(
            1,
            0,
            1_000_000,
            buck2_data::buck_event::Data::Instant(buck2_data::InstantEvent {
                data: Some(buck2_data::instant_event::Data::Snapshot(Box::new(
                    buck2_data::Snapshot {
                        re_upload_bytes: 1_024,
                        re_download_bytes: 2_048,
                        ..Default::default()
                    },
                ))),
            }),
        ),
    ));
    events.extend(converter.convert(
        4,
        &trace_event_at(
            1,
            0,
            2_100_000,
            buck2_data::buck_event::Data::Instant(buck2_data::InstantEvent {
                data: Some(buck2_data::instant_event::Data::Snapshot(Box::new(
                    buck2_data::Snapshot {
                        re_upload_bytes: 1_024 + 18 * 1024 * 1024,
                        re_download_bytes: 2_048 + 77 * 1024 * 1024,
                        ..Default::default()
                    },
                ))),
            }),
        ),
    ));

    let rendered = progress_payloads(&events)
        .iter()
        .map(|progress| progress.stderr.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(rendered.contains("Network: Up:"));
    assert!(rendered.contains("18MiB"));
    assert!(rendered.contains("Down:"));
    assert!(rendered.contains("77MiB"));
    assert!(rendered.contains("(reSessionID-123)"));
}

/// A build of two targets, one whose action succeeds and is then tested and one whose
/// action fails, converted with the given `[bes] upload_successful_action_events`.
fn convert_build_with_successful_and_failed_actions(
    upload_successful_action_events: bool,
) -> Vec<bep::BuildEvent> {
    let mut converter = BazelEventConverter::new_with_options(
        std::iter::empty::<(String, String)>(),
        upload_successful_action_events,
    );
    let passing = configured_target_with_package("pkg", "passing", "cfg");
    let failing = configured_target_with_package("pkg", "failing", "cfg");
    let mut events = Vec::new();

    events.extend(converter.convert(
        1,
        &trace_event(buck2_data::buck_event::Data::SpanStart(
            buck2_data::SpanStartEvent {
                data: Some(buck2_data::span_start_event::Data::Command(
                    buck2_data::CommandStart {
                        data: Some(buck2_data::command_start::Data::Test(
                            buck2_data::TestCommandStart::default(),
                        )),
                        ..Default::default()
                    },
                )),
            },
        )),
    ));
    let mut sequence = 2;
    for target in [&passing, &failing] {
        events.extend(converter.convert(
            sequence,
            &trace_event(buck2_data::buck_event::Data::SpanStart(
                buck2_data::SpanStartEvent {
                    data: Some(buck2_data::span_start_event::Data::Analysis(
                        buck2_data::AnalysisStart {
                            rule: "cxx_binary".to_owned(),
                            target: Some(buck2_data::analysis_start::Target::StandardTarget(
                                target.clone(),
                            )),
                        },
                    )),
                },
            )),
        ));
        events.extend(converter.convert(
            sequence + 1,
            &trace_event(buck2_data::buck_event::Data::SpanEnd(
                buck2_data::SpanEndEvent {
                    data: Some(buck2_data::span_end_event::Data::Analysis(
                        buck2_data::AnalysisEnd {
                            rule: "cxx_binary".to_owned(),
                            target: Some(buck2_data::analysis_end::Target::StandardTarget(
                                target.clone(),
                            )),
                            ..Default::default()
                        },
                    )),
                    ..Default::default()
                },
            )),
        ));
        sequence += 2;
    }
    for (target, failed, stdout, stderr, exit_code) in [
        (&passing, false, "linker stdout", "linker stderr", 0),
        (&failing, true, "compiler stdout", "compile failed", 1),
    ] {
        events.extend(converter.convert(
            sequence,
            &trace_event(buck2_data::buck_event::Data::SpanEnd(
                buck2_data::SpanEndEvent {
                    data: Some(buck2_data::span_end_event::Data::ActionExecution(Box::new(
                        buck2_data::ActionExecutionEnd {
                            key: Some(buck2_data::ActionKey {
                                key: "action-key".to_owned(),
                                owner: Some(buck2_data::action_key::Owner::TargetLabel(
                                    target.clone(),
                                )),
                                ..Default::default()
                            }),
                            kind: buck2_data::ActionKind::Run as i32,
                            name: Some(buck2_data::ActionName {
                                category: "cxx_link".to_owned(),
                                identifier: "main".to_owned(),
                            }),
                            execution_kind: buck2_data::ActionExecutionKind::Remote as i32,
                            failed,
                            outputs: vec![buck2_data::ActionOutput {
                                tiny_digest: "buck-out/main".to_owned(),
                                path: "buck-out/main".to_owned(),
                                digest: "abcd:10".to_owned(),
                                size: 10,
                                is_directory: false,
                            }],
                            commands: vec![buck2_data::CommandExecution {
                                details: Some(buck2_data::CommandExecutionDetails {
                                    signed_exit_code: Some(exit_code),
                                    cmd_stdout: stdout.to_owned(),
                                    cmd_stderr: stderr.to_owned(),
                                    ..Default::default()
                                }),
                                ..Default::default()
                            }],
                            ..Default::default()
                        },
                    ))),
                    ..Default::default()
                },
            )),
        ));
        sequence += 1;
    }
    events.extend(converter.convert(
        sequence,
        &trace_event(buck2_data::buck_event::Data::Instant(
            buck2_data::InstantEvent {
                data: Some(buck2_data::instant_event::Data::TestResult(
                    buck2_data::TestResult {
                        name: "test_passes".to_owned(),
                        status: buck2_data::TestStatus::Pass as i32,
                        target_label: Some(passing.clone()),
                        ..Default::default()
                    },
                )),
            },
        )),
    ));
    events.extend(convert_through_end_of_results(
        &mut converter,
        sequence + 1,
        &trace_event(buck2_data::buck_event::Data::SpanEnd(
            buck2_data::SpanEndEvent {
                data: Some(buck2_data::span_end_event::Data::TestRun(Box::new(
                    buck2_data::TestRunEnd {
                        suite: Some(buck2_data::TestSuite {
                            suite_name: "suite".to_owned(),
                            test_names: vec!["test_passes".to_owned()],
                            target_label: Some(passing),
                            labels: Vec::new(),
                        }),
                        command_report: Some(buck2_data::CommandExecution {
                            details: Some(buck2_data::CommandExecutionDetails {
                                signed_exit_code: Some(0),
                                ..Default::default()
                            }),
                            status: Some(buck2_data::command_execution::Status::Success(
                                buck2_data::command_execution::Success {},
                            )),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                ))),
                ..Default::default()
            },
        )),
    ));
    events.extend(converter.convert(
        sequence + 3,
        &trace_event(buck2_data::buck_event::Data::Record(
            buck2_data::RecordEvent {
                data: Some(buck2_data::record_event::Data::InvocationRecord(Box::new(
                    buck2_data::InvocationRecord {
                        outcome: Some(buck2_data::InvocationOutcome::Failed as i32),
                        ..Default::default()
                    },
                ))),
            },
        )),
    ));
    events
}

fn action_payloads(events: &[bep::BuildEvent]) -> Vec<&bep::ActionExecuted> {
    events
        .iter()
        .filter_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::Action(action)) => Some(action),
            _ => None,
        })
        .collect()
}

fn inline_contents(file: Option<&bep::File>) -> &str {
    match file.and_then(|file| file.file.as_ref()) {
        Some(bep::file::File::Contents(contents)) => {
            std::str::from_utf8(contents).expect("utf8 contents")
        }
        other => panic!("expected inline contents, got {other:?}"),
    }
}

#[test]
fn every_action_is_published_by_default() {
    let events = convert_build_with_successful_and_failed_actions(true);
    let actions = action_payloads(&events);
    assert_eq!(actions.len(), 2);
    assert!(actions.iter().any(|action| action.success));
    assert!(actions.iter().any(|action| !action.success));
}

#[test]
fn only_failed_actions_are_published_without_successful_action_events() {
    let all = convert_build_with_successful_and_failed_actions(true);
    let failed_only = convert_build_with_successful_and_failed_actions(false);

    let actions = action_payloads(&failed_only);
    assert_eq!(actions.len(), 1);
    let failed = actions[0];
    assert!(!failed.success);
    assert_eq!(failed.label, "//pkg:failing");
    assert_eq!(failed.exit_code, 1);
    assert_eq!(inline_contents(failed.stdout.as_ref()), "compiler stdout");
    assert_eq!(inline_contents(failed.stderr.as_ref()), "compile failed");
    assert!(failed.failure_detail.is_some());

    // Every other event is the one a full stream carries, less the successful action's
    // ActionExecuted and the TargetComplete children that name it.
    let successful_action_ids = all
        .iter()
        .filter(|event| {
            matches!(
                event.payload.as_ref(),
                Some(build_event::Payload::Action(action)) if action.success
            )
        })
        .filter_map(|event| event.id.clone())
        .collect::<Vec<_>>();
    assert_eq!(successful_action_ids.len(), 1);
    let expected = all
        .into_iter()
        .filter(|event| {
            !successful_action_ids
                .iter()
                .any(|id| event.id.as_ref() == Some(id))
        })
        .map(|mut event| {
            event
                .children
                .retain(|child| !successful_action_ids.contains(child));
            event
        })
        .collect::<Vec<_>>();
    assert_eq!(failed_only, expected);

    for (payload, wanted) in [
        ("TargetConfigured", 2),
        ("NamedSetOfFiles", 2),
        ("TestResult", 1),
        ("TestSummary", 1),
    ] {
        let count = failed_only
            .iter()
            .filter(|event| {
                matches!(
                    (payload, event.payload.as_ref()),
                    (
                        "TargetConfigured",
                        Some(build_event::Payload::Configured(_))
                    ) | (
                        "NamedSetOfFiles",
                        Some(build_event::Payload::NamedSetOfFiles(_))
                    ) | ("TestResult", Some(build_event::Payload::TestResult(_)))
                        | ("TestSummary", Some(build_event::Payload::TestSummary(_)))
                )
            })
            .count();
        assert!(
            count >= wanted,
            "{payload}: {count} events, wanted {wanted}"
        );
    }
    let passing_completed = failed_only
        .iter()
        .filter_map(|event| {
            match (
                event.id.as_ref().and_then(|id| id.id.as_ref()),
                event.payload.as_ref(),
            ) {
                (
                    Some(build_event_id::Id::TargetCompleted(id)),
                    Some(build_event::Payload::Completed(completed)),
                ) if id.label == "//pkg:passing" => Some(completed),
                _ => None,
            }
        })
        .next_back()
        .expect("TargetComplete for the target whose action succeeded");
    assert!(passing_completed.success);
    assert_eq!(passing_completed.important_output.len(), 1);
    assert_eq!(passing_completed.important_output[0].name, "buck-out/main");
}

#[test]
fn successful_action_upload_filter_keeps_progress() {
    let mut converter =
        BazelEventConverter::new_with_options(std::iter::empty::<(String, String)>(), false);
    let mut events = Vec::new();
    let target = configured_target();
    let key = buck2_data::ActionKey {
        owner: Some(buck2_data::action_key::Owner::TargetLabel(target)),
        key: "action-key".to_owned(),
        ..Default::default()
    };

    events.extend(converter.convert(
        1,
        &trace_event_at(
            1,
            0,
            0,
            buck2_data::buck_event::Data::SpanStart(buck2_data::SpanStartEvent {
                data: Some(buck2_data::span_start_event::Data::Command(
                    buck2_data::CommandStart {
                        data: Some(buck2_data::command_start::Data::Build(
                            buck2_data::BuildCommandStart {},
                        )),
                        ..Default::default()
                    },
                )),
            }),
        ),
    ));
    events.extend(converter.convert(
        2,
        &trace_event_at(
            2,
            1,
            1_000,
            buck2_data::buck_event::Data::SpanStart(buck2_data::SpanStartEvent {
                data: Some(buck2_data::span_start_event::Data::ActionExecution(
                    buck2_data::ActionExecutionStart {
                        key: Some(key.clone()),
                        kind: buck2_data::ActionKind::Run as i32,
                        name: Some(buck2_data::ActionName {
                            category: "genrule".to_owned(),
                            identifier: "main".to_owned(),
                        }),
                    },
                )),
            }),
        ),
    ));
    events.extend(converter.convert(
        3,
        &trace_event_at(
            2,
            1,
            2_000,
            buck2_data::buck_event::Data::SpanEnd(buck2_data::SpanEndEvent {
                data: Some(buck2_data::span_end_event::Data::ActionExecution(Box::new(
                    buck2_data::ActionExecutionEnd {
                        key: Some(key),
                        kind: buck2_data::ActionKind::Run as i32,
                        name: Some(buck2_data::ActionName {
                            category: "genrule".to_owned(),
                            identifier: "main".to_owned(),
                        }),
                        execution_kind: buck2_data::ActionExecutionKind::Remote as i32,
                        ..Default::default()
                    },
                ))),
                ..Default::default()
            }),
        ),
    ));

    assert!(
        !events
            .iter()
            .any(|event| matches!(event.payload, Some(build_event::Payload::Action(_))))
    );
    assert!(
        progress_payloads(&events)
            .iter()
            .any(|progress| progress.stderr.contains("Finished 1 remote"))
    );
}

#[test]
fn active_action_progress_includes_executor_stage() {
    let mut converter = BazelEventConverter::default();
    let mut events = Vec::new();

    events.extend(converter.convert(
        1,
        &trace_event_at(
            1,
            0,
            0,
            buck2_data::buck_event::Data::SpanStart(buck2_data::SpanStartEvent {
                data: Some(buck2_data::span_start_event::Data::Command(
                    buck2_data::CommandStart {
                        data: Some(buck2_data::command_start::Data::Build(
                            buck2_data::BuildCommandStart {},
                        )),
                        ..Default::default()
                    },
                )),
            }),
        ),
    ));

    for i in 0u64..12 {
        let target = configured_target_with_package("pkg", &format!("main{i}"), "cfg");
        events.extend(converter.convert(
            (2 + i) as i64,
            &trace_event_at(
                10 + i,
                1,
                1_000 + i as i64,
                buck2_data::buck_event::Data::SpanStart(buck2_data::SpanStartEvent {
                    data: Some(buck2_data::span_start_event::Data::ActionExecution(
                        buck2_data::ActionExecutionStart {
                            key: Some(buck2_data::ActionKey {
                                key: format!("action-key-{i}"),
                                owner: Some(buck2_data::action_key::Owner::TargetLabel(target)),
                                ..Default::default()
                            }),
                            kind: buck2_data::ActionKind::Run as i32,
                            name: Some(buck2_data::ActionName {
                                category: "rustc".to_owned(),
                                identifier: "metadata [pic]".to_owned(),
                            }),
                        },
                    )),
                }),
            ),
        ));
    }

    events.extend(converter.convert(
        20,
        &trace_event_at(
            100,
            10,
            2_100_000,
            buck2_data::buck_event::Data::SpanStart(buck2_data::SpanStartEvent {
                data: Some(buck2_data::span_start_event::Data::ExecutorStage(
                    buck2_data::ExecutorStageStart {
                        stage: Some(buck2_data::executor_stage_start::Stage::Local(
                            buck2_data::LocalStage {
                                stage: Some(buck2_data::local_stage::Stage::Queued(
                                    buck2_data::LocalQueued {},
                                )),
                            },
                        )),
                    },
                )),
            }),
        ),
    ));

    let rendered = progress_payloads(&events)
        .iter()
        .map(|progress| progress.stderr.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let command_index = rendered.find("Command: build.").expect("command line");
    let separator_index = rendered
        .find(BES_PROGRESS_SEPARATOR)
        .expect("active action separator");
    let action_index = rendered
        .find("//pkg:main0 -- action")
        .expect("active action row");
    assert!(command_index < separator_index);
    assert!(separator_index < action_index);
    assert!(rendered.contains("Time elapsed: 2.1s"));
    assert!(rendered.contains("//pkg:main0 -- action (rustc metadata [pic]) [local_queued] 2.1s"));
    assert!(rendered.contains("... and 2 more currently executing"));
}

#[test]
fn command_line_events_render_as_buck2_in_buildbuddy() {
    let command = buck2_data::CommandStart {
        cli_args: vec![
            "/root/workspace/repo-root/buck-out/buildbuddy-rbe-build/art/gh_facebook_buck2/7703741d4b7244c6/app/buck2/__buck2-bin__/buck2".to_owned(),
            "--isolation-dir".to_owned(),
            "buildbuddy-rbe-selftest".to_owned(),
            "build".to_owned(),
            "--config-file".to_owned(),
            ".buckconfig.local".to_owned(),
            "--remote-only".to_owned(),
            "//:buck2".to_owned(),
        ],
        data: Some(buck2_data::command_start::Data::Build(
            buck2_data::BuildCommandStart {},
        )),
        ..Default::default()
    };

    let original_event = original_structured_command_line_event(&command);
    let original = command_line_from_event(&original_event);
    assert_eq!(chunk_values(original, "executable"), vec!["buck2"]);
    assert_eq!(chunk_values(original, "command"), vec!["build"]);
    assert_eq!(
        option_values(original, "command options"),
        vec![
            "--isolation-dir=buildbuddy-rbe-selftest",
            "--config-file=.buckconfig.local",
            "--remote-only",
        ]
    );
    assert_eq!(chunk_values(original, "residual"), vec!["//:buck2"]);

    let canonical_event =
        canonical_structured_command_line_event(&command, BesRemoteServices::default());
    let canonical = command_line_from_event(&canonical_event);
    let canonical_options = option_values(canonical, "command options");
    assert!(canonical_options.contains(&"--remote-only".to_owned()));
    assert!(!canonical_options.contains(&"--remote-only=//:buck2".to_owned()));
    assert_eq!(chunk_values(canonical, "residue"), vec!["//:buck2"]);

    let options_parsed_event = options_parsed_event(&command);
    let Some(build_event::Payload::OptionsParsed(options_parsed)) =
        options_parsed_event.payload.as_ref()
    else {
        panic!("expected options parsed");
    };
    assert_eq!(
        options_parsed.explicit_cmd_line,
        vec![
            "--isolation-dir=buildbuddy-rbe-selftest",
            "--config-file=.buckconfig.local",
            "--remote-only",
        ]
    );
}

#[test]
fn command_line_events_infer_command_from_argv() {
    let command = buck2_data::CommandStart {
        cli_args: vec![
            "/root/workspace/repo-root/buck-out/buildbuddy-rbe-build/art/gh_facebook_buck2/7703741d4b7244c6/app/buck2/__buck2-bin__/buck2".to_owned(),
            "--isolation-dir".to_owned(),
            "buildbuddy-bes-compare".to_owned(),
            "build".to_owned(),
            "--config-file".to_owned(),
            ".buckconfig.local".to_owned(),
            "--prefer-remote".to_owned(),
            "--".to_owned(),
            "//:main".to_owned(),
        ],
        data: None,
        ..Default::default()
    };

    let mut converter = BazelEventConverter::default();
    let events = converter.convert(
        1,
        &trace_event(buck2_data::buck_event::Data::SpanStart(
            buck2_data::SpanStartEvent {
                data: Some(buck2_data::span_start_event::Data::Command(command.clone())),
            },
        )),
    );

    let started = events
        .iter()
        .find_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::Started(started)) => Some(started),
            _ => None,
        })
        .expect("started event");
    assert_eq!(started.command, "build");
    assert_eq!(command_name(&command), "build");

    let original_event = original_structured_command_line_event(&command);
    let original = command_line_from_event(&original_event);
    assert_eq!(chunk_values(original, "executable"), vec!["buck2"]);
    assert_eq!(chunk_values(original, "command"), vec!["build"]);
    assert_eq!(
        option_values(original, "command options"),
        vec![
            "--isolation-dir=buildbuddy-bes-compare",
            "--config-file=.buckconfig.local",
            "--prefer-remote",
        ]
    );
    assert_eq!(chunk_values(original, "residual"), vec!["//:main"]);

    let options_parsed_event = options_parsed_event(&command);
    let Some(build_event::Payload::OptionsParsed(options_parsed)) =
        options_parsed_event.payload.as_ref()
    else {
        panic!("expected options parsed");
    };
    assert_eq!(
        options_parsed.explicit_cmd_line,
        vec![
            "--isolation-dir=buildbuddy-bes-compare",
            "--config-file=.buckconfig.local",
            "--prefer-remote",
        ]
    );
}

#[test]
fn command_name_inference_skips_startup_option_values() {
    let args = vec![
        "buck2".to_owned(),
        "--isolation-dir".to_owned(),
        "build".to_owned(),
        "test".to_owned(),
        "//:main".to_owned(),
    ];
    assert_eq!(command_name_from_args(&args), Some("test"));

    let args_without_executable = vec!["build".to_owned(), "//:main".to_owned()];
    assert_eq!(
        command_name_from_args(&args_without_executable),
        Some("build")
    );
}

#[test]
fn workspace_status_uses_source_date_epoch_metadata() {
    let event = workspace_status_event_from_metadata(
        Some(&IntentionallyStdHashMap::from([(
            "SOURCE_DATE_EPOCH".to_owned(),
            "42".to_owned(),
        )])),
        Vec::new(),
        Some(1_000),
    );
    let Some(build_event::Payload::WorkspaceStatus(status)) = event.payload.as_ref() else {
        panic!("expected workspace status");
    };
    let workspace_item = |key: &str| {
        status
            .item
            .iter()
            .find(|item| item.key == key)
            .map(|item| item.value.as_str())
    };
    assert_eq!(workspace_item("BUILD_EMBED_LABEL"), Some(""));
    assert_eq!(workspace_item("BUILD_TIMESTAMP"), Some("42"));
    assert_eq!(
        workspace_item("FORMATTED_DATE"),
        Some("1970 Jan 01 00 00 42 Thu")
    );
}

#[test]
fn workspace_status_uses_embed_label_metadata() {
    let event = workspace_status_event_from_metadata(
        Some(&IntentionallyStdHashMap::from([(
            "BUILD_EMBED_LABEL".to_owned(),
            "release-2026".to_owned(),
        )])),
        Vec::new(),
        None,
    );
    let Some(build_event::Payload::WorkspaceStatus(status)) = event.payload.as_ref() else {
        panic!("expected workspace status");
    };
    let embed_label = status
        .item
        .iter()
        .find(|item| item.key == "BUILD_EMBED_LABEL")
        .map(|item| item.value.as_str());
    assert_eq!(embed_label, Some("release-2026"));
}

#[test]
fn options_parsed_reports_tool_tag() {
    let event = options_parsed_event_from_args(
        &[
            "buck2".to_owned(),
            "build".to_owned(),
            "--tool-tag".to_owned(),
            "ci-runner".to_owned(),
            "//:main".to_owned(),
        ],
        "build",
    );
    let Some(build_event::Payload::OptionsParsed(options)) = event.payload.as_ref() else {
        panic!("expected options parsed");
    };

    assert_eq!(options.tool_tag, "ci-runner");
    assert_eq!(options.cmd_line, vec!["--tool-tag=ci-runner"]);
    assert_eq!(options.explicit_cmd_line, vec!["--tool-tag=ci-runner"]);
}

#[test]
fn http_materialization_emits_fetch_event() {
    let mut converter = BazelEventConverter::default();
    let events = converter.convert(
        1,
        &trace_event(buck2_data::buck_event::Data::SpanEnd(
            buck2_data::SpanEndEvent {
                data: Some(buck2_data::span_end_event::Data::Materialization(
                    buck2_data::MaterializationEnd {
                        success: true,
                        method: Some(buck2_data::MaterializationMethod::HttpDownload as i32),
                        url: Some("https://example.test/archive.tar.zst".to_owned()),
                        ..Default::default()
                    },
                )),
                ..Default::default()
            },
        )),
    );

    let fetch_event = events
        .iter()
        .find(|event| matches!(event.payload, Some(build_event::Payload::Fetch(_))))
        .expect("Fetch event");
    let Some(build_event_id::Id::Fetch(fetch_id)) =
        fetch_event.id.as_ref().and_then(|id| id.id.as_ref())
    else {
        panic!("expected Fetch id");
    };
    assert_eq!(fetch_id.url, "https://example.test/archive.tar.zst");
    assert_eq!(
        fetch_id.downloader,
        build_event_id::fetch_id::Downloader::Http as i32
    );
    let Some(build_event::Payload::Fetch(fetch)) = fetch_event.payload.as_ref() else {
        panic!("expected Fetch payload");
    };
    assert!(fetch.success);
}

#[test]
fn cas_materialization_does_not_emit_fetch_event() {
    let mut converter = BazelEventConverter::default();
    let events = converter.convert(
        1,
        &trace_event(buck2_data::buck_event::Data::SpanEnd(
            buck2_data::SpanEndEvent {
                data: Some(buck2_data::span_end_event::Data::Materialization(
                    buck2_data::MaterializationEnd {
                        success: true,
                        method: Some(buck2_data::MaterializationMethod::CasDownload as i32),
                        url: Some("https://example.test/archive.tar.zst".to_owned()),
                        ..Default::default()
                    },
                )),
                ..Default::default()
            },
        )),
    );

    assert!(
        !events
            .iter()
            .any(|event| matches!(event.payload, Some(build_event::Payload::Fetch(_))))
    );
}

#[test]
fn external_resource_fetch_emits_fetch_event() {
    let mut converter = BazelEventConverter::default();
    let events = converter.convert(
        1,
        &trace_event(buck2_data::buck_event::Data::Instant(
            buck2_data::InstantEvent {
                data: Some(buck2_data::instant_event::Data::ExternalResourceFetch(
                    buck2_data::ExternalResourceFetch {
                        url: "https://github.com/example/lib.git".to_owned(),
                        downloader: buck2_data::ExternalResourceDownloader::UnknownDownloader
                            as i32,
                        success: false,
                    },
                )),
            },
        )),
    );

    let fetch_event = events
        .iter()
        .find(|event| matches!(event.payload, Some(build_event::Payload::Fetch(_))))
        .expect("Fetch event");
    let Some(build_event_id::Id::Fetch(fetch_id)) =
        fetch_event.id.as_ref().and_then(|id| id.id.as_ref())
    else {
        panic!("expected Fetch id");
    };
    assert_eq!(fetch_id.url, "https://github.com/example/lib.git");
    assert_eq!(
        fetch_id.downloader,
        build_event_id::fetch_id::Downloader::Unknown as i32
    );
    let Some(build_event::Payload::Fetch(fetch)) = fetch_event.payload.as_ref() else {
        panic!("expected Fetch payload");
    };
    assert!(!fetch.success);
}

#[test]
fn re_log_stream_emits_test_progress_for_tests() {
    let mut converter = BazelEventConverter::default();
    let target = configured_target();
    let events = converter.convert(
        1,
        &trace_event(buck2_data::buck_event::Data::Instant(
            buck2_data::InstantEvent {
                data: Some(buck2_data::instant_event::Data::ReLogStreamAvailable(
                    buck2_data::ReLogStreamAvailable {
                        action_digest: "action-digest".to_owned(),
                        stdout_stream_name: "uploads/test/stdout".to_owned(),
                        stderr_stream_name: "uploads/test/stderr".to_owned(),
                        action_key: Some("//pkg:main test test_case".to_owned()),
                        use_case: "buck2_test".to_owned(),
                        key: Some(buck2_data::ActionKey {
                            owner: Some(buck2_data::action_key::Owner::TestTargetLabel(
                                target.clone(),
                            )),
                            ..Default::default()
                        }),
                    },
                )),
            },
        )),
    );

    let progress = events
        .iter()
        .find(|event| matches!(event.payload, Some(build_event::Payload::TestProgress(_))))
        .expect("TestProgress event");
    let Some(build_event_id::Id::TestProgress(progress_id)) =
        progress.id.as_ref().and_then(|id| id.id.as_ref())
    else {
        panic!("expected TestProgress id");
    };
    assert_eq!(progress_id.label, "//pkg:main");
    assert_eq!(progress_id.configuration.as_ref().unwrap().id, "cfg");
    assert_eq!(progress_id.run, 1);
    assert_eq!(progress_id.shard, 1);
    assert_eq!(progress_id.attempt, 1);
    assert_eq!(progress_id.opaque_count, 1);
    let Some(build_event::Payload::TestProgress(progress)) = progress.payload.as_ref() else {
        panic!("expected TestProgress payload");
    };
    assert_eq!(progress.uri, "uploads/test/stdout");
}

#[test]
fn re_log_stream_ignores_non_test_actions() {
    let mut converter = BazelEventConverter::default();
    let target = configured_target();
    let events = converter.convert(
        1,
        &trace_event(buck2_data::buck_event::Data::Instant(
            buck2_data::InstantEvent {
                data: Some(buck2_data::instant_event::Data::ReLogStreamAvailable(
                    buck2_data::ReLogStreamAvailable {
                        action_digest: "action-digest".to_owned(),
                        stdout_stream_name: "uploads/action/stdout".to_owned(),
                        stderr_stream_name: String::new(),
                        action_key: Some("//pkg:main compile".to_owned()),
                        use_case: "buck2_build".to_owned(),
                        key: Some(buck2_data::ActionKey {
                            owner: Some(buck2_data::action_key::Owner::TargetLabel(target)),
                            ..Default::default()
                        }),
                    },
                )),
            },
        )),
    );

    assert!(
        !events
            .iter()
            .any(|event| matches!(event.payload, Some(build_event::Payload::TestProgress(_))))
    );
}

#[test]
fn run_exec_request_emits_exec_request_constructed() {
    let mut converter = BazelEventConverter::default();
    let events = converter.convert(
        1,
        &trace_event(buck2_data::buck_event::Data::Instant(
            buck2_data::InstantEvent {
                data: Some(buck2_data::instant_event::Data::RunExecRequest(
                    buck2_data::RunExecRequest {
                        working_directory: "/repo".to_owned(),
                        argv: vec!["buck-out/bin/app".to_owned(), "--flag".to_owned()],
                        env: vec![buck2_data::EnvironmentEntry {
                            key: "BUCK_RUN_BUILD_ID".to_owned(),
                            value: "aaaaaaaa-aaaa-4aaa-aaaa-aaaaaaaaaaaa".to_owned(),
                        }],
                        env_to_clear: vec!["BUCK2_WRAPPER".to_owned()],
                        should_exec: true,
                    },
                )),
            },
        )),
    );

    let exec_event = events
        .iter()
        .find(|event| matches!(event.payload, Some(build_event::Payload::ExecRequest(_))))
        .expect("ExecRequestConstructed event");
    assert!(matches!(
        exec_event.id.as_ref().and_then(|id| id.id.as_ref()),
        Some(build_event_id::Id::ExecRequest(_))
    ));
    let Some(build_event::Payload::ExecRequest(exec_request)) = exec_event.payload.as_ref() else {
        panic!("expected ExecRequestConstructed payload");
    };
    assert_eq!(exec_request.working_directory, b"/repo");
    assert_eq!(
        exec_request.argv,
        vec![b"buck-out/bin/app".to_vec(), b"--flag".to_vec()]
    );
    assert_eq!(exec_request.environment_variable.len(), 1);
    assert_eq!(
        exec_request.environment_variable[0].name,
        b"BUCK_RUN_BUILD_ID"
    );
    assert_eq!(
        exec_request.environment_variable[0].value,
        b"aaaaaaaa-aaaa-4aaa-aaaa-aaaaaaaaaaaa"
    );
    assert_eq!(
        exec_request.environment_variable_to_clear,
        vec![b"BUCK2_WRAPPER".to_vec()]
    );
    assert!(exec_request.should_exec);
}

#[test]
fn create_output_symlinks_emits_convenience_symlinks() {
    let mut converter = BazelEventConverter::default();
    let events = converter.convert(
        1,
        &trace_event(buck2_data::buck_event::Data::SpanEnd(
            buck2_data::SpanEndEvent {
                data: Some(buck2_data::span_end_event::Data::CreateOutputSymlinks(
                    buck2_data::CreateOutputSymlinksEnd {
                        symlinks: vec![buck2_data::OutputSymlink {
                            path: "buck-out/unhashed/pkg/app".to_owned(),
                            target: "gen/root/pkg/app".to_owned(),
                        }],
                    },
                )),
                ..Default::default()
            },
        )),
    );

    let event = events
        .iter()
        .find(|event| {
            matches!(
                event.payload,
                Some(build_event::Payload::ConvenienceSymlinksIdentified(_))
            )
        })
        .expect("convenience symlinks event");
    assert!(matches!(
        event.id.as_ref().and_then(|id| id.id.as_ref()),
        Some(build_event_id::Id::ConvenienceSymlinksIdentified(_))
    ));
    let Some(build_event::Payload::ConvenienceSymlinksIdentified(symlinks)) =
        event.payload.as_ref()
    else {
        panic!("expected ConvenienceSymlinksIdentified payload");
    };
    assert_eq!(symlinks.convenience_symlinks.len(), 1);
    let symlink = &symlinks.convenience_symlinks[0];
    assert_eq!(symlink.path, "buck-out/unhashed/pkg/app");
    assert_eq!(
        symlink.action,
        bep::convenience_symlink::Action::Create as i32
    );
    assert_eq!(symlink.target, "gen/root/pkg/app");

    let final_events = converter.convert(
        2,
        &trace_event(buck2_data::buck_event::Data::SpanEnd(
            buck2_data::SpanEndEvent {
                data: Some(buck2_data::span_end_event::Data::Command(
                    buck2_data::CommandEnd {
                        data: Some(buck2_data::command_end::Data::Build(
                            buck2_data::BuildCommandEnd {
                                ..Default::default()
                            },
                        )),
                        is_success: true,
                        build_result: Some(buck2_data::BuildResult {
                            build_completed: true,
                        }),
                    },
                )),
                ..Default::default()
            },
        )),
    );
    assert!(!final_events.iter().any(|event| matches!(
        event.payload,
        Some(build_event::Payload::ConvenienceSymlinksIdentified(_))
    )));
}

#[test]
fn invocation_record_emits_command_context_without_command_start() {
    let mut converter = BazelEventConverter::default();
    let first_events = converter.convert(
        1,
        &trace_event(buck2_data::buck_event::Data::Instant(
            buck2_data::InstantEvent {
                data: Some(buck2_data::instant_event::Data::ConsoleMessage(
                    buck2_data::ConsoleMessage {
                        message: "starting".to_owned(),
                    },
                )),
            },
        )),
    );
    assert!(matches!(
        first_events[0].payload,
        Some(build_event::Payload::Started(_))
    ));

    let final_events = converter.convert(
        2,
        &trace_event(buck2_data::buck_event::Data::Record(
            buck2_data::RecordEvent {
                data: Some(buck2_data::record_event::Data::InvocationRecord(Box::new(
                    buck2_data::InvocationRecord {
                        cli_args: vec![
                            "/root/workspace/repo-root/buck-out/buildbuddy-rbe-build/art/gh_facebook_buck2/7703741d4b7244c6/app/buck2/__buck2-bin__/buck2".to_owned(),
                            "--isolation-dir".to_owned(),
                            "buildbuddy-rbe-selftest".to_owned(),
                            "build".to_owned(),
                            "--config-file".to_owned(),
                            ".buckconfig.local".to_owned(),
                            "--remote-only".to_owned(),
                            "//:buck2".to_owned(),
                        ],
                        command_name: None,
                        metadata: Some(buck2_data::TypedMetadata {
                            strings: IntentionallyStdHashMap::from([
                                ("username".to_owned(), "alice".to_owned()),
                                ("hostname".to_owned(), "workstation".to_owned()),
                                ("CWD".to_owned(), "/repo".to_owned()),
                                ("REPO_ROOT".to_owned(), "/repo".to_owned()),
                                ("GIT_BRANCH".to_owned(), "main".to_owned()),
                                ("GIT_COMMIT".to_owned(), "abc123".to_owned()),
                            ]),
                            ..Default::default()
                        }),
                        parsed_target_patterns: Some(buck2_data::ParsedTargetPatterns {
                            target_patterns: vec![buck2_data::TargetPattern {
                                value: "//:buck2".to_owned(),
                            }],
                        }),
                        outcome: Some(buck2_data::InvocationOutcome::Success as i32),
                        exit_code: Some(0),
                        exit_result_name: Some("SUCCESS".to_owned()),
                        wrapper_start_time: Some(2_000),
                        ..Default::default()
                    },
                ))),
            },
        )),
    );

    assert!(
        !final_events
            .iter()
            .any(|event| matches!(event.payload, Some(build_event::Payload::Aborted(_))))
    );

    let unstructured = final_events
        .iter()
        .find_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::UnstructuredCommandLine(command_line)) => Some(command_line),
            _ => None,
        })
        .expect("unstructured command line");
    assert_eq!(
        unstructured.args.last().map(String::as_str),
        Some("//:buck2")
    );

    let original = final_events
        .iter()
        .find(|event| {
            event.id.as_ref() == Some(&structured_command_line_id(ORIGINAL_COMMAND_LINE_LABEL))
        })
        .map(command_line_from_event)
        .expect("original command line");
    assert_eq!(chunk_values(original, "executable"), vec!["buck2"]);
    assert_eq!(chunk_values(original, "command"), vec!["build"]);
    assert_eq!(
        option_values(original, "command options"),
        vec![
            "--isolation-dir=buildbuddy-rbe-selftest",
            "--config-file=.buckconfig.local",
            "--remote-only",
        ]
    );
    assert_eq!(chunk_values(original, "residual"), vec!["//:buck2"]);

    let canonical = final_events
        .iter()
        .find(|event| {
            event.id.as_ref() == Some(&structured_command_line_id(CANONICAL_COMMAND_LINE_LABEL))
        })
        .map(command_line_from_event)
        .expect("canonical command line");
    assert_eq!(chunk_values(canonical, "command"), vec!["build"]);
    assert_eq!(chunk_values(canonical, "residue"), vec!["//:buck2"]);
    assert!(
        option_values(canonical, "command options").contains(&"--client_env=USER=alice".to_owned())
    );

    let options_parsed = final_events
        .iter()
        .find_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::OptionsParsed(options)) => Some(options),
            _ => None,
        })
        .expect("options parsed");
    assert_eq!(
        options_parsed.explicit_cmd_line,
        vec![
            "--isolation-dir=buildbuddy-rbe-selftest",
            "--config-file=.buckconfig.local",
            "--remote-only",
        ]
    );

    let workspace_status = final_events
        .iter()
        .find_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::WorkspaceStatus(status)) => Some(status),
            _ => None,
        })
        .expect("workspace status");
    let workspace_item = |key: &str| {
        workspace_status
            .item
            .iter()
            .find(|item| item.key == key)
            .map(|item| item.value.as_str())
    };
    assert_eq!(workspace_item("BUILD_USER"), Some("alice"));
    assert_eq!(workspace_item("BUILD_HOST"), Some("workstation"));
    assert_eq!(workspace_item("BUILD_TIMESTAMP"), Some("2"));
    assert_eq!(
        workspace_item("FORMATTED_DATE"),
        Some("1970 Jan 01 00 00 02 Thu")
    );
    assert_eq!(workspace_item("BUILD_WORKING_DIRECTORY"), Some("/repo"));
    assert_eq!(workspace_item("PATTERN"), Some("//:buck2"));

    let build_metadata = final_events
        .iter()
        .find_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::BuildMetadata(metadata)) => Some(metadata),
            _ => None,
        })
        .expect("build metadata");
    assert_eq!(
        build_metadata.metadata.get("USER").map(String::as_str),
        Some("alice")
    );
    assert_eq!(
        build_metadata
            .metadata
            .get("COMMIT_SHA")
            .map(String::as_str),
        Some("abc123")
    );
    assert_eq!(
        build_metadata
            .metadata
            .get("BUCK2_COMMAND")
            .map(String::as_str),
        Some("build")
    );
    assert_eq!(
        build_metadata
            .metadata
            .get(BUILDBUDDY_VISIBILITY_KEY)
            .map(String::as_str),
        None,
        "VISIBILITY is the user's to set, as with Bazel's --build_metadata"
    );
}

#[test]
fn invocation_record_first_event_populates_started_context_and_pattern() {
    let mut converter = BazelEventConverter::default();
    let events = converter.convert(
        1,
        &trace_event(buck2_data::buck_event::Data::Record(
            buck2_data::RecordEvent {
                data: Some(buck2_data::record_event::Data::InvocationRecord(Box::new(
                    buck2_data::InvocationRecord {
                        cli_args: vec![
                            "buck2".to_owned(),
                            "build".to_owned(),
                            "--config-file".to_owned(),
                            ".buckconfig.local".to_owned(),
                            "//:buck2".to_owned(),
                        ],
                        command_name: None,
                        metadata: Some(buck2_data::TypedMetadata {
                            strings: IntentionallyStdHashMap::from([
                                ("username".to_owned(), "alice".to_owned()),
                                ("hostname".to_owned(), "workstation".to_owned()),
                                ("CWD".to_owned(), "/repo/subdir".to_owned()),
                            ]),
                            ..Default::default()
                        }),
                        repo_path: Some("/repo".to_owned()),
                        parsed_target_patterns: Some(buck2_data::ParsedTargetPatterns {
                            target_patterns: vec![buck2_data::TargetPattern {
                                value: "//:buck2".to_owned(),
                            }],
                        }),
                        outcome: Some(buck2_data::InvocationOutcome::Success as i32),
                        exit_code: Some(0),
                        exit_result_name: Some("SUCCESS".to_owned()),
                        ..Default::default()
                    },
                ))),
            },
        )),
    );

    let started = events
        .iter()
        .find_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::Started(started)) => Some((event, started)),
            _ => None,
        })
        .expect("started event");
    assert_eq!(started.1.command, "build");
    assert_eq!(
        started.1.options_description,
        "buck2 build --config-file .buckconfig.local //:buck2"
    );
    assert_eq!(started.1.working_directory, "/repo/subdir");
    assert_eq!(started.1.workspace_directory, "/repo");
    assert_eq!(started.1.host, "workstation");
    assert_eq!(started.1.user, "alice");
    assert!(
        started
            .0
            .children
            .iter()
            .any(|child| child == &pattern_expanded_id(vec!["//:buck2".to_owned()]))
    );
    assert!(events.iter().any(|event| {
        event.id.as_ref() == Some(&pattern_expanded_id(vec!["//:buck2".to_owned()]))
            && matches!(
                event.payload.as_ref(),
                Some(build_event::Payload::Expanded(_))
            )
    }));
    assert!(!events.iter().any(|event| matches!(
        event.payload.as_ref(),
        Some(build_event::Payload::Aborted(_))
    )));
}

#[test]
fn invocation_record_does_not_duplicate_command_start_context() {
    let mut converter = BazelEventConverter::default();
    let start_events = converter.convert(
        1,
        &trace_event(buck2_data::buck_event::Data::SpanStart(
            buck2_data::SpanStartEvent {
                data: Some(buck2_data::span_start_event::Data::Command(
                    buck2_data::CommandStart {
                        cli_args: vec![
                            "buck2".to_owned(),
                            "build".to_owned(),
                            "//:main".to_owned(),
                        ],
                        data: Some(buck2_data::command_start::Data::Build(
                            buck2_data::BuildCommandStart {},
                        )),
                        ..Default::default()
                    },
                )),
            },
        )),
    );
    assert!(start_events.iter().any(|event| {
        matches!(
            event.payload,
            Some(build_event::Payload::UnstructuredCommandLine(_))
        )
    }));

    let final_events = converter.convert(
        2,
        &trace_event(buck2_data::buck_event::Data::Record(
            buck2_data::RecordEvent {
                data: Some(buck2_data::record_event::Data::InvocationRecord(Box::new(
                    buck2_data::InvocationRecord {
                        cli_args: vec![
                            "buck2".to_owned(),
                            "build".to_owned(),
                            "//:main".to_owned(),
                        ],
                        command_name: Some("build".to_owned()),
                        outcome: Some(buck2_data::InvocationOutcome::Success as i32),
                        exit_code: Some(0),
                        exit_result_name: Some("SUCCESS".to_owned()),
                        ..Default::default()
                    },
                ))),
            },
        )),
    );

    assert!(!final_events.iter().any(|event| matches!(
        event.payload,
        Some(build_event::Payload::UnstructuredCommandLine(_))
            | Some(build_event::Payload::StructuredCommandLine(_))
            | Some(build_event::Payload::OptionsParsed(_))
            | Some(build_event::Payload::WorkspaceStatus(_))
            | Some(build_event::Payload::Configuration(_))
            | Some(build_event::Payload::WorkspaceInfo(_))
    )));
}

#[test]
fn command_start_preserves_explicit_buildbuddy_visibility() {
    let event = build_metadata_event(&build_metadata_from_command(
        &buck2_data::CommandStart {
            metadata: IntentionallyStdHashMap::from([(
                BUILDBUDDY_VISIBILITY_KEY.to_owned(),
                "PRIVATE".to_owned(),
            )]),
            ..Default::default()
        },
        &BTreeMap::new(),
    ));

    let build_metadata = match event.payload.as_ref() {
        Some(build_event::Payload::BuildMetadata(metadata)) => metadata,
        other => panic!("expected build metadata, got {other:?}"),
    };
    assert_eq!(
        build_metadata
            .metadata
            .get(BUILDBUDDY_VISIBILITY_KEY)
            .map(String::as_str),
        Some("PRIVATE")
    );
}

#[test]
fn user_set_public_visibility_passes_through() {
    // `[bes] build_metadata = VISIBILITY=PUBLIC` reaches the converter as its configured
    // metadata, and `[buck2_metadata] VISIBILITY = PUBLIC` as the command's own.
    for (configured, command) in [
        (
            vec![(BUILDBUDDY_VISIBILITY_KEY.to_owned(), "PUBLIC".to_owned())],
            IntentionallyStdHashMap::default(),
        ),
        (
            Vec::new(),
            IntentionallyStdHashMap::from([(
                BUILDBUDDY_VISIBILITY_KEY.to_owned(),
                "PUBLIC".to_owned(),
            )]),
        ),
    ] {
        let mut converter = BazelEventConverter::new_with_options(configured, true);
        let event = trace_event(buck2_data::buck_event::Data::SpanStart(
            buck2_data::SpanStartEvent {
                data: Some(buck2_data::span_start_event::Data::Command(
                    buck2_data::CommandStart {
                        metadata: command,
                        data: Some(buck2_data::command_start::Data::Build(
                            buck2_data::BuildCommandStart {},
                        )),
                        ..Default::default()
                    },
                )),
            },
        ));
        let events = converter.convert(1, &event);
        let build_metadata = events
            .iter()
            .find_map(|event| match event.payload.as_ref() {
                Some(build_event::Payload::BuildMetadata(metadata)) => Some(metadata),
                _ => None,
            })
            .expect("build metadata");
        assert_eq!(
            build_metadata
                .metadata
                .get(BUILDBUDDY_VISIBILITY_KEY)
                .map(String::as_str),
            Some("PUBLIC")
        );
    }
}

#[test]
fn command_start_includes_configured_build_metadata() {
    let mut converter = BazelEventConverter::new_with_options(
        [
            ("PARENT_RUN_ID".to_owned(), "workflow-run".to_owned()),
            (BUILDBUDDY_VISIBILITY_KEY.to_owned(), "PRIVATE".to_owned()),
        ],
        true,
    );
    let event = trace_event(buck2_data::buck_event::Data::SpanStart(
        buck2_data::SpanStartEvent {
            data: Some(buck2_data::span_start_event::Data::Command(
                buck2_data::CommandStart {
                    data: Some(buck2_data::command_start::Data::Build(
                        buck2_data::BuildCommandStart {},
                    )),
                    ..Default::default()
                },
            )),
        },
    ));

    let events = converter.convert(1, &event);
    let started_index = events
        .iter()
        .position(|event| matches!(event.payload, Some(build_event::Payload::Started(_))))
        .expect("started event");
    let build_metadata_index = events
        .iter()
        .position(|event| matches!(event.payload, Some(build_event::Payload::BuildMetadata(_))))
        .expect("build metadata event");
    assert!(started_index < build_metadata_index);
    assert!(
        events[started_index]
            .children
            .iter()
            .any(|child| child == &build_metadata_id())
    );
    let build_metadata = events
        .iter()
        .find_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::BuildMetadata(metadata)) => Some(metadata),
            _ => None,
        })
        .expect("build metadata");
    assert_eq!(
        build_metadata
            .metadata
            .get("PARENT_RUN_ID")
            .map(String::as_str),
        Some("workflow-run")
    );
    assert_eq!(
        build_metadata
            .metadata
            .get(BUILDBUDDY_VISIBILITY_KEY)
            .map(String::as_str),
        Some("PRIVATE")
    );
}

#[test]
fn pattern_expanded_links_resolved_targets() {
    let mut converter = BazelEventConverter::default();
    let patterns = trace_event(buck2_data::buck_event::Data::Instant(
        buck2_data::InstantEvent {
            data: Some(buck2_data::instant_event::Data::TargetPatterns(
                buck2_data::ParsedTargetPatterns {
                    target_patterns: vec![buck2_data::TargetPattern {
                        value: "//:main".to_owned(),
                    }],
                },
            )),
        },
    ));

    let events = converter.convert(1, &patterns);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event.payload, Some(build_event::Payload::Expanded(_))))
    );

    let build_graph = trace_event(buck2_data::buck_event::Data::Record(
        buck2_data::RecordEvent {
            data: Some(buck2_data::record_event::Data::BuildGraphStats(
                buck2_data::BuildGraphStats {
                    build_targets: vec![buck2_data::BuildTarget {
                        target: "//:main".to_owned(),
                        configuration: "cfg".to_owned(),
                        configured_graph_size: None,
                    }],
                },
            )),
        },
    ));
    let events = converter.convert(2, &build_graph);
    let expanded = events
        .iter()
        .find(|event| matches!(event.payload, Some(build_event::Payload::Expanded(_))))
        .expect("PatternExpanded event");

    let Some(build_event_id::Id::Pattern(pattern_id)) =
        expanded.id.as_ref().and_then(|id| id.id.as_ref())
    else {
        panic!("expected PatternExpanded id");
    };
    assert_eq!(pattern_id.pattern, vec!["//:main"]);
    assert!(
        expanded
            .children
            .iter()
            .any(|child| child == &target_configured_id("//:main".to_owned()))
    );
}

#[test]
fn parsed_target_patterns_keep_announced_cli_pattern_id() {
    let mut converter = BazelEventConverter::default();
    let raw_pattern = pattern_expanded_id(vec!["//app/...".to_owned()]);
    let qualified_pattern = pattern_expanded_id(vec!["gh_facebook_buck2//app/...".to_owned()]);

    let start_events = converter.convert(
        1,
        &trace_event(buck2_data::buck_event::Data::SpanStart(
            buck2_data::SpanStartEvent {
                data: Some(buck2_data::span_start_event::Data::Command(
                    buck2_data::CommandStart {
                        cli_args: vec![
                            "buck2".to_owned(),
                            "build".to_owned(),
                            "//app/...".to_owned(),
                        ],
                        data: Some(buck2_data::command_start::Data::Build(
                            buck2_data::BuildCommandStart {},
                        )),
                        ..Default::default()
                    },
                )),
            },
        )),
    );
    assert!(
        start_events[0]
            .children
            .iter()
            .any(|child| child == &raw_pattern)
    );

    converter.convert(
        2,
        &trace_event(buck2_data::buck_event::Data::Instant(
            buck2_data::InstantEvent {
                data: Some(buck2_data::instant_event::Data::TargetPatterns(
                    buck2_data::ParsedTargetPatterns {
                        target_patterns: vec![buck2_data::TargetPattern {
                            value: "gh_facebook_buck2//app/...".to_owned(),
                        }],
                    },
                )),
            },
        )),
    );

    let graph_events = converter.convert(
        3,
        &trace_event(buck2_data::buck_event::Data::Record(
            buck2_data::RecordEvent {
                data: Some(buck2_data::record_event::Data::BuildGraphStats(
                    buck2_data::BuildGraphStats {
                        build_targets: vec![buck2_data::BuildTarget {
                            target: "gh_facebook_buck2//app:lib".to_owned(),
                            configuration: "cfg".to_owned(),
                            configured_graph_size: None,
                        }],
                    },
                )),
            },
        )),
    );

    let expanded = graph_events
        .iter()
        .find(|event| matches!(event.payload, Some(build_event::Payload::Expanded(_))))
        .expect("PatternExpanded event");
    assert_eq!(expanded.id.as_ref(), Some(&raw_pattern));
    assert!(
        expanded.children.iter().any(|child| {
            child == &target_configured_id("@gh_facebook_buck2//app:lib".to_owned())
        })
    );

    let final_events = converter.convert(
        4,
        &trace_event(buck2_data::buck_event::Data::Record(
            buck2_data::RecordEvent {
                data: Some(buck2_data::record_event::Data::InvocationRecord(Box::new(
                    buck2_data::InvocationRecord {
                        parsed_target_patterns: Some(buck2_data::ParsedTargetPatterns {
                            target_patterns: vec![buck2_data::TargetPattern {
                                value: "gh_facebook_buck2//app/...".to_owned(),
                            }],
                        }),
                        outcome: Some(buck2_data::InvocationOutcome::Success as i32),
                        exit_code: Some(0),
                        exit_result_name: Some("SUCCESS".to_owned()),
                        ..Default::default()
                    },
                ))),
            },
        )),
    );

    assert!(
        graph_events
            .iter()
            .chain(final_events.iter())
            .all(|event| event.id.as_ref() != Some(&qualified_pattern))
    );
    assert!(!final_events.iter().any(|event| {
        event.id.as_ref() == Some(&raw_pattern)
            && matches!(event.payload, Some(build_event::Payload::Aborted(_)))
    }));
}

#[test]
fn command_start_patterns_expand_at_invocation_end() {
    let mut converter = BazelEventConverter::default();

    converter.convert(
        1,
        &trace_event(buck2_data::buck_event::Data::SpanStart(
            buck2_data::SpanStartEvent {
                data: Some(buck2_data::span_start_event::Data::Command(
                    buck2_data::CommandStart {
                        cli_args: vec![
                            "buck2".to_owned(),
                            "build".to_owned(),
                            "//:main".to_owned(),
                        ],
                        data: Some(buck2_data::command_start::Data::Build(
                            buck2_data::BuildCommandStart {},
                        )),
                        ..Default::default()
                    },
                )),
            },
        )),
    );
    let final_events = converter.convert(
        2,
        &trace_event(buck2_data::buck_event::Data::Record(
            buck2_data::RecordEvent {
                data: Some(buck2_data::record_event::Data::InvocationRecord(Box::new(
                    buck2_data::InvocationRecord {
                        outcome: Some(buck2_data::InvocationOutcome::Success as i32),
                        ..Default::default()
                    },
                ))),
            },
        )),
    );

    let expanded = final_events
        .iter()
        .find(|event| matches!(event.payload, Some(build_event::Payload::Expanded(_))))
        .expect("PatternExpanded event");
    assert_eq!(
        expanded.id.as_ref(),
        Some(&pattern_expanded_id(vec!["//:main".to_owned()]))
    );
}

#[test]
fn command_start_patterns_expand_at_command_end() {
    let mut converter = BazelEventConverter::default();

    converter.convert(
        1,
        &trace_event(buck2_data::buck_event::Data::SpanStart(
            buck2_data::SpanStartEvent {
                data: Some(buck2_data::span_start_event::Data::Command(
                    buck2_data::CommandStart {
                        cli_args: vec!["buck2".to_owned(), "test".to_owned(), "//:main".to_owned()],
                        data: Some(buck2_data::command_start::Data::Test(
                            buck2_data::TestCommandStart {},
                        )),
                        ..Default::default()
                    },
                )),
            },
        )),
    );

    let final_events = converter.convert(
        2,
        &trace_event(buck2_data::buck_event::Data::SpanEnd(
            buck2_data::SpanEndEvent {
                data: Some(buck2_data::span_end_event::Data::Command(
                    buck2_data::CommandEnd {
                        data: Some(buck2_data::command_end::Data::Test(
                            buck2_data::TestCommandEnd::default(),
                        )),
                        is_success: true,
                        build_result: Some(buck2_data::BuildResult {
                            build_completed: true,
                        }),
                    },
                )),
                ..Default::default()
            },
        )),
    );

    let expanded_index = final_events
        .iter()
        .position(|event| {
            event.id.as_ref() == Some(&pattern_expanded_id(vec!["//:main".to_owned()]))
                && matches!(
                    event.payload.as_ref(),
                    Some(build_event::Payload::Expanded(_))
                )
        })
        .expect("PatternExpanded event");
    let finished_index = final_events
        .iter()
        .position(is_build_finished_event)
        .expect("BuildFinished event");

    assert!(expanded_index < finished_index);
    assert!(!final_events.iter().any(|event| {
        event.id.as_ref() == Some(&pattern_expanded_id(vec!["//:main".to_owned()]))
            && matches!(
                event.payload.as_ref(),
                Some(build_event::Payload::Aborted(_))
            )
    }));
}

#[test]
fn test_command_patterns_expand_before_test_results() {
    let mut converter = BazelEventConverter::default();
    let target = configured_target();
    let pattern_id = pattern_expanded_id(vec!["//pkg:main".to_owned()]);
    let target_id = target_configured_id("//pkg:main".to_owned());

    let start_events = converter.convert(
        1,
        &trace_event(buck2_data::buck_event::Data::SpanStart(
            buck2_data::SpanStartEvent {
                data: Some(buck2_data::span_start_event::Data::Command(
                    buck2_data::CommandStart {
                        cli_args: vec![
                            "buck2".to_owned(),
                            "test".to_owned(),
                            "//pkg:main".to_owned(),
                        ],
                        data: Some(buck2_data::command_start::Data::Test(
                            buck2_data::TestCommandStart {},
                        )),
                        ..Default::default()
                    },
                )),
            },
        )),
    );
    assert!(!start_events.iter().any(|event| matches!(
        event.payload,
        Some(build_event::Payload::WorkspaceStatus(_))
    )));

    let build_graph_events = converter.convert(
        2,
        &trace_event(buck2_data::buck_event::Data::Record(
            buck2_data::RecordEvent {
                data: Some(buck2_data::record_event::Data::BuildGraphStats(
                    buck2_data::BuildGraphStats {
                        build_targets: Vec::new(),
                    },
                )),
            },
        )),
    );
    assert!(
        !build_graph_events
            .iter()
            .any(|event| matches!(event.payload, Some(build_event::Payload::Expanded(_))))
    );

    let discovery_events = converter.convert(
        3,
        &trace_event(buck2_data::buck_event::Data::SpanStart(
            buck2_data::SpanStartEvent {
                data: Some(buck2_data::span_start_event::Data::TestDiscovery(
                    buck2_data::TestDiscoveryStart {
                        suite_name: "suite".to_owned(),
                        target_label: Some(target.clone()),
                        labels: vec!["ci".to_owned()],
                    },
                )),
            },
        )),
    );
    assert!(
        !discovery_events
            .iter()
            .any(|event| matches!(event.payload, Some(build_event::Payload::Configured(_))))
    );

    let test_events = convert_through_end_of_results(
        &mut converter,
        4,
        &trace_event(buck2_data::buck_event::Data::SpanEnd(
            buck2_data::SpanEndEvent {
                data: Some(buck2_data::span_end_event::Data::TestRun(Box::new(
                    buck2_data::TestRunEnd {
                        suite: Some(buck2_data::TestSuite {
                            suite_name: "suite".to_owned(),
                            test_names: vec!["test_passes".to_owned()],
                            target_label: Some(target),
                            labels: vec!["ci".to_owned()],
                        }),
                        command_report: Some(buck2_data::CommandExecution {
                            details: Some(buck2_data::CommandExecutionDetails {
                                signed_exit_code: Some(0),
                                cmd_stdout: "test stdout".to_owned(),
                                command_kind: Some(buck2_data::CommandExecutionKind {
                                    command: Some(
                                        buck2_data::command_execution_kind::Command::LocalCommand(
                                            buck2_data::LocalCommand {
                                                argv: vec!["test-binary".to_owned()],
                                                ..Default::default()
                                            },
                                        ),
                                    ),
                                }),
                                ..Default::default()
                            }),
                            status: Some(buck2_data::command_execution::Status::Success(
                                buck2_data::command_execution::Success {},
                            )),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                ))),
                ..Default::default()
            },
        )),
    );

    let expanded_index = test_events
        .iter()
        .position(|event| event.id.as_ref() == Some(&pattern_id))
        .expect("PatternExpanded event");
    assert!(test_events[expanded_index].children.contains(&target_id));
    let configured_index = test_events
        .iter()
        .position(|event| matches!(event.payload, Some(build_event::Payload::Configured(_))))
        .expect("TargetConfigured event");
    let workspace_status_index = test_events
        .iter()
        .position(|event| {
            matches!(
                event.payload,
                Some(build_event::Payload::WorkspaceStatus(_))
            )
        })
        .expect("WorkspaceStatus event");
    let test_result_index = test_events
        .iter()
        .position(|event| matches!(event.payload, Some(build_event::Payload::TestResult(_))))
        .expect("TestResult event");
    let test_summary_index = test_events
        .iter()
        .position(|event| matches!(event.payload, Some(build_event::Payload::TestSummary(_))))
        .expect("TestSummary event");

    assert!(expanded_index < configured_index);
    assert!(configured_index < workspace_status_index);
    assert!(workspace_status_index < test_result_index);
    assert!(test_result_index < test_summary_index);
}

#[test]
fn test_command_build_graph_targets_expand_with_children() {
    let mut converter = BazelEventConverter::default();
    let pattern_id = pattern_expanded_id(vec!["//pkg:main".to_owned()]);
    let target_id = target_configured_id("//pkg:main".to_owned());

    converter.convert(
        1,
        &trace_event(buck2_data::buck_event::Data::SpanStart(
            buck2_data::SpanStartEvent {
                data: Some(buck2_data::span_start_event::Data::Command(
                    buck2_data::CommandStart {
                        cli_args: vec![
                            "buck2".to_owned(),
                            "test".to_owned(),
                            "//pkg:main".to_owned(),
                        ],
                        data: Some(buck2_data::command_start::Data::Test(
                            buck2_data::TestCommandStart {},
                        )),
                        ..Default::default()
                    },
                )),
            },
        )),
    );

    let build_graph_events = converter.convert(
        2,
        &trace_event(buck2_data::buck_event::Data::Record(
            buck2_data::RecordEvent {
                data: Some(buck2_data::record_event::Data::BuildGraphStats(
                    buck2_data::BuildGraphStats {
                        build_targets: vec![buck2_data::BuildTarget {
                            target: "//pkg:main".to_owned(),
                            configuration: "cfg".to_owned(),
                            configured_graph_size: None,
                        }],
                    },
                )),
            },
        )),
    );

    let expanded_index = build_graph_events
        .iter()
        .position(|event| event.id.as_ref() == Some(&pattern_id))
        .expect("PatternExpanded event");
    assert!(
        build_graph_events[expanded_index]
            .children
            .contains(&target_id)
    );
    let configured_index = build_graph_events
        .iter()
        .position(|event| matches!(event.payload, Some(build_event::Payload::Configured(_))))
        .expect("TargetConfigured event");
    let workspace_status_index = build_graph_events
        .iter()
        .position(|event| {
            matches!(
                event.payload,
                Some(build_event::Payload::WorkspaceStatus(_))
            )
        })
        .expect("WorkspaceStatus event");

    assert!(expanded_index < configured_index);
    assert!(configured_index < workspace_status_index);
}

#[test]
fn test_command_build_graph_targets_expand_to_qualified_root_cell_children() {
    let mut converter = BazelEventConverter::default();
    let pattern_id = pattern_expanded_id(vec!["//pkg:main".to_owned()]);
    let qualified_target_id = target_configured_id("@gh_facebook_buck2//pkg:main".to_owned());
    let unqualified_target_id = target_configured_id("//pkg:main".to_owned());

    converter.convert(
        1,
        &trace_event(buck2_data::buck_event::Data::SpanStart(
            buck2_data::SpanStartEvent {
                data: Some(buck2_data::span_start_event::Data::Command(
                    buck2_data::CommandStart {
                        cli_args: vec![
                            "buck2".to_owned(),
                            "test".to_owned(),
                            "//pkg:main".to_owned(),
                        ],
                        data: Some(buck2_data::command_start::Data::Test(
                            buck2_data::TestCommandStart {},
                        )),
                        ..Default::default()
                    },
                )),
            },
        )),
    );

    let build_graph_events = converter.convert(
        2,
        &trace_event(buck2_data::buck_event::Data::Record(
            buck2_data::RecordEvent {
                data: Some(buck2_data::record_event::Data::BuildGraphStats(
                    buck2_data::BuildGraphStats {
                        build_targets: vec![
                            buck2_data::BuildTarget {
                                target: "@prelude//toolchains:rust".to_owned(),
                                configuration: "cfg".to_owned(),
                                configured_graph_size: None,
                            },
                            buck2_data::BuildTarget {
                                target: "@gh_facebook_buck2//pkg:main".to_owned(),
                                configuration: "cfg".to_owned(),
                                configured_graph_size: None,
                            },
                        ],
                    },
                )),
            },
        )),
    );

    let expanded = build_graph_events
        .iter()
        .find(|event| event.id.as_ref() == Some(&pattern_id))
        .expect("PatternExpanded event");
    assert!(expanded.children.contains(&qualified_target_id));
    assert!(!expanded.children.contains(&unqualified_target_id));
}

#[test]
fn test_command_exact_patterns_expand_with_root_cell_metadata() {
    let mut converter = BazelEventConverter::new_with_options(
        [("ROOT_CELL".to_owned(), "gh_facebook_buck2".to_owned())],
        false,
    );
    let pattern_id = pattern_expanded_id(vec!["//pkg:main".to_owned()]);
    let qualified_target_id = target_configured_id("@gh_facebook_buck2//pkg:main".to_owned());
    let unqualified_target_id = target_configured_id("//pkg:main".to_owned());

    converter.convert(
        1,
        &trace_event(buck2_data::buck_event::Data::SpanStart(
            buck2_data::SpanStartEvent {
                data: Some(buck2_data::span_start_event::Data::Command(
                    buck2_data::CommandStart {
                        cli_args: vec![
                            "buck2".to_owned(),
                            "test".to_owned(),
                            "//pkg:main".to_owned(),
                        ],
                        data: Some(buck2_data::command_start::Data::Test(
                            buck2_data::TestCommandStart {},
                        )),
                        ..Default::default()
                    },
                )),
            },
        )),
    );

    let end_events = converter.convert(
        2,
        &trace_event(buck2_data::buck_event::Data::SpanEnd(
            buck2_data::SpanEndEvent {
                data: Some(buck2_data::span_end_event::Data::Command(
                    buck2_data::CommandEnd {
                        data: Some(buck2_data::command_end::Data::Test(
                            buck2_data::TestCommandEnd::default(),
                        )),
                        is_success: true,
                        build_result: Some(buck2_data::BuildResult {
                            build_completed: true,
                        }),
                    },
                )),
                ..Default::default()
            },
        )),
    );

    let expanded = end_events
        .iter()
        .find(|event| event.id.as_ref() == Some(&pattern_id))
        .expect("PatternExpanded event");
    assert!(expanded.children.contains(&qualified_target_id));
    assert!(!expanded.children.contains(&unqualified_target_id));
}

#[test]
fn test_command_root_cell_patterns_prefer_requested_targets() {
    let mut converter = BazelEventConverter::new_with_options(
        [("ROOT_CELL".to_owned(), "gh_facebook_buck2".to_owned())],
        false,
    );
    let pattern_id = pattern_expanded_id(vec!["//app/buck2_core:soft_error".to_owned()]);
    let requested_target_id =
        target_configured_id("@gh_facebook_buck2//app/buck2_core:soft_error".to_owned());
    let unrelated_target = buck2_data::ConfiguredTargetLabel {
        label: Some(buck2_data::TargetLabel {
            package: "@buildbuddy_toolchains//".to_owned(),
            name: "empty_dex".to_owned(),
        }),
        configuration: Some(buck2_data::Configuration {
            full_name: "cfg".to_owned(),
        }),
        execution_configuration: None,
    };
    let unrelated_target_id = target_configured_id("@buildbuddy_toolchains//:empty_dex".to_owned());

    converter.convert(
        1,
        &trace_event(buck2_data::buck_event::Data::SpanStart(
            buck2_data::SpanStartEvent {
                data: Some(buck2_data::span_start_event::Data::Command(
                    buck2_data::CommandStart {
                        cli_args: vec![
                            "buck2".to_owned(),
                            "test".to_owned(),
                            "//app/buck2_core:soft_error".to_owned(),
                        ],
                        data: Some(buck2_data::command_start::Data::Test(
                            buck2_data::TestCommandStart {},
                        )),
                        ..Default::default()
                    },
                )),
            },
        )),
    );

    converter.convert(
        2,
        &trace_event(buck2_data::buck_event::Data::SpanStart(
            buck2_data::SpanStartEvent {
                data: Some(buck2_data::span_start_event::Data::Analysis(
                    buck2_data::AnalysisStart {
                        target: Some(buck2_data::analysis_start::Target::StandardTarget(
                            unrelated_target,
                        )),
                        rule: "genrule".to_owned(),
                    },
                )),
            },
        )),
    );

    let end_events = converter.convert(
        3,
        &trace_event(buck2_data::buck_event::Data::SpanEnd(
            buck2_data::SpanEndEvent {
                data: Some(buck2_data::span_end_event::Data::Command(
                    buck2_data::CommandEnd {
                        data: Some(buck2_data::command_end::Data::Test(
                            buck2_data::TestCommandEnd::default(),
                        )),
                        is_success: true,
                        build_result: Some(buck2_data::BuildResult {
                            build_completed: true,
                        }),
                    },
                )),
                ..Default::default()
            },
        )),
    );

    let expanded = end_events
        .iter()
        .find(|event| event.id.as_ref() == Some(&pattern_id))
        .expect("PatternExpanded event");
    assert!(expanded.children.contains(&requested_target_id));
    assert!(!expanded.children.contains(&unrelated_target_id));
}

#[test]
fn test_command_late_patterns_expand_before_test_results() {
    let mut converter = BazelEventConverter::default();
    let target = configured_target();
    let pattern_id = pattern_expanded_id(vec!["//pkg:main".to_owned()]);
    let target_id = target_configured_id("//pkg:main".to_owned());

    let start_events = converter.convert(
        1,
        &trace_event(buck2_data::buck_event::Data::SpanStart(
            buck2_data::SpanStartEvent {
                data: Some(buck2_data::span_start_event::Data::Command(
                    buck2_data::CommandStart {
                        cli_args: vec!["buck2".to_owned(), "test".to_owned()],
                        data: Some(buck2_data::command_start::Data::Test(
                            buck2_data::TestCommandStart {},
                        )),
                        ..Default::default()
                    },
                )),
            },
        )),
    );
    assert!(!start_events.iter().any(|event| matches!(
        event.payload,
        Some(build_event::Payload::WorkspaceStatus(_))
    )));

    let pattern_events = converter.convert(
        2,
        &trace_event(buck2_data::buck_event::Data::Instant(
            buck2_data::InstantEvent {
                data: Some(buck2_data::instant_event::Data::TargetPatterns(
                    buck2_data::ParsedTargetPatterns {
                        target_patterns: vec![buck2_data::TargetPattern {
                            value: "//pkg:main".to_owned(),
                        }],
                    },
                )),
            },
        )),
    );
    assert!(pattern_events.is_empty());

    let build_graph_events = converter.convert(
        3,
        &trace_event(buck2_data::buck_event::Data::Record(
            buck2_data::RecordEvent {
                data: Some(buck2_data::record_event::Data::BuildGraphStats(
                    buck2_data::BuildGraphStats {
                        build_targets: Vec::new(),
                    },
                )),
            },
        )),
    );
    assert!(
        !build_graph_events
            .iter()
            .any(|event| matches!(event.payload, Some(build_event::Payload::Expanded(_))))
    );

    converter.convert(
        4,
        &trace_event(buck2_data::buck_event::Data::SpanStart(
            buck2_data::SpanStartEvent {
                data: Some(buck2_data::span_start_event::Data::TestDiscovery(
                    buck2_data::TestDiscoveryStart {
                        suite_name: "suite".to_owned(),
                        target_label: Some(target.clone()),
                        labels: vec!["ci".to_owned()],
                    },
                )),
            },
        )),
    );

    let test_events = convert_through_end_of_results(
        &mut converter,
        5,
        &trace_event(buck2_data::buck_event::Data::SpanEnd(
            buck2_data::SpanEndEvent {
                data: Some(buck2_data::span_end_event::Data::TestRun(Box::new(
                    buck2_data::TestRunEnd {
                        suite: Some(buck2_data::TestSuite {
                            suite_name: "suite".to_owned(),
                            test_names: vec!["test_passes".to_owned()],
                            target_label: Some(target),
                            labels: vec!["ci".to_owned()],
                        }),
                        command_report: Some(buck2_data::CommandExecution {
                            details: Some(buck2_data::CommandExecutionDetails {
                                signed_exit_code: Some(0),
                                command_kind: Some(buck2_data::CommandExecutionKind {
                                    command: Some(
                                        buck2_data::command_execution_kind::Command::LocalCommand(
                                            buck2_data::LocalCommand {
                                                argv: vec!["test-binary".to_owned()],
                                                ..Default::default()
                                            },
                                        ),
                                    ),
                                }),
                                ..Default::default()
                            }),
                            status: Some(buck2_data::command_execution::Status::Success(
                                buck2_data::command_execution::Success {},
                            )),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                ))),
                ..Default::default()
            },
        )),
    );

    let expanded_index = test_events
        .iter()
        .position(|event| event.id.as_ref() == Some(&pattern_id))
        .expect("PatternExpanded event");
    assert!(test_events[expanded_index].children.contains(&target_id));
    let workspace_status_index = test_events
        .iter()
        .position(|event| {
            matches!(
                event.payload,
                Some(build_event::Payload::WorkspaceStatus(_))
            )
        })
        .expect("WorkspaceStatus event");
    let test_result_index = test_events
        .iter()
        .position(|event| matches!(event.payload, Some(build_event::Payload::TestResult(_))))
        .expect("TestResult event");

    assert!(expanded_index < workspace_status_index);
    assert!(workspace_status_index < test_result_index);
}

#[test]
fn test_command_patterns_expand_from_first_test_result_without_discovery() {
    let mut converter = BazelEventConverter::default();
    let target = configured_target();
    let pattern_id = pattern_expanded_id(vec!["//pkg:main".to_owned()]);
    let target_id = target_configured_id("//pkg:main".to_owned());

    converter.convert(
        1,
        &trace_event(buck2_data::buck_event::Data::SpanStart(
            buck2_data::SpanStartEvent {
                data: Some(buck2_data::span_start_event::Data::Command(
                    buck2_data::CommandStart {
                        cli_args: vec!["buck2".to_owned(), "test".to_owned()],
                        data: Some(buck2_data::command_start::Data::Test(
                            buck2_data::TestCommandStart {},
                        )),
                        ..Default::default()
                    },
                )),
            },
        )),
    );

    converter.convert(
        2,
        &trace_event(buck2_data::buck_event::Data::Instant(
            buck2_data::InstantEvent {
                data: Some(buck2_data::instant_event::Data::TargetPatterns(
                    buck2_data::ParsedTargetPatterns {
                        target_patterns: vec![buck2_data::TargetPattern {
                            value: "//pkg:main".to_owned(),
                        }],
                    },
                )),
            },
        )),
    );

    converter.convert(
        3,
        &trace_event(buck2_data::buck_event::Data::Record(
            buck2_data::RecordEvent {
                data: Some(buck2_data::record_event::Data::BuildGraphStats(
                    buck2_data::BuildGraphStats {
                        build_targets: Vec::new(),
                    },
                )),
            },
        )),
    );

    let test_events = convert_through_end_of_results(
        &mut converter,
        4,
        &trace_event(buck2_data::buck_event::Data::SpanEnd(
            buck2_data::SpanEndEvent {
                data: Some(buck2_data::span_end_event::Data::TestRun(Box::new(
                    buck2_data::TestRunEnd {
                        suite: Some(buck2_data::TestSuite {
                            suite_name: "suite".to_owned(),
                            test_names: vec!["test_passes".to_owned()],
                            target_label: Some(target),
                            labels: vec!["ci".to_owned()],
                        }),
                        command_report: Some(buck2_data::CommandExecution {
                            details: Some(buck2_data::CommandExecutionDetails {
                                signed_exit_code: Some(0),
                                command_kind: Some(buck2_data::CommandExecutionKind {
                                    command: Some(
                                        buck2_data::command_execution_kind::Command::LocalCommand(
                                            buck2_data::LocalCommand {
                                                argv: vec!["test-binary".to_owned()],
                                                ..Default::default()
                                            },
                                        ),
                                    ),
                                }),
                                ..Default::default()
                            }),
                            status: Some(buck2_data::command_execution::Status::Success(
                                buck2_data::command_execution::Success {},
                            )),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                ))),
                ..Default::default()
            },
        )),
    );

    let expanded_index = test_events
        .iter()
        .position(|event| event.id.as_ref() == Some(&pattern_id))
        .expect("PatternExpanded event");
    assert!(test_events[expanded_index].children.contains(&target_id));
    let configured_index = test_events
        .iter()
        .position(|event| matches!(event.payload, Some(build_event::Payload::Configured(_))))
        .expect("TargetConfigured event");
    let workspace_status_index = test_events
        .iter()
        .position(|event| {
            matches!(
                event.payload,
                Some(build_event::Payload::WorkspaceStatus(_))
            )
        })
        .expect("WorkspaceStatus event");
    let test_result_index = test_events
        .iter()
        .position(|event| matches!(event.payload, Some(build_event::Payload::TestResult(_))))
        .expect("TestResult event");

    assert!(expanded_index < configured_index);
    assert!(configured_index < workspace_status_index);
    assert!(workspace_status_index < test_result_index);
}

#[test]
fn test_command_exact_patterns_expand_without_configured_events() {
    let mut converter = BazelEventConverter::default();
    let pattern_id = pattern_expanded_id(vec!["//pkg:main".to_owned()]);
    let target_id = target_configured_id("//pkg:main".to_owned());

    converter.convert(
        1,
        &trace_event(buck2_data::buck_event::Data::SpanStart(
            buck2_data::SpanStartEvent {
                data: Some(buck2_data::span_start_event::Data::Command(
                    buck2_data::CommandStart {
                        cli_args: vec!["buck2".to_owned(), "test".to_owned()],
                        data: Some(buck2_data::command_start::Data::Test(
                            buck2_data::TestCommandStart {},
                        )),
                        ..Default::default()
                    },
                )),
            },
        )),
    );

    converter.convert(
        2,
        &trace_event(buck2_data::buck_event::Data::Instant(
            buck2_data::InstantEvent {
                data: Some(buck2_data::instant_event::Data::TargetPatterns(
                    buck2_data::ParsedTargetPatterns {
                        target_patterns: vec![buck2_data::TargetPattern {
                            value: "//pkg:main".to_owned(),
                        }],
                    },
                )),
            },
        )),
    );

    let end_events = converter.convert(
        3,
        &trace_event(buck2_data::buck_event::Data::SpanEnd(
            buck2_data::SpanEndEvent {
                data: Some(buck2_data::span_end_event::Data::Command(
                    buck2_data::CommandEnd {
                        data: Some(buck2_data::command_end::Data::Test(
                            buck2_data::TestCommandEnd::default(),
                        )),
                        is_success: true,
                        build_result: Some(buck2_data::BuildResult {
                            build_completed: true,
                        }),
                    },
                )),
                ..Default::default()
            },
        )),
    );

    let expanded = end_events
        .iter()
        .find(|event| event.id.as_ref() == Some(&pattern_id))
        .expect("PatternExpanded event");
    assert!(expanded.children.contains(&target_id));
}

#[test]
fn invocation_record_emits_build_metrics() {
    let mut converter = BazelEventConverter::default();
    converter.convert(
        1,
        &trace_event(buck2_data::buck_event::Data::SpanEnd(
            buck2_data::SpanEndEvent {
                data: Some(buck2_data::span_end_event::Data::Analysis(
                    buck2_data::AnalysisEnd {
                        target: Some(buck2_data::analysis_end::Target::StandardTarget(
                            configured_target(),
                        )),
                        declared_actions: Some(23),
                        declared_artifacts: Some(31),
                        ..Default::default()
                    },
                )),
                ..Default::default()
            },
        )),
    );
    converter.convert(
        1,
        &trace_event(buck2_data::buck_event::Data::SpanEnd(
            buck2_data::SpanEndEvent {
                data: Some(buck2_data::span_end_event::Data::ActionExecution(Box::new(
                    buck2_data::ActionExecutionEnd {
                        key: Some(buck2_data::ActionKey {
                            owner: Some(buck2_data::action_key::Owner::TargetLabel(
                                configured_target(),
                            )),
                            key: "action-key".to_owned(),
                            ..Default::default()
                        }),
                        outputs: vec![
                            buck2_data::ActionOutput {
                                tiny_digest: "buck-out/main.o".to_owned(),
                                path: "buck-out/main.o".to_owned(),
                                digest: "abcd:10".to_owned(),
                                size: 10,
                                is_directory: false,
                            },
                            buck2_data::ActionOutput {
                                tiny_digest: "buck-out/main.d".to_owned(),
                                path: "buck-out/main.d".to_owned(),
                                digest: "efgh:9".to_owned(),
                                size: 9,
                                is_directory: false,
                            },
                        ],
                        ..Default::default()
                    },
                ))),
                ..Default::default()
            },
        )),
    );
    let event = trace_event(buck2_data::buck_event::Data::Record(
        buck2_data::RecordEvent {
            data: Some(buck2_data::record_event::Data::InvocationRecord(Box::new(
                buck2_data::InvocationRecord {
                    outcome: Some(buck2_data::InvocationOutcome::Success as i32),
                    run_local_count: 2,
                    run_remote_count: 3,
                    run_action_cache_count: 5,
                    run_remote_dep_file_cache_count: 7,
                    client_walltime: Some(prost_types::Duration {
                        seconds: 1,
                        nanos: 500_000_000,
                    }),
                    analysis_count: Some(7),
                    command_name: Some("build".to_owned()),
                    re_session_id: "re-session".to_owned(),
                    tags: vec!["ci".to_owned()],
                    first_snapshot: Some(buck2_data::Snapshot {
                        buck2_user_cpu_us: 10_000,
                        buck2_system_cpu_us: 20_000,
                        network_interface_stats: [(
                            "eth0".to_owned(),
                            buck2_data::NetworkInterfaceStats {
                                tx_bytes: 1_000,
                                rx_bytes: 2_000,
                                network_kind: buck2_data::NetworkKind::Ethernet as i32,
                            },
                        )]
                        .into_iter()
                        .collect(),
                        ..Default::default()
                    }),
                    last_snapshot: Some(buck2_data::Snapshot {
                        buck2_user_cpu_us: 1_210_000,
                        buck2_system_cpu_us: 820_000,
                        dice_key_count: 44,
                        network_interface_stats: [(
                            "eth0".to_owned(),
                            buck2_data::NetworkInterfaceStats {
                                tx_bytes: 7_000,
                                rx_bytes: 11_000,
                                network_kind: buck2_data::NetworkKind::Ethernet as i32,
                            },
                        )]
                        .into_iter()
                        .collect(),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            ))),
        },
    ));

    let events = converter.convert(1, &event);
    let finished_index = events
        .iter()
        .position(is_build_finished_event)
        .expect("build finished event");
    assert!(
        events[finished_index]
            .children
            .iter()
            .any(|child| child == &build_tool_logs_id())
    );
    assert!(
        events[finished_index]
            .children
            .iter()
            .any(|child| child == &build_metrics_id())
    );
    let metrics = events
        .iter()
        .find_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::BuildMetrics(metrics)) => Some(metrics),
            _ => None,
        })
        .expect("build metrics event");
    let action_summary = metrics.action_summary.as_ref().unwrap();
    assert_eq!(action_summary.actions_created, 23);
    assert_eq!(action_summary.actions_created_not_including_aspects, 23);
    assert_eq!(action_summary.actions_executed, 17);
    assert_eq!(action_summary.remote_cache_hits, 12);
    assert!(
        action_summary.runner_count.iter().any(|count| {
            count.name == "total" && count.count == 17 && count.exec_kind.is_empty()
        })
    );
    assert!(action_summary.runner_count.iter().any(|count| {
        count.name == "remote dep file cache hit"
            && count.count == 7
            && count.exec_kind == "remote-cache"
    }));
    let action_cache_statistics = action_summary.action_cache_statistics.as_ref().unwrap();
    assert_eq!(action_cache_statistics.hits, 5);
    assert_eq!(action_cache_statistics.misses, 5);
    assert_eq!(action_cache_statistics.miss_details.len(), 1);
    assert_eq!(
        action_cache_statistics.miss_details[0].reason,
        blaze::action_cache_statistics::MissReason::NotCached as i32
    );
    assert_eq!(action_cache_statistics.miss_details[0].count, 5);
    assert_eq!(
        metrics.timing_metrics.as_ref().unwrap().wall_time_in_ms,
        1500
    );
    assert_eq!(
        metrics.timing_metrics.as_ref().unwrap().cpu_time_in_ms,
        2000
    );
    let network_stats = metrics
        .network_metrics
        .as_ref()
        .and_then(|metrics| metrics.system_network_stats.as_ref())
        .expect("system network stats");
    assert_eq!(network_stats.bytes_sent, 6_000);
    assert_eq!(network_stats.bytes_recv, 9_000);
    assert_eq!(network_stats.packets_sent, 0);
    assert_eq!(network_stats.packets_recv, 0);
    assert_eq!(
        metrics.target_metrics.as_ref().unwrap().targets_configured,
        7
    );
    let cumulative_metrics = metrics
        .cumulative_metrics
        .as_ref()
        .expect("cumulative metrics");
    assert_eq!(cumulative_metrics.num_analyses, 7);
    assert_eq!(cumulative_metrics.num_builds, 1);
    let graph_metrics = metrics
        .build_graph_metrics
        .as_ref()
        .expect("build graph metrics");
    assert_eq!(graph_metrics.action_count, 23);
    assert_eq!(graph_metrics.action_count_not_including_aspects, 23);
    assert_eq!(graph_metrics.output_artifact_count, 31);
    assert_eq!(graph_metrics.post_invocation_skyframe_node_count, 44);
    let output_artifacts_seen = metrics
        .artifact_metrics
        .as_ref()
        .and_then(|metrics| metrics.output_artifacts_seen.as_ref())
        .expect("output artifacts seen metric");
    assert_eq!(output_artifacts_seen.size_in_bytes, 19);
    assert_eq!(output_artifacts_seen.count, 2);
    let logs = events
        .iter()
        .find_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::BuildToolLogs(logs)) => Some(logs),
            _ => None,
        })
        .expect("build tool logs event");
    assert_eq!(logs.log[0].name, "buck2-invocation.json");
    assert_eq!(logs.log[1].name, COMMAND_PROFILE_NAME);
    let contents = match logs.log[0].file.as_ref() {
        Some(bep::file::File::Contents(contents)) => contents,
        other => panic!("expected inline invocation summary, got {other:?}"),
    };
    let summary: serde_json::Value = serde_json::from_slice(contents).expect("valid summary json");
    assert_eq!(summary["command"], "build");
    assert_eq!(summary["outcome"], "success");
    assert_eq!(summary["re_session_id"], "re-session");
    assert_eq!(summary["actions"]["remote_cache"], 5);
    assert_eq!(summary["actions"]["remote_dep_file_cache"], 7);
    let profile_contents = match logs.log[1].file.as_ref() {
        Some(bep::file::File::Contents(contents)) => contents,
        other => panic!("expected inline command profile, got {other:?}"),
    };
    let mut decoder = GzDecoder::new(profile_contents.as_slice());
    let mut profile = String::new();
    decoder
        .read_to_string(&mut profile)
        .expect("valid gzip profile");
    assert!(profile.contains("\"traceEvents\":[\n"));
    let profile_json: serde_json::Value =
        serde_json::from_str(&profile).expect("valid profile json");
    assert!(
        profile_json["traceEvents"]
            .as_array()
            .expect("trace events array")
            .iter()
            .any(|event| event["name"] == "buck2 build")
    );
}

#[test]
fn invocation_record_emits_dice_graph_size_without_actions() {
    let mut converter = BazelEventConverter::default();
    let events = converter.convert(
        1,
        &trace_event(buck2_data::buck_event::Data::Record(
            buck2_data::RecordEvent {
                data: Some(buck2_data::record_event::Data::InvocationRecord(Box::new(
                    buck2_data::InvocationRecord {
                        outcome: Some(buck2_data::InvocationOutcome::Success as i32),
                        last_snapshot: Some(buck2_data::Snapshot {
                            dice_key_count: 12,
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                ))),
            },
        )),
    );

    let metrics = events
        .iter()
        .find_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::BuildMetrics(metrics)) => Some(metrics),
            _ => None,
        })
        .expect("build metrics event");
    let graph_metrics = metrics
        .build_graph_metrics
        .as_ref()
        .expect("build graph metrics");
    assert_eq!(graph_metrics.action_count, 0);
    assert_eq!(graph_metrics.output_artifact_count, 0);
    assert_eq!(graph_metrics.post_invocation_skyframe_node_count, 12);
}

#[test]
fn invocation_record_emits_package_metrics() {
    let mut converter = BazelEventConverter::default();
    for (sequence_number, path, duration_ms) in [(1, "pkg", 10), (2, "pkg/dep", 25), (3, "pkg", 50)]
    {
        converter.convert(
            sequence_number,
            &trace_event(buck2_data::buck_event::Data::SpanEnd(
                buck2_data::SpanEndEvent {
                    data: Some(buck2_data::span_end_event::Data::LoadPackage(
                        buck2_data::LoadPackageEnd {
                            path: path.to_owned(),
                        },
                    )),
                    duration: Some(prost_types::Duration {
                        seconds: 0,
                        nanos: duration_ms * 1_000_000,
                    }),
                    ..Default::default()
                },
            )),
        );
    }
    for (sequence_number, module_id, target_count, tick_count) in [
        (4, "pkg:BUCK", 3, 100),
        (5, "pkg/dep:BUCK", 5, 200),
        (6, "pkg:BUCK", 7, 500),
    ] {
        converter.convert(
            sequence_number,
            &trace_event(buck2_data::buck_event::Data::SpanEnd(
                buck2_data::SpanEndEvent {
                    data: Some(buck2_data::span_end_event::Data::Load(
                        buck2_data::LoadBuildFileEnd {
                            module_id: module_id.to_owned(),
                            target_count: Some(target_count),
                            starlark_tick_count: Some(tick_count),
                            ..Default::default()
                        },
                    )),
                    ..Default::default()
                },
            )),
        );
    }

    let events = converter.convert(
        7,
        &trace_event(buck2_data::buck_event::Data::Record(
            buck2_data::RecordEvent {
                data: Some(buck2_data::record_event::Data::InvocationRecord(Box::new(
                    buck2_data::InvocationRecord {
                        outcome: Some(buck2_data::InvocationOutcome::Success as i32),
                        ..Default::default()
                    },
                ))),
            },
        )),
    );

    let metrics = events
        .iter()
        .find_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::BuildMetrics(metrics)) => Some(metrics),
            _ => None,
        })
        .expect("build metrics event");
    let package_metrics = metrics.package_metrics.as_ref().expect("package metrics");
    assert_eq!(package_metrics.packages_loaded, 2);
    assert_eq!(package_metrics.package_load_metrics.len(), 2);
    assert_eq!(
        package_metrics.package_load_metrics[0].name.as_deref(),
        Some("pkg")
    );
    assert_eq!(
        package_metrics.package_load_metrics[0]
            .load_duration
            .as_ref()
            .map(duration_millis),
        Some(10)
    );
    assert_eq!(package_metrics.package_load_metrics[0].num_targets, Some(3));
    assert_eq!(
        package_metrics.package_load_metrics[0].computation_steps,
        Some(100)
    );
    assert_eq!(
        package_metrics.package_load_metrics[1].name.as_deref(),
        Some("pkg/dep")
    );
    assert_eq!(
        package_metrics.package_load_metrics[1]
            .load_duration
            .as_ref()
            .map(duration_millis),
        Some(25)
    );
    assert_eq!(package_metrics.package_load_metrics[1].num_targets, Some(5));
    assert_eq!(
        package_metrics.package_load_metrics[1].computation_steps,
        Some(200)
    );
}

#[test]
fn invocation_record_emits_package_metrics_from_load_count() {
    let mut converter = BazelEventConverter::default();
    let events = converter.convert(
        1,
        &trace_event(buck2_data::buck_event::Data::Record(
            buck2_data::RecordEvent {
                data: Some(buck2_data::record_event::Data::InvocationRecord(Box::new(
                    buck2_data::InvocationRecord {
                        outcome: Some(buck2_data::InvocationOutcome::Success as i32),
                        load_count: Some(3),
                        ..Default::default()
                    },
                ))),
            },
        )),
    );

    let metrics = events
        .iter()
        .find_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::BuildMetrics(metrics)) => Some(metrics),
            _ => None,
        })
        .expect("build metrics event");
    assert_eq!(
        metrics
            .package_metrics
            .as_ref()
            .expect("package metrics")
            .packages_loaded,
        3
    );
}

#[test]
fn invocation_record_emits_action_cache_artifact_metrics() {
    let mut converter = BazelEventConverter::default();
    converter.convert(
        1,
        &trace_event(buck2_data::buck_event::Data::SpanEnd(
            buck2_data::SpanEndEvent {
                data: Some(buck2_data::span_end_event::Data::ActionExecution(Box::new(
                    buck2_data::ActionExecutionEnd {
                        execution_kind: buck2_data::ActionExecutionKind::LocalActionCache as i32,
                        outputs: vec![
                            buck2_data::ActionOutput {
                                tiny_digest: "buck-out/local.o".to_owned(),
                                path: "buck-out/local.o".to_owned(),
                                digest: "abcd:10".to_owned(),
                                size: 10,
                                is_directory: false,
                            },
                            buck2_data::ActionOutput {
                                tiny_digest: "buck-out/local.d".to_owned(),
                                path: "buck-out/local.d".to_owned(),
                                digest: "efgh:9".to_owned(),
                                size: 9,
                                is_directory: false,
                            },
                        ],
                        ..Default::default()
                    },
                ))),
                ..Default::default()
            },
        )),
    );
    converter.convert(
        2,
        &trace_event(buck2_data::buck_event::Data::SpanEnd(
            buck2_data::SpanEndEvent {
                data: Some(buck2_data::span_end_event::Data::ActionExecution(Box::new(
                    buck2_data::ActionExecutionEnd {
                        execution_kind: buck2_data::ActionExecutionKind::ActionCache as i32,
                        outputs: vec![buck2_data::ActionOutput {
                            tiny_digest: "buck-out/remote.o".to_owned(),
                            path: "buck-out/remote.o".to_owned(),
                            digest: "ijkl:4".to_owned(),
                            size: 4,
                            is_directory: false,
                        }],
                        ..Default::default()
                    },
                ))),
                ..Default::default()
            },
        )),
    );

    let events = converter.convert(
        3,
        &trace_event(buck2_data::buck_event::Data::Record(
            buck2_data::RecordEvent {
                data: Some(buck2_data::record_event::Data::InvocationRecord(Box::new(
                    buck2_data::InvocationRecord {
                        outcome: Some(buck2_data::InvocationOutcome::Success as i32),
                        ..Default::default()
                    },
                ))),
            },
        )),
    );

    let metrics = events
        .iter()
        .find_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::BuildMetrics(metrics)) => Some(metrics),
            _ => None,
        })
        .expect("build metrics event");
    let artifact_metrics = metrics.artifact_metrics.as_ref().unwrap();
    let output_artifacts_seen = artifact_metrics.output_artifacts_seen.as_ref().unwrap();
    assert_eq!(output_artifacts_seen.size_in_bytes, 23);
    assert_eq!(output_artifacts_seen.count, 3);
    let output_artifacts_from_action_cache = artifact_metrics
        .output_artifacts_from_action_cache
        .as_ref()
        .expect("output artifacts from action cache");
    assert_eq!(output_artifacts_from_action_cache.size_in_bytes, 19);
    assert_eq!(output_artifacts_from_action_cache.count, 2);
}

#[test]
fn invocation_record_emits_materialization_file_count() {
    let mut converter = BazelEventConverter::default();
    let events = converter.convert(
        1,
        &trace_event(buck2_data::buck_event::Data::Record(
            buck2_data::RecordEvent {
                data: Some(buck2_data::record_event::Data::InvocationRecord(Box::new(
                    buck2_data::InvocationRecord {
                        outcome: Some(buck2_data::InvocationOutcome::Success as i32),
                        materialization_output_size: Some(4096),
                        materialization_files: Some(7),
                        ..Default::default()
                    },
                ))),
            },
        )),
    );

    let output_artifacts_seen = events
        .iter()
        .find_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::BuildMetrics(metrics)) => metrics
                .artifact_metrics
                .as_ref()
                .and_then(|metrics| metrics.output_artifacts_seen.as_ref()),
            _ => None,
        })
        .expect("output artifacts seen");
    assert_eq!(output_artifacts_seen.size_in_bytes, 4096);
    assert_eq!(output_artifacts_seen.count, 7);
}

#[test]
fn invocation_record_emits_top_level_artifact_metrics() {
    let mut converter = BazelEventConverter::default();
    converter.convert(
        1,
        &trace_event(buck2_data::buck_event::Data::Record(
            buck2_data::RecordEvent {
                data: Some(buck2_data::record_event::Data::BuildGraphStats(
                    buck2_data::BuildGraphStats {
                        build_targets: vec![
                            buck2_data::BuildTarget {
                                target: "//:main".to_owned(),
                                configuration: "cfg".to_owned(),
                                configured_graph_size: None,
                            },
                            buck2_data::BuildTarget {
                                target: "//:other".to_owned(),
                                configuration: "cfg".to_owned(),
                                configured_graph_size: None,
                            },
                        ],
                    },
                )),
            },
        )),
    );

    let main = configured_target_with_package("", "main", "cfg");
    let other = configured_target_with_package("", "other", "cfg");
    let dep = configured_target_with_package("", "dep", "cfg");
    for (sequence_number, target, action_key, output_path, size) in [
        (2, main, "main-action", "buck-out/shared.o", 10),
        (3, other, "other-action", "buck-out/shared.o", 10),
        (4, dep, "dep-action", "buck-out/dep.o", 5),
    ] {
        converter.convert(
            sequence_number,
            &trace_event(buck2_data::buck_event::Data::SpanEnd(
                buck2_data::SpanEndEvent {
                    data: Some(buck2_data::span_end_event::Data::ActionExecution(Box::new(
                        buck2_data::ActionExecutionEnd {
                            key: Some(buck2_data::ActionKey {
                                key: action_key.to_owned(),
                                owner: Some(buck2_data::action_key::Owner::TargetLabel(target)),
                                ..Default::default()
                            }),
                            outputs: vec![buck2_data::ActionOutput {
                                tiny_digest: output_path.to_owned(),
                                path: output_path.to_owned(),
                                digest: format!("{action_key}:{size}"),
                                size,
                                is_directory: false,
                            }],
                            ..Default::default()
                        },
                    ))),
                    ..Default::default()
                },
            )),
        );
    }

    let events = converter.convert(
        5,
        &trace_event(buck2_data::buck_event::Data::Record(
            buck2_data::RecordEvent {
                data: Some(buck2_data::record_event::Data::InvocationRecord(Box::new(
                    buck2_data::InvocationRecord {
                        outcome: Some(buck2_data::InvocationOutcome::Success as i32),
                        ..Default::default()
                    },
                ))),
            },
        )),
    );

    let metrics = events
        .iter()
        .find_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::BuildMetrics(metrics)) => Some(metrics),
            _ => None,
        })
        .expect("build metrics event");
    let artifact_metrics = metrics.artifact_metrics.as_ref().unwrap();
    let output_artifacts_seen = artifact_metrics.output_artifacts_seen.as_ref().unwrap();
    assert_eq!(output_artifacts_seen.size_in_bytes, 25);
    assert_eq!(output_artifacts_seen.count, 3);
    let top_level_artifacts = artifact_metrics
        .top_level_artifacts
        .as_ref()
        .expect("top level artifacts");
    assert_eq!(top_level_artifacts.size_in_bytes, 20);
    assert_eq!(top_level_artifacts.count, 2);
}

#[test]
fn invocation_record_emits_action_data() {
    let mut converter = BazelEventConverter::default();

    for (sequence_number, category, execution_kind, end_micros, duration_ms) in [
        (
            1,
            "cxx_compile",
            buck2_data::ActionExecutionKind::Local,
            20_000,
            10,
        ),
        (
            2,
            "genrule",
            buck2_data::ActionExecutionKind::Remote,
            40_000,
            5,
        ),
        (
            3,
            "cxx_compile",
            buck2_data::ActionExecutionKind::ActionCache,
            50_000,
            15,
        ),
        (
            4,
            "local_cache",
            buck2_data::ActionExecutionKind::LocalActionCache,
            60_000,
            5,
        ),
    ] {
        converter.convert(
            sequence_number,
            &trace_event_at(
                sequence_number as u64,
                1,
                end_micros,
                buck2_data::buck_event::Data::SpanEnd(buck2_data::SpanEndEvent {
                    data: Some(buck2_data::span_end_event::Data::ActionExecution(Box::new(
                        buck2_data::ActionExecutionEnd {
                            name: Some(buck2_data::ActionName {
                                category: category.to_owned(),
                                identifier: "main".to_owned(),
                            }),
                            execution_kind: execution_kind as i32,
                            ..Default::default()
                        },
                    ))),
                    duration: Some(prost_types::Duration {
                        seconds: 0,
                        nanos: duration_ms * 1_000_000,
                    }),
                    ..Default::default()
                }),
            ),
        );
    }

    let events = converter.convert(
        5,
        &trace_event(buck2_data::buck_event::Data::Record(
            buck2_data::RecordEvent {
                data: Some(buck2_data::record_event::Data::InvocationRecord(Box::new(
                    buck2_data::InvocationRecord {
                        outcome: Some(buck2_data::InvocationOutcome::Success as i32),
                        ..Default::default()
                    },
                ))),
            },
        )),
    );

    let metrics = events
        .iter()
        .find_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::BuildMetrics(metrics)) => Some(metrics),
            _ => None,
        })
        .expect("build metrics event");
    let action_data = &metrics.action_summary.as_ref().unwrap().action_data;
    assert_eq!(action_data.len(), 2);
    assert_eq!(action_data[0].mnemonic, "cxx_compile");
    assert_eq!(action_data[0].actions_executed, 2);
    assert_eq!(action_data[0].actions_created, 0);
    assert_eq!(action_data[0].first_started_ms, 1010);
    assert_eq!(action_data[0].last_ended_ms, 1050);
    assert_eq!(action_data[1].mnemonic, "genrule");
    assert_eq!(action_data[1].actions_executed, 1);
    assert_eq!(action_data[1].first_started_ms, 1035);
    assert_eq!(action_data[1].last_ended_ms, 1040);
}

#[test]
fn command_end_emits_build_finished() {
    let mut converter = BazelEventConverter::default();
    let events = converter.convert(
        1,
        &trace_event(buck2_data::buck_event::Data::SpanEnd(
            buck2_data::SpanEndEvent {
                data: Some(buck2_data::span_end_event::Data::Command(
                    buck2_data::CommandEnd {
                        data: Some(buck2_data::command_end::Data::Query(
                            buck2_data::QueryCommandEnd {},
                        )),
                        is_success: false,
                        build_result: Some(buck2_data::BuildResult {
                            build_completed: true,
                        }),
                    },
                )),
                duration: Some(prost_types::Duration {
                    seconds: 2,
                    nanos: 500_000_000,
                }),
                ..Default::default()
            },
        )),
    );

    let finished_index = events
        .iter()
        .position(is_build_finished_event)
        .expect("build finished event");
    let convenience_index = events
        .iter()
        .position(|event| {
            matches!(
                event.payload.as_ref(),
                Some(build_event::Payload::ConvenienceSymlinksIdentified(_))
            )
        })
        .expect("convenience symlinks event");
    assert!(convenience_index < finished_index);
    let Some(build_event::Payload::ConvenienceSymlinksIdentified(symlinks)) =
        events[convenience_index].payload.as_ref()
    else {
        panic!("expected ConvenienceSymlinksIdentified payload");
    };
    assert!(symlinks.convenience_symlinks.is_empty());
    let finished = match events[finished_index].payload.as_ref() {
        Some(build_event::Payload::Finished(finished)) => finished,
        _ => unreachable!("finished index was matched above"),
    };
    assert_eq!(events[finished_index].children, vec![build_tool_logs_id()]);
    assert!(!finished.overall_success);
    assert_eq!(finished.finish_time_millis, 1_000);
    let exit_code = finished.exit_code.as_ref().expect("exit code");
    assert_eq!(exit_code.code, 1);
    assert_eq!(exit_code.name, "FAILED");

    let logs_index = events
        .iter()
        .position(|event| {
            matches!(
                event.payload.as_ref(),
                Some(build_event::Payload::BuildToolLogs(_))
            )
        })
        .expect("build tool logs event");
    let logs = match events[logs_index].payload.as_ref() {
        Some(build_event::Payload::BuildToolLogs(logs)) => logs,
        _ => unreachable!("logs index was matched above"),
    };
    assert!(finished_index < logs_index);
    assert_eq!(logs_index, events.len() - 1);
    assert!(!events[finished_index].last_message);
    assert!(events[logs_index].last_message);
    let final_progress_index = events
        .iter()
        .position(|event| {
            event.id.as_ref() == Some(&progress_id(0))
                && matches!(
                    event.payload.as_ref(),
                    Some(build_event::Payload::Progress(_))
                )
        })
        .expect("final progress event");
    assert!(finished_index < final_progress_index);
    assert!(final_progress_index < logs_index);
    assert_eq!(logs.log[1].name, COMMAND_PROFILE_NAME);
    let profile_contents = match logs.log[1].file.as_ref() {
        Some(bep::file::File::Contents(contents)) => contents,
        other => panic!("expected inline command profile, got {other:?}"),
    };
    let mut decoder = GzDecoder::new(profile_contents.as_slice());
    let mut profile = String::new();
    decoder
        .read_to_string(&mut profile)
        .expect("valid gzip profile");
    let profile_json: serde_json::Value =
        serde_json::from_str(&profile).expect("valid profile json");
    assert!(
        profile_json["traceEvents"]
            .as_array()
            .expect("trace events array")
            .iter()
            .any(|event| event["name"] == "buck2 query" && event["dur"] == 2_500_000)
    );
}

#[test]
fn invocation_record_updates_command_end_final_events() {
    let mut converter = BazelEventConverter::default();
    let command_end_events = converter.convert(
        1,
        &trace_event(buck2_data::buck_event::Data::SpanEnd(
            buck2_data::SpanEndEvent {
                data: Some(buck2_data::span_end_event::Data::Command(
                    buck2_data::CommandEnd {
                        data: Some(buck2_data::command_end::Data::Test(
                            buck2_data::TestCommandEnd {
                                ..Default::default()
                            },
                        )),
                        is_success: false,
                        build_result: Some(buck2_data::BuildResult {
                            build_completed: true,
                        }),
                    },
                )),
                ..Default::default()
            },
        )),
    );
    let command_finished = command_end_events
        .iter()
        .find(|event| is_build_finished_event(event))
        .expect("command-end BuildFinished");
    assert_eq!(command_finished.children, vec![build_tool_logs_id()]);

    let final_events = converter.convert(
        2,
        &trace_event(buck2_data::buck_event::Data::Record(
            buck2_data::RecordEvent {
                data: Some(buck2_data::record_event::Data::InvocationRecord(Box::new(
                    buck2_data::InvocationRecord {
                        outcome: Some(buck2_data::InvocationOutcome::Failed as i32),
                        exit_code: Some(32),
                        exit_result_name: Some("TESTS_FAILED".to_owned()),
                        command_name: Some("test".to_owned()),
                        analysis_count: Some(1),
                        run_local_count: 1,
                        ..Default::default()
                    },
                ))),
            },
        )),
    );

    let updated_finished = final_events
        .iter()
        .find(|event| is_build_finished_event(event))
        .expect("updated BuildFinished");
    assert!(
        updated_finished
            .children
            .iter()
            .any(|child| child == &build_tool_logs_id())
    );
    assert!(
        updated_finished
            .children
            .iter()
            .any(|child| child == &build_metrics_id())
    );
    let Some(build_event::Payload::Finished(finished)) = updated_finished.payload.as_ref() else {
        panic!("expected BuildFinished payload");
    };
    let exit_code = finished.exit_code.as_ref().expect("exit code");
    assert_eq!(exit_code.code, 32);
    assert_eq!(exit_code.name, "TESTS_FAILED");
    assert!(
        final_events
            .iter()
            .any(|event| matches!(event.payload, Some(build_event::Payload::BuildMetrics(_))))
    );
    assert!(!final_events.iter().any(|event| {
        event.id.as_ref() == Some(&build_metrics_id())
            && matches!(event.payload, Some(build_event::Payload::Aborted(_)))
    }));

    let logs = final_events
        .iter()
        .find_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::BuildToolLogs(logs)) => Some(logs),
            _ => None,
        })
        .expect("updated build tool logs");
    let contents = match logs.log[0].file.as_ref() {
        Some(bep::file::File::Contents(contents)) => contents,
        other => panic!("expected inline invocation summary, got {other:?}"),
    };
    let summary: serde_json::Value = serde_json::from_slice(contents).expect("valid summary json");
    assert_eq!(summary["command"], "test");
    assert_eq!(summary["exit_result_name"], "TESTS_FAILED");
    assert_eq!(summary["actions"]["local"], 1);
}

#[test]
fn finished_aborts_announced_events_without_payloads() {
    let mut converter = BazelEventConverter::default();
    let first_events = converter.convert(
        1,
        &trace_event(buck2_data::buck_event::Data::Instant(
            buck2_data::InstantEvent {
                data: Some(buck2_data::instant_event::Data::ConsoleMessage(
                    buck2_data::ConsoleMessage {
                        message: "starting".to_owned(),
                    },
                )),
            },
        )),
    );
    assert!(matches!(
        first_events[0].payload,
        Some(build_event::Payload::Started(_))
    ));

    let final_events = converter.convert(
        2,
        &trace_event(buck2_data::buck_event::Data::Record(
            buck2_data::RecordEvent {
                data: Some(buck2_data::record_event::Data::InvocationRecord(Box::new(
                    buck2_data::InvocationRecord {
                        outcome: Some(buck2_data::InvocationOutcome::Failed as i32),
                        exit_code: Some(1),
                        exit_result_name: Some("FAILED".to_owned()),
                        ..Default::default()
                    },
                ))),
            },
        )),
    );

    let aborted_index = final_events
        .iter()
        .position(|event| event.id.as_ref() == Some(&unstructured_command_line_id()))
        .expect("aborted unstructured command line event");
    let Some(build_event::Payload::Aborted(aborted)) = final_events[aborted_index].payload.as_ref()
    else {
        panic!("expected Aborted payload");
    };
    assert_eq!(aborted.reason, bep::aborted::AbortReason::Incomplete as i32);
    assert!(aborted.description.contains("announced by Buck2"));

    let finished_index = final_events
        .iter()
        .position(is_build_finished_event)
        .expect("build finished event");
    let logs_index = final_events
        .iter()
        .position(|event| {
            matches!(
                event.payload.as_ref(),
                Some(build_event::Payload::BuildToolLogs(_))
            )
        })
        .expect("build tool logs event");
    assert!(finished_index < aborted_index);
    assert!(aborted_index < logs_index);
    assert_eq!(logs_index, final_events.len() - 1);
    assert!(!final_events[finished_index].last_message);
    assert!(final_events[logs_index].last_message);
    assert!(final_events.iter().any(|event| {
        event.id.as_ref() == Some(&progress_id(1))
            && matches!(
                event.payload.as_ref(),
                Some(build_event::Payload::Progress(_))
            )
    }));
    assert!(!final_events.iter().any(|event| {
        event.id.as_ref() == Some(&progress_id(1))
            && matches!(
                event.payload.as_ref(),
                Some(build_event::Payload::Aborted(_))
            )
    }));
}

#[test]
fn command_profile_includes_buck_spans_and_lanes() {
    let mut converter = BazelEventConverter::default();
    let target = configured_target();
    let command_start = trace_event_at(
        1,
        0,
        0,
        buck2_data::buck_event::Data::SpanStart(buck2_data::SpanStartEvent {
            data: Some(buck2_data::span_start_event::Data::Command(
                buck2_data::CommandStart {
                    cli_args: vec!["buck2".to_owned(), "build".to_owned(), "//:main".to_owned()],
                    data: Some(buck2_data::command_start::Data::Build(
                        buck2_data::BuildCommandStart {},
                    )),
                    ..Default::default()
                },
            )),
        }),
    );
    converter.convert(1, &command_start);

    let analysis_start = trace_event_at(
        2,
        1,
        1_000,
        buck2_data::buck_event::Data::SpanStart(buck2_data::SpanStartEvent {
            data: Some(buck2_data::span_start_event::Data::Analysis(
                buck2_data::AnalysisStart {
                    target: Some(buck2_data::analysis_start::Target::StandardTarget(
                        target.clone(),
                    )),
                    rule: "genrule".to_owned(),
                },
            )),
        }),
    );
    converter.convert(2, &analysis_start);

    let analysis_end = trace_event_at(
        2,
        1,
        11_000,
        buck2_data::buck_event::Data::SpanEnd(buck2_data::SpanEndEvent {
            data: Some(buck2_data::span_end_event::Data::Analysis(
                buck2_data::AnalysisEnd {
                    target: Some(buck2_data::analysis_end::Target::StandardTarget(
                        target.clone(),
                    )),
                    rule: "genrule".to_owned(),
                    declared_actions: Some(1),
                    ..Default::default()
                },
            )),
            duration: Some(prost_types::Duration {
                seconds: 0,
                nanos: 10_000_000,
            }),
            ..Default::default()
        }),
    );
    converter.convert(3, &analysis_end);

    let action_key = buck2_data::ActionKey {
        owner: Some(buck2_data::action_key::Owner::TargetLabel(target.clone())),
        key: "action-key".to_owned(),
        ..Default::default()
    };
    let action_name = buck2_data::ActionName {
        category: "write".to_owned(),
        identifier: "main".to_owned(),
    };
    let action_start = trace_event_at(
        3,
        1,
        12_000,
        buck2_data::buck_event::Data::SpanStart(buck2_data::SpanStartEvent {
            data: Some(buck2_data::span_start_event::Data::ActionExecution(
                buck2_data::ActionExecutionStart {
                    key: Some(action_key.clone()),
                    kind: buck2_data::ActionKind::Write as i32,
                    name: Some(action_name.clone()),
                },
            )),
        }),
    );
    converter.convert(4, &action_start);

    let action_end = trace_event_at(
        3,
        1,
        32_000,
        buck2_data::buck_event::Data::SpanEnd(buck2_data::SpanEndEvent {
            data: Some(buck2_data::span_end_event::Data::ActionExecution(Box::new(
                buck2_data::ActionExecutionEnd {
                    key: Some(action_key),
                    kind: buck2_data::ActionKind::Write as i32,
                    name: Some(action_name),
                    execution_kind: buck2_data::ActionExecutionKind::Local as i32,
                    output_size: 42,
                    ..Default::default()
                },
            ))),
            duration: Some(prost_types::Duration {
                seconds: 0,
                nanos: 20_000_000,
            }),
            ..Default::default()
        }),
    );
    converter.convert(5, &action_end);

    let command_end = trace_event_at(
        1,
        0,
        50_000,
        buck2_data::buck_event::Data::SpanEnd(buck2_data::SpanEndEvent {
            data: Some(buck2_data::span_end_event::Data::Command(
                buck2_data::CommandEnd {
                    data: Some(buck2_data::command_end::Data::Build(
                        buck2_data::BuildCommandEnd::default(),
                    )),
                    is_success: true,
                    ..Default::default()
                },
            )),
            duration: Some(prost_types::Duration {
                seconds: 0,
                nanos: 50_000_000,
            }),
            ..Default::default()
        }),
    );
    let events = converter.convert(6, &command_end);
    let logs = events
        .iter()
        .find_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::BuildToolLogs(logs)) => Some(logs),
            _ => None,
        })
        .expect("build tool logs event");
    let profile_json = decode_profile_from_logs(logs);
    let trace_events = profile_json["traceEvents"]
        .as_array()
        .expect("trace events array");
    assert!(
        trace_events
            .iter()
            .filter(|event| event["ph"] == "X")
            .count()
            >= 3
    );
    assert!(
        trace_events
            .iter()
            .any(|event| { event["ph"] == "M" && event["args"]["name"] == "Buck2 command" })
    );
    assert!(
        trace_events
            .iter()
            .any(|event| { event["ph"] == "M" && event["args"]["name"] == "Buck2 analysis" })
    );
    assert!(
        trace_events
            .iter()
            .any(|event| event["ph"] == "M" && event["args"]["name"] == "Buck2 actions")
    );
    assert!(
        trace_events
            .iter()
            .any(|event| event["name"] == "analysis //pkg:main")
    );
    assert!(
        trace_events
            .iter()
            .any(|event| event["name"] == "write:main //pkg:main")
    );
}

#[test]
fn invocation_record_emits_build_finished_when_command_end_did_not() {
    let mut converter = BazelEventConverter::default();

    let final_events = converter.convert(
        1,
        &trace_event(buck2_data::buck_event::Data::Record(
            buck2_data::RecordEvent {
                data: Some(buck2_data::record_event::Data::InvocationRecord(Box::new(
                    buck2_data::InvocationRecord {
                        outcome: Some(buck2_data::InvocationOutcome::Failed as i32),
                        exit_code: Some(32),
                        exit_result_name: Some("TESTS_FAILED".to_owned()),
                        ..Default::default()
                    },
                ))),
            },
        )),
    );

    let finished = final_events
        .iter()
        .find_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::Finished(finished)) => Some(finished),
            _ => None,
        })
        .expect("build finished");
    assert!(!finished.overall_success);
    let exit_code = finished.exit_code.as_ref().expect("exit code");
    assert_eq!(exit_code.code, 32);
    assert_eq!(exit_code.name, "TESTS_FAILED");
}

#[test]
fn re_session_emits_remote_execution_metadata() {
    let mut converter = BazelEventConverter::default();
    let events = converter.convert(
        1,
        &trace_event(buck2_data::buck_event::Data::Instant(
            buck2_data::InstantEvent {
                data: Some(buck2_data::instant_event::Data::ReSession(
                    buck2_data::RemoteExecutionSessionCreated {
                        session_id: "re-session".to_owned(),
                        experiment_name: String::new(),
                        persistent_cache_mode: None,
                        logs_dir: None,
                    },
                )),
            },
        )),
    );

    let metadata = events
        .iter()
        .find_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::BuildMetadata(metadata)) => Some(metadata),
            _ => None,
        })
        .expect("build metadata");
    assert_eq!(
        metadata
            .metadata
            .get("REMOTE_EXECUTION_ENABLED")
            .map(String::as_str),
        Some("1")
    );
    assert_eq!(
        metadata
            .metadata
            .get("BUCK2_RE_SESSION_ID")
            .map(String::as_str),
        Some("re-session")
    );
}

#[test]
fn invocation_record_emits_version_control_metadata() {
    let mut converter = BazelEventConverter::default();
    let events = converter.convert(
        1,
        &trace_event(buck2_data::buck_event::Data::Record(
            buck2_data::RecordEvent {
                data: Some(buck2_data::record_event::Data::InvocationRecord(Box::new(
                    buck2_data::InvocationRecord {
                        outcome: Some(buck2_data::InvocationOutcome::Success as i32),
                        hg_revision: Some("abcdef123456".to_owned()),
                        has_local_changes: Some(true),
                        ..Default::default()
                    },
                ))),
            },
        )),
    );

    let metadata = events
        .iter()
        .find_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::BuildMetadata(metadata)) => Some(metadata),
            _ => None,
        })
        .expect("build metadata");
    assert_eq!(
        metadata.metadata.get("COMMIT_SHA").map(String::as_str),
        Some("abcdef123456")
    );
    assert_eq!(
        metadata
            .metadata
            .get("HAS_LOCAL_CHANGES")
            .map(String::as_str),
        Some("true")
    );
}

#[test]
fn non_command_event_synthesizes_started() {
    let mut converter = BazelEventConverter::default();
    let event = trace_event(buck2_data::buck_event::Data::Instant(
        buck2_data::InstantEvent {
            data: Some(buck2_data::instant_event::Data::ConsoleMessage(
                buck2_data::ConsoleMessage {
                    message: "hello".to_owned(),
                },
            )),
        },
    ));

    let events = converter.convert(1, &event);
    assert!(matches!(
        events[0].payload,
        Some(build_event::Payload::Started(_))
    ));
    assert!(
        events[0]
            .children
            .iter()
            .any(|child| child == &progress_id(0))
    );
    assert!(matches!(
        events[1].payload,
        Some(build_event::Payload::Progress(_))
    ));
    assert_eq!(events[1].id.as_ref(), Some(&progress_id(0)));
    assert_eq!(events[1].children, vec![progress_id(1)]);
}

#[test]
fn buck_cell_labels_are_normalized_for_bazel() {
    assert_eq!(normalize_buck_label("//:main").as_deref(), Some("//:main"));
    assert_eq!(
        normalize_buck_label("//root//:main").as_deref(),
        Some("//:main")
    );
    assert_eq!(
        normalize_buck_label("root//pkg:main").as_deref(),
        Some("//pkg:main")
    );
    assert_eq!(
        normalize_buck_label("//prelude//cpu:x86_64").as_deref(),
        Some("@prelude//cpu:x86_64")
    );
    assert_eq!(
        label_for_target(&buck2_data::TargetLabel {
            package: "root//pkg".to_owned(),
            name: "main".to_owned(),
        })
        .as_deref(),
        Some("//pkg:main")
    );
}

#[test]
fn final_completed_update_links_actions_to_target() {
    let mut converter = BazelEventConverter::default();
    let target = configured_target_with_package("root//", "main", "cfg");

    converter.convert(
        1,
        &trace_event(buck2_data::buck_event::Data::SpanEnd(
            buck2_data::SpanEndEvent {
                data: Some(buck2_data::span_end_event::Data::Analysis(
                    buck2_data::AnalysisEnd {
                        rule: "cxx_binary".to_owned(),
                        target: Some(buck2_data::analysis_end::Target::StandardTarget(
                            target.clone(),
                        )),
                        ..Default::default()
                    },
                )),
                ..Default::default()
            },
        )),
    );
    let action = converter.convert(
        2,
        &trace_event(buck2_data::buck_event::Data::SpanEnd(
            buck2_data::SpanEndEvent {
                data: Some(buck2_data::span_end_event::Data::ActionExecution(Box::new(
                    buck2_data::ActionExecutionEnd {
                        key: Some(buck2_data::ActionKey {
                            key: "action-key".to_owned(),
                            owner: Some(buck2_data::action_key::Owner::TargetLabel(target.clone())),
                            ..Default::default()
                        }),
                        outputs: vec![buck2_data::ActionOutput {
                            tiny_digest: "buck-out/main.o".to_owned(),
                            path: "buck-out/main.o".to_owned(),
                            digest: "abcd:10".to_owned(),
                            size: 10,
                            is_directory: false,
                        }],
                        ..Default::default()
                    },
                ))),
                ..Default::default()
            },
        )),
    );
    let final_events = converter.convert(
        3,
        &trace_event(buck2_data::buck_event::Data::Record(
            buck2_data::RecordEvent {
                data: Some(buck2_data::record_event::Data::InvocationRecord(Box::new(
                    buck2_data::InvocationRecord {
                        outcome: Some(buck2_data::InvocationOutcome::Success as i32),
                        ..Default::default()
                    },
                ))),
            },
        )),
    );

    let Some(build_event_id::Id::ActionCompleted(action_id)) =
        action[0].id.as_ref().and_then(|id| id.id.as_ref())
    else {
        panic!("expected ActionCompleted id");
    };
    assert_eq!(action_id.label, "//:main");
    let Some(build_event::Payload::Action(action_payload)) = action[0].payload.as_ref() else {
        panic!("expected ActionExecuted payload");
    };
    let primary_output = action_payload
        .primary_output
        .as_ref()
        .expect("successful action primary output");
    assert_eq!(primary_output.name, "buck-out/main.o");
    assert_eq!(primary_output.digest, "abcd:10");
    assert_eq!(primary_output.length, 10);
    assert!(primary_output.file.is_none());

    let completed_update = final_events
        .iter()
        .find(|event| {
            matches!(
                event.id.as_ref().and_then(|id| id.id.as_ref()),
                Some(build_event_id::Id::TargetCompleted(_))
            ) && !event.children.is_empty()
        })
        .expect("expected TargetComplete update with action children");
    let Some(build_event_id::Id::TargetCompleted(completed_id)) =
        completed_update.id.as_ref().and_then(|id| id.id.as_ref())
    else {
        panic!("expected TargetCompleted id");
    };
    assert_eq!(completed_id.label, "//:main");
    assert!(
        completed_update
            .children
            .iter()
            .any(|child| child == &action[0].id.clone().unwrap())
    );
    assert!(
        completed_update
            .children
            .iter()
            .any(|child| matches!(child.id, Some(build_event_id::Id::TargetSummary(_))))
    );
    let Some(build_event::Payload::Completed(completed)) = completed_update.payload.as_ref() else {
        panic!("expected TargetComplete payload");
    };
    assert_eq!(completed.output_group.len(), 1);
    assert_eq!(completed.important_output.len(), 1);
    let important_output = &completed.important_output[0];
    assert_eq!(important_output.name, "buck-out/main.o");
    assert_eq!(important_output.digest, "abcd:10");
    assert_eq!(important_output.length, 10);
    let target_summary = final_events
        .iter()
        .find_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::TargetSummary(summary)) => Some(summary),
            _ => None,
        })
        .expect("target summary event");
    assert!(target_summary.overall_build_success);
    assert_eq!(
        target_summary.overall_test_status,
        bep::TestStatus::NoStatus as i32
    );
    assert!(final_events.iter().any(|event| matches!(
        event.payload,
        Some(build_event::Payload::NamedSetOfFiles(_))
    )));
}

#[test]
fn final_completed_update_reports_directory_outputs() {
    let mut converter = BazelEventConverter::default();
    let target = configured_target_with_package("root//", "main", "cfg");

    converter.convert(
        1,
        &trace_event(buck2_data::buck_event::Data::SpanEnd(
            buck2_data::SpanEndEvent {
                data: Some(buck2_data::span_end_event::Data::Analysis(
                    buck2_data::AnalysisEnd {
                        target: Some(buck2_data::analysis_end::Target::StandardTarget(
                            target.clone(),
                        )),
                        ..Default::default()
                    },
                )),
                ..Default::default()
            },
        )),
    );
    converter.convert(
        2,
        &trace_event(buck2_data::buck_event::Data::SpanEnd(
            buck2_data::SpanEndEvent {
                data: Some(buck2_data::span_end_event::Data::ActionExecution(Box::new(
                    buck2_data::ActionExecutionEnd {
                        key: Some(buck2_data::ActionKey {
                            key: "directory-action".to_owned(),
                            owner: Some(buck2_data::action_key::Owner::TargetLabel(target)),
                            ..Default::default()
                        }),
                        outputs: vec![buck2_data::ActionOutput {
                            tiny_digest: "buck-out/main.resources".to_owned(),
                            path: "buck-out/main.resources".to_owned(),
                            digest: "tree-digest:42".to_owned(),
                            size: 42,
                            is_directory: true,
                        }],
                        ..Default::default()
                    },
                ))),
                ..Default::default()
            },
        )),
    );
    let final_events = converter.convert(
        3,
        &trace_event(buck2_data::buck_event::Data::Record(
            buck2_data::RecordEvent {
                data: Some(buck2_data::record_event::Data::InvocationRecord(Box::new(
                    buck2_data::InvocationRecord {
                        outcome: Some(buck2_data::InvocationOutcome::Success as i32),
                        ..Default::default()
                    },
                ))),
            },
        )),
    );

    let completed = final_events
        .iter()
        .find_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::Completed(completed))
                if !completed.directory_output.is_empty() =>
            {
                Some(completed)
            }
            _ => None,
        })
        .expect("TargetComplete with directory output");
    assert_eq!(completed.directory_output.len(), 1);
    let directory = &completed.directory_output[0];
    assert_eq!(directory.name, "buck-out/main.resources");
    assert_eq!(directory.digest, "tree-digest:42");
    assert_eq!(directory.length, 42);
    assert!(directory.file.is_none());
    assert_eq!(completed.output_group.len(), 1);
    assert_eq!(completed.important_output.len(), 1);
    assert_eq!(
        completed.important_output[0].name,
        "buck-out/main.resources"
    );
    let named_set = final_events
        .iter()
        .find_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::NamedSetOfFiles(named_set)) => Some(named_set),
            _ => None,
        })
        .expect("NamedSetOfFiles event");
    assert_eq!(named_set.files.len(), 1);
    assert_eq!(named_set.files[0].name, "buck-out/main.resources");
    assert_eq!(named_set.files[0].digest, "tree-digest:42");
    assert_eq!(named_set.files[0].length, 42);
    assert!(named_set.files[0].file.is_none());
}

#[test]
fn final_completed_update_links_tests_to_target() {
    let mut converter = BazelEventConverter::default();
    let target = configured_target();

    let test_events = convert_through_end_of_results(
        &mut converter,
        1,
        &trace_event(buck2_data::buck_event::Data::SpanEnd(
            buck2_data::SpanEndEvent {
                data: Some(buck2_data::span_end_event::Data::TestRun(Box::new(
                    buck2_data::TestRunEnd {
                        suite: Some(buck2_data::TestSuite {
                            suite_name: "suite".to_owned(),
                            test_names: vec!["test_passes".to_owned()],
                            target_label: Some(target.clone()),
                            labels: vec!["ci".to_owned(), "small".to_owned()],
                        }),
                        command_report: Some(buck2_data::CommandExecution {
                            details: Some(buck2_data::CommandExecutionDetails {
                                signed_exit_code: Some(0),
                                ..Default::default()
                            }),
                            status: Some(buck2_data::command_execution::Status::Success(
                                buck2_data::command_execution::Success {},
                            )),
                            ..Default::default()
                        }),
                        timeout: Some(prost_types::Duration {
                            seconds: 45,
                            nanos: 0,
                        }),
                        ..Default::default()
                    },
                ))),
                ..Default::default()
            },
        )),
    );
    let test_result_id = test_events
        .iter()
        .find_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::TestResult(_)) => event.id.clone(),
            _ => None,
        })
        .expect("expected TestResult event");
    let test_summary_id = test_events
        .iter()
        .find_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::TestSummary(_)) => event.id.clone(),
            _ => None,
        })
        .expect("expected TestSummary event");

    let final_events = converter.convert(
        2,
        &trace_event(buck2_data::buck_event::Data::Record(
            buck2_data::RecordEvent {
                data: Some(buck2_data::record_event::Data::InvocationRecord(Box::new(
                    buck2_data::InvocationRecord {
                        outcome: Some(buck2_data::InvocationOutcome::Success as i32),
                        ..Default::default()
                    },
                ))),
            },
        )),
    );

    let completed_update = final_events
        .iter()
        .find(|event| {
            matches!(
                event.id.as_ref().and_then(|id| id.id.as_ref()),
                Some(build_event_id::Id::TargetCompleted(_))
            ) && !event.children.is_empty()
        })
        .expect("expected TargetComplete update with test children");
    assert!(
        completed_update
            .children
            .iter()
            .any(|child| child == &test_result_id)
    );
    assert!(
        completed_update
            .children
            .iter()
            .any(|child| child == &test_summary_id)
    );
    let Some(build_event::Payload::Completed(completed)) = completed_update.payload.as_ref() else {
        panic!("expected TargetComplete payload");
    };
    assert_eq!(completed.tag, vec!["ci", "small"]);
    assert_eq!(completed.test_timeout_seconds, 45);
    assert_eq!(
        completed
            .test_timeout
            .as_ref()
            .map(|timeout| timeout.seconds),
        Some(45)
    );
    let target_summary = final_events
        .iter()
        .find_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::TargetSummary(summary)) => Some(summary),
            _ => None,
        })
        .expect("target summary event");
    assert!(target_summary.overall_build_success);
    assert_eq!(
        target_summary.overall_test_status,
        bep::TestStatus::Passed as i32
    );
}

#[test]
fn remote_cached_tests_report_cache_metadata() {
    let mut converter = BazelEventConverter::default();
    let target = configured_target();

    let test_events = convert_through_end_of_results(
        &mut converter,
        1,
        &trace_event(buck2_data::buck_event::Data::SpanEnd(
            buck2_data::SpanEndEvent {
                data: Some(buck2_data::span_end_event::Data::TestRun(Box::new(
                    buck2_data::TestRunEnd {
                        suite: Some(buck2_data::TestSuite {
                            suite_name: "suite".to_owned(),
                            test_names: vec!["test_passes".to_owned()],
                            target_label: Some(target),
                            labels: Vec::new(),
                        }),
                        command_report: Some(buck2_data::CommandExecution {
                            details: Some(buck2_data::CommandExecutionDetails {
                                signed_exit_code: Some(0),
                                command_kind: Some(buck2_data::CommandExecutionKind {
                                    command: Some(
                                        buck2_data::command_execution_kind::Command::RemoteCommand(
                                            buck2_data::RemoteCommand {
                                                cache_hit: true,
                                                ..Default::default()
                                            },
                                        ),
                                    ),
                                }),
                                ..Default::default()
                            }),
                            status: Some(buck2_data::command_execution::Status::Success(
                                buck2_data::command_execution::Success {},
                            )),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                ))),
                ..Default::default()
            },
        )),
    );

    let result = test_events
        .iter()
        .find_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::TestResult(result)) => Some(result),
            _ => None,
        })
        .expect("expected TestResult event");
    assert!(
        result
            .execution_info
            .as_ref()
            .expect("test execution info")
            .cached_remotely
    );

    let summary = test_events
        .iter()
        .find_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::TestSummary(summary)) => Some(summary),
            _ => None,
        })
        .expect("expected TestSummary event");
    assert_eq!(summary.total_num_cached, 1);
}

fn test_run_end_event(
    target: &buck2_data::ConfiguredTargetLabel,
    exit_code: i32,
) -> buck2_data::BuckEvent {
    let status = if exit_code == 0 {
        buck2_data::command_execution::Status::Success(buck2_data::command_execution::Success {})
    } else {
        buck2_data::command_execution::Status::Failure(
            buck2_data::command_execution::Failure::default(),
        )
    };
    trace_event(buck2_data::buck_event::Data::SpanEnd(
        buck2_data::SpanEndEvent {
            data: Some(buck2_data::span_end_event::Data::TestRun(Box::new(
                buck2_data::TestRunEnd {
                    suite: Some(buck2_data::TestSuite {
                        suite_name: "suite".to_owned(),
                        test_names: Vec::new(),
                        target_label: Some(target.clone()),
                        labels: Vec::new(),
                    }),
                    command_report: Some(buck2_data::CommandExecution {
                        details: Some(buck2_data::CommandExecutionDetails {
                            signed_exit_code: Some(exit_code),
                            ..Default::default()
                        }),
                        status: Some(status),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            ))),
            ..Default::default()
        },
    ))
}

fn test_case_event(
    target: &buck2_data::ConfiguredTargetLabel,
    status: buck2_data::TestStatus,
    msg: &str,
) -> buck2_data::BuckEvent {
    trace_event(buck2_data::buck_event::Data::Instant(
        buck2_data::InstantEvent {
            data: Some(buck2_data::instant_event::Data::TestResult(
                buck2_data::TestResult {
                    name: "test_fails".to_owned(),
                    status: status as i32,
                    msg: Some(buck2_data::test_result::OptionalMsg {
                        msg: msg.to_owned(),
                    }),
                    target_label: Some(target.clone()),
                    ..Default::default()
                },
            )),
        },
    ))
}

fn end_of_test_results_event() -> buck2_data::BuckEvent {
    trace_event(buck2_data::buck_event::Data::Instant(
        buck2_data::InstantEvent {
            data: Some(buck2_data::instant_event::Data::EndOfTestResults(
                buck2_data::EndOfTestResults::default(),
            )),
        },
    ))
}

fn test_discovery_event(target: &buck2_data::ConfiguredTargetLabel) -> buck2_data::BuckEvent {
    trace_event(buck2_data::buck_event::Data::SpanStart(
        buck2_data::SpanStartEvent {
            data: Some(buck2_data::span_start_event::Data::TestDiscovery(
                buck2_data::TestDiscoveryStart {
                    suite_name: "suite".to_owned(),
                    target_label: Some(target.clone()),
                    labels: Vec::new(),
                },
            )),
        },
    ))
}

fn count_test_events(events: &[bep::BuildEvent]) -> (usize, usize) {
    let results = events
        .iter()
        .filter(|e| matches!(e.payload, Some(build_event::Payload::TestResult(_))))
        .count();
    let summaries = events
        .iter()
        .filter(|e| matches!(e.payload, Some(build_event::Payload::TestSummary(_))))
        .count();
    (results, summaries)
}

/// buck2's test runner reports a target's per-test result after the run's span ends
/// (buck2_test_runner src/runner.rs), so the summary must wait for it to carry its log.
#[test]
fn test_run_waits_for_its_test_result_reported_after_the_span_end() {
    let mut converter = BazelEventConverter::default();
    let target = configured_target();

    let at_end = converter.convert(1, &test_run_end_event(&target, 1));
    assert_eq!(
        count_test_events(&at_end),
        (0, 0),
        "TestResult and TestSummary went out before the run's test result arrived"
    );

    let at_case = converter.convert(
        2,
        &test_case_event(&target, buck2_data::TestStatus::Fail, "expected true"),
    );
    assert_eq!(count_test_events(&at_case), (1, 1));
    let summary = at_case
        .iter()
        .find_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::TestSummary(summary)) => Some(summary),
            _ => None,
        })
        .expect("TestSummary");
    let log = summary
        .failed
        .iter()
        .find(|file| file.name == "test.log")
        .expect("test summary log");
    let Some(bep::file::File::Contents(contents)) = log.file.as_ref() else {
        panic!("expected an inline test log, got {:?}", log.file);
    };
    assert!(
        std::str::from_utf8(contents)
            .expect("utf8")
            .contains("test_fails: expected true"),
        "the summary's log is missing the test case reported after the span end"
    );

    let at_end_of_results = converter.convert(3, &end_of_test_results_event());
    assert_eq!(count_test_events(&at_end_of_results), (0, 0), "sent twice");
    assert!(converter.held_test_ends.is_empty());
    assert!(
        converter.test_cases.is_empty(),
        "a case was kept after its summary"
    );
}

/// A test command's PatternExpanded goes out with its first target event, so a test target
/// configured later needs an announcement of its own for BuildBuddy's target tracker.
#[test]
fn test_target_configured_after_the_pattern_expansion_is_announced_first() {
    let mut converter = BazelEventConverter::default();
    let first = configured_target();
    let second = configured_target_with_package("pkg", "second", "cfg");
    let second_id = target_configured_id("//pkg:second".to_owned());

    converter.convert(
        1,
        &trace_event(buck2_data::buck_event::Data::SpanStart(
            buck2_data::SpanStartEvent {
                data: Some(buck2_data::span_start_event::Data::Command(
                    buck2_data::CommandStart {
                        cli_args: vec![
                            "buck2".to_owned(),
                            "test".to_owned(),
                            "//pkg/...".to_owned(),
                        ],
                        data: Some(buck2_data::command_start::Data::Test(
                            buck2_data::TestCommandStart {},
                        )),
                        ..Default::default()
                    },
                )),
            },
        )),
    );
    let mut first_events = converter.convert(2, &test_discovery_event(&first));
    first_events.extend(converter.convert(3, &test_run_end_event(&first, 0)));
    first_events.extend(converter.convert(
        4,
        &test_case_event(&first, buck2_data::TestStatus::Pass, ""),
    ));
    let first_expansion = first_events
        .iter()
        .find(|event| matches!(event.payload, Some(build_event::Payload::Expanded(_))))
        .expect("the first PatternExpanded");
    assert!(!first_expansion.children.contains(&second_id));

    let later = converter.convert(5, &test_discovery_event(&second));
    let announced = later
        .iter()
        .position(|event| {
            matches!(event.payload, Some(build_event::Payload::Expanded(_)))
                && event.children.contains(&second_id)
        })
        .expect("a PatternExpanded naming the late test target");
    let configured = later
        .iter()
        .position(|event| event.id.as_ref() == Some(&second_id))
        .expect("the late target's TargetConfigured");
    assert!(
        announced < configured,
        "announced after its TargetConfigured"
    );
}

/// Converts a test run's span end and then the stream's EndOfTestResults, the order a test
/// command sends them in, and returns the events of both.
fn convert_through_end_of_results(
    converter: &mut BazelEventConverter,
    sequence: i64,
    event: &buck2_data::BuckEvent,
) -> Vec<bep::BuildEvent> {
    let mut events = converter.convert(sequence, event);
    events.extend(converter.convert(
        sequence + 1,
        &trace_event(buck2_data::buck_event::Data::Instant(
            buck2_data::InstantEvent {
                data: Some(buck2_data::instant_event::Data::EndOfTestResults(
                    buck2_data::EndOfTestResults::default(),
                )),
            },
        )),
    ));
    events
}

#[test]
fn test_summary_includes_test_case_logs() {
    let mut converter = BazelEventConverter::default();
    let target = configured_target();
    let testcase = converter.convert(
        1,
        &trace_event(buck2_data::buck_event::Data::Instant(
            buck2_data::InstantEvent {
                data: Some(buck2_data::instant_event::Data::TestResult(
                    buck2_data::TestResult {
                        name: "test_fails".to_owned(),
                        status: buck2_data::TestStatus::Fail as i32,
                        msg: Some(buck2_data::test_result::OptionalMsg {
                            msg: "expected true".to_owned(),
                        }),
                        details: "assertion details".to_owned(),
                        target_label: Some(target.clone()),
                        ..Default::default()
                    },
                )),
            },
        )),
    );
    assert!(!testcase.iter().any(|event| matches!(
        event.payload,
        Some(build_event::Payload::TestResult(_)) | Some(build_event::Payload::TestSummary(_))
    )));

    let test_events = converter.convert(
        2,
        &trace_event(buck2_data::buck_event::Data::SpanEnd(
            buck2_data::SpanEndEvent {
                data: Some(buck2_data::span_end_event::Data::TestRun(Box::new(
                    buck2_data::TestRunEnd {
                        suite: Some(buck2_data::TestSuite {
                            suite_name: "suite".to_owned(),
                            test_names: vec!["test_fails".to_owned()],
                            target_label: Some(target),
                            labels: Vec::new(),
                        }),
                        command_report: Some(buck2_data::CommandExecution {
                            details: Some(buck2_data::CommandExecutionDetails {
                                signed_exit_code: Some(1),
                                ..Default::default()
                            }),
                            status: Some(buck2_data::command_execution::Status::Failure(
                                buck2_data::command_execution::Failure::default(),
                            )),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                ))),
                ..Default::default()
            },
        )),
    );

    let summary = test_events
        .iter()
        .find_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::TestSummary(summary)) => Some(summary),
            _ => None,
        })
        .expect("expected TestSummary event");
    assert!(summary.passed.is_empty());
    let log = summary
        .failed
        .iter()
        .find(|file| file.name == "test.log")
        .expect("test summary log");
    let contents = match log.file.as_ref() {
        Some(bep::file::File::Contents(contents)) => contents,
        other => panic!("expected inline test log, got {other:?}"),
    };
    let contents = std::str::from_utf8(contents).expect("test log utf8");
    assert!(contents.contains("test_fails: expected true"));
}

#[test]
fn test_result_details_are_streamed_to_progress() {
    let mut converter = BazelEventConverter::default();
    let target = configured_target();

    let events = converter.convert(
        1,
        &trace_event(buck2_data::buck_event::Data::Instant(
            buck2_data::InstantEvent {
                data: Some(buck2_data::instant_event::Data::TestResult(
                    buck2_data::TestResult {
                        name: "gh_facebook_buck2//app/buck2_core:soft_error".to_owned(),
                        status: buck2_data::TestStatus::Pass as i32,
                        duration: Some(prost_types::Duration {
                            seconds: 0,
                            nanos: 30_000_000,
                        }),
                        details: "---- STDOUT ----\nrunning 2 tests\n---- STDERR ----\n".to_owned(),
                        target_label: Some(target.clone()),
                        ..Default::default()
                    },
                )),
            },
        )),
    );

    let progress = progress_payload(&events);
    assert_eq!(progress.stdout, "");
    assert!(
        progress
            .stderr
            .contains("✓ Pass: gh_facebook_buck2//app/buck2_core:soft_error (0.0s)")
    );
    assert!(progress.stderr.contains("---- STDOUT ----"));
    assert!(progress.stderr.contains("running 2 tests"));
    assert!(progress.stderr.contains("---- STDERR ----"));

    let without_details = converter.convert(
        2,
        &trace_event(buck2_data::buck_event::Data::Instant(
            buck2_data::InstantEvent {
                data: Some(buck2_data::instant_event::Data::TestResult(
                    buck2_data::TestResult {
                        name: "quiet_test".to_owned(),
                        status: buck2_data::TestStatus::Pass as i32,
                        target_label: Some(target),
                        ..Default::default()
                    },
                )),
            },
        )),
    );
    assert!(
        !without_details
            .iter()
            .any(|event| matches!(event.payload, Some(build_event::Payload::Progress(_))))
    );
}

#[test]
fn test_events_include_legacy_timing_millis() {
    let mut converter = BazelEventConverter::default();
    let target = configured_target();

    let test_events = convert_through_end_of_results(
        &mut converter,
        1,
        &trace_event_at(
            1,
            0,
            5_000_000,
            buck2_data::buck_event::Data::SpanEnd(buck2_data::SpanEndEvent {
                data: Some(buck2_data::span_end_event::Data::TestRun(Box::new(
                    buck2_data::TestRunEnd {
                        suite: Some(buck2_data::TestSuite {
                            suite_name: "suite".to_owned(),
                            test_names: vec!["test_passes".to_owned()],
                            target_label: Some(target),
                            labels: Vec::new(),
                        }),
                        command_report: Some(buck2_data::CommandExecution {
                            details: Some(buck2_data::CommandExecutionDetails {
                                signed_exit_code: Some(0),
                                ..Default::default()
                            }),
                            status: Some(buck2_data::command_execution::Status::Success(
                                buck2_data::command_execution::Success {},
                            )),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                ))),
                duration: Some(prost_types::Duration {
                    seconds: 2,
                    nanos: 500_000_000,
                }),
                ..Default::default()
            }),
        ),
    );

    let result = test_events
        .iter()
        .find_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::TestResult(result)) => Some(result),
            _ => None,
        })
        .expect("expected TestResult event");
    assert_eq!(result.test_attempt_start_millis_epoch, 3_500);
    assert_eq!(result.test_attempt_duration_millis, 2_500);

    let summary = test_events
        .iter()
        .find_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::TestSummary(summary)) => Some(summary),
            _ => None,
        })
        .expect("expected TestSummary event");
    assert_eq!(summary.first_start_time_millis, 3_500);
    assert_eq!(summary.last_stop_time_millis, 6_000);
    assert_eq!(summary.total_run_duration_millis, 2_500);
}

#[test]
fn test_execution_info_includes_timing_breakdown() {
    let mut converter = BazelEventConverter::default();
    let target = configured_target();

    let test_events = convert_through_end_of_results(
        &mut converter,
        1,
        &trace_event(buck2_data::buck_event::Data::SpanEnd(
            buck2_data::SpanEndEvent {
                data: Some(buck2_data::span_end_event::Data::TestRun(Box::new(
                    buck2_data::TestRunEnd {
                        suite: Some(buck2_data::TestSuite {
                            suite_name: "suite".to_owned(),
                            test_names: vec!["test_passes".to_owned()],
                            target_label: Some(target),
                            labels: Vec::new(),
                        }),
                        command_report: Some(buck2_data::CommandExecution {
                            details: Some(buck2_data::CommandExecutionDetails {
                                signed_exit_code: Some(0),
                                metadata: Some(buck2_data::CommandExecutionMetadata {
                                    wall_time: Some(prost_types::Duration {
                                        seconds: 3,
                                        nanos: 0,
                                    }),
                                    execution_time: Some(prost_types::Duration {
                                        seconds: 2,
                                        nanos: 0,
                                    }),
                                    input_materialization_duration: Some(prost_types::Duration {
                                        seconds: 0,
                                        nanos: 500_000_000,
                                    }),
                                    queue_duration: Some(prost_types::Duration {
                                        seconds: 0,
                                        nanos: 400_000_000,
                                    }),
                                    hashing_duration: Some(prost_types::Duration {
                                        seconds: 0,
                                        nanos: 100_000_000,
                                    }),
                                    suspend_duration: Some(prost_types::Duration {
                                        seconds: 0,
                                        nanos: 50_000_000,
                                    }),
                                    ..Default::default()
                                }),
                                ..Default::default()
                            }),
                            status: Some(buck2_data::command_execution::Status::Success(
                                buck2_data::command_execution::Success {},
                            )),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                ))),
                ..Default::default()
            },
        )),
    );

    let result = test_events
        .iter()
        .find_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::TestResult(result)) => Some(result),
            _ => None,
        })
        .expect("expected TestResult event");
    let timing = result
        .execution_info
        .as_ref()
        .and_then(|info| info.timing_breakdown.as_ref())
        .expect("test execution timing breakdown");
    assert_eq!(timing.name, "totalTime");
    assert_eq!(timing.time_millis, 3_000);
    assert_eq!(timing.time.as_ref().unwrap().seconds, 3);

    let child_millis = |name: &str| {
        timing
            .child
            .iter()
            .find(|child| child.name == name)
            .map(|child| child.time_millis)
    };
    assert_eq!(child_millis("parseTime"), Some(0));
    assert_eq!(child_millis("fetchTime"), Some(0));
    assert_eq!(child_millis("queueTime"), Some(400));
    assert_eq!(child_millis("uploadTime"), Some(0));
    assert_eq!(child_millis("setupTime"), Some(0));
    assert_eq!(child_millis("inputMaterializationTime"), Some(500));
    assert_eq!(child_millis("executionWallTime"), Some(2_000));
    assert_eq!(child_millis("processOutputsTime"), Some(0));
    assert_eq!(child_millis("networkTime"), Some(0));
    assert_eq!(child_millis("hashingTime"), Some(100));
    assert_eq!(child_millis("suspendTime"), Some(50));
}

#[test]
fn test_execution_info_includes_resource_usage() {
    let mut converter = BazelEventConverter::default();
    let target = configured_target();

    let test_events = convert_through_end_of_results(
        &mut converter,
        1,
        &trace_event(buck2_data::buck_event::Data::SpanEnd(
            buck2_data::SpanEndEvent {
                data: Some(buck2_data::span_end_event::Data::TestRun(Box::new(
                    buck2_data::TestRunEnd {
                        suite: Some(buck2_data::TestSuite {
                            suite_name: "suite".to_owned(),
                            test_names: vec!["test_passes".to_owned()],
                            target_label: Some(target),
                            labels: Vec::new(),
                        }),
                        command_report: Some(buck2_data::CommandExecution {
                            details: Some(buck2_data::CommandExecutionDetails {
                                signed_exit_code: Some(0),
                                metadata: Some(buck2_data::CommandExecutionMetadata {
                                    execution_stats: Some(buck2_data::CommandExecutionStats {
                                        memory_peak: Some(123_456),
                                        cpu_instructions_user: Some(10),
                                        cpu_instructions_kernel: Some(20),
                                        ..Default::default()
                                    }),
                                    ..Default::default()
                                }),
                                ..Default::default()
                            }),
                            status: Some(buck2_data::command_execution::Status::Success(
                                buck2_data::command_execution::Success {},
                            )),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                ))),
                ..Default::default()
            },
        )),
    );

    let result = test_events
        .iter()
        .find_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::TestResult(result)) => Some(result),
            _ => None,
        })
        .expect("expected TestResult event");
    let execution_info = result.execution_info.as_ref().expect("test execution info");
    let usage_value = |name: &str| {
        execution_info
            .resource_usage
            .iter()
            .find(|usage| usage.name == name)
            .map(|usage| usage.value)
    };
    assert_eq!(usage_value("memory_peak_bytes"), Some(123_456));
    assert_eq!(usage_value("cpu_instructions_user"), Some(10));
    assert_eq!(usage_value("cpu_instructions_kernel"), Some(20));
}

#[test]
fn analysis_only_target_completes_at_invocation_end() {
    let mut converter = BazelEventConverter::default();
    let target = configured_target_with_package("root//", "main", "cfg");

    let analysis_end = converter.convert(
        1,
        &trace_event(buck2_data::buck_event::Data::SpanEnd(
            buck2_data::SpanEndEvent {
                data: Some(buck2_data::span_end_event::Data::Analysis(
                    buck2_data::AnalysisEnd {
                        rule: "cxx_binary".to_owned(),
                        target: Some(buck2_data::analysis_end::Target::StandardTarget(target)),
                        ..Default::default()
                    },
                )),
                ..Default::default()
            },
        )),
    );
    assert!(
        !analysis_end
            .iter()
            .any(|event| matches!(event.payload, Some(build_event::Payload::Completed(_))))
    );

    let final_events = converter.convert(
        2,
        &trace_event(buck2_data::buck_event::Data::Record(
            buck2_data::RecordEvent {
                data: Some(buck2_data::record_event::Data::InvocationRecord(Box::new(
                    buck2_data::InvocationRecord {
                        outcome: Some(buck2_data::InvocationOutcome::Success as i32),
                        ..Default::default()
                    },
                ))),
            },
        )),
    );

    let completed = final_events
        .iter()
        .find_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::Completed(completed)) => Some(completed),
            _ => None,
        })
        .expect("analysis-only target completion");
    assert!(completed.success);
}

#[test]
fn configured_targets_are_deduplicated() {
    let mut converter = BazelEventConverter::default();
    let target = configured_target_with_package("root//", "main", "cfg");
    let event = trace_event(buck2_data::buck_event::Data::SpanStart(
        buck2_data::SpanStartEvent {
            data: Some(buck2_data::span_start_event::Data::Analysis(
                buck2_data::AnalysisStart {
                    rule: "cxx_binary".to_owned(),
                    target: Some(buck2_data::analysis_start::Target::StandardTarget(target)),
                },
            )),
        },
    ));

    let first = converter.convert(1, &event);
    let configured = first
        .iter()
        .find(|event| matches!(event.payload, Some(build_event::Payload::Configured(_))))
        .expect("configured target event");
    let Some(build_event_id::Id::TargetCompleted(completed_id)) =
        configured.children[0].id.as_ref()
    else {
        panic!("expected configured target to announce completion");
    };
    assert_eq!(completed_id.label, "//:main");
    assert_eq!(completed_id.configuration.as_ref().unwrap().id, "cfg");

    let second = converter.convert(2, &event);
    assert!(
        !second
            .iter()
            .any(|event| matches!(event.payload, Some(build_event::Payload::Configured(_))))
    );
}

#[test]
fn test_rule_configured_targets_have_default_test_size() {
    let mut converter = BazelEventConverter::default();
    let target = configured_target();
    let events = converter.convert(
        1,
        &trace_event(buck2_data::buck_event::Data::SpanStart(
            buck2_data::SpanStartEvent {
                data: Some(buck2_data::span_start_event::Data::Analysis(
                    buck2_data::AnalysisStart {
                        rule: "prelude//rules.bzl:rust_test".to_owned(),
                        target: Some(buck2_data::analysis_start::Target::StandardTarget(target)),
                    },
                )),
            },
        )),
    );

    let configured = events
        .iter()
        .find_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::Configured(configured)) => Some(configured),
            _ => None,
        })
        .expect("configured target event");
    assert_eq!(configured.target_kind, "prelude//rules.bzl:rust_test rule");
    assert_eq!(configured.test_size, bep::TestSize::Medium as i32);
}

#[test]
fn test_discovery_labels_update_configured_tags() {
    let mut converter = BazelEventConverter::default();
    let target = configured_target();

    let start = trace_event(buck2_data::buck_event::Data::SpanStart(
        buck2_data::SpanStartEvent {
            data: Some(buck2_data::span_start_event::Data::TestDiscovery(
                buck2_data::TestDiscoveryStart {
                    suite_name: "suite".to_owned(),
                    target_label: Some(target.clone()),
                    labels: Vec::new(),
                },
            )),
        },
    ));
    assert!(
        converter
            .convert(1, &start)
            .iter()
            .any(|event| matches!(event.payload, Some(build_event::Payload::Configured(_))))
    );

    let end = trace_event(buck2_data::buck_event::Data::SpanEnd(
        buck2_data::SpanEndEvent {
            data: Some(buck2_data::span_end_event::Data::TestDiscovery(Box::new(
                buck2_data::TestDiscoveryEnd {
                    suite_name: "suite".to_owned(),
                    target_label: Some(target),
                    labels: vec!["ci".to_owned(), "small".to_owned()],
                    ..Default::default()
                },
            ))),
            ..Default::default()
        },
    ));
    let configured = converter
        .convert(2, &end)
        .into_iter()
        .find_map(|event| match event.payload {
            Some(build_event::Payload::Configured(configured)) => Some(configured),
            _ => None,
        })
        .expect("updated configured target event");
    assert_eq!(configured.tag, vec!["ci", "small"]);
    assert_eq!(configured.test_size, bep::TestSize::Small as i32);
}

#[test]
fn target_action_and_test_events_use_stable_ids() {
    let mut converter = BazelEventConverter::default();
    let target = configured_target();

    converter.convert(
        1,
        &trace_event(buck2_data::buck_event::Data::SpanStart(
            buck2_data::SpanStartEvent {
                data: Some(buck2_data::span_start_event::Data::Command(
                    buck2_data::CommandStart {
                        data: Some(buck2_data::command_start::Data::Build(
                            buck2_data::BuildCommandStart {},
                        )),
                        ..Default::default()
                    },
                )),
            },
        )),
    );

    let configured = converter.convert(
        2,
        &trace_event(buck2_data::buck_event::Data::SpanStart(
            buck2_data::SpanStartEvent {
                data: Some(buck2_data::span_start_event::Data::Analysis(
                    buck2_data::AnalysisStart {
                        rule: "cxx_binary".to_owned(),
                        target: Some(buck2_data::analysis_start::Target::StandardTarget(
                            target.clone(),
                        )),
                    },
                )),
            },
        )),
    );
    let completed = converter.convert(
        3,
        &trace_event(buck2_data::buck_event::Data::SpanEnd(
            buck2_data::SpanEndEvent {
                data: Some(buck2_data::span_end_event::Data::Analysis(
                    buck2_data::AnalysisEnd {
                        rule: "cxx_binary".to_owned(),
                        target: Some(buck2_data::analysis_end::Target::StandardTarget(
                            target.clone(),
                        )),
                        ..Default::default()
                    },
                )),
                ..Default::default()
            },
        )),
    );
    let action = converter.convert(
        4,
        &trace_event(buck2_data::buck_event::Data::SpanEnd(
            buck2_data::SpanEndEvent {
                data: Some(buck2_data::span_end_event::Data::ActionExecution(Box::new(
                    buck2_data::ActionExecutionEnd {
                        key: Some(buck2_data::ActionKey {
                            key: "action-key".to_owned(),
                            owner: Some(buck2_data::action_key::Owner::TargetLabel(target.clone())),
                            ..Default::default()
                        }),
                        name: Some(buck2_data::ActionName {
                            category: "cxx_compile".to_owned(),
                            identifier: "main.cpp".to_owned(),
                        }),
                        failed: true,
                        outputs: vec![buck2_data::ActionOutput {
                            tiny_digest: "buck-out/main.o".to_owned(),
                            path: "buck-out/main.o".to_owned(),
                            digest: "abcd:10".to_owned(),
                            size: 10,
                            is_directory: false,
                        }],
                        commands: vec![buck2_data::CommandExecution {
                            details: Some(buck2_data::CommandExecutionDetails {
                                signed_exit_code: Some(1),
                                cmd_stdout: "compiler stdout".to_owned(),
                                cmd_stderr: "compile failed".to_owned(),
                                command_kind: Some(buck2_data::CommandExecutionKind {
                                    command: Some(
                                        buck2_data::command_execution_kind::Command::LocalCommand(
                                            buck2_data::LocalCommand {
                                                argv: vec!["cc".to_owned(), "main.cpp".to_owned()],
                                                ..Default::default()
                                            },
                                        ),
                                    ),
                                }),
                                ..Default::default()
                            }),
                            status: Some(buck2_data::command_execution::Status::Failure(
                                buck2_data::command_execution::Failure::default(),
                            )),
                            ..Default::default()
                        }],
                        ..Default::default()
                    },
                ))),
                ..Default::default()
            },
        )),
    );
    let testcase = converter.convert(
        5,
        &trace_event(buck2_data::buck_event::Data::Instant(
            buck2_data::InstantEvent {
                data: Some(buck2_data::instant_event::Data::TestResult(
                    buck2_data::TestResult {
                        name: "test_passes".to_owned(),
                        status: buck2_data::TestStatus::Pass as i32,
                        target_label: Some(target.clone()),
                        details: "passed".to_owned(),
                        ..Default::default()
                    },
                )),
            },
        )),
    );
    assert!(!testcase.iter().any(|event| matches!(
        event.payload,
        Some(build_event::Payload::TestResult(_)) | Some(build_event::Payload::TestSummary(_))
    )));
    assert!(
        progress_payloads(&testcase)
            .iter()
            .any(|progress| progress.stderr.contains("✓ Pass: test_passes"))
    );
    let test_result = converter.convert(
        6,
        &trace_event(buck2_data::buck_event::Data::SpanEnd(
            buck2_data::SpanEndEvent {
                data: Some(buck2_data::span_end_event::Data::TestRun(Box::new(
                    buck2_data::TestRunEnd {
                        suite: Some(buck2_data::TestSuite {
                            suite_name: "suite".to_owned(),
                            test_names: vec!["test_passes".to_owned()],
                            target_label: Some(target.clone()),
                            labels: Vec::new(),
                        }),
                        command_report: Some(buck2_data::CommandExecution {
                            details: Some(buck2_data::CommandExecutionDetails {
                                signed_exit_code: Some(0),
                                cmd_stdout: "test stdout".to_owned(),
                                command_kind: Some(buck2_data::CommandExecutionKind {
                                    command: Some(
                                        buck2_data::command_execution_kind::Command::LocalCommand(
                                            buck2_data::LocalCommand {
                                                argv: vec!["test-binary".to_owned()],
                                                ..Default::default()
                                            },
                                        ),
                                    ),
                                }),
                                ..Default::default()
                            }),
                            status: Some(buck2_data::command_execution::Status::Success(
                                buck2_data::command_execution::Success {},
                            )),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                ))),
                ..Default::default()
            },
        )),
    );

    let Some(build_event_id::Id::TargetConfigured(configured_id)) =
        configured[0].id.as_ref().and_then(|id| id.id.as_ref())
    else {
        panic!("expected TargetConfigured id");
    };
    assert_eq!(configured_id.label, "//pkg:main");
    assert!(matches!(
        configured[0].payload,
        Some(build_event::Payload::Configured(_))
    ));

    assert!(
        !completed
            .iter()
            .any(|event| matches!(event.payload, Some(build_event::Payload::Completed(_))))
    );

    let Some(build_event_id::Id::ActionCompleted(action_id)) =
        action[0].id.as_ref().and_then(|id| id.id.as_ref())
    else {
        panic!("expected ActionCompleted id");
    };
    assert_eq!(action_id.label, "//pkg:main");
    assert_eq!(action_id.configuration.as_ref().unwrap().id, "cfg");
    assert!(matches!(
        action[0].payload,
        Some(build_event::Payload::Action(bep::ActionExecuted {
            success: false,
            ..
        }))
    ));
    let Some(build_event::Payload::Action(action_payload)) = action[0].payload.as_ref() else {
        panic!("expected ActionExecuted payload");
    };
    assert!(action_payload.primary_output.is_none());
    let action_stdout = match action_payload
        .stdout
        .as_ref()
        .and_then(|file| file.file.as_ref())
    {
        Some(bep::file::File::Contents(contents)) => contents,
        other => panic!("expected inline action stdout, got {other:?}"),
    };
    assert_eq!(
        std::str::from_utf8(action_stdout).expect("action stdout utf8"),
        "compiler stdout"
    );
    let action_stderr = match action_payload
        .stderr
        .as_ref()
        .and_then(|file| file.file.as_ref())
    {
        Some(bep::file::File::Contents(contents)) => contents,
        other => panic!("expected inline action stderr, got {other:?}"),
    };
    assert_eq!(
        std::str::from_utf8(action_stderr).expect("action stderr utf8"),
        "compile failed"
    );
    assert_eq!(
        action_payload
            .failure_detail
            .as_ref()
            .map(|detail| detail.message.as_str()),
        Some("Action failed for //pkg:main: compile failed")
    );
    assert_eq!(action_payload.strategy_details.len(), 1);
    assert_eq!(action_payload.strategy_details[0].type_url, STRUCT_TYPE_URL);
    let strategy_details = Struct::decode(action_payload.strategy_details[0].value.as_slice())
        .expect("strategy details struct");
    assert_eq!(
        struct_string_field(&strategy_details, "strategy"),
        Some("local")
    );
    assert_eq!(
        struct_string_field(&strategy_details, "runner"),
        Some("local")
    );
    assert_eq!(
        struct_string_field(&strategy_details, "label"),
        Some("//pkg:main")
    );
    assert_eq!(
        struct_string_field(&strategy_details, "mnemonic"),
        Some("cxx_compile")
    );
    assert_eq!(struct_string_field(&strategy_details, "argv0"), Some("cc"));
    assert_eq!(
        struct_number_field(&strategy_details, "exit_code"),
        Some(1.0)
    );

    let Some(build_event_id::Id::TestResult(test_id)) =
        test_result[0].id.as_ref().and_then(|id| id.id.as_ref())
    else {
        panic!("expected TestResult id");
    };
    assert_eq!(test_id.label, "//pkg:main");
    assert_eq!(test_id.configuration.as_ref().unwrap().id, "cfg");
    assert!(matches!(
        test_result[0].payload,
        Some(build_event::Payload::TestResult(bep::TestResult {
            status,
            ..
        })) if status == bep::TestStatus::Passed as i32
    ));
    let Some(build_event::Payload::TestResult(result)) = test_result[0].payload.as_ref() else {
        panic!("expected TestResult payload");
    };
    assert!(
        result
            .test_action_output
            .iter()
            .any(|file| file.name == "test.log")
    );
    assert!(
        result
            .test_action_output
            .iter()
            .any(|file| file.name == "test.xml")
    );
    let Some(build_event::Payload::TestSummary(summary)) = test_result[1].payload.as_ref() else {
        panic!("expected TestSummary payload");
    };
    let summary_log = summary
        .passed
        .iter()
        .find(|file| file.name == "test.log")
        .and_then(|file| file.file.as_ref())
        .expect("test summary log");
    let bep::file::File::Contents(summary_log) = summary_log else {
        panic!("expected inline test summary log");
    };
    assert!(
        std::str::from_utf8(summary_log)
            .expect("test summary log utf8")
            .contains("test_passes: passed")
    );

    let final_events = converter.convert(
        7,
        &trace_event(buck2_data::buck_event::Data::Record(
            buck2_data::RecordEvent {
                data: Some(buck2_data::record_event::Data::InvocationRecord(Box::new(
                    buck2_data::InvocationRecord {
                        outcome: Some(buck2_data::InvocationOutcome::Failed as i32),
                        exit_code: Some(1),
                        exit_result_name: Some("FAILED".to_owned()),
                        ..Default::default()
                    },
                ))),
            },
        )),
    );
    let completed = final_events
        .iter()
        .find_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::Completed(completed)) if !event.children.is_empty() => {
                Some(completed)
            }
            _ => None,
        })
        .expect("failed target completion");
    assert_eq!(
        completed
            .failure_detail
            .as_ref()
            .map(|detail| detail.message.as_str()),
        Some("Target failed: //pkg:main")
    );
    let finished = final_events
        .iter()
        .find_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::Finished(finished)) => Some(finished),
            _ => None,
        })
        .expect("build finished");
    assert_eq!(
        finished
            .failure_detail
            .as_ref()
            .map(|detail| detail.message.as_str()),
        Some("Buck2 invocation failed with FAILED (1)")
    );
}

fn command_end_event(
    data: buck2_data::command_end::Data,
    is_success: bool,
    build_completed: Option<bool>,
) -> buck2_data::BuckEvent {
    trace_event(buck2_data::buck_event::Data::SpanEnd(
        buck2_data::SpanEndEvent {
            data: Some(buck2_data::span_end_event::Data::Command(
                buck2_data::CommandEnd {
                    data: Some(data),
                    is_success,
                    build_result: build_completed
                        .map(|build_completed| buck2_data::BuildResult { build_completed }),
                },
            )),
            ..Default::default()
        },
    ))
}

fn end_of_test_results_with_exit_code(exit_code: i32) -> buck2_data::BuckEvent {
    trace_event(buck2_data::buck_event::Data::Instant(
        buck2_data::InstantEvent {
            data: Some(buck2_data::instant_event::Data::EndOfTestResults(
                buck2_data::EndOfTestResults { exit_code },
            )),
        },
    ))
}

/// The BuildFinished exit code, its name, and overall_success, and the outcome and exit code
/// in buck2-invocation.json, which has to say the same.
fn finished_outcome(events: &[bep::BuildEvent]) -> (i32, String, bool, serde_json::Value) {
    let finished = events
        .iter()
        .find_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::Finished(finished)) => Some(finished),
            _ => None,
        })
        .expect("BuildFinished");
    let exit_code = finished.exit_code.as_ref().expect("exit code");
    let summary = events
        .iter()
        .find_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::BuildToolLogs(logs)) => logs
                .log
                .iter()
                .find(|file| file.name == "buck2-invocation.json"),
            _ => None,
        })
        .and_then(|file| match file.file.as_ref() {
            Some(bep::file::File::Contents(contents)) => {
                serde_json::from_slice::<serde_json::Value>(contents).ok()
            }
            _ => None,
        })
        .expect("buck2-invocation.json");
    (
        exit_code.code,
        exit_code.name.clone(),
        finished.overall_success,
        serde_json::json!([summary["outcome"], summary["exit_code"]]),
    )
}

/// A build with failed targets returns Ok with the failures in BuildResponse.errors
/// (buck2_server_commands build.rs), so `is_success` is true and only `build_completed`
/// says the build failed.
#[test]
fn build_with_errors_finishes_as_build_failure() {
    let mut converter = BazelEventConverter::default();
    let events = converter.convert(
        1,
        &command_end_event(
            buck2_data::command_end::Data::Build(buck2_data::BuildCommandEnd::default()),
            true,
            Some(false),
        ),
    );
    assert_eq!(
        finished_outcome(&events),
        (
            1,
            "BUILD_FAILURE".to_owned(),
            false,
            serde_json::json!(["failed", 1])
        )
    );
}

#[test]
fn clean_build_finishes_as_success() {
    let mut converter = BazelEventConverter::default();
    let events = converter.convert(
        1,
        &command_end_event(
            buck2_data::command_end::Data::Build(buck2_data::BuildCommandEnd::default()),
            true,
            Some(true),
        ),
    );
    assert_eq!(
        finished_outcome(&events),
        (
            0,
            "SUCCESS".to_owned(),
            true,
            serde_json::json!(["success", 0])
        )
    );
}

/// A test run whose tests fail still returns Ok with every target built, so the failure is
/// only in the test events: the executor's exit code, which `buck2 test` exits with.
#[test]
fn failed_test_run_finishes_as_tests_failed() {
    let mut converter = BazelEventConverter::default();
    let target = configured_target();
    converter.convert(
        1,
        &test_case_event(&target, buck2_data::TestStatus::Fail, "expected true"),
    );
    converter.convert(2, &end_of_test_results_with_exit_code(32));
    let events = converter.convert(
        3,
        &command_end_event(
            buck2_data::command_end::Data::Test(buck2_data::TestCommandEnd::default()),
            true,
            Some(true),
        ),
    );
    assert_eq!(
        finished_outcome(&events),
        (
            3,
            "TESTS_FAILED".to_owned(),
            false,
            serde_json::json!(["failed", 3])
        )
    );
}

/// Without an EndOfTestResults, as when the executor dies before sending it, a failing
/// result is what is left to go on.
#[test]
fn failing_test_result_without_end_of_results_finishes_as_tests_failed() {
    let mut converter = BazelEventConverter::default();
    let target = configured_target();
    converter.convert(
        1,
        &test_case_event(&target, buck2_data::TestStatus::Timeout, "timed out"),
    );
    let events = converter.convert(
        2,
        &command_end_event(
            buck2_data::command_end::Data::Test(buck2_data::TestCommandEnd::default()),
            true,
            Some(true),
        ),
    );
    assert_eq!(finished_outcome(&events).1, "TESTS_FAILED");
}

#[test]
fn passing_test_run_finishes_as_success() {
    let mut converter = BazelEventConverter::default();
    let target = configured_target();
    converter.convert(
        1,
        &test_case_event(&target, buck2_data::TestStatus::Pass, ""),
    );
    converter.convert(2, &end_of_test_results_with_exit_code(0));
    let events = converter.convert(
        3,
        &command_end_event(
            buck2_data::command_end::Data::Test(buck2_data::TestCommandEnd::default()),
            true,
            Some(true),
        ),
    );
    assert_eq!(finished_outcome(&events).1, "SUCCESS");
}

/// A test whose targets fail to build is a build failure, as in Bazel, whatever the tests
/// that did run reported.
#[test]
fn test_run_with_build_errors_finishes_as_build_failure() {
    let mut converter = BazelEventConverter::default();
    converter.convert(1, &end_of_test_results_with_exit_code(32));
    let events = converter.convert(
        2,
        &command_end_event(
            buck2_data::command_end::Data::Test(buck2_data::TestCommandEnd::default()),
            true,
            Some(false),
        ),
    );
    assert_eq!(finished_outcome(&events).1, "BUILD_FAILURE");
}

/// The options of the canonical command line, as BuildBuddy's invocation model reads them
/// (app/invocation/invocation_model.tsx at 231c9ae, lines 218-227): name to value.
fn canonical_options(events: &[bep::BuildEvent]) -> BTreeMap<String, String> {
    let canonical = events
        .iter()
        .find_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::StructuredCommandLine(command_line))
                if command_line.command_line_label == CANONICAL_COMMAND_LINE_LABEL =>
            {
                Some(command_line)
            }
            _ => None,
        })
        .expect("canonical structured command line");
    let mut options = BTreeMap::new();
    for section in &canonical.sections {
        if let Some(cl::command_line_section::SectionType::OptionList(list)) =
            section.section_type.as_ref()
        {
            for option in &list.option {
                options.insert(option.option_name.clone(), option.option_value.clone());
            }
        }
    }
    options
}

/// BuildBuddy's `getCache()` label (invocation_model.tsx at 231c9ae, lines 391-405), up to
/// the first branch: "Cache off" unless `remote_cache` or `remote_executor` has a value.
fn page_cache_label(options: &BTreeMap<String, String>) -> &'static str {
    let set = |name: &str| options.get(name).is_some_and(|value| !value.is_empty());
    if !set("remote_cache") && !set("remote_executor") {
        "Cache off"
    } else {
        "Cache on"
    }
}

fn command_start_with_args(args: &[&str]) -> buck2_data::BuckEvent {
    trace_event(buck2_data::buck_event::Data::SpanStart(
        buck2_data::SpanStartEvent {
            data: Some(buck2_data::span_start_event::Data::Command(
                buck2_data::CommandStart {
                    cli_args: args.iter().map(|arg| (*arg).to_owned()).collect(),
                    data: Some(buck2_data::command_start::Data::Build(
                        buck2_data::BuildCommandStart {},
                    )),
                    ..Default::default()
                },
            )),
        },
    ))
}

fn converter_with_services(remote_cache: bool, remote_executor: bool) -> BazelEventConverter {
    let mut converter = BazelEventConverter::default();
    converter.set_remote_services(BesRemoteServices {
        remote_cache,
        remote_executor,
    });
    converter
}

#[test]
fn canonical_command_line_reports_the_re_client_services() {
    let mut converter = converter_with_services(true, true);
    let events = converter.convert(1, &command_start_with_args(&["buck2", "build", "//:main"]));
    let options = canonical_options(&events);
    assert_eq!(
        options.get("remote_cache").map(String::as_str),
        Some(RE_CLIENT_OPTION_VALUE)
    );
    assert_eq!(
        options.get("remote_executor").map(String::as_str),
        Some(RE_CLIENT_OPTION_VALUE)
    );
    assert_eq!(page_cache_label(&options), "Cache on");
}

#[test]
fn canonical_command_line_reports_a_cache_without_an_executor() {
    let mut converter = converter_with_services(true, false);
    let events = converter.convert(1, &command_start_with_args(&["buck2", "build", "//:main"]));
    let options = canonical_options(&events);
    assert!(options.contains_key("remote_cache"));
    assert!(!options.contains_key("remote_executor"));
    assert_eq!(page_cache_label(&options), "Cache on");
}

#[test]
fn canonical_command_line_has_no_remote_options_without_an_re_client() {
    let mut converter = BazelEventConverter::default();
    let events = converter.convert(1, &command_start_with_args(&["buck2", "build", "//:main"]));
    let options = canonical_options(&events);
    assert!(!options.contains_key("remote_cache"));
    assert!(!options.contains_key("remote_executor"));
    assert_eq!(page_cache_label(&options), "Cache off");
}

#[test]
fn command_line_flags_win_over_the_re_client_services() {
    let mut converter = converter_with_services(true, true);
    let events = converter.convert(
        1,
        &command_start_with_args(&[
            "buck2",
            "build",
            "--remote-cache=grpc://cache.example.com",
            "--remote-executor=grpc://engine.example.com",
            "//:main",
        ]),
    );
    let canonical = events
        .iter()
        .find_map(|event| match event.payload.as_ref() {
            Some(build_event::Payload::StructuredCommandLine(command_line))
                if command_line.command_line_label == CANONICAL_COMMAND_LINE_LABEL =>
            {
                Some(command_line)
            }
            _ => None,
        })
        .expect("canonical structured command line");
    let names = canonical
        .sections
        .iter()
        .filter_map(|section| match section.section_type.as_ref() {
            Some(cl::command_line_section::SectionType::OptionList(list)) => Some(list),
            _ => None,
        })
        .flat_map(|list| list.option.iter().map(|option| option.option_name.as_str()))
        .collect::<Vec<_>>();
    assert_eq!(
        names.iter().filter(|name| **name == "remote_cache").count(),
        1
    );
    assert_eq!(
        names
            .iter()
            .filter(|name| **name == "remote_executor")
            .count(),
        1
    );
    let options = canonical_options(&events);
    assert_eq!(options["remote_cache"], "grpc://cache.example.com");
    assert_eq!(options["remote_executor"], "grpc://engine.example.com");
}

#[test]
fn local_only_and_no_remote_cache_keep_their_meaning() {
    let mut converter = converter_with_services(true, true);
    let events = converter.convert(
        1,
        &command_start_with_args(&["buck2", "build", "--local-only", "//:main"]),
    );
    let options = canonical_options(&events);
    assert!(!options.contains_key("remote_executor"));
    assert_eq!(
        options.get("remote_cache").map(String::as_str),
        Some(RE_CLIENT_OPTION_VALUE)
    );

    let mut converter = converter_with_services(true, true);
    let events = converter.convert(
        1,
        &command_start_with_args(&["buck2", "build", "--no-remote-cache", "//:main"]),
    );
    let options = canonical_options(&events);
    // `--no-remote-cache` arrives from argv as `remote_cache=0`, and no second option joins it.
    assert_eq!(options.get("remote_cache").map(String::as_str), Some("0"));
}

#[test]
fn invocation_records_report_the_re_client_services() {
    let args = ["buck2".to_owned(), "build".to_owned(), "//:main".to_owned()];
    let event = canonical_structured_command_line_event_from_args(
        &args,
        "build",
        Vec::new(),
        BesRemoteServices {
            remote_cache: true,
            remote_executor: true,
        },
    );
    let options = canonical_options(std::slice::from_ref(&event));
    assert_eq!(page_cache_label(&options), "Cache on");
}

/// Invocation pages can be readable without signing in, so the stream says that a cache
/// and an executor are configured and never where: the converter is never handed an
/// address, and nothing it emits for a command spells one.
#[test]
fn remote_options_carry_no_address() {
    let mut converter = converter_with_services(true, true);
    let events = converter.convert(1, &command_start_with_args(&["buck2", "build", "//:main"]));
    for event in &events {
        let encoded = format!("{event:?}");
        for needle in ["grpc://", "grpcs://"] {
            assert!(
                !encoded.contains(needle),
                "{needle} appears in an emitted event: {encoded}"
            );
        }
    }
    let options = canonical_options(&events);
    assert_eq!(options["remote_cache"], RE_CLIENT_OPTION_VALUE);
}
