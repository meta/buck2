/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::time::SystemTime;

use bes_grpc_proto::google::devtools::build::v1::PublishLifecycleEventRequest;
use bes_grpc_proto::google::devtools::build::v1::publish_build_event_server::PublishBuildEvent;
use bes_grpc_proto::google::devtools::build::v1::publish_build_event_server::PublishBuildEventServer;
use buck2_wrapper_common::invocation_id::TraceId;
use google_grpc_proto::google::bytestream::QueryWriteStatusRequest;
use google_grpc_proto::google::bytestream::QueryWriteStatusResponse;
use google_grpc_proto::google::bytestream::ReadRequest;
use google_grpc_proto::google::bytestream::ReadResponse;
use google_grpc_proto::google::bytestream::WriteResponse;
use google_grpc_proto::google::bytestream::byte_stream_server::ByteStream;
use google_grpc_proto::google::bytestream::byte_stream_server::ByteStreamServer;

use super::*;

fn command_start_data() -> buck2_data::buck_event::Data {
    buck2_data::buck_event::Data::SpanStart(buck2_data::SpanStartEvent {
        data: Some(buck2_data::CommandStart::default().into()),
    })
}

fn invocation_record_data() -> buck2_data::buck_event::Data {
    buck2_data::buck_event::Data::Record(buck2_data::RecordEvent {
        data: Some(record_event::Data::InvocationRecord(Box::default())),
    })
}

fn make_message(
    trace_id: Option<&str>,
    message_key: Option<i64>,
    data: buck2_data::buck_event::Data,
) -> Message {
    let event = buck2_data::BuckEvent {
        timestamp: Some(SystemTime::now().into()),
        trace_id: trace_id.unwrap_or_default().to_owned(),
        span_id: 0,
        parent_id: 0,
        data: Some(data),
    };
    Message {
        category: "test".to_owned(),
        message: event.encode_to_vec(),
        message_key,
    }
}

#[test]
fn normalize_invocation_id_is_deterministic_for_invalid_input() {
    let normalized_1 = normalize_invocation_id("not-a-uuid");
    let normalized_2 = normalize_invocation_id("not-a-uuid");
    assert_eq!(normalized_1, normalized_2);
    assert!(uuid::Uuid::parse_str(&normalized_1).is_ok());
}

#[test]
fn parsed_message_preserves_per_event_trace_id() {
    let trace_a = TraceId::new().to_string();
    let trace_b = TraceId::new().to_string();

    let message_a = make_message(Some(&trace_a), Some(1), command_start_data());
    let message_b = make_message(Some(&trace_b), Some(2), command_start_data());

    let parsed_a = ParsedMessage::from_message(&message_a).expect("valid message");
    let parsed_b = ParsedMessage::from_message(&message_b).expect("valid message");

    assert_eq!(parsed_a.build_id, trace_a);
    assert_eq!(parsed_a.invocation_id, trace_a);
    assert_eq!(parsed_b.build_id, trace_b);
    assert_eq!(parsed_b.invocation_id, trace_b);
    assert_ne!(parsed_a.invocation_id, parsed_b.invocation_id);
}

#[test]
fn parsed_message_uses_message_key_when_trace_id_is_missing() {
    let message = make_message(None, Some(42), command_start_data());
    let parsed = ParsedMessage::from_message(&message).expect("valid message");
    assert_eq!(parsed.build_id, normalize_invocation_id("42"));
    assert_eq!(parsed.invocation_id, normalize_invocation_id("42"));
}

#[test]
fn parsed_message_marks_nil_trace_as_daemon_scoped() {
    let daemon = make_message(
        Some(&TraceId::null().to_string()),
        Some(1),
        command_start_data(),
    );
    let command = make_message(
        Some(&TraceId::new().to_string()),
        Some(1),
        command_start_data(),
    );
    assert!(
        ParsedMessage::from_message(&daemon)
            .expect("valid message")
            .is_daemon_scoped
    );
    assert!(
        !ParsedMessage::from_message(&command)
            .expect("valid message")
            .is_daemon_scoped
    );
}

#[test]
fn parsed_message_uses_random_uuid_only_when_ids_are_missing() {
    let message_a = make_message(None, None, command_start_data());
    let message_b = make_message(None, None, command_start_data());
    let parsed_a = ParsedMessage::from_message(&message_a).expect("valid message");
    let parsed_b = ParsedMessage::from_message(&message_b).expect("valid message");

    assert!(uuid::Uuid::parse_str(&parsed_a.build_id).is_ok());
    assert!(uuid::Uuid::parse_str(&parsed_a.invocation_id).is_ok());
    assert_eq!(parsed_a.build_id, parsed_a.invocation_id);

    assert!(uuid::Uuid::parse_str(&parsed_b.build_id).is_ok());
    assert!(uuid::Uuid::parse_str(&parsed_b.invocation_id).is_ok());
    assert_eq!(parsed_b.build_id, parsed_b.invocation_id);

    // Random fallback should avoid forcing all such events into one stream.
    assert_ne!(parsed_a.build_id, parsed_b.build_id);
}

#[test]
fn bes_backend_accepts_grpc_and_grpcs_endpoints() {
    assert_eq!(
        bes_backend(Some("grpc://localhost:8980")).unwrap(),
        "http://localhost:8980"
    );
    assert_eq!(
        bes_backend(Some("grpcs://example.com:443")).unwrap(),
        "https://example.com:443"
    );
}

#[test]
fn bes_backend_rejects_non_grpc_endpoints() {
    for endpoint in [
        "http://localhost:8980",
        "https://localhost:8980",
        "localhost:8980",
    ] {
        assert!(
            bes_backend(Some(endpoint)).is_err(),
            "expected `{}` to be rejected",
            endpoint
        );
    }
}

#[test]
fn endpoint_authority_extracts_host_port() {
    assert_eq!(
        endpoint_authority("http://localhost:1985/foo").as_deref(),
        Some("localhost:1985")
    );
    assert_eq!(
        endpoint_authority("https://bes.example.com").as_deref(),
        Some("bes.example.com")
    );
}

#[test]
fn re_client_cas_endpoint_defaults_to_tls() {
    assert_eq!(
        re_client_cas_endpoint("remote.buildbuddy.io").as_deref(),
        Some("https://remote.buildbuddy.io")
    );
    assert_eq!(
        re_client_cas_endpoint("grpc://localhost:1985").as_deref(),
        Some("http://localhost:1985")
    );
    assert_eq!(
        re_client_cas_endpoint("grpcs://remote.buildbuddy.io").as_deref(),
        Some("https://remote.buildbuddy.io")
    );
}

#[test]
fn bazel_artifact_upload_defaults_to_re_client_cas() {
    let config = BesConfig {
        event_format: BesEventFormat::Bazel,
        re_client_cas_address: Some("remote.buildbuddy.io".to_owned()),
        re_client_instance_name: Some("instance".to_owned()),
        ..Default::default()
    };
    let connection = ConnectionConfig {
        endpoint: "https://bes.example.com".to_owned(),
        headers: Vec::new(),
        tls: BesTls::default(),
    };
    let upload = BazelArtifactUploadConfig::from_bes(&config, &connection)
        .unwrap()
        .unwrap();
    assert_eq!(upload.endpoint, "https://remote.buildbuddy.io");
    assert_eq!(upload.uri_authority, "remote.buildbuddy.io");
    assert_eq!(upload.instance_name, "instance");
    assert_eq!(upload.max_bytes, 10 * 1024 * 1024);
}

#[test]
fn bytestream_uri_includes_instance_prefix() {
    assert_eq!(
        bytestream_uri("localhost:1985", "", "abc", 3),
        "bytestream://localhost:1985/blobs/abc/3"
    );
    assert_eq!(
        bytestream_uri("localhost:1985", "remote/instance", "abc", 3),
        "bytestream://localhost:1985/remote/instance/blobs/abc/3"
    );
}

fn test_artifact_upload_config() -> BazelArtifactUploadConfig {
    BazelArtifactUploadConfig {
        endpoint: "test://bytestream".to_owned(),
        headers: Vec::new(),
        tls: BesTls::default(),
        instance_name: "remote/instance".to_owned(),
        uri_authority: "localhost:1985".to_owned(),
        max_bytes: 1024,
        grpc_timeout: Duration::from_secs(1),
        channel: BesChannelSettings::default(),
    }
}

#[tokio::test]
async fn upload_event_files_adds_named_set_uris_from_digest() {
    let hash = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let mut uploader = BazelArtifactUploader::new(test_artifact_upload_config(), Arc::default());
    let mut event = bazel_bep_proto::build_event_stream::BuildEvent {
        id: None,
        children: Vec::new(),
        payload: Some(
            bazel_bep_proto::build_event_stream::build_event::Payload::NamedSetOfFiles(
                bazel_bep_proto::build_event_stream::NamedSetOfFiles {
                    files: vec![bazel_bep_proto::build_event_stream::File {
                        name: "buck-out/gen/root/main".to_owned(),
                        path_prefix: Vec::new(),
                        file: None,
                        digest: format!("{hash}:3"),
                        length: 3,
                    }],
                    file_sets: Vec::new(),
                },
            ),
        ),
        last_message: false,
    };

    uploader.upload_event_files(&mut event).await;

    let Some(bazel_bep_proto::build_event_stream::build_event::Payload::NamedSetOfFiles(files)) =
        event.payload
    else {
        panic!("expected named set");
    };
    let uri = match files.files[0].file.as_ref() {
        Some(bazel_bep_proto::build_event_stream::file::File::Uri(uri)) => uri,
        other => panic!("expected URI, got {other:?}"),
    };
    assert_eq!(
        uri,
        &format!("bytestream://localhost:1985/remote/instance/blobs/{hash}/3")
    );
}

/// BuildBuddy's Timing tab reads the profile only from a `command.profile.gz` tool log with a
/// `bytestream://` URI (app/invocation/invocation_timing_card.tsx at v2.310.0); one left
/// inline reads as "Could not find profile info".
#[tokio::test]
async fn upload_event_files_moves_the_command_profile_into_the_cas() {
    let profile = b"\x1f\x8b profile".to_vec();
    let hash = lower_hex(&Sha256::digest(&profile));
    let mut uploader = BazelArtifactUploader::new(test_artifact_upload_config(), Arc::default());
    let mut event = bazel_bep_proto::build_event_stream::BuildEvent {
        id: None,
        children: Vec::new(),
        payload: Some(
            bazel_bep_proto::build_event_stream::build_event::Payload::BuildToolLogs(
                bazel_bep_proto::build_event_stream::BuildToolLogs {
                    log: vec![bazel_bep_proto::build_event_stream::File {
                        name: "command.profile.gz".to_owned(),
                        path_prefix: Vec::new(),
                        file: Some(bazel_bep_proto::build_event_stream::file::File::Contents(
                            profile.clone(),
                        )),
                        digest: String::new(),
                        length: 0,
                    }],
                },
            ),
        ),
        last_message: true,
    };

    uploader.upload_event_files(&mut event).await;

    let Some(bazel_bep_proto::build_event_stream::build_event::Payload::BuildToolLogs(logs)) =
        event.payload
    else {
        panic!("expected build tool logs");
    };
    let log = &logs.log[0];
    assert_eq!(log.name, "command.profile.gz");
    assert_eq!(
        log.file,
        Some(bazel_bep_proto::build_event_stream::file::File::Uri(
            format!(
                "bytestream://localhost:1985/remote/instance/blobs/{hash}/{}",
                profile.len()
            )
        ))
    );
    assert_eq!(uploader.test_writes.len(), 1);
    assert_eq!(uploader.test_writes[0].data, profile);
}

#[tokio::test]
async fn upload_event_files_leaves_directory_named_set_files_without_uri() {
    let directory = bazel_bep_proto::build_event_stream::File {
        name: "buck-out/gen/root/tree".to_owned(),
        path_prefix: Vec::new(),
        file: None,
        digest: "tree-digest:42".to_owned(),
        length: 42,
    };
    let mut uploader = BazelArtifactUploader::new(test_artifact_upload_config(), Arc::default());
    uploader.observe_bazel_events(&[bazel_bep_proto::build_event_stream::BuildEvent {
        id: None,
        children: Vec::new(),
        payload: Some(
            bazel_bep_proto::build_event_stream::build_event::Payload::Completed(
                bazel_bep_proto::build_event_stream::TargetComplete {
                    directory_output: vec![directory.clone()],
                    ..Default::default()
                },
            ),
        ),
        last_message: false,
    }]);
    let mut event = bazel_bep_proto::build_event_stream::BuildEvent {
        id: None,
        children: Vec::new(),
        payload: Some(
            bazel_bep_proto::build_event_stream::build_event::Payload::NamedSetOfFiles(
                bazel_bep_proto::build_event_stream::NamedSetOfFiles {
                    files: vec![directory],
                    file_sets: Vec::new(),
                },
            ),
        ),
        last_message: false,
    };

    uploader.upload_event_files(&mut event).await;

    assert!(uploader.test_writes.is_empty());
    let Some(bazel_bep_proto::build_event_stream::build_event::Payload::NamedSetOfFiles(files)) =
        event.payload
    else {
        panic!("expected named set");
    };
    assert!(files.files[0].file.is_none());
    assert_eq!(files.files[0].digest, "tree-digest:42");
    assert_eq!(files.files[0].length, 42);
}

