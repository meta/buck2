/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! `buck2-bes-forwarder`: an event forwarding helper that publishes a command's events to a
//! Bazel Build Event Service.
//!
//! The daemon starts it for each command whose client metadata names one of the
//! `event_forwarding.trigger_client_metadata` keys, and writes it the command's event log on
//! standard input (see `buck2_event_forwarding`). It reads the header, offers each event the
//! in-daemon sink would have sent to the BES client, and once the input closes waits for the
//! server to acknowledge the stream, then exits. The daemon kills a helper 300 seconds after
//! the input closes, so the wait is bounded below that.
//!
//! The daemon starts helpers with its own environment and no arguments, so the settings come
//! from the daemon's environment:
//!
//! - `BUCK2_BES_BACKEND`: the server, as `grpc://host:port` or `grpcs://host:port`. Unset or
//!   empty, the helper reads its input and sends nothing.
//! - `BUCK2_BES_HEADERS`: request headers, one `NAME=VALUE` per line, with `$VAR` and `${VAR}`
//!   expanded from the environment. A header that names an unset variable turns BES off, as
//!   `[bes] header` does.
//! - `BUCK2_BES_TLS_CA_CERTS`: a PEM file of the certificates a `grpcs://` server's chain must
//!   lead to, relative to the project root. Unset, the system's roots.
//! - `BUCK2_BES_EVENT_FORMAT`: `bazel` (the default) or `buck`.
//! - `BUCK2_BES_FORWARDER_LOG_DIR`: where the helper writes one summary per command, by default
//!   `buck-out/v2/log/bes-forwarder` under the project root, the helper's working directory.
//! - `BUCK2_BES_FORWARDER_TEE`: when set, the helper also saves its input there as
//!   `<trace id>.pb.zst`, a log `buck2 log` commands read.
//!
//! A client metadata entry whose key starts with `bes_meta_` becomes build metadata on the
//! stream, under the rest of the key in upper case: `--client-metadata bes_meta_role=CI` sends
//! `ROLE=CI`, the key BuildBuddy reads. Client metadata keys are snake_case, and BuildBuddy's
//! build metadata keys are upper case.

use std::fs;
use std::io;
use std::io::Read;
use std::io::Write;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;
use std::time::Instant;

use buck2_bes::bes_client::BesClient;
use buck2_bes::bes_client::BesConfig;
use buck2_bes::bes_client::BesEventFormat;
use buck2_bes::bes_client::BesTls;
use buck2_bes::bes_client::Message;
use buck2_bes::drain::DrainScope;
use buck2_bes::env::expand_bes_config_env_vars_reporting;
use buck2_bes::filter::should_send_event_data;
use buck2_cli_proto::command_progress::Progress;
use buck2_wrapper_common::invocation_id::TraceId;
use prost::Message as _;

/// Below the 300 seconds after which the daemon kills a helper whose input closed.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(240);

const CATEGORY: &str = "buck2_events";

struct Settings {
    backend: Option<String>,
    headers: Vec<(String, String)>,
    missing_vars: Vec<String>,
    event_format: BesEventFormat,
    tls_ca_certs: Option<String>,
    log_dir: PathBuf,
    tee_dir: Option<PathBuf>,
}

