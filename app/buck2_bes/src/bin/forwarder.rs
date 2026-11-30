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
//! The settings are the project's `[bes]` buckconfig, read with buck2's own loader in the
//! project root the daemon starts the helper in, with the command's `-c` and `--config-file`
//! from the header's command line applied; see `buck2_bes::config`. These variables, from the
//! daemon's environment, win over the buckconfig when set:
//!
//! - `BUCK2_BES_BACKEND`: the server, as `grpc://host:port` or `grpcs://host:port`.
//! - `BUCK2_BES_HEADERS`: request headers, one `NAME=VALUE` per line, with `$VAR` and `${VAR}`
//!   expanded from the environment.
//! - `BUCK2_BES_TLS_CA_CERTS`: a PEM file of the certificates a `grpcs://` server's chain must
//!   lead to, relative to the project root.
//! - `BUCK2_BES_EVENT_FORMAT`: `bazel` or `buck`.
//!
//! and these only say where the helper writes:
//!
//! - `BUCK2_BES_FORWARDER_LOG_DIR`: where the helper writes one summary (`<trace id>.json`) and
//!   one log (`<trace id>.log`) per command, by default `buck-out/v2/log/bes-forwarder`. The
//!   daemon discards the helper's standard error, so the log holds what it would have said.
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
use std::path::Path;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;
use std::time::Instant;

use buck2_bes::bes_client::BesClient;
use buck2_bes::bes_client::Message;
use buck2_bes::config::EnvOverrides;
use buck2_bes::config::Resolved;
use buck2_bes::config::config_args_from_argv;
use buck2_bes::config::load_root_config;
use buck2_bes::config::project_root;
use buck2_bes::config::resolve;
use buck2_bes::drain::DrainScope;
use buck2_bes::filter::should_send_event_data;
use buck2_cli_proto::command_progress::Progress;
use buck2_wrapper_common::invocation_id::TraceId;
use prost::Message as _;

/// Below the 300 seconds after which the daemon kills a helper whose input closed.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(240);

const CATEGORY: &str = "buck2_events";

struct Paths {
    log_dir: PathBuf,
    tee_dir: Option<PathBuf>,
}

fn paths() -> Paths {
    Paths {
        log_dir: std::env::var_os("BUCK2_BES_FORWARDER_LOG_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("buck-out/v2/log/bes-forwarder")),
        tee_dir: std::env::var_os("BUCK2_BES_FORWARDER_TEE").map(PathBuf::from),
    }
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
    config_args: Vec<String>,
    events: u64,
    events_offered: u64,
    result: Option<String>,
    bes: String,
    results_url: Option<String>,
    drain_complete: Option<bool>,
    unacked_events: Option<u64>,
    elapsed_ms: u128,
    error: Option<String>,
    /// What the helper would print, one line each; the daemon discards its standard error.
    log: Vec<String>,
}

impl Summary {
    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "trace_id": self.trace_id,
            "command_line": self.command_line,
            "client_metadata": self.client_metadata.iter().map(|(k, v)| serde_json::json!({"key": k, "value": v})).collect::<Vec<_>>(),
            "config_args": self.config_args,
            "events": self.events,
            "events_offered": self.events_offered,
            "result": self.result,
            "bes": self.bes,
            "results_url": self.results_url,
            "drain_complete": self.drain_complete,
            "unacked_events": self.unacked_events,
            "elapsed_ms": self.elapsed_ms,
            "error": self.error,
        })
    }

    fn say(&mut self, line: String) {
        let line = line.replace('\n', " ");
        eprintln!("buck2-bes-forwarder: {line}");
        self.log.push(line);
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

/// Without a client, `summary.bes` holds the one line that says why.
fn client_for(
    summary: &mut Summary,
    header: &buck2_data::Invocation,
    rt: &tokio::runtime::Runtime,
) -> Option<BesClient> {
    let root = match project_root() {
        Ok(root) => root,
        Err(e) => {
            summary.bes = format!("BES off: the helper's working directory: {e}");
            return None;
        }
    };
    let working_dir = if header.working_dir.is_empty() {
        root.clone()
    } else {
        PathBuf::from(&header.working_dir)
    };
    let args = config_args_from_argv(&header.command_line_args, &working_dir);
    summary.config_args = args
        .overrides
        .iter()
        .map(|o| o.config_override.clone())
        .collect();
    for line in &args.not_honoured {
        summary.say(format!("not applied: {line}"));
    }
    let config = match rt.block_on(load_root_config(&root, &args.overrides)) {
        Ok(config) => config,
        Err(e) => {
            summary.bes = format!(
                "BES off: reading the buckconfig of {}: {e:#}",
                root.display()
            );
            return None;
        }
    };
    let resolved = match resolve(&config, &EnvOverrides::from_env(), |name| {
        std::env::var(name).ok()
    }) {
        Ok(resolved) => resolved,
        Err(e) => {
            summary.bes = format!("BES off: {e:#}");
            return None;
        }
    };
    let (mut bes, results_url) = match resolved {
        Resolved::On {
            config,
            results_url,
        } => (*config, results_url),
        Resolved::Off(reason) => {
            summary.bes = reason;
            return None;
        }
    };
    bes.build_metadata
        .extend(summary.client_metadata.iter().filter_map(|(k, v)| {
            k.strip_prefix("bes_meta_")
                .filter(|k| !k.is_empty())
                .map(|k| (k.to_ascii_uppercase(), v.clone()))
        }));
    summary.bes = bes.bes_backend.clone().unwrap_or_default();
    summary.results_url = results_url.map(|url| format!("{url}{}", summary.trace_id));
    // SAFETY: called once, before any thread of this process but the runtime's starts.
    let fb = unsafe { fbinit::perform_init() };
    match BesClient::new(fb, bes) {
        Ok(client) => Some(client),
        Err(e) => {
            summary.bes = format!("BES off: starting the client: {e:#}");
            None
        }
    }
}

fn run(summary: &mut Summary, paths: &Paths) -> Result<(), String> {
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
    let mut tee = paths.tee_dir.as_ref().and_then(|dir| {
        fs::create_dir_all(dir).ok()?;
        let path = dir.join(format!("{}.pb.zst", sanitize(&summary.trace_id)));
        let mut enc = zstd::stream::write::Encoder::new(fs::File::create(path).ok()?, 0).ok()?;
        enc.write_all(&header.encode_length_delimited_to_vec())
            .ok()?;
        Some(enc)
    });

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let client = client_for(summary, &header, &rt);
    if client.is_none() {
        let line = summary.bes.clone();
        summary.say(line);
    } else if let Some(url) = summary.results_url.clone() {
        summary.say(format!("streaming to {}; results at {url}", summary.bes));
    }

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
    let paths = paths();
    if let Err(e) = run(&mut summary, &paths) {
        summary.say(e.clone());
        summary.error = Some(e);
        io::copy(&mut io::stdin().lock(), &mut io::sink()).ok();
    }
    summary.elapsed_ms = start.elapsed().as_millis();
    write_summary(&paths.log_dir, &summary);
}

fn write_summary(dir: &Path, summary: &Summary) {
    if fs::create_dir_all(dir).is_err() {
        return;
    }
    let name = sanitize(&summary.trace_id);
    drop(fs::write(
        dir.join(format!("{name}.json")),
        serde_json::to_vec_pretty(&summary.to_json()).unwrap_or_default(),
    ));
    let mut log = summary.log.join("\n");
    if !log.is_empty() {
        log.push('\n');
    }
    drop(fs::write(dir.join(format!("{name}.log")), log));
}