#[tokio::test]
async fn upload_event_files_uploads_named_set_local_files() {
    let contents = b"abc";
    let mut hasher = Sha256::new();
    hasher.update(contents);
    let hash = lower_hex(&hasher.finalize());
    let repo_path =
        std::env::temp_dir().join(format!("buck2-bes-client-test-{}", uuid::Uuid::new_v4()));
    let output_path = repo_path.join("buck-out/gen/root/main");
    std::fs::create_dir_all(output_path.parent().unwrap()).unwrap();
    std::fs::write(&output_path, contents).unwrap();
    let mut uploader = BazelArtifactUploader::new(test_artifact_upload_config(), Arc::default());
    let mut metadata = buck2_hash::IntentionallyStdHashMap::new();
    metadata.insert(
        "REPO_ROOT".to_owned(),
        repo_path.to_string_lossy().into_owned(),
    );
    uploader.observe_buck_event(&buck2_data::BuckEvent {
        timestamp: None,
        trace_id: String::new(),
        span_id: 0,
        parent_id: 0,
        data: Some(buck2_data::buck_event::Data::SpanStart(
            buck2_data::SpanStartEvent {
                data: Some(
                    buck2_data::CommandStart {
                        metadata,
                        ..Default::default()
                    }
                    .into(),
                ),
            },
        )),
    });
    let mut event = bazel_bep_proto::build_event_stream::BuildEvent {
        id: None,
        children: Vec::new(),
        payload: Some(
            bazel_bep_proto::build_event_stream::build_event::Payload::NamedSetOfFiles(
                bazel_bep_proto::build_event_stream::NamedSetOfFiles {
                    files: vec![bazel_bep_proto::build_event_stream::File {
                        name: "buck-out/gen/root/main".to_owned(),
                        path_prefix: Vec::new(),
                        file: None,
                        digest: "buck-digest:3".to_owned(),
                        length: 3,
                    }],
                    file_sets: Vec::new(),
                },
            ),
        ),
        last_message: false,
    };

    uploader.upload_event_files(&mut event).await;

    assert_eq!(uploader.test_writes.len(), 1);
    assert_eq!(uploader.test_writes[0].data, contents);
    assert!(
        uploader.test_writes[0]
            .resource_name
            .contains(&format!("blobs/{hash}/3"))
    );
    let Some(bazel_bep_proto::build_event_stream::build_event::Payload::NamedSetOfFiles(files)) =
        event.payload
    else {
        panic!("expected named set");
    };
    assert_eq!(files.files[0].digest, format!("{hash}:3"));
    assert_eq!(files.files[0].length, 3);
    let uri = match files.files[0].file.as_ref() {
        Some(bazel_bep_proto::build_event_stream::file::File::Uri(uri)) => uri,
        other => panic!("expected URI, got {other:?}"),
    };
    assert_eq!(
        uri,
        &format!("bytestream://localhost:1985/remote/instance/blobs/{hash}/3")
    );
    std::fs::remove_dir_all(repo_path).ok();
}

/// A local output whose digest is a CAS digest is named by it and not written again.
#[tokio::test]
async fn upload_event_files_names_local_outputs_by_their_cas_digest_without_writing() {
    let contents = b"abc";
    let mut hasher = Sha256::new();
    hasher.update(contents);
    let hash = lower_hex(&hasher.finalize());
    let repo_path =
        std::env::temp_dir().join(format!("buck2-bes-client-test-{}", uuid::Uuid::new_v4()));
    let output_path = repo_path.join("buck-out/gen/root/main");
    std::fs::create_dir_all(output_path.parent().unwrap()).unwrap();
    std::fs::write(&output_path, contents).unwrap();
    let mut uploader = BazelArtifactUploader::new(test_artifact_upload_config(), Arc::default());
    let mut metadata = buck2_hash::IntentionallyStdHashMap::new();
    metadata.insert(
        "REPO_ROOT".to_owned(),
        repo_path.to_string_lossy().into_owned(),
    );
    uploader.observe_buck_event(&buck2_data::BuckEvent {
        timestamp: None,
        trace_id: String::new(),
        span_id: 0,
        parent_id: 0,
        data: Some(buck2_data::buck_event::Data::SpanStart(
            buck2_data::SpanStartEvent {
                data: Some(
                    buck2_data::CommandStart {
                        metadata,
                        ..Default::default()
                    }
                    .into(),
                ),
            },
        )),
    });
    let mut event = bazel_bep_proto::build_event_stream::BuildEvent {
        id: None,
        children: Vec::new(),
        payload: Some(
            bazel_bep_proto::build_event_stream::build_event::Payload::NamedSetOfFiles(
                bazel_bep_proto::build_event_stream::NamedSetOfFiles {
                    files: vec![bazel_bep_proto::build_event_stream::File {
                        name: "buck-out/gen/root/main".to_owned(),
                        path_prefix: Vec::new(),
                        file: None,
                        digest: format!("{hash}:3"),
                        length: 3,
                    }],
                    file_sets: Vec::new(),
                },
            ),
        ),
        last_message: false,
    };

    uploader.upload_event_files(&mut event).await;

    assert!(
        uploader.test_writes.is_empty(),
        "the local copy was written again"
    );
    let Some(bazel_bep_proto::build_event_stream::build_event::Payload::NamedSetOfFiles(files)) =
        event.payload
    else {
        panic!("expected named set");
    };
    assert_eq!(
        files.files[0].file,
        Some(bazel_bep_proto::build_event_stream::file::File::Uri(
            format!("bytestream://localhost:1985/remote/instance/blobs/{hash}/3")
        ))
    );
    std::fs::remove_dir_all(repo_path).ok();
}

#[tokio::test]
async fn upload_event_files_streams_oversized_named_set_local_files() {
    let contents = b"abcdef";
    let mut hasher = Sha256::new();
    hasher.update(contents);
    let hash = lower_hex(&hasher.finalize());
    let repo_path =
        std::env::temp_dir().join(format!("buck2-bes-client-test-{}", uuid::Uuid::new_v4()));
    let output_path = repo_path.join("buck-out/gen/root/main");
    std::fs::create_dir_all(output_path.parent().unwrap()).unwrap();
    std::fs::write(&output_path, contents).unwrap();
    let mut config = test_artifact_upload_config();
    config.max_bytes = 4;
    let mut uploader = BazelArtifactUploader::new(config, Arc::default());
    uploader.repo_path = Some(repo_path.clone());
    let mut event = bazel_bep_proto::build_event_stream::BuildEvent {
        id: None,
        children: Vec::new(),
        payload: Some(
            bazel_bep_proto::build_event_stream::build_event::Payload::NamedSetOfFiles(
                bazel_bep_proto::build_event_stream::NamedSetOfFiles {
                    files: vec![bazel_bep_proto::build_event_stream::File {
                        name: "buck-out/gen/root/main".to_owned(),
                        path_prefix: Vec::new(),
                        file: None,
                        digest: "buck-digest:6".to_owned(),
                        length: 6,
                    }],
                    file_sets: Vec::new(),
                },
            ),
        ),
        last_message: false,
    };

    uploader.upload_event_files(&mut event).await;

    assert_eq!(uploader.test_writes.len(), 2);
    assert_eq!(uploader.test_writes[0].data, b"abcd");
    assert_eq!(uploader.test_writes[0].write_offset, 0);
    assert!(!uploader.test_writes[0].finish_write);
    assert!(
        uploader.test_writes[0]
            .resource_name
            .contains(&format!("blobs/{hash}/6"))
    );
    assert_eq!(uploader.test_writes[1].data, b"ef");
    assert_eq!(uploader.test_writes[1].write_offset, 4);
    assert!(uploader.test_writes[1].finish_write);
    assert!(uploader.test_writes[1].resource_name.is_empty());
    let Some(bazel_bep_proto::build_event_stream::build_event::Payload::NamedSetOfFiles(files)) =
        event.payload
    else {
        panic!("expected named set");
    };
    assert_eq!(files.files[0].digest, format!("{hash}:6"));
    assert_eq!(files.files[0].length, 6);
    let uri = match files.files[0].file.as_ref() {
        Some(bazel_bep_proto::build_event_stream::file::File::Uri(uri)) => uri,
        other => panic!("expected URI, got {other:?}"),
    };
    assert_eq!(
        uri,
        &format!("bytestream://localhost:1985/remote/instance/blobs/{hash}/6")
    );
    std::fs::remove_dir_all(repo_path).ok();
}