fn settings() -> Result<Settings, String> {
    let backend = std::env::var("BUCK2_BES_BACKEND")
        .ok()
        .map(|b| b.trim().to_owned())
        .filter(|b| !b.is_empty());
    let mut headers = Vec::new();
    let mut missing_vars = Vec::new();
    for line in std::env::var("BUCK2_BES_HEADERS")
        .unwrap_or_default()
        .lines()
    {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let (expanded, unset) =
            expand_bes_config_env_vars_reporting(line, |name| std::env::var(name).ok());
        missing_vars.extend(unset);
        let (name, value) = expanded
            .split_once('=')
            .ok_or_else(|| "a BUCK2_BES_HEADERS line is not NAME=VALUE".to_owned())?;
        if name.trim().is_empty() {
            return Err("a BUCK2_BES_HEADERS line has an empty header name".to_owned());
        }
        headers.push((name.trim().to_owned(), value.to_owned()));
    }
    let event_format = match std::env::var("BUCK2_BES_EVENT_FORMAT") {
        Ok(v) if !v.trim().is_empty() => {
            BesEventFormat::from_str(v.trim()).map_err(|e| format!("{e:#}"))?
        }
        _ => BesEventFormat::Bazel,
    };
    let tls_ca_certs = std::env::var("BUCK2_BES_TLS_CA_CERTS")
        .ok()
        .filter(|p| !p.trim().is_empty());
    let log_dir = std::env::var_os("BUCK2_BES_FORWARDER_LOG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("buck-out/v2/log/bes-forwarder"));
    let tee_dir = std::env::var_os("BUCK2_BES_FORWARDER_TEE").map(PathBuf::from);
    Ok(Settings {
        backend,
        headers,
        missing_vars,
        event_format,
        tls_ca_certs,
        log_dir,
        tee_dir,
    })
}

/// Reads one length-delimited message, or `None` at the end of the input. A frame cut short,
/// as the daemon leaves it when it gives up on writing the result, also ends the input.
fn read_delimited(input: &mut impl Read) -> io::Result<Option<Vec<u8>>> {
    let mut len: u64 = 0;
    let mut shift = 0;
    loop {
        let mut byte = [0u8; 1];
        match input.read(&mut byte) {
            Ok(0) => return Ok(None),
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) if shift == 0 => return Ok(None),
            Err(e) => return Err(e),
        }
        len |= u64::from(byte[0] & 0x7f) << shift;
        if byte[0] & 0x80 == 0 {
            break;
        }
        shift += 7;
        if shift > 63 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "varint too long",
            ));
        }
    }
    let mut buf = vec![0u8; len as usize];
    match input.read_exact(&mut buf) {
        Ok(()) => Ok(Some(buf)),
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(None),
        Err(e) => Err(e),
    }
}

#[derive(Default)]
struct Summary {
    trace_id: String,
    command_line: Vec<String>,
    client_metadata: Vec<(String, String)>,
    events: u64,
    events_offered: u64,
    result: Option<String>,
    bes: String,
    drain_complete: Option<bool>,
    unacked_events: Option<u64>,
    elapsed_ms: u128,
    error: Option<String>,
}

impl Summary {
    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "trace_id": self.trace_id,
            "command_line": self.command_line,
            "client_metadata": self.client_metadata.iter().map(|(k, v)| serde_json::json!({"key": k, "value": v})).collect::<Vec<_>>(),
            "events": self.events,
            "events_offered": self.events_offered,
            "result": self.result,
            "bes": self.bes,
            "drain_complete": self.drain_complete,
            "unacked_events": self.unacked_events,
            "elapsed_ms": self.elapsed_ms,
            "error": self.error,
        })
    }
}

fn result_kind(result: &buck2_cli_proto::CommandResult) -> String {
    use buck2_cli_proto::command_result::Result as R;
    match &result.result {
        Some(R::Error(_)) => "error".to_owned(),
        Some(R::BuildResponse(r)) => format!("build_response errors={}", r.errors.len()),
        Some(R::TestResponse(r)) => format!(
            "test_response executor_exit_code={} build_errors={}",
            r.executor_exit_code,
            r.build_errors.len()
        ),
        Some(_) => "other".to_owned(),
        None => "empty".to_owned(),
    }
}