#[tokio::test]
async fn upload_event_files_rejects_named_set_path_traversal() {
    let hash = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let repo_path =
        std::env::temp_dir().join(format!("buck2-bes-client-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&repo_path).unwrap();
    let mut uploader = BazelArtifactUploader::new(test_artifact_upload_config(), Arc::default());
    uploader.repo_path = Some(repo_path.clone());
    let mut event = bazel_bep_proto::build_event_stream::BuildEvent {
        id: None,
        children: Vec::new(),
        payload: Some(
            bazel_bep_proto::build_event_stream::build_event::Payload::NamedSetOfFiles(
                bazel_bep_proto::build_event_stream::NamedSetOfFiles {
                    files: vec![bazel_bep_proto::build_event_stream::File {
                        name: "../secret".to_owned(),
                        path_prefix: Vec::new(),
                        file: None,
                        digest: format!("{hash}:3"),
                        length: 3,
                    }],
                    file_sets: Vec::new(),
                },
            ),
        ),
        last_message: false,
    };

    uploader.upload_event_files(&mut event).await;

    assert!(uploader.test_writes.is_empty());
    let Some(bazel_bep_proto::build_event_stream::build_event::Payload::NamedSetOfFiles(files)) =
        event.payload
    else {
        panic!("expected named set");
    };
    let uri = match files.files[0].file.as_ref() {
        Some(bazel_bep_proto::build_event_stream::file::File::Uri(uri)) => uri,
        other => panic!("expected URI, got {other:?}"),
    };
    assert_eq!(
        uri,
        &format!("bytestream://localhost:1985/remote/instance/blobs/{hash}/3")
    );
    std::fs::remove_dir_all(repo_path).ok();
}

#[test]
fn event_format_defaults_to_buck() {
    assert_eq!(BesConfig::default().event_format, BesEventFormat::Buck);
}

#[test]
fn event_format_parses_supported_values() {
    assert_eq!(
        "buck".parse::<BesEventFormat>().unwrap(),
        BesEventFormat::Buck
    );
    assert_eq!(
        "bazel".parse::<BesEventFormat>().unwrap(),
        BesEventFormat::Bazel
    );
    assert_eq!(
        " bazel ".parse::<BesEventFormat>().unwrap(),
        BesEventFormat::Bazel
    );
}

#[test]
fn event_format_rejects_unknown_values() {
    let err = "Bazel".parse::<BesEventFormat>().unwrap_err();
    assert!(err.to_string().contains("expected `buck` or `bazel`"));
}

#[test]
fn bes_worker_runtime_drives_spawned_transport_tasks() {
    let runtime = bes_worker_runtime().expect("runtime should build");

    assert_eq!(
        runtime.handle().runtime_flavor(),
        tokio::runtime::RuntimeFlavor::MultiThread
    );
}

#[tokio::test]
async fn bazel_enqueue_returns_highest_emitted_sequence_number() {
    let message = make_message(
        Some(&TraceId::new().to_string()),
        Some(1),
        command_start_data(),
    );
    let parsed = ParsedMessage::from_message(&message).expect("valid message");
    let mut stream = StreamState::new(&parsed, &[], None, true, Arc::default(), None);

    let last_sequence = stream.enqueue_event(&parsed, BesEventFormat::Bazel).await;

    assert_eq!(last_sequence, Some(stream.pending_unacked.len() as i64));
    assert!(stream.pending_unacked.len() > 1);
    assert_eq!(request_sequence_number(&stream.pending_unacked[0]), 1);
    assert_eq!(request_sequence_number(&stream.pending_unacked[1]), 2);
    let event = stream.pending_unacked[0]
        .ordered_build_event
        .as_ref()
        .and_then(|ordered| ordered.event.as_ref())
        .and_then(|event| event.event.as_ref());
    assert!(matches!(event, Some(build_event::Event::BazelEvent(_))));
}

#[tokio::test]
async fn standalone_non_record_events_are_not_silently_dropped() {
    let message = make_message(
        Some(&TraceId::new().to_string()),
        Some(1),
        command_start_data(),
    );
    let config = BesConfig {
        retry_attempts: 0,
        grpc_timeout: Duration::from_millis(20),
        ..BesConfig::default()
    };
    let connection = ConnectionConfig {
        endpoint: "http://127.0.0.1:1".to_owned(),
        headers: Vec::new(),
        tls: BesTls::default(),
    };
    let counters = Arc::new(CounterState::default());
    let mut worker = WorkerState::new(config, connection, counters);

    // Before this change, this returned Ok(()) because standalone non-record
    // events were dropped when there was no active command context.
    assert!(
        worker
            .send_message_with_retry(&message, true)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn immediate_close_failures_still_retry() {
    let trace_id = TraceId::new().to_string();
    let message = make_message(Some(&trace_id), Some(1), invocation_record_data());
    let config = BesConfig {
        retry_attempts: 1,
        retry_backoff: Duration::ZERO,
        grpc_timeout: Duration::from_millis(20),
        ..BesConfig::default()
    };
    let connection = ConnectionConfig {
        endpoint: "http://127.0.0.1:1".to_owned(),
        headers: Vec::new(),
        tls: BesTls::default(),
    };
    let counters = Arc::new(CounterState::default());
    let mut worker = WorkerState::new(config, connection, counters.clone());

    let parsed = ParsedMessage::from_message(&message).expect("valid message");
    worker.ensure_stream_exists(&parsed).unwrap();
    {
        let (sender, receiver) = mpsc::channel(1);
        drop(receiver);
        let ack_task = tokio::spawn(async { std::future::pending::<Result<(), Status>>().await });
        let stream = worker
            .streams
            .get_mut(&parsed.invocation_id)
            .expect("stream inserted");
        stream.attach_transport(StreamTransport {
            sender,
            ack_task,
            progress: Arc::new(TransportProgress {
                opened_at: Instant::now(),
                taken_sequence_number: AtomicI64::new(0),
                taken_at_millis: AtomicU64::new(0),
            }),
        });
        // Make the outer flush a no-op so failure originates from the immediate-close path.
        stream.last_sent_sequence_number = 1;
    }

    assert!(
        worker
            .send_message_with_retry(&message, true)
            .await
            .is_err()
    );
    assert_eq!(counters.snapshot().failures_pushed_back, 2);
}

#[tokio::test]
async fn close_stream_keeps_pending_close_when_close_flush_fails() {
    let trace_id = TraceId::new().to_string();
    let message = make_message(Some(&trace_id), Some(1), command_start_data());
    let config = BesConfig {
        grpc_timeout: Duration::from_millis(20),
        ..BesConfig::default()
    };
    let connection = ConnectionConfig {
        endpoint: "http://127.0.0.1:1".to_owned(),
        headers: Vec::new(),
        tls: BesTls::default(),
    };
    let counters = Arc::new(CounterState::default());
    let mut worker = WorkerState::new(config, connection, counters);

    let parsed = ParsedMessage::from_message(&message).expect("valid message");
    worker.ensure_stream_exists(&parsed).unwrap();
    let stream = worker
        .streams
        .get_mut(&parsed.invocation_id)
        .expect("stream inserted");
    stream.pending_close = Some(PendingClose {
        close_after: Instant::now(),
        event_time: None,
    });

    assert!(
        worker
            .close_stream(&parsed.invocation_id, None)
            .await
            .is_err()
    );
    assert!(
        worker
            .streams
            .get(&parsed.invocation_id)
            .and_then(|stream| stream.pending_close.as_ref())
            .is_some()
    );
}

struct BesThatStopsAcking {
    acks: i64,
    failed: std::sync::Mutex<Option<oneshot::Sender<()>>>,
}

#[tonic::async_trait]
impl PublishBuildEvent for BesThatStopsAcking {
    async fn publish_lifecycle_event(
        &self,
        _request: tonic::Request<PublishLifecycleEventRequest>,
    ) -> Result<tonic::Response<()>, Status> {
        Ok(tonic::Response::new(()))
    }

    type PublishBuildToolEventStreamStream =
        ReceiverStream<Result<PublishBuildToolEventStreamResponse, Status>>;

    async fn publish_build_tool_event_stream(
        &self,
        request: tonic::Request<tonic::Streaming<PublishBuildToolEventStreamRequest>>,
    ) -> Result<tonic::Response<Self::PublishBuildToolEventStreamStream>, Status> {
        let mut inbound = request.into_inner();
        let (tx, rx) = mpsc::channel(16);
        let acks = self.acks;
        let failed = self.failed.lock().unwrap().take();
        tokio::spawn(async move {
            while let Ok(Some(request)) = inbound.message().await {
                let sequence_number = request_sequence_number(&request);
                if sequence_number > acks {
                    break;
                }
                let response = PublishBuildToolEventStreamResponse {
                    stream_id: request
                        .ordered_build_event
                        .and_then(|ordered| ordered.stream_id),
                    sequence_number,
                };
                if tx.send(Ok(response)).await.is_err() {
                    break;
                }
            }
            if let Some(failed) = failed {
                failed.send(()).ok();
            }
        });
        Ok(tonic::Response::new(ReceiverStream::new(rx)))
    }
}

async fn serve_bes_that_stops_acking(acks: i64) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let endpoint = format!("http://{}", listener.local_addr().expect("local addr"));
    let (failed_tx, failed_rx) = oneshot::channel();
    let server = tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(PublishBuildEventServer::new(BesThatStopsAcking {
                acks,
                failed: std::sync::Mutex::new(Some(failed_tx)),
            }))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
    );
    // Aborting drops the listener at once, so reconnects are refused rather than left in
    // the accept backlog; a graceful shutdown keeps listening while connections drain.
    tokio::spawn(async move {
        drop(failed_rx.await);
        server.abort();
    });
    endpoint
}

/// Acknowledges nothing until the client half-closes the stream, then every sequence number
/// it carried, provided they run from 1 without a gap; BuildBuddy's `postProcessStream` does
/// the same. Records each stream's sequence numbers. The first stream fails once it carries
/// `fail_first_stream_at`.
struct BesThatAcksAtEof {
    fail_first_stream_at: Option<i64>,
    streams: Arc<std::sync::Mutex<Vec<Vec<i64>>>>,
    /// The Bazel build events the streams carried, decoded, in arrival order.
    bazel_events: Arc<std::sync::Mutex<Vec<bazel_bep_proto::build_event_stream::BuildEvent>>>,
}

#[tonic::async_trait]
impl PublishBuildEvent for BesThatAcksAtEof {
    async fn publish_lifecycle_event(
        &self,
        _request: tonic::Request<PublishLifecycleEventRequest>,
    ) -> Result<tonic::Response<()>, Status> {
        Ok(tonic::Response::new(()))
    }

    type PublishBuildToolEventStreamStream =
        ReceiverStream<Result<PublishBuildToolEventStreamResponse, Status>>;

    async fn publish_build_tool_event_stream(
        &self,
        request: tonic::Request<tonic::Streaming<PublishBuildToolEventStreamRequest>>,
    ) -> Result<tonic::Response<Self::PublishBuildToolEventStreamStream>, Status> {
        let mut inbound = request.into_inner();
        let (tx, rx) = mpsc::channel(16);
        let index = {
            let mut streams = self.streams.lock().unwrap();
            streams.push(Vec::new());
            streams.len() - 1
        };
        let fail_at = self.fail_first_stream_at.filter(|_| index == 0);
        let streams = self.streams.clone();
        let bazel_events = self.bazel_events.clone();
        tokio::spawn(async move {
            let mut stream_id = None;
            loop {
                match inbound.message().await {
                    Ok(Some(request)) => {
                        let sequence_number = request_sequence_number(&request);
                        if let Some(build_event::Event::BazelEvent(any)) = request
                            .ordered_build_event
                            .as_ref()
                            .and_then(|ordered| ordered.event.as_ref())
                            .and_then(|event| event.event.as_ref())
                            && let Ok(event) =
                                bazel_bep_proto::build_event_stream::BuildEvent::decode(
                                    any.value.as_slice(),
                                )
                        {
                            bazel_events.lock().unwrap().push(event);
                        }
                        stream_id = request
                            .ordered_build_event
                            .and_then(|ordered| ordered.stream_id);
                        streams.lock().unwrap()[index].push(sequence_number);
                        if fail_at == Some(sequence_number) {
                            drop(tx.send(Err(Status::unavailable("injected failure"))).await);
                            return;
                        }
                    }
                    Ok(None) => break,
                    Err(_) => return,
                }
            }
            let received = streams.lock().unwrap()[index].clone();
            if received.iter().copied().ne(1..=received.len() as i64) {
                drop(
                    tx.send(Err(Status::unknown("event sequence number mismatch")))
                        .await,
                );
                return;
            }
            for sequence_number in received {
                let response = PublishBuildToolEventStreamResponse {
                    stream_id: stream_id.clone(),
                    sequence_number,
                };
                if tx.send(Ok(response)).await.is_err() {
                    return;
                }
            }
        });
        Ok(tonic::Response::new(ReceiverStream::new(rx)))
    }
}

async fn serve_bes_that_acks_at_eof(
    fail_first_stream_at: Option<i64>,
) -> (String, Arc<std::sync::Mutex<Vec<Vec<i64>>>>) {
    let (endpoint, streams, _bazel_events) =
        serve_bes_that_acks_at_eof_keeping_bazel_events(fail_first_stream_at).await;
    (endpoint, streams)
}

async fn serve_bes_that_acks_at_eof_keeping_bazel_events(
    fail_first_stream_at: Option<i64>,
) -> (
    String,
    Arc<std::sync::Mutex<Vec<Vec<i64>>>>,
    Arc<std::sync::Mutex<Vec<bazel_bep_proto::build_event_stream::BuildEvent>>>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let endpoint = format!("http://{}", listener.local_addr().expect("local addr"));
    let streams = Arc::new(std::sync::Mutex::new(Vec::new()));
    let bazel_events = Arc::new(std::sync::Mutex::new(Vec::new()));
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(PublishBuildEventServer::new(BesThatAcksAtEof {
                fail_first_stream_at,
                streams: streams.clone(),
                bazel_events: bazel_events.clone(),
            }))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
    );
    (endpoint, streams, bazel_events)
}

/// Acknowledges each event up to sequence number `acks` as it arrives, then keeps the stream
/// open and acknowledges nothing more.
struct BesThatWithholdsAcks {
    acks: i64,
}

#[tonic::async_trait]
impl PublishBuildEvent for BesThatWithholdsAcks {
    async fn publish_lifecycle_event(
        &self,
        _request: tonic::Request<PublishLifecycleEventRequest>,
    ) -> Result<tonic::Response<()>, Status> {
        Ok(tonic::Response::new(()))
    }

    type PublishBuildToolEventStreamStream =
        ReceiverStream<Result<PublishBuildToolEventStreamResponse, Status>>;

    async fn publish_build_tool_event_stream(
        &self,
        request: tonic::Request<tonic::Streaming<PublishBuildToolEventStreamRequest>>,
    ) -> Result<tonic::Response<Self::PublishBuildToolEventStreamStream>, Status> {
        let mut inbound = request.into_inner();
        let (tx, rx) = mpsc::channel(16);
        let acks = self.acks;
        tokio::spawn(async move {
            while let Ok(Some(request)) = inbound.message().await {
                let sequence_number = request_sequence_number(&request);
                if sequence_number > acks {
                    continue;
                }
                let response = PublishBuildToolEventStreamResponse {
                    stream_id: request
                        .ordered_build_event
                        .and_then(|ordered| ordered.stream_id),
                    sequence_number,
                };
                if tx.send(Ok(response)).await.is_err() {
                    break;
                }
            }
        });
        Ok(tonic::Response::new(ReceiverStream::new(rx)))
    }
}

async fn serve_bes_that_withholds_acks(acks: i64) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let endpoint = format!("http://{}", listener.local_addr().expect("local addr"));
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(PublishBuildEventServer::new(BesThatWithholdsAcks { acks }))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
    );
    endpoint
}

fn action_start_data() -> buck2_data::buck_event::Data {
    buck2_data::buck_event::Data::SpanStart(buck2_data::SpanStartEvent {
        data: Some(buck2_data::span_start_event::Data::ActionExecution(
            buck2_data::ActionExecutionStart::default(),
        )),
    })
}

fn command_end_data() -> buck2_data::buck_event::Data {
    buck2_data::buck_event::Data::SpanEnd(buck2_data::SpanEndEvent {
        data: Some(buck2_data::CommandEnd::default().into()),
        ..Default::default()
    })
}

/// A worker that sends Bazel build events, as a client configured with
/// `[bes] event_format = bazel` does, without the artifact upload, which needs a CAS.
fn bazel_worker_for(endpoint: String) -> WorkerState {
    let config = BesConfig {
        buffer_size: 3,
        retry_backoff: Duration::from_millis(20),
        retry_window: Duration::from_secs(5),
        grpc_timeout: Duration::from_secs(2),
        event_format: BesEventFormat::Bazel,
        bazel_artifact_upload: false,
        ..BesConfig::default()
    };
    let connection = ConnectionConfig {
        endpoint,
        headers: Vec::new(),
        tls: BesTls::default(),
    };
    WorkerState::new(config, connection, Arc::new(CounterState::default()))
}

fn worker_for(endpoint: String) -> (WorkerState, Arc<CounterState>) {
    let config = BesConfig {
        buffer_size: 3,
        retry_backoff: Duration::from_millis(20),
        retry_window: Duration::from_secs(5),
        grpc_timeout: Duration::from_secs(2),
        ..BesConfig::default()
    };
    let connection = ConnectionConfig {
        endpoint,
        headers: Vec::new(),
        tls: BesTls::default(),
    };
    let counters = Arc::new(CounterState::default());
    (
        WorkerState::new(config, connection, counters.clone()),
        counters,
    )
}

async fn send_queued_ok(
    worker: &mut WorkerState,
    trace_id: &str,
    data: buck2_data::buck_event::Data,
) {
    let message = make_message(Some(trace_id), Some(1), data);
    assert!(
        worker
            .send_message_with_retry(&message, false)
            .await
            .is_ok(),
        "queued sends never fail the command"
    );
    // The server and the ack task share this test's thread.
    tokio::task::yield_now().await;
}

fn failures(counters: &CounterState) -> u64 {
    let c = counters.snapshot();
    c.failures_invalid_request
        + c.failures_unauthorized
        + c.failures_rate_limited
        + c.failures_pushed_back
        + c.failures_enqueue_failed
        + c.failures_internal_error
        + c.failures_timed_out
        + c.failures_unknown
}

/// A stream's transport is counted once when it opens, for the snapshot's account of the
/// worker's time.
#[tokio::test]
async fn worker_counts_the_transports_it_opens() {
    let (endpoint, _streams) = serve_bes_that_acks_at_eof(None).await;
    let (mut worker, counters) = worker_for(endpoint);
    let trace_id = TraceId::new().to_string();

    send_queued_ok(&mut worker, &trace_id, command_start_data()).await;
    send_queued_ok(&mut worker, &trace_id, action_start_data()).await;
    send_queued_ok(&mut worker, &trace_id, command_end_data()).await;
    send_queued_ok(&mut worker, &trace_id, invocation_record_data()).await;

    assert_eq!(counters.snapshot().worker_transport_opens, 1);
}

#[tokio::test]
async fn stream_acked_only_at_eof_delivers_every_event_past_the_bound() {
    let (endpoint, streams) = serve_bes_that_acks_at_eof(None).await;
    let (mut worker, counters) = worker_for(endpoint);
    let bound = worker.max_unacked();
    let trace_id = TraceId::new().to_string();

    send_queued_ok(&mut worker, &trace_id, command_start_data()).await;
    let invocation_id = worker.streams.keys().next().expect("stream opened").clone();
    let actions = 3 * bound;
    for _ in 0..actions {
        send_queued_ok(&mut worker, &trace_id, action_start_data()).await;
        let stream = &worker.streams[&invocation_id];
        assert!(
            !stream.abandoned,
            "a stream that is not acked yet was abandoned"
        );
        assert_eq!(stream.last_acked_sequence_number(), 0);
        let pending = stream.pending_unacked.len();
        assert!(pending <= bound, "{pending} events held, bound is {bound}");
    }
    assert_eq!(
        worker.streams[&invocation_id].replay_copies_dropped,
        (1 + actions - bound) as u64
    );
    send_queued_ok(&mut worker, &trace_id, command_end_data()).await;
    send_queued_ok(&mut worker, &trace_id, invocation_record_data()).await;
    finish_closing(&mut worker).await;

    assert!(
        !worker.streams.contains_key(&invocation_id),
        "the record closes the stream once every event is acknowledged"
    );
    // Every message, the stream's finish event, and nothing twice.
    let events = (1 + actions + 2 + 1) as i64;
    assert_eq!(
        *streams.lock().unwrap(),
        vec![(1..=events).collect::<Vec<_>>()]
    );
    assert_eq!(counters.snapshot().successes, (events - 1) as u64);
    assert_eq!(counters.snapshot().dropped, 0);
    assert_eq!(failures(&counters), 0);
}

/// Refuses every stream as a server refuses a client without a valid API key, and counts
/// the streams opened.
struct BesThatRefusesCredentials {
    opens: Arc<std::sync::atomic::AtomicUsize>,
}

#[tonic::async_trait]
impl PublishBuildEvent for BesThatRefusesCredentials {
    async fn publish_lifecycle_event(
        &self,
        _request: tonic::Request<PublishLifecycleEventRequest>,
    ) -> Result<tonic::Response<()>, Status> {
        Err(Status::unauthenticated("anonymous access disabled"))
    }

    type PublishBuildToolEventStreamStream =
        ReceiverStream<Result<PublishBuildToolEventStreamResponse, Status>>;

    async fn publish_build_tool_event_stream(
        &self,
        _request: tonic::Request<tonic::Streaming<PublishBuildToolEventStreamRequest>>,
    ) -> Result<tonic::Response<Self::PublishBuildToolEventStreamStream>, Status> {
        self.opens.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err(Status::unauthenticated("anonymous access disabled"))
    }
}

#[tokio::test]
async fn a_refused_stream_is_not_redialled_and_no_later_stream_opens() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let endpoint = format!("http://{}", listener.local_addr().expect("local addr"));
    let opens = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(PublishBuildEventServer::new(BesThatRefusesCredentials {
                opens: opens.clone(),
            }))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
    );
    let (mut worker, counters) = worker_for(endpoint);

    let first = TraceId::new().to_string();
    send_queued_ok(&mut worker, &first, command_start_data()).await;
    for _ in 0..10 {
        // Let the server's refusal reach the stream's acknowledgement task.
        tokio::time::sleep(Duration::from_millis(20)).await;
        send_queued_ok(&mut worker, &first, action_start_data()).await;
    }
    let second = TraceId::new().to_string();
    send_queued_ok(&mut worker, &second, command_start_data()).await;
    send_queued_ok(&mut worker, &second, action_start_data()).await;

    assert_eq!(
        opens.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "a refusal must not be answered by redialling, nor a later invocation open a stream"
    );
    let snapshot = counters.snapshot();
    assert!(snapshot.failures_unauthorized >= 1, "{snapshot:?}");
    assert!(
        snapshot.dropped >= 2,
        "later events are dropped: {snapshot:?}"
    );
    // A priority send returns at once rather than waiting on a refused stream.
    let message = make_message(Some(&second), Some(1), action_start_data());
    let sent = tokio::time::timeout(
        Duration::from_secs(1),
        worker.send_message_with_retry(&message, true),
    )
    .await
    .expect("a priority send must not wait on a refused stream");
    assert_eq!(sent.expect("not an error"), None);
}

/// Fails every stream with `code`, and counts the streams opened.
struct BesThatFailsEveryStream {
    opens: Arc<std::sync::atomic::AtomicUsize>,
    code: tonic::Code,
}

#[tonic::async_trait]
impl PublishBuildEvent for BesThatFailsEveryStream {
    async fn publish_lifecycle_event(
        &self,
        _request: tonic::Request<PublishLifecycleEventRequest>,
    ) -> Result<tonic::Response<()>, Status> {
        Err(Status::new(self.code, "refused by the test server"))
    }

    type PublishBuildToolEventStreamStream =
        ReceiverStream<Result<PublishBuildToolEventStreamResponse, Status>>;

    async fn publish_build_tool_event_stream(
        &self,
        _request: tonic::Request<tonic::Streaming<PublishBuildToolEventStreamRequest>>,
    ) -> Result<tonic::Response<Self::PublishBuildToolEventStreamStream>, Status> {
        self.opens.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err(Status::new(self.code, "refused by the test server"))
    }
}

/// Serves `BesThatFailsEveryStream` and returns a worker for it, the opens counter and the
/// counters, after sending one invocation's start and ten more of its events, each after the
/// last refusal had time to reach the stream's acknowledgement task.
async fn worker_after_refused_events(
    code: tonic::Code,
    invocation: &str,
) -> (
    WorkerState,
    Arc<std::sync::atomic::AtomicUsize>,
    Arc<CounterState>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let endpoint = format!("http://{}", listener.local_addr().expect("local addr"));
    let opens = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(PublishBuildEventServer::new(BesThatFailsEveryStream {
                opens: opens.clone(),
                code,
            }))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
    );
    let (mut worker, counters) = worker_for(endpoint);
    send_queued_ok(&mut worker, invocation, command_start_data()).await;
    for _ in 0..10 {
        tokio::time::sleep(Duration::from_millis(20)).await;
        send_queued_ok(&mut worker, invocation, action_start_data()).await;
    }
    (worker, opens, counters)
}

/// PERMISSION_DENIED is a refusal of this client's credentials, as UNAUTHENTICATED is: Bazel
/// does not retry it (NON_RETRYABLE_STATUS_CODES in bazelbuild/bazel
/// src/main/java/com/google/devtools/build/lib/buildeventservice/client/
/// BuildEventServiceGrpcClient.java), and its test
/// `testAfterCommand_waitForUploadComplete_permissionDeniedErrorEarlyInStream` expects one
/// request.
#[tokio::test]
async fn a_stream_refused_with_permission_denied_is_not_redialled_and_no_later_stream_opens() {
    let first = TraceId::new().to_string();
    let (mut worker, opens, counters) =
        worker_after_refused_events(tonic::Code::PermissionDenied, &first).await;
    let second = TraceId::new().to_string();
    send_queued_ok(&mut worker, &second, command_start_data()).await;
    send_queued_ok(&mut worker, &second, action_start_data()).await;

    assert_eq!(
        opens.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "a PERMISSION_DENIED refusal must not be answered by redialling, nor a later invocation open a stream"
    );
    let snapshot = counters.snapshot();
    assert!(snapshot.failures_unauthorized >= 1, "{snapshot:?}");
    assert!(
        snapshot.dropped >= 2,
        "later events are dropped: {snapshot:?}"
    );
}

/// INVALID_ARGUMENT says this stream's requests are wrong, so sending them again cannot
/// succeed: Bazel does not retry it (NON_RETRYABLE_STATUS_CODES, as above) and its test
/// `testAfterCommand_waitForUploadComplete_invalidArgumentErrorEarlyInStream` expects one
/// request. It says nothing about the daemon's credentials, so the next invocation still
/// opens its own stream.
#[tokio::test]
async fn a_stream_rejected_as_invalid_argument_is_not_retried_and_a_later_stream_opens() {
    let first = TraceId::new().to_string();
    let (mut worker, opens, counters) =
        worker_after_refused_events(tonic::Code::InvalidArgument, &first).await;
    assert_eq!(
        opens.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "an INVALID_ARGUMENT stream must not be reopened"
    );
    let second = TraceId::new().to_string();
    send_queued_ok(&mut worker, &second, command_start_data()).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(
        opens.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "a later invocation opens its own stream"
    );
    let snapshot = counters.snapshot();
    assert!(snapshot.failures_invalid_request >= 1, "{snapshot:?}");
    assert!(
        snapshot.dropped >= 1,
        "the rejected stream's events are dropped: {snapshot:?}"
    );
}

#[tokio::test]
async fn daemon_scoped_events_open_no_stream() {
    let nil_trace_id = TraceId::null().to_string();
    for fail_fast in [false, true] {
        let (endpoint, streams) = serve_bes_that_acks_at_eof(None).await;
        let (mut worker, counters) = worker_for(endpoint);
        let trace_id = TraceId::new().to_string();

        let daemon_event = make_message(Some(&nil_trace_id), Some(1), action_start_data());
        let sent = worker
            .send_message_with_retry(&daemon_event, fail_fast)
            .await
            .expect("a daemon-scoped event is not an error");
        assert_eq!(sent, None, "fail_fast={fail_fast}");
        send_queued_ok(&mut worker, &trace_id, command_start_data()).await;

        assert_eq!(
            worker.streams.keys().collect::<Vec<_>>(),
            vec![&trace_id],
            "fail_fast={fail_fast}"
        );
        send_queued_ok(&mut worker, &trace_id, invocation_record_data()).await;
        finish_closing(&mut worker).await;

        // The command's start, its record and the stream's finish event, on one stream.
        assert_eq!(
            *streams.lock().unwrap(),
            vec![vec![1, 2, 3]],
            "fail_fast={fail_fast}"
        );
        assert_eq!(counters.snapshot().dropped, 0, "fail_fast={fail_fast}");
        assert_eq!(failures(&counters), 0, "fail_fast={fail_fast}");
    }
}