fn run(summary: &mut Summary, settings: &Settings) -> Result<(), String> {
    let stdin = io::stdin().lock();
    let mut decoder = zstd::stream::read::Decoder::new(stdin).map_err(|e| e.to_string())?;

    let header = read_delimited(&mut decoder)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "the input ended before its header".to_owned())?;
    let header = buck2_data::Invocation::decode(header.as_slice()).map_err(|e| e.to_string())?;
    summary.trace_id = header.trace_id.clone().unwrap_or_default();
    summary.command_line = header.command_line_args.clone();
    summary.client_metadata = header
        .client_metadata
        .iter()
        .map(|m| (m.key.clone(), m.value.clone()))
        .collect();

    // One zstd frame, as the daemon writes it: the header, then each message as it is read.
    let mut tee = settings.tee_dir.as_ref().and_then(|dir| {
        fs::create_dir_all(dir).ok()?;
        let path = dir.join(format!("{}.pb.zst", sanitize(&summary.trace_id)));
        let mut enc = zstd::stream::write::Encoder::new(fs::File::create(path).ok()?, 0).ok()?;
        enc.write_all(&header.encode_length_delimited_to_vec())
            .ok()?;
        Some(enc)
    });

    let build_metadata: Vec<(String, String)> = summary
        .client_metadata
        .iter()
        .filter_map(|(k, v)| {
            k.strip_prefix("bes_meta_")
                .filter(|k| !k.is_empty())
                .map(|k| (k.to_ascii_uppercase(), v.clone()))
        })
        .collect();

    let client = match (&settings.backend, settings.missing_vars.is_empty()) {
        (Some(backend), true) => {
            summary.bes = backend.clone();
            let config = BesConfig {
                bes_backend: Some(backend.clone()),
                bes_headers: settings.headers.clone(),
                build_metadata,
                event_format: settings.event_format,
                bes_tls: BesTls {
                    ca_certs: settings.tls_ca_certs.clone(),
                    client_cert: None,
                },
                // The CAS the artifacts would go to is the RE client's, which the helper does
                // not have; see DESIGN.md.
                bazel_artifact_upload: false,
                ..BesConfig::default()
            };
            // SAFETY: called once, before any other thread of this process starts.
            let fb = unsafe { fbinit::perform_init() };
            Some(BesClient::new(fb, config).map_err(|e| format!("{e:#}"))?)
        }
        (Some(_), false) => {
            summary.bes = format!("off: unset {}", settings.missing_vars.join(", "));
            None
        }
        (None, _) => {
            summary.bes = "off: BUCK2_BES_BACKEND unset".to_owned();
            None
        }
    };

    loop {
        let msg = match read_delimited(&mut decoder) {
            Ok(Some(m)) => m,
            Ok(None) => break,
            Err(e) => {
                summary.error = Some(format!("reading the input: {e}"));
                break;
            }
        };
        if let Some(enc) = &mut tee {
            let mut framed = Vec::new();
            prost::encoding::encode_varint(msg.len() as u64, &mut framed);
            framed.extend_from_slice(&msg);
            if enc.write_all(&framed).is_err() {
                tee = None;
            }
        }
        let progress = match buck2_cli_proto::CommandProgress::decode(msg.as_slice()) {
            Ok(p) => p,
            Err(e) => {
                summary.error = Some(format!("decoding a message: {e}"));
                continue;
            }
        };
        match progress.progress {
            Some(Progress::Event(event)) => {
                summary.events += 1;
                let Some(data) = event.data.as_ref() else {
                    continue;
                };
                if !should_send_event_data(data, true, false) {
                    continue;
                }
                if let Some(client) = &client {
                    let key = TraceId::from_str(&event.trace_id)
                        .map(|t| t.hash())
                        .unwrap_or_default();
                    client.offer(Message {
                        category: CATEGORY.to_owned(),
                        message: event.encode_to_vec(),
                        message_key: Some(key),
                    });
                    summary.events_offered += 1;
                }
            }
            Some(Progress::Result(result)) => summary.result = Some(result_kind(&result)),
            Some(Progress::PartialResult(_)) | None => {}
        }
    }

    if let Some(enc) = tee {
        enc.finish().ok();
    }

    if let Some(client) = client {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        match rt.block_on(client.drain(DrainScope::Shutdown, DRAIN_TIMEOUT)) {
            Ok(report) => {
                summary.drain_complete = Some(report.is_complete());
                summary.unacked_events = Some(report.unacked_events());
            }
            Err(e) => summary.error = Some(format!("draining: {e:#}")),
        }
    }
    Ok(())
}

fn sanitize(s: &str) -> String {
    let s: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if s.is_empty() {
        "unknown".to_owned()
    } else {
        s
    }
}

fn main() {
    let start = Instant::now();
    let mut summary = Summary::default();
    let settings = match settings() {
        Ok(s) => s,
        Err(e) => {
            summary.error = Some(e);
            // Without settings there is nowhere known to write the summary but the default.
            io::copy(&mut io::stdin().lock(), &mut io::sink()).ok();
            write_summary(&PathBuf::from("buck-out/v2/log/bes-forwarder"), &summary);
            return;
        }
    };
    if let Err(e) = run(&mut summary, &settings) {
        summary.error = Some(e);
        io::copy(&mut io::stdin().lock(), &mut io::sink()).ok();
    }
    summary.elapsed_ms = start.elapsed().as_millis();
    write_summary(&settings.log_dir, &summary);
}

fn write_summary(dir: &PathBuf, summary: &Summary) {
    if fs::create_dir_all(dir).is_err() {
        return;
    }
    let path = dir.join(format!("{}.json", sanitize(&summary.trace_id)));
    drop(fs::write(
        path,
        serde_json::to_vec_pretty(&summary.to_json()).unwrap_or_default(),
    ));
}