/// A `buck2 test //pkg/...` in Bazel format: the second test target is discovered after the
/// first target's results set off the PatternExpanded, and its per-test result follows its
/// run's span end, as buck2's test runner sends them. BuildBuddy's target tracker reads only
/// announced targets (target_tracker.go at v2.310.0), so the server must see the late target
/// announced before its TargetConfigured, and its TestSummary.
#[tokio::test]
async fn a_late_test_target_reaches_the_server_announced_with_its_summary() {
    let (endpoint, _streams, bazel_events) =
        serve_bes_that_acks_at_eof_keeping_bazel_events(None).await;
    let mut worker = bazel_worker_for(endpoint);
    let trace_id = TraceId::new().to_string();
    let target = |name: &str| buck2_data::ConfiguredTargetLabel {
        label: Some(buck2_data::TargetLabel {
            package: "root//pkg".to_owned(),
            name: name.to_owned(),
        }),
        configuration: Some(buck2_data::Configuration {
            full_name: "cfg".to_owned(),
        }),
        execution_configuration: None,
    };
    let discovery = |name: &str| {
        buck2_data::buck_event::Data::SpanStart(buck2_data::SpanStartEvent {
            data: Some(buck2_data::span_start_event::Data::TestDiscovery(
                buck2_data::TestDiscoveryStart {
                    suite_name: name.to_owned(),
                    target_label: Some(target(name)),
                    labels: Vec::new(),
                },
            )),
        })
    };
    let run_end = |name: &str| {
        buck2_data::buck_event::Data::SpanEnd(buck2_data::SpanEndEvent {
            data: Some(buck2_data::span_end_event::Data::TestRun(Box::new(
                buck2_data::TestRunEnd {
                    suite: Some(buck2_data::TestSuite {
                        suite_name: name.to_owned(),
                        test_names: Vec::new(),
                        target_label: Some(target(name)),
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
        })
    };
    let case = |name: &str| {
        buck2_data::buck_event::Data::Instant(buck2_data::InstantEvent {
            data: Some(buck2_data::instant_event::Data::TestResult(
                buck2_data::TestResult {
                    name: format!("root//pkg:{name}"),
                    status: buck2_data::TestStatus::Pass as i32,
                    target_label: Some(target(name)),
                    ..Default::default()
                },
            )),
        })
    };

    send_queued_ok(
        &mut worker,
        &trace_id,
        buck2_data::buck_event::Data::SpanStart(buck2_data::SpanStartEvent {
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
        }),
    )
    .await;
    for data in [
        buck2_data::buck_event::Data::Instant(buck2_data::InstantEvent {
            data: Some(buck2_data::instant_event::Data::TargetPatterns(
                buck2_data::ParsedTargetPatterns {
                    target_patterns: vec![buck2_data::TargetPattern {
                        value: "//pkg/...".to_owned(),
                    }],
                },
            )),
        }),
        discovery("first"),
        run_end("first"),
        case("first"),
        discovery("second"),
        run_end("second"),
        case("second"),
        buck2_data::buck_event::Data::Instant(buck2_data::InstantEvent {
            data: Some(buck2_data::instant_event::Data::EndOfTestResults(
                buck2_data::EndOfTestResults::default(),
            )),
        }),
        command_end_data(),
        invocation_record_data(),
    ] {
        send_queued_ok(&mut worker, &trace_id, data).await;
    }
    let waited = tokio::time::timeout(Duration::from_secs(5), async {
        while worker.streams.contains_key(&trace_id) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert!(waited.is_ok(), "the stream did not close");

    use bazel_bep_proto::build_event_stream::build_event::Payload;
    use bazel_bep_proto::build_event_stream::build_event_id::Id;
    let events = bazel_events.lock().unwrap().clone();
    let configured_second = |id: &bazel_bep_proto::build_event_stream::BuildEventId| matches!(id.id.as_ref(), Some(Id::TargetConfigured(c)) if c.label.ends_with(":second"));
    let announced = events
        .iter()
        .position(|e| {
            matches!(e.payload, Some(Payload::Expanded(_)))
                && e.children.iter().any(configured_second)
        })
        .expect("a PatternExpanded announcing the second test target");
    let configured = events
        .iter()
        .position(|e| e.id.as_ref().is_some_and(configured_second))
        .expect("the second target's TargetConfigured");
    assert!(announced < configured);
    assert!(
        events.iter().any(|e| matches!(
            e.id.as_ref().and_then(|id| id.id.as_ref()),
            Some(Id::TestSummary(summary)) if summary.label.ends_with(":second")
        )),
        "no TestSummary for the second test target reached the server"
    );
}

#[tokio::test]
async fn send_messages_now_does_not_wait_for_a_server_that_acks_only_at_eof() {
    let (endpoint, streams) = serve_bes_that_acks_at_eof(None).await;
    let config = BesConfig {
        bes_backend: Some(endpoint.replacen("http://", "grpc://", 1)),
        grpc_timeout: Duration::from_secs(1),
        ..BesConfig::default()
    };
    let ack_timeout = close_ack_timeout(config.grpc_timeout);
    // SAFETY: `BesClient::new` ignores the token, which outside fbcode stands for nothing.
    let client = BesClient::new(unsafe { fbinit::assume_init() }, config).expect("client");
    let trace_id = TraceId::new().to_string();
    let messages = vec![
        make_message(Some(&trace_id), Some(1), command_start_data()),
        make_message(Some(&trace_id), Some(1), action_start_data()),
    ];

    let sent =
        tokio::time::timeout(Duration::from_secs(5), client.send_messages_now(messages)).await;
    let Ok(sent) = sent else {
        panic!(
            "send_messages_now waited for acknowledgements the server sends only at EOF \
             (close_ack_timeout {ack_timeout:?})"
        );
    };
    sent.expect("events sent");
    client.close_all_streams().await.expect("streams closed");

    // Both events and the stream's finish event, each acknowledged at EOF: the server
    // acknowledges only a stream without a gap, and closing fails on a missing one.
    assert_eq!(*streams.lock().unwrap(), vec![vec![1, 2, 3]]);
    assert_eq!(failures(&client.counters), 0);
    assert_eq!(client.counters.snapshot().dropped, 0);
}

#[tokio::test]
async fn wait_for_acks_waits_on_a_stream_that_was_acknowledged_before() {
    let endpoint = serve_bes_that_withholds_acks(1).await;
    let (mut worker, _counters) = worker_for(endpoint);
    let trace_id = TraceId::new().to_string();

    send_queued_ok(&mut worker, &trace_id, command_start_data()).await;
    let invocation_id = worker.streams.keys().next().expect("stream opened").clone();
    let acked = tokio::time::timeout(Duration::from_secs(5), async {
        while worker.streams[&invocation_id].last_acked_sequence_number() < 1 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert!(acked.is_ok(), "the server did not ack the command start");

    let message = make_message(Some(&trace_id), Some(1), action_start_data());
    let target = worker
        .send_message_with_retry(&message, true)
        .await
        .expect("sent")
        .expect("the event has a sequence number");
    assert_eq!(target, (invocation_id, 2));
    let waited = tokio::time::timeout(
        Duration::from_millis(500),
        worker.wait_for_acks(
            &BuckMutMap::from_iter([target]),
            Instant::now() + Duration::from_secs(60),
        ),
    )
    .await;
    assert!(
        waited.is_err(),
        "returned {waited:?} for an event an acknowledging server has not acknowledged"
    );
}

#[tokio::test]
async fn stream_that_fails_after_dropping_replay_copies_is_abandoned() {
    let (endpoint, streams) = serve_bes_that_acks_at_eof(Some(60)).await;
    let (mut worker, counters) = worker_for(endpoint);
    let bound = worker.max_unacked();
    assert!(bound < 60, "the stream must overflow before it fails");
    let trace_id = TraceId::new().to_string();

    send_queued_ok(&mut worker, &trace_id, command_start_data()).await;
    let invocation_id = worker.streams.keys().next().expect("stream opened").clone();
    let abandoned = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            send_queued_ok(&mut worker, &trace_id, action_start_data()).await;
            let stream = &worker.streams[&invocation_id];
            let pending = stream.pending_unacked.len();
            assert!(pending <= bound, "{pending} events held, bound is {bound}");
            if stream.abandoned {
                return;
            }
            if stream.next_sequence_number > 60 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
    })
    .await;
    assert!(abandoned.is_ok(), "stream not abandoned after it failed");

    let stream = &worker.streams[&invocation_id];
    assert!(stream.replay_copies_dropped > 0);
    assert!(stream.pending_unacked.is_empty());
    assert!(stream.sender.is_none() && stream.ack_task.is_none());
    assert_eq!(
        streams.lock().unwrap().len(),
        1,
        "a stream that dropped replay copies must not be replayed"
    );
    let dropped_before = counters.snapshot().dropped;
    send_queued_ok(&mut worker, &trace_id, action_start_data()).await;
    assert_eq!(counters.snapshot().dropped - dropped_before, 1);
}

#[tokio::test]
async fn stream_that_fails_within_the_bound_replays_from_the_first_unacknowledged_event() {
    let (endpoint, streams) = serve_bes_that_acks_at_eof(Some(5)).await;
    let (mut worker, counters) = worker_for(endpoint);
    let trace_id = TraceId::new().to_string();

    send_queued_ok(&mut worker, &trace_id, command_start_data()).await;
    let invocation_id = worker.streams.keys().next().expect("stream opened").clone();
    let actions = 10;
    for _ in 0..actions {
        send_queued_ok(&mut worker, &trace_id, action_start_data()).await;
    }
    let failed = tokio::time::timeout(Duration::from_secs(5), async {
        while streams.lock().unwrap()[0].last() != Some(&5) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert!(failed.is_ok(), "the server did not fail the first stream");
    // Past the backoff of the stream's first failure, if the sink saw it yet.
    tokio::time::sleep(Duration::from_millis(50)).await;
    send_queued_ok(&mut worker, &trace_id, command_end_data()).await;
    send_queued_ok(&mut worker, &trace_id, invocation_record_data()).await;
    // A send that meets the failure backs off without closing; the worker's poll loop
    // closes the stream after it.
    let closed = tokio::time::timeout(Duration::from_secs(5), async {
        while still_closing(&worker, &invocation_id) {
            worker.close_due_streams().await;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(
        closed.is_ok(),
        "the replayed stream closes once every event is acknowledged"
    );
    let events = (1 + actions + 2 + 1) as i64;
    assert_eq!(
        *streams.lock().unwrap(),
        vec![
            (1..=5).collect::<Vec<_>>(),
            (1..=events).collect::<Vec<_>>()
        ]
    );
    assert_eq!(counters.snapshot().dropped, 0);
}

#[tokio::test]
async fn stream_whose_server_ends_it_at_the_bound_replays_before_dropping_copies() {
    let (endpoint, streams) = serve_bes_that_acks_at_eof(Some(30)).await;
    let (mut worker, counters) = worker_for(endpoint);
    let bound = worker.max_unacked();
    assert_eq!(bound, 30, "the server ends the first stream at the bound");
    let trace_id = TraceId::new().to_string();

    send_queued_ok(&mut worker, &trace_id, command_start_data()).await;
    let invocation_id = worker.streams.keys().next().expect("stream opened").clone();
    let actions = 2 * bound;
    for _ in 1..bound {
        send_queued_ok(&mut worker, &trace_id, action_start_data()).await;
    }
    let ended = tokio::time::timeout(Duration::from_secs(5), async {
        while !worker.streams[&invocation_id].transport_needs_reopen() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert!(ended.is_ok(), "the server did not end the first stream");
    assert!(worker.streams[&invocation_id].failing.is_none());
    for _ in bound..=actions {
        send_queued_ok(&mut worker, &trace_id, action_start_data()).await;
        assert!(!worker.streams[&invocation_id].abandoned);
    }
    send_queued_ok(&mut worker, &trace_id, command_end_data()).await;
    send_queued_ok(&mut worker, &trace_id, invocation_record_data()).await;
    finish_closing(&mut worker).await;

    assert!(
        !worker.streams.contains_key(&invocation_id),
        "the replayed stream closes once every event is acknowledged"
    );
    let events = (1 + actions + 2 + 1) as i64;
    assert_eq!(
        *streams.lock().unwrap(),
        vec![
            (1..=bound as i64).collect::<Vec<_>>(),
            (1..=events).collect::<Vec<_>>()
        ]
    );
    assert_eq!(counters.snapshot().dropped, 0);
}

#[tokio::test]
async fn stream_is_replayable_again_once_acks_pass_its_dropped_copies() {
    let message = make_message(
        Some(&TraceId::new().to_string()),
        Some(1),
        command_start_data(),
    );
    let parsed = ParsedMessage::from_message(&message).expect("valid message");
    let mut stream = StreamState::new(&parsed, &[], None, true, Arc::default(), None);
    for _ in 0..10 {
        stream.enqueue_event(&parsed, BesEventFormat::Buck).await;
    }
    let held = stream.pending_unacked.len() as i64;
    stream.last_sent_sequence_number = held;

    assert!(stream.drop_oldest_replay_copies(6));
    let newest_dropped = held - 6;
    assert_eq!(
        request_sequence_number(&stream.pending_unacked[0]),
        newest_dropped + 1
    );
    assert!(stream.replay_has_gap());
    stream
        .last_acked_sequence_number
        .store(newest_dropped - 1, Ordering::Relaxed);
    assert!(stream.replay_has_gap());
    stream
        .last_acked_sequence_number
        .store(newest_dropped, Ordering::Relaxed);
    assert!(!stream.replay_has_gap());
}

#[tokio::test]
async fn stream_whose_server_goes_away_is_abandoned_within_bounds() {
    let endpoint = serve_bes_that_stops_acking(3).await;
    let config = BesConfig {
        buffer_size: 3,
        retry_backoff: Duration::from_millis(20),
        retry_attempts: 5,
        retry_window: Duration::from_millis(400),
        grpc_timeout: Duration::from_millis(500),
        ..BesConfig::default()
    };
    let connection = ConnectionConfig {
        endpoint,
        headers: Vec::new(),
        tls: BesTls::default(),
    };
    let counters = Arc::new(CounterState::default());
    let mut worker = WorkerState::new(config.clone(), connection, counters.clone());
    let trace_id = TraceId::new().to_string();
    async fn send_queued(
        worker: &mut WorkerState,
        trace_id: &str,
        data: buck2_data::buck_event::Data,
    ) -> Duration {
        let message = make_message(Some(trace_id), Some(1), data);
        let started = Instant::now();
        let result = worker.send_message_with_retry(&message, false).await;
        assert!(result.is_ok(), "queued sends never fail the command");
        started.elapsed()
    }
    let per_message_retry_cost = (0..=config.retry_attempts)
        .map(|attempt| backoff_for(&config.retry_backoff, attempt))
        .sum::<Duration>();
    // Half the retry cost: a send that waited out the retries would take all of it, and a slow
    // runner (Windows CI took 505 ms for one send) needs the headroom.
    let bound = per_message_retry_cost / 2;
    let mut slowest = Duration::ZERO;

    slowest = slowest.max(send_queued(&mut worker, &trace_id, command_start_data()).await);
    let invocation_id = worker.streams.keys().next().expect("stream opened").clone();
    let acked = tokio::time::timeout(Duration::from_secs(5), async {
        while worker.streams[&invocation_id].last_acked_sequence_number() < 1 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert!(
        acked.is_ok(),
        "the server acked the command start before dying"
    );
    let cap = config.buffer_size * UNACKED_EVENTS_PER_QUEUED_EVENT;
    for _ in 0..(2 * cap) {
        slowest = slowest.max(send_queued(&mut worker, &trace_id, action_start_data()).await);
        // The server and the ack task share this test's thread; without a yield the burst
        // would starve them and measure that starvation instead of the dead server.
        tokio::task::yield_now().await;
        let pending = worker.streams[&invocation_id].pending_unacked.len();
        assert!(
            pending <= cap,
            "{pending} unacknowledged events held, cap is {cap}"
        );
    }

    let stream = &worker.streams[&invocation_id];
    assert!(
        stream.abandoned,
        "stream not abandoned after the server went away"
    );
    assert!(stream.pending_unacked.is_empty());
    assert!(stream.sender.is_none() && stream.ack_task.is_none());
    let dropped_before = counters.snapshot().dropped;
    slowest = slowest.max(send_queued(&mut worker, &trace_id, action_start_data()).await);
    slowest = slowest.max(send_queued(&mut worker, &trace_id, command_end_data()).await);
    slowest = slowest.max(send_queued(&mut worker, &trace_id, invocation_record_data()).await);
    assert_eq!(counters.snapshot().dropped - dropped_before, 3);
    assert!(
        !worker.streams.contains_key(&invocation_id),
        "the record closes an abandoned stream without waiting for acks"
    );
    assert!(
        slowest < bound,
        "slowest send took {slowest:?}, bound {bound:?} (per-message retries cost {per_message_retry_cost:?})"
    );
}

#[tokio::test]
async fn stream_failing_for_the_retry_window_is_abandoned() {
    let config = BesConfig {
        retry_backoff: Duration::from_millis(30),
        retry_window: Duration::from_millis(100),
        grpc_timeout: Duration::from_millis(500),
        ..BesConfig::default()
    };
    let connection = ConnectionConfig {
        endpoint: "http://127.0.0.1:1".to_owned(),
        headers: Vec::new(),
        tls: BesTls::default(),
    };
    let counters = Arc::new(CounterState::default());
    let mut worker = WorkerState::new(config, connection, counters.clone());
    let trace_id = TraceId::new().to_string();
    let message = make_message(Some(&trace_id), Some(1), command_start_data());
    let parsed = ParsedMessage::from_message(&message).expect("valid message");

    assert!(
        worker
            .send_message_with_retry(&message, false)
            .await
            .is_ok()
    );
    let failures_after_first = counters.snapshot().failures_pushed_back;
    assert_eq!(failures_after_first, 1);
    let started = Instant::now();
    let message = make_message(Some(&trace_id), Some(1), action_start_data());
    assert!(
        worker
            .send_message_with_retry(&message, false)
            .await
            .is_ok()
    );
    assert!(
        started.elapsed() < Duration::from_millis(30),
        "a send in backoff must not connect or sleep"
    );
    assert_eq!(
        counters.snapshot().failures_pushed_back,
        failures_after_first
    );
    assert_eq!(
        worker.streams[&parsed.invocation_id].pending_unacked.len(),
        2
    );

    tokio::time::sleep(Duration::from_millis(120)).await;
    let message = make_message(Some(&trace_id), Some(1), action_start_data());
    assert!(
        worker
            .send_message_with_retry(&message, false)
            .await
            .is_ok()
    );

    let stream = &worker.streams[&parsed.invocation_id];
    assert!(
        stream.abandoned,
        "stream not abandoned after failing for the whole window"
    );
    assert!(stream.pending_unacked.is_empty());
    assert_eq!(counters.snapshot().dropped, 3);
    let message = make_message(Some(&trace_id), Some(1), action_start_data());
    assert!(
        worker
            .send_message_with_retry(&message, false)
            .await
            .is_ok()
    );
    assert_eq!(counters.snapshot().dropped, 4);
    assert_eq!(
        counters.snapshot().failures_pushed_back,
        failures_after_first + 1
    );
}

fn spill_worker_for(
    endpoint: String,
    spill_dir: &Path,
    replay_spill_max_bytes: u64,
) -> (WorkerState, Arc<CounterState>) {
    let config = BesConfig {
        buffer_size: 3,
        retry_backoff: Duration::from_millis(20),
        retry_window: Duration::from_secs(5),
        grpc_timeout: Duration::from_secs(2),
        replay_spill_dir: Some(spill_dir.to_owned()),
        replay_spill_max_bytes,
        ..BesConfig::default()
    };
    let connection = ConnectionConfig {
        endpoint,
        headers: Vec::new(),
        tls: BesTls::default(),
    };
    let counters = Arc::new(CounterState::default());
    (
        WorkerState::new(config, connection, counters.clone()),
        counters,
    )
}

fn spill_files(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .collect()
        })
        .unwrap_or_default()
}

/// Sends actions until the server has failed the first stream at `fail_at`, past the
/// stream's in-memory bound, and the failure's backoff is over.
async fn send_until_the_first_stream_fails(
    worker: &mut WorkerState,
    streams: &std::sync::Mutex<Vec<Vec<i64>>>,
    trace_id: &str,
    invocation_id: &str,
    fail_at: i64,
) {
    let bound = worker.max_unacked();
    while worker.streams[invocation_id].next_sequence_number <= fail_at {
        send_queued_ok(worker, trace_id, action_start_data()).await;
        let stream = &worker.streams[invocation_id];
        assert!(!stream.abandoned);
        assert!(stream.pending_unacked.len() <= bound);
    }
    let failed = tokio::time::timeout(Duration::from_secs(5), async {
        while streams.lock().unwrap()[0].last() != Some(&fail_at) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert!(failed.is_ok(), "the server did not fail the first stream");
    tokio::time::sleep(Duration::from_millis(50)).await;
}

fn still_closing(worker: &WorkerState, invocation_id: &str) -> bool {
    worker.streams.contains_key(invocation_id)
        || worker
            .closing
            .iter()
            .any(|closing| closing.invocation_id == invocation_id)
}

async fn close_within(worker: &mut WorkerState, invocation_id: &str) -> bool {
    tokio::time::timeout(Duration::from_secs(5), async {
        while still_closing(worker, invocation_id) {
            worker.close_due_streams().await;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .is_ok()
}

#[tokio::test]
async fn stream_past_the_bound_that_fails_replays_every_event_from_disk_and_memory() {
    let spill_dir = tempfile::tempdir().expect("tempdir");
    let (endpoint, streams) = serve_bes_that_acks_at_eof(Some(60)).await;
    let (mut worker, counters) =
        spill_worker_for(endpoint, spill_dir.path(), DEFAULT_REPLAY_SPILL_MAX_BYTES);
    let bound = worker.max_unacked();
    assert!(bound < 60, "the stream must pass its bound before it fails");
    let trace_id = TraceId::new().to_string();

    send_queued_ok(&mut worker, &trace_id, command_start_data()).await;
    let invocation_id = worker.streams.keys().next().expect("stream opened").clone();
    send_until_the_first_stream_fails(&mut worker, &streams, &trace_id, &invocation_id, 60).await;
    for _ in 0..(2 * bound) {
        send_queued_ok(&mut worker, &trace_id, action_start_data()).await;
        let stream = &worker.streams[&invocation_id];
        assert!(!stream.abandoned, "a stream with a spill was abandoned");
        assert!(stream.pending_unacked.len() <= bound);
    }
    assert_eq!(spill_files(spill_dir.path()).len(), 1);
    let sent = worker.streams[&invocation_id].next_sequence_number - 1;
    send_queued_ok(&mut worker, &trace_id, command_end_data()).await;
    send_queued_ok(&mut worker, &trace_id, invocation_record_data()).await;

    assert!(
        close_within(&mut worker, &invocation_id).await,
        "the replayed stream closes once every event is acknowledged"
    );
    let events = sent + 2 + 1;
    assert_eq!(
        *streams.lock().unwrap(),
        vec![
            (1..=60).collect::<Vec<_>>(),
            (1..=events).collect::<Vec<_>>()
        ]
    );
    assert_eq!(counters.snapshot().dropped, 0);
    assert!(spill_files(spill_dir.path()).is_empty());
}

#[tokio::test]
async fn a_spill_is_trimmed_by_acknowledgements_and_replayed_ahead_of_memory() {
    let spill_dir = tempfile::tempdir().expect("tempdir");
    let budget = Arc::new(SpillBudget {
        max_bytes: DEFAULT_REPLAY_SPILL_MAX_BYTES,
        used_bytes: AtomicU64::new(0),
    });
    let message = make_message(
        Some(&TraceId::new().to_string()),
        Some(1),
        command_start_data(),
    );
    let parsed = ParsedMessage::from_message(&message).expect("valid message");
    let mut stream = StreamState::new(
        &parsed,
        &[],
        None,
        true,
        Arc::default(),
        Some(SpillTarget {
            dir: spill_dir.path().to_owned(),
            budget: budget.clone(),
        }),
    );
    for _ in 0..10 {
        stream.enqueue_event(&parsed, BesEventFormat::Buck).await;
    }
    stream.last_sent_sequence_number = 10;

    assert!(matches!(stream.spill_oldest_replay_copies(4), Some(Ok(()))));
    assert_eq!(stream.pending_unacked.len(), 4);
    assert_eq!(request_sequence_number(&stream.pending_unacked[0]), 7);
    assert!(!stream.replay_has_gap());
    assert_eq!(spill_files(spill_dir.path()).len(), 1);
    assert!(budget.used_bytes.load(Ordering::Relaxed) > 0);

    // A reopen replays from the first unacknowledged event: the spilled copies after the
    // acknowledged ones, then the ones in memory.
    stream
        .last_acked_sequence_number
        .store(3, Ordering::Relaxed);
    stream.prune_acked_requests();
    stream.last_sent_sequence_number = 3;
    let (tx, mut rx) = mpsc::channel(16);
    stream.sender = Some(tx);
    stream
        .flush_pending(Duration::from_secs(1))
        .await
        .expect("replay");
    let mut replayed = Vec::new();
    while let Ok(request) = rx.try_recv() {
        replayed.push(request_sequence_number(&request));
    }
    assert_eq!(replayed, (4..=10).collect::<Vec<_>>());
    let spill = stream
        .spill
        .as_ref()
        .expect("spill keeps unacknowledged copies");
    assert_eq!(spill.acked_through, 3);
    assert!(spill.acked_offset > 0);

    stream
        .last_acked_sequence_number
        .store(6, Ordering::Relaxed);
    stream.prune_acked_requests();
    assert!(stream.spill.is_none());
    assert!(spill_files(spill_dir.path()).is_empty());
    assert_eq!(budget.used_bytes.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn a_flush_examines_only_the_copies_it_has_not_sent() {
    let message = make_message(
        Some(&TraceId::new().to_string()),
        Some(1),
        command_start_data(),
    );
    let parsed = ParsedMessage::from_message(&message).expect("valid message");
    let mut stream = StreamState::new(&parsed, &[], None, true, Arc::default(), None);
    let held = 4096;
    let flushes = 64;
    let (tx, mut rx) = mpsc::channel(held + flushes);
    stream.sender = Some(tx);
    for _ in 0..held {
        stream.enqueue_event(&parsed, BesEventFormat::Buck).await;
    }
    stream
        .flush_pending(Duration::from_secs(1))
        .await
        .expect("flush");

    // The server acknowledges nothing, so every copy stays in `pending_unacked`, as it does
    // against BuildBuddy until the client closes the stream.
    let reads_before = SEQUENCE_NUMBER_READS.with(|reads| reads.get());
    for _ in 0..flushes {
        stream.enqueue_event(&parsed, BesEventFormat::Buck).await;
        stream
            .flush_pending(Duration::from_secs(1))
            .await
            .expect("flush");
    }
    let reads_per_flush =
        (SEQUENCE_NUMBER_READS.with(|reads| reads.get()) - reads_before) / flushes as u64;
    assert_eq!(stream.pending_unacked.len(), held + flushes);
    assert!(
        reads_per_flush < 64,
        "a flush of one new event read {reads_per_flush} sequence numbers with {held} copies held"
    );

    let mut sent = Vec::new();
    while let Ok(request) = rx.try_recv() {
        sent.push(request_sequence_number(&request));
    }
    assert_eq!(sent, (1..=(held + flushes) as i64).collect::<Vec<_>>());
}

#[tokio::test]
async fn a_spill_replay_cut_short_resumes_where_it_stopped() {
    let spill_dir = tempfile::tempdir().expect("tempdir");
    let message = make_message(
        Some(&TraceId::new().to_string()),
        Some(1),
        command_start_data(),
    );
    let parsed = ParsedMessage::from_message(&message).expect("valid message");
    let mut stream = StreamState::new(
        &parsed,
        &[],
        None,
        true,
        Arc::default(),
        Some(SpillTarget {
            dir: spill_dir.path().to_owned(),
            budget: Arc::new(SpillBudget {
                max_bytes: DEFAULT_REPLAY_SPILL_MAX_BYTES,
                used_bytes: AtomicU64::new(0),
            }),
        }),
    );
    for _ in 0..10 {
        stream.enqueue_event(&parsed, BesEventFormat::Buck).await;
    }
    assert!(matches!(stream.spill_oldest_replay_copies(4), Some(Ok(()))));
    assert_eq!(
        stream
            .spill
            .as_ref()
            .map(|spill| spill.last_sequence_number),
        Some(6)
    );
    assert_eq!(stream.last_sent_sequence_number, 0);

    let drain = |rx: &mut mpsc::Receiver<PublishBuildToolEventStreamRequest>| {
        let mut sent = Vec::new();
        while let Ok(request) = rx.try_recv() {
            sent.push(request_sequence_number(&request));
        }
        sent
    };
    let (tx, mut rx) = mpsc::channel(3);
    stream.sender = Some(tx);
    assert!(
        stream
            .flush_pending(Duration::from_millis(20))
            .await
            .is_err()
    );
    assert_eq!(drain(&mut rx), vec![1, 2, 3]);
    let spill = stream.spill.as_ref().expect("spill");
    assert_eq!(spill.sent_through, 3);

    let (tx, mut rx) = mpsc::channel(16);
    stream.sender = Some(tx);
    stream
        .flush_pending(Duration::from_secs(1))
        .await
        .expect("flush");
    assert_eq!(drain(&mut rx), (4..=10).collect::<Vec<_>>());

    // A new transport starts again from the first unacknowledged copy, behind the cursor.
    stream
        .last_acked_sequence_number
        .store(2, Ordering::Relaxed);
    stream.prune_acked_requests();
    stream.last_sent_sequence_number = 2;
    let (tx, mut rx) = mpsc::channel(16);
    stream.sender = Some(tx);
    stream
        .flush_pending(Duration::from_secs(1))
        .await
        .expect("replay");
    assert_eq!(drain(&mut rx), (3..=10).collect::<Vec<_>>());
}

#[tokio::test]
async fn a_closed_stream_removes_its_spill_file() {
    let spill_dir = tempfile::tempdir().expect("tempdir");
    let (endpoint, streams) = serve_bes_that_acks_at_eof(None).await;
    let (mut worker, counters) =
        spill_worker_for(endpoint, spill_dir.path(), DEFAULT_REPLAY_SPILL_MAX_BYTES);
    let bound = worker.max_unacked();
    let trace_id = TraceId::new().to_string();

    send_queued_ok(&mut worker, &trace_id, command_start_data()).await;
    let invocation_id = worker.streams.keys().next().expect("stream opened").clone();
    let actions = 3 * bound;
    for _ in 0..actions {
        send_queued_ok(&mut worker, &trace_id, action_start_data()).await;
    }
    assert_eq!(spill_files(spill_dir.path()).len(), 1);
    assert_eq!(worker.streams[&invocation_id].replay_copies_dropped, 0);
    send_queued_ok(&mut worker, &trace_id, command_end_data()).await;
    send_queued_ok(&mut worker, &trace_id, invocation_record_data()).await;
    finish_closing(&mut worker).await;

    assert!(!worker.streams.contains_key(&invocation_id));
    assert!(spill_files(spill_dir.path()).is_empty());
    let events = (1 + actions + 2 + 1) as i64;
    assert_eq!(
        *streams.lock().unwrap(),
        vec![(1..=events).collect::<Vec<_>>()]
    );
    assert_eq!(counters.snapshot().dropped, 0);
    assert_eq!(
        worker
            .spill_target
            .as_ref()
            .expect("spill configured")
            .budget
            .used_bytes
            .load(Ordering::Relaxed),
        0
    );
}

#[tokio::test]
async fn a_full_spill_lets_copies_go_and_a_failure_then_abandons_the_stream() {
    let spill_dir = tempfile::tempdir().expect("tempdir");
    let (endpoint, streams) = serve_bes_that_acks_at_eof(Some(60)).await;
    // Room for a few events, so the cap is reached well before the failure.
    let (mut worker, _counters) = spill_worker_for(endpoint, spill_dir.path(), 300);
    let trace_id = TraceId::new().to_string();

    send_queued_ok(&mut worker, &trace_id, command_start_data()).await;
    let invocation_id = worker.streams.keys().next().expect("stream opened").clone();
    let abandoned = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            send_queued_ok(&mut worker, &trace_id, action_start_data()).await;
            if worker.streams[&invocation_id].abandoned {
                return;
            }
            if worker.streams[&invocation_id].next_sequence_number > 60 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
    })
    .await;
    assert!(abandoned.is_ok(), "stream not abandoned after it failed");

    let stream = &worker.streams[&invocation_id];
    assert!(stream.replay_copies_dropped > 0);
    assert!(stream.spill.is_none() && stream.spill_target.is_none());
    assert!(
        stream
            .spill_refused
            .as_deref()
            .is_some_and(|reason| reason.contains("replay_spill_max_bytes")),
        "{:?}",
        stream.spill_refused
    );
    assert!(spill_files(spill_dir.path()).is_empty());
    assert_eq!(streams.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_spill_directory_that_cannot_be_written_falls_back_without_failing() {
    let scratch = tempfile::tempdir().expect("tempdir");
    let file = scratch.path().join("file");
    std::fs::write(&file, b"").expect("write");
    let (endpoint, streams) = serve_bes_that_acks_at_eof(None).await;
    let (mut worker, counters) = spill_worker_for(
        endpoint,
        &file.join("spill"),
        DEFAULT_REPLAY_SPILL_MAX_BYTES,
    );
    let bound = worker.max_unacked();
    let trace_id = TraceId::new().to_string();

    send_queued_ok(&mut worker, &trace_id, command_start_data()).await;
    let invocation_id = worker.streams.keys().next().expect("stream opened").clone();
    let actions = 3 * bound;
    for _ in 0..actions {
        send_queued_ok(&mut worker, &trace_id, action_start_data()).await;
        let stream = &worker.streams[&invocation_id];
        assert!(!stream.abandoned);
        assert!(stream.pending_unacked.len() <= bound);
    }
    let stream = &worker.streams[&invocation_id];
    assert!(stream.replay_copies_dropped > 0);
    assert!(
        stream
            .spill_refused
            .as_deref()
            .is_some_and(|reason| reason.contains("spill file failed"))
    );
    send_queued_ok(&mut worker, &trace_id, command_end_data()).await;
    send_queued_ok(&mut worker, &trace_id, invocation_record_data()).await;
    finish_closing(&mut worker).await;

    assert!(!worker.streams.contains_key(&invocation_id));
    let events = (1 + actions + 2 + 1) as i64;
    assert_eq!(
        *streams.lock().unwrap(),
        vec![(1..=events).collect::<Vec<_>>()]
    );
    assert_eq!(counters.snapshot().dropped, 0);
}

#[tokio::test]
async fn a_spill_file_that_cannot_be_read_abandons_the_stream_without_failing() {
    let spill_dir = tempfile::tempdir().expect("tempdir");
    let (endpoint, streams) = serve_bes_that_acks_at_eof(Some(60)).await;
    let (mut worker, _counters) =
        spill_worker_for(endpoint, spill_dir.path(), DEFAULT_REPLAY_SPILL_MAX_BYTES);
    let trace_id = TraceId::new().to_string();

    send_queued_ok(&mut worker, &trace_id, command_start_data()).await;
    let invocation_id = worker.streams.keys().next().expect("stream opened").clone();
    send_until_the_first_stream_fails(&mut worker, &streams, &trace_id, &invocation_id, 60).await;
    for path in spill_files(spill_dir.path()) {
        std::fs::remove_file(path).expect("remove spill file");
    }
    send_queued_ok(&mut worker, &trace_id, action_start_data()).await;

    let stream = &worker.streams[&invocation_id];
    assert!(
        stream.abandoned,
        "a replay that lost its spill must not leave a gap"
    );
    assert!(
        stream
            .spill_refused
            .as_deref()
            .is_some_and(|reason| reason.contains("spill file failed"))
    );
    send_queued_ok(&mut worker, &trace_id, command_end_data()).await;
    send_queued_ok(&mut worker, &trace_id, invocation_record_data()).await;
    assert!(!worker.streams.contains_key(&invocation_id));
    assert!(
        streams
            .lock()
            .unwrap()
            .iter()
            .all(|stream| stream.iter().copied().eq(1..=stream.len() as i64)),
        "no stream reached the server with a gap"
    );
}

#[tokio::test]
async fn a_stream_failing_within_its_retry_window_is_kept() {
    let config = BesConfig {
        retry_backoff: Duration::from_millis(30),
        retry_window: Duration::from_secs(DEFAULT_RETRY_WINDOW_SECS),
        grpc_timeout: Duration::from_millis(500),
        ..BesConfig::default()
    };
    let connection = ConnectionConfig {
        endpoint: "http://127.0.0.1:1".to_owned(),
        headers: Vec::new(),
        tls: BesTls::default(),
    };
    let counters = Arc::new(CounterState::default());
    let mut worker = WorkerState::new(config, connection, counters.clone());
    let trace_id = TraceId::new().to_string();
    let message = make_message(Some(&trace_id), Some(1), command_start_data());
    let parsed = ParsedMessage::from_message(&message).expect("valid message");

    assert!(
        worker
            .send_message_with_retry(&message, false)
            .await
            .is_ok()
    );
    // Past the 100 ms after which `stream_failing_for_the_retry_window_is_abandoned`
    // abandons the same stream under a 100 ms window.
    tokio::time::sleep(Duration::from_millis(120)).await;
    let message = make_message(Some(&trace_id), Some(1), action_start_data());
    assert!(
        worker
            .send_message_with_retry(&message, false)
            .await
            .is_ok()
    );

    let stream = &worker.streams[&parsed.invocation_id];
    assert!(!stream.abandoned);
    assert!(
        stream
            .failing
            .as_ref()
            .is_some_and(|failing| failing.attempts >= 2)
    );
    assert_eq!(stream.pending_unacked.len(), 2);
    assert_eq!(counters.snapshot().dropped, 0);
}

struct ByteStreamThatNeverAnswers;

#[tonic::async_trait]
impl ByteStream for ByteStreamThatNeverAnswers {
    type ReadStream = ReceiverStream<Result<ReadResponse, Status>>;

    async fn read(
        &self,
        _request: tonic::Request<ReadRequest>,
    ) -> Result<tonic::Response<Self::ReadStream>, Status> {
        Err(Status::unimplemented("read"))
    }

    async fn write(
        &self,
        request: tonic::Request<tonic::Streaming<WriteRequest>>,
    ) -> Result<tonic::Response<WriteResponse>, Status> {
        let mut inbound = request.into_inner();
        while let Ok(Some(_)) = inbound.message().await {}
        std::future::pending().await
    }

    async fn query_write_status(
        &self,
        _request: tonic::Request<QueryWriteStatusRequest>,
    ) -> Result<tonic::Response<QueryWriteStatusResponse>, Status> {
        Err(Status::unimplemented("query_write_status"))
    }
}

async fn serve_bytestream_that_never_answers() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let endpoint = format!("http://{}", listener.local_addr().expect("local addr"));
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(ByteStreamServer::new(ByteStreamThatNeverAnswers))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
    );
    endpoint
}

/// Answers each Write `delay` after its last chunk, committing every byte, and counts
/// the Writes it answered.
struct SlowByteStream {
    delay: Duration,
    writes: Arc<AtomicU64>,
}

#[tonic::async_trait]
impl ByteStream for SlowByteStream {
    type ReadStream = ReceiverStream<Result<ReadResponse, Status>>;

    async fn read(
        &self,
        _request: tonic::Request<ReadRequest>,
    ) -> Result<tonic::Response<Self::ReadStream>, Status> {
        Err(Status::unimplemented("read"))
    }

    async fn write(
        &self,
        request: tonic::Request<tonic::Streaming<WriteRequest>>,
    ) -> Result<tonic::Response<WriteResponse>, Status> {
        let mut inbound = request.into_inner();
        let mut committed_size = 0i64;
        while let Ok(Some(chunk)) = inbound.message().await {
            committed_size += i64::try_from(chunk.data.len()).unwrap_or(0);
        }
        tokio::time::sleep(self.delay).await;
        self.writes.fetch_add(1, Ordering::SeqCst);
        Ok(tonic::Response::new(WriteResponse { committed_size }))
    }

    async fn query_write_status(
        &self,
        _request: tonic::Request<QueryWriteStatusRequest>,
    ) -> Result<tonic::Response<QueryWriteStatusResponse>, Status> {
        Err(Status::unimplemented("query_write_status"))
    }
}

/// A stream's inline files get their URIs without a round trip each, and its end waits
/// for them: 64 files against a server that takes 200 ms a Write were 12.8 s one by one.
#[tokio::test]
async fn inline_files_are_uploaded_off_the_event_path_and_finished_at_the_end() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let endpoint = format!("http://{}", listener.local_addr().expect("local addr"));
    let writes = Arc::new(AtomicU64::new(0));
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(ByteStreamServer::new(SlowByteStream {
                delay: Duration::from_millis(200),
                writes: writes.clone(),
            }))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
    );
    let counters = Arc::new(CounterState::default());
    let mut uploader = BazelArtifactUploader::new(
        BazelArtifactUploadConfig {
            endpoint,
            ..test_artifact_upload_config()
        },
        counters.clone(),
    );

    let started = Instant::now();
    for i in 0..64 {
        let (uri, _digest, _size) = uploader
            .upload_bytes(format!("stderr {i}").as_bytes())
            .await
            .expect("a URI for the file");
        assert!(uri.starts_with("bytestream://"), "{uri}");
    }
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "64 files took {:?} to get their URIs",
        started.elapsed()
    );
    uploader
        .finish_uploads(Instant::now() + Duration::from_secs(30))
        .await;
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "64 Writes took {:?} in all",
        started.elapsed()
    );
    assert_eq!(writes.load(Ordering::SeqCst), 64);
    assert_eq!(counters.snapshot().failures_internal_error, 0);
}

/// More files than writes in flight still get their URIs without the worker waiting for a
/// write: on 2026-10-08 a test's 15,561 logs held the worker 156 s when it waited for one of
/// 64 slots. 256 files against a server that takes 250 ms a Write waited 1 s that way.
#[tokio::test]
async fn more_files_than_writes_in_flight_do_not_hold_the_worker() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let endpoint = format!("http://{}", listener.local_addr().expect("local addr"));
    let writes = Arc::new(AtomicU64::new(0));
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(ByteStreamServer::new(SlowByteStream {
                delay: Duration::from_millis(250),
                writes: writes.clone(),
            }))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
    );
    let counters = Arc::new(CounterState::default());
    let mut uploader = BazelArtifactUploader::new(
        BazelArtifactUploadConfig {
            endpoint,
            ..test_artifact_upload_config()
        },
        counters.clone(),
    );
    // Connect before timing, so only the files are measured.
    uploader.upload_bytes(b"warm").await.expect("a URI");

    let started = Instant::now();
    for i in 0..4 * MAX_UPLOADS_IN_FLIGHT {
        uploader
            .upload_bytes(format!("test log {i}").as_bytes())
            .await
            .expect("a URI for the file");
    }
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "{} files held the worker {:?}",
        4 * MAX_UPLOADS_IN_FLIGHT,
        started.elapsed()
    );
    uploader
        .finish_uploads(Instant::now() + Duration::from_secs(30))
        .await;
    assert_eq!(
        writes.load(Ordering::SeqCst),
        4 * MAX_UPLOADS_IN_FLIGHT as u64 + 1
    );
    assert_eq!(uploader.queued_bytes, 0);
    assert_eq!(counters.snapshot().failures_internal_error, 0);
}

fn serve_silence() -> std::net::SocketAddr {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let address = listener.local_addr().expect("local addr");
    thread::spawn(move || {
        let mut held = Vec::new();
        for connection in listener.incoming().flatten() {
            held.push(connection);
        }
    });
    address
}

#[tokio::test]
async fn a_bytestream_write_the_server_never_answers_is_given_up() {
    // The server's connection answers HTTP/2 pings, so no keepalive ends this Write.
    let endpoint = serve_bytestream_that_never_answers().await;
    let counters = Arc::new(CounterState::default());
    let mut uploader = BazelArtifactUploader::new(
        BazelArtifactUploadConfig {
            endpoint,
            channel: BesChannelSettings {
                bytestream_progress_timeout_secs: Some(1),
                ..BesChannelSettings::default()
            },
            ..test_artifact_upload_config()
        },
        counters.clone(),
    );

    // The event gets its URI without waiting for the Write.
    let started = Instant::now();
    assert!(uploader.upload_bytes(b"stdout").await.is_some());
    assert!(started.elapsed() < Duration::from_millis(500));
    let finished = tokio::time::timeout(
        Duration::from_secs(10),
        uploader.finish_uploads(Instant::now() + Duration::from_secs(30)),
    )
    .await;
    assert!(
        finished.is_ok(),
        "a Write the server never answered held the stream's end past 10 s"
    );
    assert_eq!(counters.snapshot().failures_timed_out, 1);

    // The stream's later files are not tried against the same server.
    let started = Instant::now();
    assert_eq!(uploader.upload_bytes(b"stderr").await, None);
    assert!(started.elapsed() < Duration::from_millis(500));
}

#[tokio::test]
async fn keepalive_ends_a_write_to_a_peer_that_stopped_answering() {
    let address = serve_silence();
    let counters = Arc::new(CounterState::default());
    let mut uploader = BazelArtifactUploader::new(
        BazelArtifactUploadConfig {
            endpoint: format!("http://{address}"),
            grpc_timeout: Duration::from_secs(5),
            channel: BesChannelSettings {
                grpc_keepalive_time_secs: Some(1),
                grpc_keepalive_timeout_secs: Some(1),
                // Only the keepalive can end the Write within the test.
                bytestream_progress_timeout_secs: Some(3600),
                ..BesChannelSettings::default()
            },
            ..test_artifact_upload_config()
        },
        counters.clone(),
    );

    let ended = tokio::time::timeout(Duration::from_secs(15), async {
        uploader.upload_bytes(b"stdout").await;
        uploader
            .finish_uploads(Instant::now() + Duration::from_secs(3600))
            .await;
    })
    .await;
    assert!(
        ended.is_ok(),
        "no keepalive ended a Write to a peer that never answered within 15 s"
    );
    let c = counters.snapshot();
    assert_eq!(c.failures_timed_out + c.failures_internal_error, 1);
}

#[tokio::test]
async fn a_bes_server_that_accepts_and_says_nothing_does_not_hold_the_worker() {
    let address = serve_silence();
    let (mut worker, _counters) = worker_for(format!("https://{address}"));
    let trace_id = TraceId::new().to_string();
    let message = make_message(Some(&trace_id), Some(1), command_start_data());

    let sent = tokio::time::timeout(
        Duration::from_secs(10),
        worker.send_message_with_retry(&message, false),
    )
    .await;
    assert!(
        sent.is_ok(),
        "a TLS handshake the server never answered held the worker past 10 s \
         (grpc_timeout {:?})",
        worker.config.grpc_timeout
    );
}

#[test]
fn a_priority_send_returns_at_its_deadline_while_the_worker_is_held() {
    let address = serve_silence();
    let config = BesConfig {
        bes_backend: Some(format!("grpcs://{address}")),
        // Holds the worker in the first connection for the whole test.
        grpc_timeout: Duration::from_secs(60),
        ..BesConfig::default()
    };
    // SAFETY: `BesClient::new` ignores the token, which outside fbcode stands for nothing.
    let client = BesClient::new(unsafe { fbinit::assume_init() }, config).expect("client");
    client.offer(make_message(
        Some(&TraceId::new().to_string()),
        Some(1),
        command_start_data(),
    ));
    thread::sleep(Duration::from_millis(100));

    let started = Instant::now();
    let sent = client.send_messages_within(
        vec![make_message(
            Some(&TraceId::new().to_string()),
            Some(1),
            command_start_data(),
        )],
        Duration::from_millis(200),
    );
    assert!(matches!(sent, PrioritySend::StillQueued));
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[derive(Default)]
struct ZeroWindowLog {
    opened: AtomicU64,
    reset: AtomicU64,
}

/// An HTTP/2 peer that grants every stream a send window of 0 (RFC 9113 6.5.2,
/// SETTINGS_INITIAL_WINDOW_SIZE) and never raises it, while it answers PINGs, so keepalive
/// sees a healthy connection and no event ever reaches it.
async fn serve_zero_window() -> (String, Arc<ZeroWindowLog>) {
    use tokio::io::AsyncReadExt;
    use tokio::io::AsyncWriteExt;

    fn frame(kind: u8, flags: u8, stream: u32, payload: &[u8]) -> Vec<u8> {
        let mut frame = (payload.len() as u32).to_be_bytes()[1..].to_vec();
        frame.extend([kind, flags]);
        frame.extend(stream.to_be_bytes());
        frame.extend(payload);
        frame
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let endpoint = format!("http://{}", listener.local_addr().expect("local addr"));
    let log = Arc::new(ZeroWindowLog::default());
    let server_log = log.clone();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let log = server_log.clone();
            tokio::spawn(async move {
                let mut preface = [0u8; 24];
                socket.read_exact(&mut preface).await?;
                socket
                    .write_all(&frame(0x4, 0, 0, &[0, 4, 0, 0, 0, 0]))
                    .await?;
                loop {
                    let mut header = [0u8; 9];
                    socket.read_exact(&mut header).await?;
                    let len = u32::from_be_bytes([0, header[0], header[1], header[2]]) as usize;
                    let (kind, flags) = (header[3], header[4]);
                    let mut payload = vec![0u8; len];
                    socket.read_exact(&mut payload).await?;
                    match kind {
                        0x1 => {
                            log.opened.fetch_add(1, Ordering::SeqCst);
                        }
                        0x3 => {
                            log.reset.fetch_add(1, Ordering::SeqCst);
                        }
                        0x4 if flags & 0x1 == 0 => {
                            socket.write_all(&frame(0x4, 0x1, 0, &[])).await?;
                        }
                        0x6 if flags & 0x1 == 0 => {
                            socket.write_all(&frame(0x6, 0x1, 0, &payload)).await?;
                        }
                        _ => {}
                    }
                }
                #[allow(unreachable_code)]
                Ok::<(), std::io::Error>(())
            });
        }
    });
    (endpoint, log)
}

#[tokio::test]
async fn a_stream_whose_connection_takes_no_event_is_reset() {
    let (endpoint, log) = serve_zero_window().await;
    let (mut worker, counters) = worker_for(endpoint);
    let trace_id = TraceId::new().to_string();
    // The first event can go out before the client applies the peer's SETTINGS; hyper then
    // holds the next one while it waits for window, and the third stays queued. tonic
    // encodes the events ready together into one frame, so each is given time to go alone.
    // Fewer than `buffer_size` events wait, so the channel never fills and no send times out.
    for data in [
        command_start_data(),
        action_start_data(),
        action_start_data(),
    ] {
        send_queued_ok(&mut worker, &trace_id, data).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(log.opened.load(Ordering::SeqCst), 1);

    let started = Instant::now();
    let reset = tokio::time::timeout(Duration::from_secs(10), async {
        while log.reset.load(Ordering::SeqCst) == 0 {
            worker.close_due_streams().await;
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    assert!(
        reset.is_ok(),
        "a stream that carried no event stayed open past 10 s (grpc_timeout {:?})",
        worker.config.grpc_timeout
    );
    assert!(started.elapsed() < worker.config.grpc_timeout + Duration::from_secs(2));
    assert_eq!(counters.snapshot().failures_timed_out, 1);
}

#[test]
fn command_start_goes_ahead_of_a_stream_whose_connection_takes_no_event() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    let (endpoint, _log) = runtime.block_on(serve_zero_window());
    let config = BesConfig {
        bes_backend: Some(endpoint.replacen("http://", "grpc://", 1)),
        // A channel of one event fills at once, and each later event of the stalled stream
        // waits out grpc_timeout on the worker.
        buffer_size: 1,
        grpc_timeout: Duration::from_secs(30),
        ..BesConfig::default()
    };
    // SAFETY: `BesClient::new` ignores the token, which outside fbcode stands for nothing.
    let client = BesClient::new(unsafe { fbinit::assume_init() }, config).expect("client");
    let stalled = TraceId::new().to_string();
    let stalled_events = [
        command_start_data(),
        action_start_data(),
        action_start_data(),
    ];
    for data in stalled_events {
        client.offer(make_message(Some(&stalled), Some(1), data));
        thread::sleep(Duration::from_millis(50));
    }

    let deadline = Duration::from_secs(2);
    let started = Instant::now();
    let sent = client.send_messages_within(
        vec![make_message(
            Some(&TraceId::new().to_string()),
            Some(1),
            command_start_data(),
        )],
        deadline,
    );
    let elapsed = started.elapsed();
    assert!(
        elapsed < deadline + Duration::from_millis(500),
        "CommandStart returned after {elapsed:?}"
    );
    drop(sent);
}

#[tokio::test]
async fn no_stream_opens_for_events_the_converter_holds_back() {
    let (endpoint, log) = serve_zero_window().await;
    let mut worker = bazel_worker_for(endpoint);
    let trace_id = TraceId::new().to_string();
    let snapshot = buck2_data::buck_event::Data::Instant(buck2_data::InstantEvent {
        data: Some(buck2_data::instant_event::Data::Snapshot(Box::default())),
    });

    send_queued_ok(&mut worker, &trace_id, snapshot).await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    assert_eq!(log.opened.load(Ordering::SeqCst), 0);
}

/// Acknowledges nothing until the client half-closes the stream, as BuildBuddy does, and
/// then, after `ack_after` or never, every sequence number the stream carried: an app slow
/// to finalize an invocation, or one that never does.
struct BesThatHoldsAcksPastEof {
    ack_after: Option<Duration>,
}

#[tonic::async_trait]
impl PublishBuildEvent for BesThatHoldsAcksPastEof {
    async fn publish_lifecycle_event(
        &self,
        _request: tonic::Request<PublishLifecycleEventRequest>,
    ) -> Result<tonic::Response<()>, Status> {
        Ok(tonic::Response::new(()))
    }

    type PublishBuildToolEventStreamStream =
        ReceiverStream<Result<PublishBuildToolEventStreamResponse, Status>>;

    async fn publish_build_tool_event_stream(
        &self,
        request: tonic::Request<tonic::Streaming<PublishBuildToolEventStreamRequest>>,
    ) -> Result<tonic::Response<Self::PublishBuildToolEventStreamStream>, Status> {
        let mut inbound = request.into_inner();
        let (tx, rx) = mpsc::channel(1024);
        let ack_after = self.ack_after;
        tokio::spawn(async move {
            let mut received = Vec::new();
            while let Ok(Some(request)) = inbound.message().await {
                received.push((
                    request_sequence_number(&request),
                    request
                        .ordered_build_event
                        .and_then(|ordered| ordered.stream_id),
                ));
            }
            let Some(ack_after) = ack_after else {
                // Holding the sender keeps the response stream open.
                tx.closed().await;
                return;
            };
            tokio::time::sleep(ack_after).await;
            for (sequence_number, stream_id) in received {
                let response = PublishBuildToolEventStreamResponse {
                    stream_id,
                    sequence_number,
                };
                if tx.send(Ok(response)).await.is_err() {
                    return;
                }
            }
        });
        Ok(tonic::Response::new(ReceiverStream::new(rx)))
    }
}

async fn serve_bes_that_holds_acks_past_eof(ack_after: Option<Duration>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let endpoint = format!("http://{}", listener.local_addr().expect("local addr"));
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(PublishBuildEventServer::new(BesThatHoldsAcksPastEof {
                ack_after,
            }))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
    );
    endpoint
}

const COMMAND_EVENTS_WITH_FINISH: u64 = 4;

/// Waits for the streams that records closed to be acknowledged, as a drain does: a record
/// half-closes its stream and leaves it among `closing`.
async fn finish_closing(worker: &mut WorkerState) {
    worker
        .drain(
            DrainScope::FinishedCommands,
            Instant::now() + Duration::from_secs(10),
            std::future::pending(),
        )
        .await;
}

async fn run_a_command(worker: &mut WorkerState) -> String {
    let trace_id = TraceId::new().to_string();
    send_queued_ok(worker, &trace_id, command_start_data()).await;
    send_queued_ok(worker, &trace_id, action_start_data()).await;
    send_queued_ok(worker, &trace_id, command_end_data()).await;
    normalize_invocation_id(&trace_id)
}

fn drained(invocation_id: &str, outcome: StreamDrainOutcome) -> StreamDrain {
    StreamDrain {
        invocation_id: invocation_id.to_owned(),
        outcome,
    }
}

#[tokio::test]
async fn a_drain_closes_a_finished_command_and_waits_for_a_server_that_acks_at_eof() {
    let (endpoint, streams) = serve_bes_that_acks_at_eof(None).await;
    let (mut worker, counters) = worker_for(endpoint);
    let invocation_id = run_a_command(&mut worker).await;

    let report = worker
        .drain(
            DrainScope::FinishedCommands,
            Instant::now() + Duration::from_secs(5),
            std::future::pending(),
        )
        .await;

    assert_eq!(
        report.streams,
        vec![drained(&invocation_id, StreamDrainOutcome::Acked)]
    );
    assert!(report.is_complete());
    assert!(worker.streams.is_empty() && worker.closing.is_empty());
    assert_eq!(
        *streams.lock().unwrap(),
        vec![(1..=COMMAND_EVENTS_WITH_FINISH as i64).collect::<Vec<_>>()]
    );
    assert_eq!(failures(&counters), 0);
}

/// The record that ends a command closes its stream without waiting for the server to
/// acknowledge it, so the next command's events are taken while BuildBuddy finalizes the
/// last one, and a drain still waits for that acknowledgement.
#[tokio::test]
async fn the_next_command_is_taken_while_the_last_one_waits_for_its_acknowledgement() {
    let endpoint = serve_bes_that_holds_acks_past_eof(Some(Duration::from_secs(1))).await;
    let (mut worker, counters) = worker_for(endpoint);
    let first = run_a_command(&mut worker).await;

    let started = Instant::now();
    send_queued_ok(&mut worker, &first, invocation_record_data()).await;
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "the record waited {:?} for the server",
        started.elapsed()
    );
    assert!(!worker.streams.contains_key(&first));
    assert_eq!(worker.closing.len(), 1);

    let second = run_a_command(&mut worker).await;
    assert!(worker.streams.contains_key(&second));
    assert_eq!(counters.snapshot().dropped, 0);

    let report = worker
        .drain(
            DrainScope::FinishedCommands,
            Instant::now() + Duration::from_secs(10),
            std::future::pending(),
        )
        .await;
    assert!(
        report
            .streams
            .contains(&drained(&first, StreamDrainOutcome::Acked)),
        "{:?}",
        report.streams
    );
}

#[tokio::test]
async fn a_drain_waits_for_a_close_already_waiting_on_a_slow_server() {
    let endpoint = serve_bes_that_holds_acks_past_eof(Some(Duration::from_secs(1))).await;
    let (mut worker, _counters) = worker_for(endpoint);
    let invocation_id = run_a_command(&mut worker).await;
    tokio::time::sleep(COMMAND_END_CLOSE_GRACE).await;
    let started = Instant::now();
    worker.close_due_streams().await;
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "closing a stream waited {:?} for its server",
        started.elapsed()
    );
    assert!(worker.streams.is_empty());
    assert_eq!(worker.closing.len(), 1);

    let report = worker
        .drain(
            DrainScope::FinishedCommands,
            Instant::now() + Duration::from_secs(10),
            std::future::pending(),
        )
        .await;

    assert_eq!(
        report.streams,
        vec![drained(&invocation_id, StreamDrainOutcome::Acked)]
    );
    assert!(worker.closing.is_empty());
}

#[tokio::test]
async fn a_drain_returns_at_its_deadline_holding_what_a_server_never_acked() {
    let endpoint = serve_bes_that_holds_acks_past_eof(None).await;
    let (mut worker, _counters) = worker_for(endpoint);
    let invocation_id = run_a_command(&mut worker).await;

    let started = Instant::now();
    let report = worker
        .drain(
            DrainScope::FinishedCommands,
            Instant::now() + Duration::from_secs(1),
            std::future::pending(),
        )
        .await;
    let elapsed = started.elapsed();

    assert!(
        elapsed >= Duration::from_secs(1) && elapsed < Duration::from_millis(1500),
        "a drain bounded to 1 s returned after {elapsed:?}"
    );
    assert_eq!(
        report.streams,
        vec![drained(
            &invocation_id,
            StreamDrainOutcome::Pending {
                events: COMMAND_EVENTS_WITH_FINISH
            }
        )]
    );
    assert!(!report.is_complete());
    assert_eq!(report.unacked_events(), COMMAND_EVENTS_WITH_FINISH);
    // Still closing, not dropped: a later drain or the shutdown can still see it acked.
    assert_eq!(worker.closing.len(), 1);
    assert!(!worker.closing[0].ended());
}

#[tokio::test]
async fn a_drain_sends_a_running_command_what_it_holds_and_leaves_it_open() {
    let (endpoint, streams) = serve_bes_that_acks_at_eof(None).await;
    let (mut worker, _counters) = worker_for(endpoint);
    let trace_id = TraceId::new().to_string();
    send_queued_ok(&mut worker, &trace_id, command_start_data()).await;
    send_queued_ok(&mut worker, &trace_id, action_start_data()).await;
    let invocation_id = normalize_invocation_id(&trace_id);

    let report = worker
        .drain(
            DrainScope::FinishedCommands,
            Instant::now() + Duration::from_secs(1),
            std::future::pending(),
        )
        .await;

    assert_eq!(
        report.streams,
        vec![drained(
            &invocation_id,
            StreamDrainOutcome::Pending { events: 2 }
        )]
    );
    assert!(worker.streams[&invocation_id].sender.is_some());
    assert!(worker.closing.is_empty());
    assert!(!worker.closed);
    let delivered = tokio::time::timeout(Duration::from_secs(5), async {
        while *streams.lock().unwrap() != vec![vec![1, 2]] {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(delivered.is_ok(), "got {:?}", streams.lock().unwrap());
}

#[tokio::test]
async fn a_shutdown_drain_finishes_a_running_command_and_waits_for_its_acks() {
    let (endpoint, streams) = serve_bes_that_acks_at_eof(None).await;
    let (mut worker, _counters) = worker_for(endpoint);
    let trace_id = TraceId::new().to_string();
    send_queued_ok(&mut worker, &trace_id, command_start_data()).await;
    let invocation_id = normalize_invocation_id(&trace_id);

    let report = worker
        .drain(
            DrainScope::Shutdown,
            Instant::now() + Duration::from_secs(5),
            std::future::pending(),
        )
        .await;

    assert_eq!(
        report.streams,
        vec![drained(&invocation_id, StreamDrainOutcome::Acked)]
    );
    assert!(worker.closed);
    assert_eq!(*streams.lock().unwrap(), vec![vec![1, 2]]);
}

#[tokio::test]
async fn a_drain_reports_a_stream_its_server_ended_unacknowledged_as_failed() {
    let endpoint = serve_bes_that_withholds_acks(0).await;
    let (mut worker, counters) = worker_for(endpoint);
    let invocation_id = run_a_command(&mut worker).await;

    let report = worker
        .drain(
            DrainScope::FinishedCommands,
            Instant::now() + Duration::from_secs(5),
            std::future::pending(),
        )
        .await;

    assert_eq!(report.streams.len(), 1);
    assert_eq!(report.streams[0].invocation_id, invocation_id);
    assert!(
        matches!(
            report.streams[0].outcome,
            StreamDrainOutcome::Failed {
                events: COMMAND_EVENTS_WITH_FINISH,
                ..
            }
        ),
        "{:?}",
        report.streams[0].outcome
    );
    assert_eq!(failures(&counters), 1);
}

fn client_for(endpoint: String) -> BesClient {
    let config = BesConfig {
        bes_backend: Some(endpoint.replacen("http://", "grpc://", 1)),
        grpc_timeout: Duration::from_secs(2),
        ..BesConfig::default()
    };
    // SAFETY: `BesClient::new` ignores the token, which outside fbcode stands for nothing.
    BesClient::new(unsafe { fbinit::assume_init() }, config).expect("client")
}

fn offer_a_command(client: &BesClient) {
    let trace_id = TraceId::new().to_string();
    for data in [
        command_start_data(),
        action_start_data(),
        command_end_data(),
    ] {
        client.offer(make_message(Some(&trace_id), Some(1), data));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_drain_is_bounded_by_its_timeout() {
    let endpoint = serve_bes_that_holds_acks_past_eof(None).await;
    let client = client_for(endpoint);
    offer_a_command(&client);

    let started = Instant::now();
    let report = client
        .drain(DrainScope::FinishedCommands, Duration::from_secs(1))
        .await
        .expect("the worker answers");
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_millis(1500),
        "a drain bounded to 1 s returned after {elapsed:?}"
    );
    assert!(!report.is_complete());
    assert_eq!(report.unacked_events(), COMMAND_EVENTS_WITH_FINISH);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_drain_its_caller_gave_up_on_frees_the_worker() {
    let endpoint = serve_bes_that_holds_acks_past_eof(None).await;
    let client = client_for(endpoint);
    offer_a_command(&client);

    let abandoned = tokio::time::timeout(
        Duration::from_millis(300),
        client.drain(DrainScope::FinishedCommands, Duration::from_secs(60)),
    )
    .await;
    assert!(abandoned.is_err());

    let started = Instant::now();
    let report = client
        .drain(DrainScope::FinishedCommands, Duration::from_secs(1))
        .await
        .expect("the worker answers");
    assert!(
        started.elapsed() < Duration::from_millis(1500),
        "the worker went on with a drain nobody waited for: {:?}",
        started.elapsed()
    );
    assert_eq!(report.unacked_events(), COMMAND_EVENTS_WITH_FINISH);
}
