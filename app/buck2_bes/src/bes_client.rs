/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::collections::VecDeque;
use std::io::Read;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::AtomicI64;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;

use bes_grpc_proto::google::devtools::build::v1::BuildEvent;
use bes_grpc_proto::google::devtools::build::v1::OrderedBuildEvent;
use bes_grpc_proto::google::devtools::build::v1::PublishBuildToolEventStreamRequest;
use bes_grpc_proto::google::devtools::build::v1::PublishBuildToolEventStreamResponse;
use bes_grpc_proto::google::devtools::build::v1::StreamId;
use bes_grpc_proto::google::devtools::build::v1::build_event;
use bes_grpc_proto::google::devtools::build::v1::publish_build_event_client::PublishBuildEventClient;
use bes_grpc_proto::google::devtools::build::v1::stream_id;
use buck2_data::buck_event;
use buck2_data::record_event;
use buck2_data::span_end_event;
use buck2_error::ErrorTag;
use buck2_hash::BuckMutMap;
use buck2_hash::BuckMutSet;
use fbinit::FacebookInit;
use google_grpc_proto::google::bytestream::WriteRequest;
use google_grpc_proto::google::bytestream::byte_stream_client::ByteStreamClient;
use prost::Message as _;
use prost_types::Any;
use prost_types::Timestamp;
use sha2::Digest as _;
use sha2::Sha256;
use tokio::runtime::Runtime;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio_stream::wrappers::ReceiverStream;
use tonic::Status;
use tonic::metadata::MetadataKey;
use tonic::metadata::MetadataValue;
use tonic::transport::Certificate;
use tonic::transport::Channel;
use tonic::transport::ClientTlsConfig;
use tonic::transport::Endpoint;
use tonic::transport::Identity;

use crate::bazel_converter::BazelEventConverter;
use crate::bazel_converter::BesRemoteServices;
use crate::bazel_converter::encode_bep_event;
use crate::bazel_converter::interrupted_finish_event;
use crate::drain::DrainReport;
use crate::drain::DrainScope;
use crate::drain::StreamDrain;
use crate::drain::StreamDrainOutcome;

const BUCK2_EVENT_TYPE_URL: &str = "type.googleapis.com/buck.data.BuckEvent";
const DEFAULT_BATCH_SIZE: usize = 1;
const UNACKED_EVENTS_PER_QUEUED_EVENT: usize = 10;
const CLOSE_ACK_TIMEOUT_MULTIPLIER: u32 = 30;
const MIN_CLOSE_ACK_TIMEOUT: Duration = Duration::from_secs(30);
const COMMAND_END_CLOSE_GRACE: Duration = Duration::from_millis(500);
const COMMAND_END_CLOSE_POLL_INTERVAL: Duration = Duration::from_millis(100);
const DRAIN_ANSWER_MARGIN: Duration = Duration::from_millis(250);
const DEFAULT_BAZEL_ARTIFACT_UPLOAD_MAX_BYTES: usize = 10 * 1024 * 1024;
// The remote execution client's defaults for the same `[buck2_re_client]` keys
// (remote_execution/oss/re_grpc/src/client.rs:146-150). The artifact uploads go to that client's
// CAS unless `[bes] bazel_artifact_upload_backend` names another, and the BES endpoint is usually
// the same server, so a connection the client gives up on is one the sink gives up on too.
// The 20 s timeout is gRPC's own client default (https://grpc.io/docs/guides/keepalive/, where
// the interval is off by default). An interval under 10 s draws GOAWAY too_many_pings from
// BuildBuddy, whose KeepaliveEnforcementPolicy has MinTime 10 s (v2.310.0
// server/util/grpc_server/grpc_server.go:253-256).
const DEFAULT_GRPC_KEEPALIVE_TIME_SECS: u64 = 60;
const DEFAULT_GRPC_KEEPALIVE_TIMEOUT_SECS: u64 = 20;
const DEFAULT_GRPC_KEEPALIVE_WHILE_IDLE: bool = false;
const DEFAULT_BYTESTREAM_PROGRESS_TIMEOUT_SECS: u64 = 60;
pub const DEFAULT_RETRY_WINDOW_SECS: u64 = 60;
/// `[bes] replay_spill_max_bytes` unset: the disk the sink's replay copies may take, across
/// every stream of the daemon. At an assumed 1 to 2 KiB per Bazel-format event, 2 GiB holds one
/// to two million copies: ten to twenty times the 100,000 the default `buffer_size` keeps in
/// memory, and as many as `-c bes.buffer_size=100000` keeps there instead.
pub const DEFAULT_REPLAY_SPILL_MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct BesConfig {
    pub buffer_size: usize,
    pub retry_backoff: Duration,
    pub retry_attempts: usize,
    /// How long one invocation's stream may keep failing before the sink gives up on it and
    /// drops its events. Past this the stream's memory is worth more than its events.
    /// `[bes] retry_window_secs`.
    pub retry_window: Duration,
    /// Where a stream keeps the replay copies past its in-memory bound, one file per stream.
    /// `None` keeps none: a stream past the bound lets the oldest copies go, and a failure then
    /// abandons it. Only the daemon sets it, to a directory no other process writes.
    pub replay_spill_dir: Option<PathBuf>,
    /// `[bes] replay_spill_max_bytes`: the most the spill files of all streams may hold.
    pub replay_spill_max_bytes: u64,
    pub message_batch_size: Option<usize>,
    pub grpc_timeout: Duration,
    pub bes_backend: Option<String>,
    pub bes_headers: Vec<(String, String)>,
    pub bes_tls: BesTls,
    pub build_metadata: Vec<(String, String)>,
    pub event_format: BesEventFormat,
    pub bazel_artifact_upload: bool,
    pub upload_successful_action_events: bool,
    pub bazel_artifact_upload_backend: Option<String>,
    pub re_client_cas_address: Option<String>,
    pub bazel_artifact_upload_instance_name: Option<String>,
    pub re_client_instance_name: Option<String>,
    pub bazel_artifact_uri_authority: Option<String>,
    pub bazel_artifact_upload_max_bytes: usize,
    pub channel: BesChannelSettings,
    /// The remote services `[buck2_re_client]` names, which a Bazel-format stream reports as the
    /// canonical command line's `remote_cache` and `remote_executor` options.
    pub remote_services: BesRemoteServices,
}

/// The `[buck2_re_client]` keys that bound how long the sink's connections may go unanswered.
/// Unset keys take the remote execution client's defaults. The sink has one worker thread, and
/// before these bounds a connection to a server that stopped answering held it, and every
/// command that waited on it, for as long as TCP took to give up: a quarter of an hour or more.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BesChannelSettings {
    pub grpc_keepalive_time_secs: Option<u64>,
    pub grpc_keepalive_timeout_secs: Option<u64>,
    pub grpc_keepalive_while_idle: Option<bool>,
    pub tcp_keepalive_secs: Option<u64>,
    /// How long an artifact upload may go without the transport taking a chunk or the server
    /// answering. The key's documentation speaks of downloads, the only use the remote
    /// execution client makes of it; an upload is the same wait in the other direction.
    pub bytestream_progress_timeout_secs: Option<u64>,
}

impl BesChannelSettings {
    /// HTTP/2 pings find a peer that stopped answering on a connection whose TCP session looks
    /// alive, which only the kernel's retransmission timeout would otherwise end.
    fn apply(&self, endpoint: Endpoint) -> Endpoint {
        endpoint
            .http2_keep_alive_interval(Duration::from_secs(
                self.grpc_keepalive_time_secs
                    .unwrap_or(DEFAULT_GRPC_KEEPALIVE_TIME_SECS),
            ))
            .keep_alive_timeout(Duration::from_secs(
                self.grpc_keepalive_timeout_secs
                    .unwrap_or(DEFAULT_GRPC_KEEPALIVE_TIMEOUT_SECS),
            ))
            .keep_alive_while_idle(
                self.grpc_keepalive_while_idle
                    .unwrap_or(DEFAULT_GRPC_KEEPALIVE_WHILE_IDLE),
            )
            .tcp_keepalive(self.tcp_keepalive_secs.map(Duration::from_secs))
    }

    fn bytestream_progress_timeout(&self) -> Duration {
        Duration::from_secs(
            self.bytestream_progress_timeout_secs
                .unwrap_or(DEFAULT_BYTESTREAM_PROGRESS_TIMEOUT_SECS),
        )
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum BesEventFormat {
    #[default]
    Buck,
    Bazel,
}

impl Default for BesConfig {
    fn default() -> Self {
        Self {
            buffer_size: 10_000,
            retry_backoff: Duration::from_millis(500),
            retry_attempts: 5,
            retry_window: Duration::from_secs(DEFAULT_RETRY_WINDOW_SECS),
            replay_spill_dir: None,
            replay_spill_max_bytes: DEFAULT_REPLAY_SPILL_MAX_BYTES,
            message_batch_size: None,
            grpc_timeout: Duration::from_secs(10),
            bes_backend: None,
            bes_headers: Vec::new(),
            bes_tls: BesTls::default(),
            build_metadata: Vec::new(),
            event_format: BesEventFormat::Buck,
            bazel_artifact_upload: true,
            upload_successful_action_events: true,
            bazel_artifact_upload_backend: None,
            re_client_cas_address: None,
            bazel_artifact_upload_instance_name: None,
            re_client_instance_name: None,
            bazel_artifact_uri_authority: None,
            bazel_artifact_upload_max_bytes: DEFAULT_BAZEL_ARTIFACT_UPLOAD_MAX_BYTES,
            channel: BesChannelSettings::default(),
            remote_services: BesRemoteServices::default(),
        }
    }
}

impl BesConfig {
    pub fn bes_enabled(&self) -> bool {
        self.bes_backend
            .as_deref()
            .is_some_and(|backend| !backend.trim().is_empty())
    }
}

impl FromStr for BesEventFormat {
    type Err = buck2_error::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim() {
            "buck" => Ok(Self::Buck),
            "bazel" => Ok(Self::Bazel),
            value => Err(buck2_error::buck2_error!(
                ErrorTag::Input,
                "Invalid `bes.event_format` value `{}` (expected `buck` or `bazel`)",
                value
            )),
        }
    }
}

pub struct Message {
    pub category: String,
    pub message: Vec<u8>,
    pub message_key: Option<i64>,
}

enum WorkerRequest {
    Send(SendNowRequest),
    Drain(DrainRequest),
}

struct SendNowRequest {
    messages: Vec<Message>,
    wait_for_acks: bool,
    done: SendNowReply,
}

struct DrainRequest {
    scope: DrainScope,
    deadline: Instant,
    /// Dropped by a caller that stopped waiting, which ends the drain's wait early.
    done: oneshot::Sender<DrainReport>,
}

/// Where the worker reports a priority send: to an awaiting task, or to a thread that waits
/// with a deadline and may have gone on without the answer.
enum SendNowReply {
    Await(oneshot::Sender<buck2_error::Result<()>>),
    Block(crossbeam_channel::Sender<buck2_error::Result<()>>),
}

impl SendNowReply {
    fn send(self, result: buck2_error::Result<()>) {
        match self {
            Self::Await(done) => drop(done.send(result)),
            Self::Block(done) => drop(done.try_send(result)),
        }
    }
}

pub enum PrioritySend {
    Done(buck2_error::Result<()>),
    /// The worker did not answer within the deadline. The events stay first in its priority
    /// lane, which it drains before any event queued after them, and are sent when it gets to
    /// them.
    StillQueued,
}

#[derive(Clone, Debug, Default)]
pub struct Counters {
    pub successes: u64,
    pub failures_invalid_request: u64,
    pub failures_unauthorized: u64,
    pub failures_rate_limited: u64,
    pub failures_pushed_back: u64,
    pub failures_enqueue_failed: u64,
    pub failures_internal_error: u64,
    pub failures_timed_out: u64,
    pub failures_unknown: u64,
    pub queue_depth: u64,
    pub dropped: u64,
    pub bytes_written: u64,
    pub worker_busy_us: u64,
    pub worker_convert_us: u64,
    pub worker_upload_us: u64,
    pub worker_send_wait_us: u64,
    pub worker_transport_opens: u64,
    pub worker_upload_connect_us: u64,
    pub worker_upload_slot_wait_us: u64,
}

#[derive(Default)]
struct CounterState {
    successes: AtomicU64,
    failures_invalid_request: AtomicU64,
    failures_unauthorized: AtomicU64,
    failures_rate_limited: AtomicU64,
    failures_pushed_back: AtomicU64,
    failures_enqueue_failed: AtomicU64,
    failures_internal_error: AtomicU64,
    failures_timed_out: AtomicU64,
    failures_unknown: AtomicU64,
    queue_depth: AtomicU64,
    dropped: AtomicU64,
    bytes_written: AtomicU64,
    /// Where the worker thread's time goes, so a snapshot can tell a starved worker from one
    /// waiting on the server. Microseconds, cumulative.
    worker_busy_us: AtomicU64,
    worker_convert_us: AtomicU64,
    worker_upload_us: AtomicU64,
    worker_send_wait_us: AtomicU64,
    worker_transport_opens: AtomicU64,
    /// Within `worker_upload_us`: opening an uploader's ByteStream connection, and waiting for
    /// one of its `MAX_UPLOADS_IN_FLIGHT` writes to finish.
    worker_upload_connect_us: AtomicU64,
    worker_upload_slot_wait_us: AtomicU64,
}

impl CounterState {
    fn inc_success(&self, bytes: u64) {
        self.successes.fetch_add(1, Ordering::Relaxed);
        self.bytes_written.fetch_add(bytes, Ordering::Relaxed);
    }

    fn inc_failures_invalid_request(&self) {
        self.failures_invalid_request
            .fetch_add(1, Ordering::Relaxed);
    }

    fn inc_failures_unauthorized(&self) {
        self.failures_unauthorized.fetch_add(1, Ordering::Relaxed);
    }

    fn inc_failures_rate_limited(&self) {
        self.failures_rate_limited.fetch_add(1, Ordering::Relaxed);
    }

    fn inc_failures_pushed_back(&self) {
        self.failures_pushed_back.fetch_add(1, Ordering::Relaxed);
    }

    fn inc_failures_enqueue_failed(&self) {
        self.failures_enqueue_failed.fetch_add(1, Ordering::Relaxed);
    }

    fn inc_failures_internal_error(&self) {
        self.failures_internal_error.fetch_add(1, Ordering::Relaxed);
    }

    fn inc_failures_timed_out(&self) {
        self.failures_timed_out.fetch_add(1, Ordering::Relaxed);
    }

    fn inc_failures_unknown(&self) {
        self.failures_unknown.fetch_add(1, Ordering::Relaxed);
    }

    fn inc_queue_depth(&self) {
        self.queue_depth.fetch_add(1, Ordering::Relaxed);
    }

    fn dec_queue_depth(&self) {
        self.queue_depth.fetch_sub(1, Ordering::Relaxed);
    }

    fn inc_dropped(&self) {
        self.dropped.fetch_add(1, Ordering::Relaxed);
    }

    fn add_dropped(&self, count: u64) {
        self.dropped.fetch_add(count, Ordering::Relaxed);
    }

    fn snapshot(&self) -> Counters {
        Counters {
            successes: self.successes.load(Ordering::Relaxed),
            failures_invalid_request: self.failures_invalid_request.load(Ordering::Relaxed),
            failures_unauthorized: self.failures_unauthorized.load(Ordering::Relaxed),
            failures_rate_limited: self.failures_rate_limited.load(Ordering::Relaxed),
            failures_pushed_back: self.failures_pushed_back.load(Ordering::Relaxed),
            failures_enqueue_failed: self.failures_enqueue_failed.load(Ordering::Relaxed),
            failures_internal_error: self.failures_internal_error.load(Ordering::Relaxed),
            failures_timed_out: self.failures_timed_out.load(Ordering::Relaxed),
            failures_unknown: self.failures_unknown.load(Ordering::Relaxed),
            queue_depth: self.queue_depth.load(Ordering::Relaxed),
            dropped: self.dropped.load(Ordering::Relaxed),
            bytes_written: self.bytes_written.load(Ordering::Relaxed),
            worker_busy_us: self.worker_busy_us.load(Ordering::Relaxed),
            worker_convert_us: self.worker_convert_us.load(Ordering::Relaxed),
            worker_upload_us: self.worker_upload_us.load(Ordering::Relaxed),
            worker_send_wait_us: self.worker_send_wait_us.load(Ordering::Relaxed),
            worker_transport_opens: self.worker_transport_opens.load(Ordering::Relaxed),
            worker_upload_connect_us: self.worker_upload_connect_us.load(Ordering::Relaxed),
            worker_upload_slot_wait_us: self.worker_upload_slot_wait_us.load(Ordering::Relaxed),
        }
    }

    fn add_elapsed(counter: &AtomicU64, since: Instant) {
        counter.fetch_add(
            u64::try_from(since.elapsed().as_micros()).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
    }
}

/// PEM files for the sink's TLS connections. Set by `[bes] connection = re_client`, which hands
/// the remote execution client's identity to the sink. Paths may reference environment
/// variables.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BesTls {
    pub client_cert: Option<String>,
    pub ca_certs: Option<String>,
}

#[derive(Clone, Debug)]
struct ConnectionConfig {
    endpoint: String,
    headers: Vec<(String, String)>,
    tls: BesTls,
}

#[derive(Clone, Debug)]
struct BazelArtifactUploadConfig {
    endpoint: String,
    headers: Vec<(String, String)>,
    tls: BesTls,
    instance_name: String,
    uri_authority: String,
    max_bytes: usize,
    grpc_timeout: Duration,
    channel: BesChannelSettings,
}

impl BazelArtifactUploadConfig {
    fn from_bes(
        config: &BesConfig,
        connection: &ConnectionConfig,
    ) -> buck2_error::Result<Option<Self>> {
        if config.event_format != BesEventFormat::Bazel || !config.bazel_artifact_upload {
            return Ok(None);
        }
        let endpoint = config
            .bazel_artifact_upload_backend
            .as_deref()
            .map(|backend| bes_backend(Some(backend)))
            .transpose()?
            .or_else(|| {
                config
                    .re_client_cas_address
                    .as_deref()
                    .and_then(re_client_cas_endpoint)
            })
            .unwrap_or_else(|| connection.endpoint.clone());
        let uri_authority = config
            .bazel_artifact_uri_authority
            .as_deref()
            .map(str::trim)
            .filter(|authority| !authority.is_empty())
            .map(str::to_owned)
            .or_else(|| endpoint_authority(&endpoint))
            .unwrap_or_default();
        if uri_authority.is_empty() {
            return Ok(None);
        }
        Ok(Some(Self {
            endpoint,
            headers: connection.headers.clone(),
            tls: connection.tls.clone(),
            instance_name: config
                .bazel_artifact_upload_instance_name
                .clone()
                .or_else(|| config.re_client_instance_name.clone())
                .unwrap_or_default(),
            uri_authority,
            max_bytes: config.bazel_artifact_upload_max_bytes,
            grpc_timeout: config.grpc_timeout,
            channel: config.channel.clone(),
        }))
    }
}

struct BazelArtifactUploader {
    config: BazelArtifactUploadConfig,
    counters: Arc<CounterState>,
    client: Option<ByteStreamClient<Channel>>,
    /// An upload of this stream's ran out of time. The rest of its files are not uploaded: each
    /// would hold the worker, and every event queued behind it, for as long again.
    timed_out: bool,
    /// A failed upload has been reported. The files stay inline, where BuildBuddy shows none of
    /// them, so one warning says why; one per file would bury the console.
    reported_failure: bool,
    repo_path: Option<PathBuf>,
    directory_outputs: BuckMutSet<BepFileIdentity>,
    /// Writes of inline contents still running. An event names its blob's URI, a function of the
    /// blob's digest, before the blob is written, so the worker does not wait one round trip
    /// per file: on 2026-10-08 those waits, 43,075 of them in one build, took 99% of its time.
    in_flight: tokio::task::JoinSet<(u64, Result<(), Status>)>,
    /// At most `MAX_UPLOADS_IN_FLIGHT` writes talk to the server at once. A write waits for its
    /// permit inside its task, not on the worker, which would hold every event behind it: on
    /// 2026-10-08 a test's 15,561 logs held the worker 156 s when it waited here.
    permits: Arc<tokio::sync::Semaphore>,
    /// Bytes of contents whose writes have not finished. Past `MAX_UPLOAD_BYTES_QUEUED` the
    /// worker waits for writes to finish, which bounds what the queued contents hold in memory.
    queued_bytes: u64,
    #[cfg(test)]
    test_writes: Vec<WriteRequest>,
}

/// Writes of inline contents in flight per stream.
const MAX_UPLOADS_IN_FLIGHT: usize = 64;

/// Contents queued for writing per stream before the worker waits for writes to finish.
const MAX_UPLOAD_BYTES_QUEUED: u64 = 256 * 1024 * 1024;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct BepFileIdentity {
    path_prefix: Vec<String>,
    name: String,
    digest: String,
    length: i64,
}

impl BepFileIdentity {
    fn new(file: &bazel_bep_proto::build_event_stream::File) -> Self {
        Self {
            path_prefix: file.path_prefix.clone(),
            name: file.name.clone(),
            digest: file.digest.clone(),
            length: file.length,
        }
    }
}

impl BazelArtifactUploader {
    fn new(config: BazelArtifactUploadConfig, counters: Arc<CounterState>) -> Self {
        Self {
            config,
            counters,
            client: None,
            timed_out: false,
            reported_failure: false,
            repo_path: None,
            directory_outputs: BuckMutSet::default(),
            in_flight: tokio::task::JoinSet::new(),
            permits: Arc::new(tokio::sync::Semaphore::new(MAX_UPLOADS_IN_FLIGHT)),
            queued_bytes: 0,
            #[cfg(test)]
            test_writes: Vec::new(),
        }
    }

    fn observe_buck_event(&mut self, event: &buck2_data::BuckEvent) {
        match event.data.as_ref() {
            Some(buck_event::Data::SpanStart(span_start)) => {
                if let Some(buck2_data::span_start_event::Data::Command(command)) =
                    span_start.data.as_ref()
                {
                    self.observe_workspace_directory(
                        command
                            .metadata
                            .get("REPO_ROOT")
                            .or_else(|| command.metadata.get("WORKSPACE_DIRECTORY")),
                    );
                }
            }
            Some(buck_event::Data::Record(record)) => {
                if let Some(record_event::Data::InvocationRecord(record)) = record.data.as_ref() {
                    self.observe_workspace_directory(record.repo_path.as_ref());
                }
            }
            _ => {}
        }
    }

    fn observe_workspace_directory(&mut self, path: Option<&String>) {
        let Some(path) = path else {
            return;
        };
        if path.is_empty() {
            return;
        }
        let path = PathBuf::from(path);
        if path.is_absolute() {
            self.repo_path = Some(path);
        }
    }

    fn observe_bazel_events(&mut self, events: &[bazel_bep_proto::build_event_stream::BuildEvent]) {
        use bazel_bep_proto::build_event_stream::build_event::Payload;

        for event in events {
            let Some(Payload::Completed(completed)) = event.payload.as_ref() else {
                continue;
            };
            for file in &completed.directory_output {
                self.directory_outputs.insert(BepFileIdentity::new(file));
            }
        }
    }

    async fn upload_event_files(
        &mut self,
        event: &mut bazel_bep_proto::build_event_stream::BuildEvent,
    ) {
        use bazel_bep_proto::build_event_stream::build_event::Payload;

        match event.payload.as_mut() {
            Some(Payload::Action(action)) => {
                upload_named_file(self, action.stdout.as_mut()).await;
                upload_named_file(self, action.stderr.as_mut()).await;
                #[allow(deprecated)]
                for file in &mut action.action_metadata_logs {
                    self.upload_file_if_inline(file).await;
                }
            }
            Some(Payload::TestResult(result)) => {
                for file in &mut result.test_action_output {
                    self.upload_file_if_inline(file).await;
                }
            }
            Some(Payload::TestSummary(summary)) => {
                for file in &mut summary.passed {
                    self.upload_file_if_inline(file).await;
                }
                for file in &mut summary.failed {
                    self.upload_file_if_inline(file).await;
                }
            }
            Some(Payload::BuildToolLogs(logs)) => {
                for file in &mut logs.log {
                    self.upload_file_if_inline(file).await;
                }
            }
            Some(Payload::NamedSetOfFiles(files)) => {
                for file in &mut files.files {
                    if self.is_directory_output(file) {
                        continue;
                    }
                    // An output whose digest is the CAS's own is already stored under it, and
                    // writing it again from the local copy costs a read and a round trip per
                    // file on the worker: on 2026-10-08 a build's 15,552 outputs that dynamic
                    // analysis had materialized locally, 183 MB, held it about 126 s.
                    if has_cas_digest(file) || !self.upload_file_if_local(file).await {
                        self.add_uri_for_digest_file(file);
                    }
                }
            }
            _ => {}
        }
    }

    fn is_directory_output(&self, file: &bazel_bep_proto::build_event_stream::File) -> bool {
        self.directory_outputs.contains(&BepFileIdentity::new(file))
    }

    async fn upload_file_if_inline(
        &mut self,
        file: &mut bazel_bep_proto::build_event_stream::File,
    ) {
        let Some(bazel_bep_proto::build_event_stream::file::File::Contents(contents)) =
            file.file.as_ref()
        else {
            return;
        };
        if file.name == "primary_output"
            || contents.is_empty()
            || contents.len() > self.config.max_bytes
        {
            return;
        }
        let contents = contents.clone();
        let Some((uri, digest, len)) = self.upload_bytes(&contents).await else {
            return;
        };
        file.file = Some(bazel_bep_proto::build_event_stream::file::File::Uri(uri));
        file.digest = digest;
        file.length = len;
    }

    async fn upload_file_if_local(
        &mut self,
        file: &mut bazel_bep_proto::build_event_stream::File,
    ) -> bool {
        if file.file.is_some() {
            return false;
        }
        let Some(path) = self.local_file_path(file) else {
            return false;
        };
        let Ok(metadata) = std::fs::metadata(&path) else {
            return false;
        };
        if !metadata.is_file() {
            return false;
        }
        let Ok(size) = i64::try_from(metadata.len()) else {
            return false;
        };
        if let Some((_hash, expected_size)) = file_digest_and_size(file)
            && expected_size != size
        {
            return false;
        }
        let Some((uri, digest, len)) = self.upload_local_file(&path, size).await else {
            return false;
        };
        file.file = Some(bazel_bep_proto::build_event_stream::file::File::Uri(uri));
        file.digest = digest;
        file.length = len;
        true
    }

    fn local_file_path(&self, file: &bazel_bep_proto::build_event_stream::File) -> Option<PathBuf> {
        let repo_path = self.repo_path.as_ref()?;
        let mut relative = PathBuf::new();
        for path in file.path_prefix.iter().chain(std::iter::once(&file.name)) {
            let path = Path::new(path);
            if path.is_absolute() {
                return None;
            }
            for component in path.components() {
                match component {
                    Component::Normal(component) => relative.push(component),
                    Component::CurDir => {}
                    Component::Prefix(_) | Component::RootDir | Component::ParentDir => {
                        return None;
                    }
                }
            }
        }
        if relative.as_os_str().is_empty() {
            return None;
        }
        Some(repo_path.join(relative))
    }

    fn add_uri_for_digest_file(&self, file: &mut bazel_bep_proto::build_event_stream::File) {
        if file.file.is_some() {
            return;
        }
        let Some((hash, size)) = file_digest_and_size(file) else {
            return;
        };
        file.file = Some(bazel_bep_proto::build_event_stream::file::File::Uri(
            bytestream_uri(
                &self.config.uri_authority,
                &self.config.instance_name,
                hash,
                size,
            ),
        ));
        file.length = size;
    }

    async fn upload_bytes(&mut self, contents: &[u8]) -> Option<(String, String, i64)> {
        let mut hasher = Sha256::new();
        hasher.update(contents);
        let hash = lower_hex(&hasher.finalize());
        let size = i64::try_from(contents.len()).ok()?;
        let resource_name = upload_resource_name(&self.config.instance_name, &hash, size);
        let request = WriteRequest {
            resource_name,
            write_offset: 0,
            finish_write: true,
            data: contents.to_vec(),
        };
        if !self.write_in_background(request, size).await {
            return None;
        }
        let uri = bytestream_uri(
            &self.config.uri_authority,
            &self.config.instance_name,
            &hash,
            size,
        );
        Some((uri, format!("{hash}:{size}"), size))
    }

    /// Starts `request`'s write and returns whether it started, after waiting for a slot when
    /// `MAX_UPLOADS_IN_FLIGHT` are running. A write that fails later is counted and warned about
    /// like a failed write was; its event names a blob the server does not have.
    async fn write_in_background(&mut self, request: WriteRequest, size: i64) -> bool {
        #[cfg(test)]
        if self.config.endpoint == "test://bytestream" {
            return self.write_request(request).await.is_ok_and(|response| {
                response.committed_size == size || response.committed_size == -1
            });
        }
        if self.timed_out {
            return false;
        }
        self.reap_finished_uploads();
        let waiting = Instant::now();
        while self.queued_bytes > MAX_UPLOAD_BYTES_QUEUED {
            match self.in_flight.join_next().await {
                Some(joined) => self.record_upload(joined),
                None => break,
            }
        }
        CounterState::add_elapsed(&self.counters.worker_upload_slot_wait_us, waiting);
        let connecting = Instant::now();
        let client = self.client().await;
        CounterState::add_elapsed(&self.counters.worker_upload_connect_us, connecting);
        let client = match client {
            Ok(client) => client,
            Err(status) => {
                self.record_failure(status);
                return false;
            }
        };
        let config = self.config.clone();
        let permits = Arc::clone(&self.permits);
        let bytes = u64::try_from(size).unwrap_or(0);
        self.queued_bytes += bytes;
        self.in_flight.spawn(async move {
            let written = async {
                let _permit = permits
                    .acquire_owned()
                    .await
                    .map_err(|e| Status::internal(e.to_string()))?;
                let response =
                    write_with_progress_timeout(client, &config, tokio_stream::iter(vec![request]))
                        .await?;
                if response.committed_size != size && response.committed_size != -1 {
                    return Err(Status::data_loss(format!(
                        "ByteStream Write committed {} of {size} bytes",
                        response.committed_size
                    )));
                }
                Ok(())
            };
            (bytes, written.await)
        });
        true
    }

    fn reap_finished_uploads(&mut self) {
        while let Some(joined) = self.in_flight.try_join_next() {
            self.record_upload(joined);
        }
    }

    /// Waits for this stream's writes until `deadline`, and gives up on the rest, so that the
    /// stream ends only once the blobs its events name are written, as when each write was
    /// awaited in turn.
    async fn finish_uploads(&mut self, deadline: Instant) {
        loop {
            match tokio::time::timeout_at(
                tokio::time::Instant::from_std(deadline),
                self.in_flight.join_next(),
            )
            .await
            {
                Ok(Some(joined)) => self.record_upload(joined),
                Ok(None) => return,
                Err(_) => {
                    let abandoned = self.in_flight.len();
                    self.in_flight.abort_all();
                    self.queued_bytes = 0;
                    self.record_failure(Status::deadline_exceeded(format!(
                        "{abandoned} artifact uploads were still running when the stream ended"
                    )));
                    return;
                }
            }
        }
    }

    fn record_upload(&mut self, joined: Result<(u64, Result<(), Status>), tokio::task::JoinError>) {
        let status = match joined {
            Ok((bytes, result)) => {
                self.queued_bytes = self.queued_bytes.saturating_sub(bytes);
                match result {
                    Ok(()) => return,
                    Err(status) => status,
                }
            }
            Err(e) => {
                // A task that ended without saying its size: none is queued once none runs.
                if self.in_flight.is_empty() {
                    self.queued_bytes = 0;
                }
                if e.is_cancelled() {
                    return;
                }
                Status::internal(e.to_string())
            }
        };
        self.record_failure(status);
    }

    fn record_failure(&mut self, status: Status) {
        if status.code() == tonic::Code::DeadlineExceeded {
            if !self.timed_out {
                self.timed_out = true;
                self.client = None;
                tracing::warn!(
                    "BES sink: artifact upload to {} gave up, and this stream uploads no more: {}",
                    self.config.endpoint,
                    status.message()
                );
            }
            self.counters.inc_failures_timed_out();
        } else {
            self.counters.inc_failures_internal_error();
            if !self.reported_failure {
                self.reported_failure = true;
                tracing::warn!(
                    "BES sink: artifact upload to {} failed, and the event names a blob the server lacks: {}",
                    self.config.endpoint,
                    status
                );
            }
        }
    }

    async fn client(&mut self) -> Result<ByteStreamClient<Channel>, Status> {
        if let Some(client) = &self.client {
            return Ok(client.clone());
        }
        let endpoint = endpoint_for(
            &self.config.endpoint,
            self.config.grpc_timeout,
            &self.config.tls,
            &self.config.channel,
        )?;
        let client =
            ByteStreamClient::new(connect_within(&endpoint, self.config.grpc_timeout).await?);
        self.client = Some(client.clone());
        Ok(client)
    }

    async fn upload_local_file(&mut self, path: &Path, size: i64) -> Option<(String, String, i64)> {
        let hash = sha256_file(path)?;
        let resource_name = upload_resource_name(&self.config.instance_name, &hash, size);
        let response = self
            .write_file_requests(resource_name, path, size)
            .await
            .ok()?;
        if response.committed_size != size && response.committed_size != -1 {
            return None;
        }
        let uri = bytestream_uri(
            &self.config.uri_authority,
            &self.config.instance_name,
            &hash,
            size,
        );
        Some((uri, format!("{hash}:{size}"), size))
    }

    #[cfg(test)]
    async fn write_request(
        &mut self,
        request: WriteRequest,
    ) -> Result<google_grpc_proto::google::bytestream::WriteResponse, Status> {
        self.write_requests(vec![request]).await
    }

    #[cfg(test)]
    async fn write_requests(
        &mut self,
        requests: Vec<WriteRequest>,
    ) -> Result<google_grpc_proto::google::bytestream::WriteResponse, Status> {
        #[cfg(test)]
        if self.config.endpoint == "test://bytestream" {
            let committed_size = requests
                .iter()
                .map(|request| i64::try_from(request.data.len()).unwrap_or(i64::MAX))
                .sum();
            self.test_writes.extend(requests);
            return Ok(google_grpc_proto::google::bytestream::WriteResponse { committed_size });
        }

        self.write(tokio_stream::iter(requests)).await
    }

    async fn write_file_requests(
        &mut self,
        resource_name: String,
        path: &Path,
        size: i64,
    ) -> Result<google_grpc_proto::google::bytestream::WriteResponse, Status> {
        let chunk_size = self.config.max_bytes.max(1);

        #[cfg(test)]
        if self.config.endpoint == "test://bytestream" {
            let requests = write_requests_for_file(resource_name, path, size, chunk_size)?;
            return self.write_requests(requests).await;
        }

        self.write(file_write_stream(resource_name, path, size, chunk_size)?)
            .await
    }

    /// One ByteStream Write, given up once neither the transport takes a chunk nor the server
    /// answers for `bytestream_progress_timeout_secs`. A bound on the whole Write would cut off
    /// a large file on a slow link; this one only ends a Write that stopped moving.
    async fn write(
        &mut self,
        outbound: impl futures::Stream<Item = WriteRequest> + Send + 'static,
    ) -> Result<google_grpc_proto::google::bytestream::WriteResponse, Status> {
        if self.timed_out {
            return Err(Status::deadline_exceeded(
                "an earlier artifact upload of this stream timed out",
            ));
        }
        let result = self.write_with_progress_timeout(outbound).await;
        if let Err(status) = &result
            && status.code() != tonic::Code::DeadlineExceeded
            && !self.reported_failure
        {
            self.reported_failure = true;
            tracing::warn!(
                "BES sink: artifact upload to {} failed, and the file stays inline: {}",
                self.config.endpoint,
                status
            );
        }
        if let Err(status) = &result
            && status.code() == tonic::Code::DeadlineExceeded
        {
            self.timed_out = true;
            // The cached channel may be the one that went quiet. A later stream dials again.
            self.client = None;
            self.counters.inc_failures_timed_out();
            tracing::warn!(
                "BES sink: artifact upload to {} gave up, and this stream uploads no more: {}",
                self.config.endpoint,
                status.message()
            );
        }
        result
    }

    async fn write_with_progress_timeout(
        &mut self,
        outbound: impl futures::Stream<Item = WriteRequest> + Send + 'static,
    ) -> Result<google_grpc_proto::google::bytestream::WriteResponse, Status> {
        let client = self.client().await?;
        write_with_progress_timeout(client, &self.config, outbound).await
    }
}

/// One ByteStream Write, given up when its stream goes `bytestream_progress_timeout` without the
/// transport taking a chunk or the server answering.
async fn write_with_progress_timeout(
    mut client: ByteStreamClient<Channel>,
    config: &BazelArtifactUploadConfig,
    outbound: impl futures::Stream<Item = WriteRequest> + Send + 'static,
) -> Result<google_grpc_proto::google::bytestream::WriteResponse, Status> {
    let progress_timeout = config.channel.bytestream_progress_timeout();
    let started = tokio::time::Instant::now();
    let last_progress_millis = Arc::new(AtomicU64::new(0));
    let outbound = {
        let last_progress_millis = last_progress_millis.clone();
        futures::StreamExt::inspect(outbound, move |_| {
            last_progress_millis.store(
                u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                Ordering::Relaxed,
            );
        })
    };
    let mut request = tonic::Request::new(outbound);
    attach_headers(&mut request, &config.headers)?;
    let write = client.write(request);
    tokio::pin!(write);
    loop {
        let deadline = started
            + Duration::from_millis(last_progress_millis.load(Ordering::Relaxed))
            + progress_timeout;
        tokio::select! {
            response = &mut write => return Ok(response?.into_inner()),
            () = tokio::time::sleep_until(deadline) => {
                let deadline = started
                    + Duration::from_millis(last_progress_millis.load(Ordering::Relaxed))
                    + progress_timeout;
                if tokio::time::Instant::now() >= deadline {
                    return Err(Status::deadline_exceeded(format!(
                        "ByteStream Write made no progress for {progress_timeout:?}"
                    )));
                }
            }
        }
    }
}

struct FileWriteState {
    file: std::fs::File,
    resource_name: Option<String>,
    offset: i64,
    size: i64,
    chunk_size: usize,
    finished: bool,
}

fn sha256_file(path: &Path) -> Option<String> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let bytes_read = file.read(&mut buffer).ok()?;
        if bytes_read == 0 {
            break;
        }
        hasher.update(&buffer[..bytes_read]);
    }
    Some(lower_hex(&hasher.finalize()))
}

fn file_write_stream(
    resource_name: String,
    path: &Path,
    size: i64,
    chunk_size: usize,
) -> Result<impl futures::Stream<Item = WriteRequest> + Send + 'static, Status> {
    let file = std::fs::File::open(path).map_err(map_io_status)?;
    Ok(futures::stream::unfold(
        FileWriteState {
            file,
            resource_name: Some(resource_name),
            offset: 0,
            size,
            chunk_size,
            finished: false,
        },
        |mut state| async move {
            match next_file_write_request(&mut state) {
                Ok(Some(request)) => Some((request, state)),
                Ok(None) | Err(_) => None,
            }
        },
    ))
}

#[cfg(test)]
fn write_requests_for_file(
    resource_name: String,
    path: &Path,
    size: i64,
    chunk_size: usize,
) -> Result<Vec<WriteRequest>, Status> {
    let mut state = FileWriteState {
        file: std::fs::File::open(path).map_err(map_io_status)?,
        resource_name: Some(resource_name),
        offset: 0,
        size,
        chunk_size,
        finished: false,
    };
    let mut requests = Vec::new();
    while let Some(request) = next_file_write_request(&mut state)? {
        requests.push(request);
    }
    Ok(requests)
}

fn next_file_write_request(state: &mut FileWriteState) -> Result<Option<WriteRequest>, Status> {
    if state.finished {
        return Ok(None);
    }
    if state.offset >= state.size {
        state.finished = true;
        return Ok(Some(WriteRequest {
            resource_name: state.resource_name.take().unwrap_or_default(),
            write_offset: state.offset,
            finish_write: true,
            data: Vec::new(),
        }));
    }

    let remaining = usize::try_from(state.size - state.offset).unwrap_or(usize::MAX);
    let mut data = vec![0; state.chunk_size.min(remaining).max(1)];
    let bytes_read = state.file.read(&mut data).map_err(map_io_status)?;
    if bytes_read == 0 {
        state.finished = true;
        return Ok(Some(WriteRequest {
            resource_name: state.resource_name.take().unwrap_or_default(),
            write_offset: state.offset,
            finish_write: true,
            data: Vec::new(),
        }));
    }

    data.truncate(bytes_read);
    let write_offset = state.offset;
    state.offset += i64::try_from(bytes_read).unwrap_or(i64::MAX);
    let finish_write = state.offset >= state.size;
    state.finished = finish_write;
    Ok(Some(WriteRequest {
        resource_name: state.resource_name.take().unwrap_or_default(),
        write_offset,
        finish_write,
        data,
    }))
}

fn map_io_status(error: std::io::Error) -> Status {
    Status::internal(error.to_string())
}

async fn upload_named_file(
    uploader: &mut BazelArtifactUploader,
    file: Option<&mut bazel_bep_proto::build_event_stream::File>,
) {
    if let Some(file) = file {
        uploader.upload_file_if_inline(file).await;
    }
}

fn endpoint_authority(endpoint: &str) -> Option<String> {
    let without_scheme = endpoint
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(endpoint);
    without_scheme
        .split('/')
        .next()
        .map(str::trim)
        .filter(|authority| !authority.is_empty())
        .map(str::to_owned)
}

fn re_client_cas_endpoint(address: &str) -> Option<String> {
    let address = address.trim();
    if address.is_empty() {
        return None;
    }

    if let Some((scheme, target)) = address.split_once("://") {
        let target = target.trim();
        if target.is_empty() {
            return None;
        }
        match scheme.to_ascii_lowercase().as_str() {
            "grpc" | "http" => Some(format!("http://{target}")),
            "grpcs" | "https" => Some(format!("https://{target}")),
            _ => None,
        }
    } else {
        Some(format!("https://{address}"))
    }
}

fn upload_resource_name(instance_name: &str, hash: &str, size: i64) -> String {
    let prefix = if instance_name.is_empty() {
        String::new()
    } else {
        format!("{}/", instance_name.trim_matches('/'))
    };
    format!(
        "{prefix}uploads/{}/blobs/{hash}/{size}",
        uuid::Uuid::new_v4()
    )
}

fn bytestream_uri(authority: &str, instance_name: &str, hash: &str, size: i64) -> String {
    let prefix = if instance_name.is_empty() {
        String::new()
    } else {
        format!("{}/", instance_name.trim_matches('/'))
    };
    format!("bytestream://{authority}/{prefix}blobs/{hash}/{size}")
}

/// Whether a file's digest has the form of a CAS digest: 64 lowercase hex characters, as SHA-256
/// and BLAKE3 give, and a size. buck2 gives an action's outputs the remote execution digest, under
/// which the CAS stores them; a digest of another form names nothing in the CAS.
fn has_cas_digest(file: &bazel_bep_proto::build_event_stream::File) -> bool {
    file_digest_and_size(file).is_some_and(|(hash, _)| {
        hash.len() == 64
            && hash
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

fn file_digest_and_size(file: &bazel_bep_proto::build_event_stream::File) -> Option<(&str, i64)> {
    if file.digest.is_empty() {
        return None;
    }
    if let Some((hash, size)) = file.digest.split_once(':') {
        let size = size.parse::<i64>().ok()?;
        if hash.is_empty() || size < 0 {
            return None;
        }
        Some((hash, size))
    } else if file.length >= 0 {
        Some((file.digest.as_str(), file.length))
    } else {
        None
    }
}

pub struct BesClient {
    tx: crossbeam_channel::Sender<Message>,
    send_now_tx: crossbeam_channel::Sender<WorkerRequest>,
    counters: Arc<CounterState>,
    grpc_timeout: Duration,
}

impl BesClient {
    pub fn new(_fb: FacebookInit, config: BesConfig) -> buck2_error::Result<Self> {
        let connection = ConnectionConfig {
            endpoint: bes_backend(config.bes_backend.as_deref())?,
            headers: config.bes_headers.clone(),
            tls: config.bes_tls.clone(),
        };
        if let Some(dir) = &config.replay_spill_dir {
            // Only this daemon writes there, so what is there is a dead daemon's.
            if let Err(e) = std::fs::remove_dir_all(dir)
                && e.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(
                    "BES sink: could not clear the replay spill directory {}: {}",
                    dir.display(),
                    e
                );
            }
        }
        let queue_capacity = config.buffer_size.max(1);
        let (tx, rx) = crossbeam_channel::bounded(queue_capacity);
        let (send_now_tx, send_now_rx) = crossbeam_channel::unbounded();
        let counters = Arc::new(CounterState::default());

        let thread_counters = counters.clone();
        let thread_config = config.clone();
        let thread_connection = connection.clone();

        thread::Builder::new()
            .name("buck2-bes-sink".to_owned())
            .spawn(move || {
                let runtime = match bes_worker_runtime() {
                    Ok(runtime) => runtime,
                    Err(_) => {
                        thread_counters.inc_failures_internal_error();
                        return;
                    }
                };

                let mut worker =
                    WorkerState::new(thread_config, thread_connection, thread_counters);
                let batch_size = worker.batch_size();
                let mut send_now_open = true;
                loop {
                    if send_now_open {
                        loop {
                            match send_now_rx.try_recv() {
                                Ok(request) => {
                                    process_request(&runtime, &mut worker, request, &rx);
                                }
                                Err(crossbeam_channel::TryRecvError::Empty) => break,
                                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                                    send_now_open = false;
                                    break;
                                }
                            }
                        }
                    }

                    if send_now_open {
                        crossbeam_channel::select! {
                            recv(send_now_rx) -> request => match request {
                                Ok(request) => {
                                    process_request(&runtime, &mut worker, request, &rx);
                                }
                                Err(_) => {
                                    send_now_open = false;
                                }
                            },
                            recv(rx) -> message => match message {
                                Ok(message) => {
                                    process_queued_message(&runtime, &mut worker, message);
                                    for _ in 1..batch_size {
                                        let mut handled_send_now = false;
                                        loop {
                                            match send_now_rx.try_recv() {
                                                Ok(request) => {
                                                    handled_send_now = true;
                                                    process_request(
                                                        &runtime,
                                                        &mut worker,
                                                        request,
                                                        &rx,
                                                    );
                                                }
                                                Err(crossbeam_channel::TryRecvError::Empty) => break,
                                                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                                                    send_now_open = false;
                                                    break;
                                                }
                                            }
                                        }
                                        if handled_send_now {
                                            break;
                                        }

                                        let Ok(message) = rx.try_recv() else {
                                            break;
                                        };
                                        process_queued_message(&runtime, &mut worker, message);
                                    }
                                    runtime.block_on(worker.close_due_streams());
                                }
                                Err(_) => break,
                            },
                            default(COMMAND_END_CLOSE_POLL_INTERVAL) => {
                                runtime.block_on(worker.close_due_streams());
                            }
                        }
                    } else {
                        match rx.recv_timeout(COMMAND_END_CLOSE_POLL_INTERVAL) {
                            Ok(message) => {
                                process_queued_message(&runtime, &mut worker, message);
                                for _ in 1..batch_size {
                                    let Ok(message) = rx.try_recv() else {
                                        break;
                                    };
                                    process_queued_message(&runtime, &mut worker, message);
                                }
                                runtime.block_on(worker.close_due_streams());
                            }
                            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                                runtime.block_on(worker.close_due_streams());
                            }
                            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
                        }
                    }
                }
                let deadline = Instant::now() + close_ack_timeout(worker.config.grpc_timeout);
                runtime.block_on(worker.drain(DrainScope::Shutdown, deadline, std::future::pending()));
            })
            .map_err(|e| {
                buck2_error::buck2_error!(ErrorTag::Tier0, "Failed to start BES worker thread: {e}")
            })?;

        Ok(Self {
            tx,
            send_now_tx,
            counters,
            grpc_timeout: config.grpc_timeout,
        })
    }

    pub fn offer(&self, message: Message) {
        match self.tx.try_send(message) {
            Ok(()) => {
                self.counters.inc_queue_depth();
            }
            Err(_) => {
                self.counters.inc_failures_enqueue_failed();
                self.counters.inc_dropped();
            }
        }
    }

    async fn send_messages_with_priority(
        &self,
        messages: Vec<Message>,
        wait_for_acks: bool,
    ) -> buck2_error::Result<()> {
        if messages.is_empty() {
            return Ok(());
        }

        let (done_tx, done_rx) = oneshot::channel();
        self.send_now_tx
            .send(WorkerRequest::Send(SendNowRequest {
                messages,
                wait_for_acks,
                done: SendNowReply::Await(done_tx),
            }))
            .map_err(|_| {
                buck2_error::buck2_error!(
                    ErrorTag::Tier0,
                    "Failed to enqueue BES priority send request"
                )
            })?;

        done_rx.await.map_err(|_| {
            buck2_error::buck2_error!(
                ErrorTag::Tier0,
                "BES worker dropped priority send response channel"
            )
        })?
    }

    // Send through a dedicated priority lane on the background worker and wait
    // for completion. This keeps emergency delivery semantics while reusing the
    // worker's existing per-invocation stream state.
    pub async fn send_messages_now(&self, messages: Vec<Message>) -> buck2_error::Result<()> {
        self.send_messages_with_priority(messages, true).await
    }

    /// Sends ahead of the queue without waiting for acknowledgements, and waits for the worker
    /// at most `deadline`. For a caller that must not stall: the worker has one thread, and an
    /// earlier event can hold it for as long as its connection takes to fail.
    pub fn send_messages_within(&self, messages: Vec<Message>, deadline: Duration) -> PrioritySend {
        if messages.is_empty() {
            return PrioritySend::Done(Ok(()));
        }
        let (done_tx, done_rx) = crossbeam_channel::bounded(1);
        if self
            .send_now_tx
            .send(WorkerRequest::Send(SendNowRequest {
                messages,
                wait_for_acks: false,
                done: SendNowReply::Block(done_tx),
            }))
            .is_err()
        {
            return PrioritySend::Done(Err(buck2_error::buck2_error!(
                ErrorTag::Tier0,
                "Failed to enqueue BES priority send request"
            )));
        }
        match done_rx.recv_timeout(deadline) {
            Ok(result) => PrioritySend::Done(result),
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => PrioritySend::StillQueued,
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                PrioritySend::Done(Err(buck2_error::buck2_error!(
                    ErrorTag::Tier0,
                    "BES worker dropped priority send response channel"
                )))
            }
        }
    }

    pub fn export_counters(&self) -> Counters {
        self.counters.snapshot()
    }

    /// Finish every open stream and wait for the acknowledgements. For the daemon's shutdown:
    /// the worker would close streams when this client is dropped, but the process exits
    /// first, and a stream left open shows as a build still running on the server.
    pub async fn close_all_streams(&self) -> buck2_error::Result<()> {
        let timeout = close_ack_timeout(self.grpc_timeout);
        let report = self.drain(DrainScope::Shutdown, timeout).await?;
        if report.is_complete() {
            return Ok(());
        }
        Err(buck2_error::buck2_error!(
            ErrorTag::Tier0,
            "{} BES events of invocations {} were not acknowledged",
            report.unacked_events(),
            report.unacked_invocations().join(", ")
        ))
    }

    /// Sends what every stream in `scope` holds, closes those streams, and waits until the
    /// server has acknowledged every event or `timeout` passes. Nothing is dropped at the
    /// deadline: what is still unacknowledged stays held, and a stream already closing goes
    /// on waiting for its server under its own `close_ack_timeout`. The worker has one
    /// thread, and an event it is sending when the request arrives can hold it for up to
    /// `grpc_timeout`; a drain it has not started by the deadline is an error.
    pub async fn drain(
        &self,
        scope: DrainScope,
        timeout: Duration,
    ) -> buck2_error::Result<DrainReport> {
        let deadline = Instant::now() + timeout;
        let (done_tx, done_rx) = oneshot::channel();
        self.send_now_tx
            .send(WorkerRequest::Drain(DrainRequest {
                scope,
                deadline,
                done: done_tx,
            }))
            .map_err(|_| {
                buck2_error::buck2_error!(ErrorTag::Tier0, "Failed to enqueue BES drain request")
            })?;
        // The worker answers at its deadline; the margin is for the answer to cross threads.
        match tokio::time::timeout_at((deadline + DRAIN_ANSWER_MARGIN).into(), done_rx).await {
            Ok(Ok(report)) => Ok(report),
            Ok(Err(_)) => Err(buck2_error::buck2_error!(
                ErrorTag::Tier0,
                "BES worker dropped drain response channel"
            )),
            Err(_) => Err(buck2_error::buck2_error!(
                ErrorTag::Tier0,
                "The BES worker did not start the drain within {:?}: it was still sending an earlier event",
                timeout
            )),
        }
    }
}

fn bes_worker_runtime() -> std::io::Result<Runtime> {
    // The worker loop blocks on crossbeam while idle. Keep spawned tonic
    // transport tasks running so BES events can reach the server before close.
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_name("buck2-bes-runtime")
        .enable_all()
        .build()
}

fn process_queued_message(
    runtime: &tokio::runtime::Runtime,
    worker: &mut WorkerState,
    message: Message,
) {
    worker.counters.dec_queue_depth();
    let started = Instant::now();
    drop(runtime.block_on(worker.send_message_with_retry(&message, false)));
    CounterState::add_elapsed(&worker.counters.worker_busy_us, started);
}

fn process_request(
    runtime: &tokio::runtime::Runtime,
    worker: &mut WorkerState,
    request: WorkerRequest,
    queued: &crossbeam_channel::Receiver<Message>,
) {
    match request {
        WorkerRequest::Send(request) => process_send_now_request(runtime, worker, request),
        WorkerRequest::Drain(DrainRequest {
            scope,
            deadline,
            mut done,
        }) => {
            // A drain comes through the priority lane, ahead of the events queued before it,
            // which are what it is for.
            while Instant::now() < deadline
                && let Ok(message) = queued.try_recv()
            {
                process_queued_message(runtime, worker, message);
            }
            let report = runtime.block_on(worker.drain(scope, deadline, done.closed()));
            drop(done.send(report));
        }
    }
}

fn process_send_now_request(
    runtime: &tokio::runtime::Runtime,
    worker: &mut WorkerState,
    request: SendNowRequest,
) {
    // Desired behavior for the ACK-waiting path (mirroring Bazel's BES
    // uploader semantics):
    //
    // 1) `send_messages_now()` is an emergency path. Returning `Ok(())` means every event of this
    //    request was queued on an open stream for its invocation and, where that stream has
    //    been acknowledged before, that BES acknowledged it. A stream with no acknowledgement
    //    yet is not waited on: BuildBuddy acknowledges nothing until the client half-closes the
    //    stream, so the wait could only time out, holding up every queued event behind it. Such
    //    a stream fails the call only if its transport had already ended when the call checked;
    //    a rejection that arrives later is counted when the stream closes. Its events stay held
    //    for replay like any other, and closing the stream waits for the server to acknowledge
    //    them, so they are confirmed only if the worker closes the stream before the process
    //    exits. A sink opened to send one event, as `buck2 rage` does, is always in this case.
    // 2) Stream retries must preserve delivery intent for already-enqueued events.
    //
    // Bazel keeps an "unacked queue" and, after reconnect, replays unacked events with their
    // original sequence numbers. This implementation mirrors that strategy per invocation stream:
    // - each stream keeps pending unacked requests in order;
    // - reconnect replays those requests before accepting new progress;
    // - sequence numbers remain stable across reconnects.
    //
    // Because sequence numbers are stable, `send_now` can safely wait for the max sequence per
    // invocation from this request.
    let mut ack_targets: BuckMutMap<String, i64> = BuckMutMap::default();
    let mut result = Ok(());
    for message in &request.messages {
        match runtime.block_on(worker.send_message_with_retry(message, true)) {
            Ok(Some((invocation_id, sequence_number))) => {
                ack_targets
                    .entry(invocation_id)
                    .and_modify(|seq| *seq = (*seq).max(sequence_number))
                    .or_insert(sequence_number);
            }
            Ok(None) => {}
            Err(e) => {
                result = Err(e);
                break;
            }
        }
    }
    if request.wait_for_acks && result.is_ok() && !ack_targets.is_empty() {
        let deadline = Instant::now() + close_ack_timeout(worker.config.grpc_timeout);
        if let Err(status) = runtime.block_on(worker.wait_for_acks(&ack_targets, deadline)) {
            worker.record_status_failure(&status);
            result = Err(buck2_error::buck2_error!(
                ErrorTag::Tier0,
                "Failed waiting for BES acknowledgements: {} ({})",
                status.message(),
                status.code()
            ));
        }
    }
    let _ = request.done.send(result);
}

struct WorkerState {
    config: BesConfig,
    connection: ConnectionConfig,
    counters: Arc<CounterState>,
    streams: BuckMutMap<String, StreamState>,
    /// Streams sent their last event and half-closed, whose server has not ended them yet.
    /// The worker goes on while their acknowledgements come in, because BuildBuddy
    /// acknowledges a stream only once it ends, and waiting here would hold up every other
    /// stream and every drain for as long as that server is slow. A drain waits for them.
    closing: Vec<ClosingStream>,
    /// Set once the streams were finished for shutdown. Events that arrive afterwards, from
    /// commands being cancelled, are dropped rather than opening a second stream for an
    /// invocation the server already saw end.
    closed: bool,
    /// The server refused this daemon's credentials and nothing can change them: the configured
    /// headers are fixed for the daemon's life, and either no credential helper can refresh them
    /// or its refreshed ones were refused too. No stream opens again; events are dropped.
    credentials_refused: bool,
    /// The credential helper's credentials were refreshed after a refusal, so the next refusal
    /// is final.
    spill_target: Option<SpillTarget>,
}

impl WorkerState {
    fn new(config: BesConfig, connection: ConnectionConfig, counters: Arc<CounterState>) -> Self {
        let spill_target = config.replay_spill_dir.clone().map(|dir| SpillTarget {
            dir,
            budget: Arc::new(SpillBudget {
                max_bytes: config.replay_spill_max_bytes,
                used_bytes: AtomicU64::new(0),
            }),
        });
        Self {
            config,
            connection,
            counters,
            streams: BuckMutMap::default(),
            closing: Vec::new(),
            closed: false,
            credentials_refused: false,
            spill_target,
        }
    }

    /// How many events a stream keeps in memory for replay. A server may hold every
    /// acknowledgement until the client half-closes the stream, so a healthy stream can pass
    /// this; it then spills the oldest copies to disk, or, past the spill's own bound, lets them
    /// go, which costs it only the ability to replay.
    fn max_unacked(&self) -> usize {
        self.config
            .buffer_size
            .saturating_mul(UNACKED_EVENTS_PER_QUEUED_EVENT)
    }

    fn batch_size(&self) -> usize {
        self.config
            .message_batch_size
            .unwrap_or(DEFAULT_BATCH_SIZE)
            .max(1)
    }

    async fn send_message_with_retry(
        &mut self,
        message: &Message,
        fail_fast: bool,
    ) -> buck2_error::Result<Option<(String, i64)>> {
        if self.closed || self.credentials_refused {
            self.counters.inc_dropped();
            return Ok(None);
        }
        // Route by each event's own invocation ID. Buck2 can process commands
        // concurrently, so a shared "active invocation" can misroute events
        // across streams and cause one command's end event to close another.
        //
        // We intentionally keep standalone non-record events in this path.
        // `send_messages_now()` callers expect to bypass queueing and still
        // deliver emergency events even without an active command context.
        let parsed = match ParsedMessage::from_message(message) {
            Ok(parsed) => parsed,
            Err(_) => {
                self.counters.inc_failures_invalid_request();
                return if fail_fast {
                    Err(buck2_error::buck2_error!(
                        ErrorTag::Tier0,
                        "Invalid Buck event payload"
                    ))
                } else {
                    Ok(None)
                };
            }
        };
        // The daemon's dispatcher in buck2_server's daemon/state.rs sends events outside any
        // command under the nil trace ID; a stream for them would stay open for the daemon's life.
        // They are not counted as dropped: that count is daemon-wide, and each command's record
        // reports its growth as BES events lost during the command.
        if parsed.is_daemon_scoped {
            return Ok(None);
        }

        if let Err(e) = self.ensure_stream_exists(&parsed) {
            self.counters.inc_failures_invalid_request();
            return if fail_fast { Err(e) } else { Ok(None) };
        }

        let close_after = Instant::now() + COMMAND_END_CLOSE_GRACE;
        let close_immediately = parsed.is_invocation_record;
        let sequence_number;
        let mut abandoned;
        {
            let stream = self
                .streams
                .get_mut(&parsed.invocation_id)
                .expect("stream was inserted");
            abandoned = stream.abandoned;
            sequence_number = if abandoned {
                self.counters.inc_dropped();
                None
            } else {
                stream
                    .enqueue_event(&parsed, self.config.event_format)
                    .await
            };

            if parsed.is_command_end || close_immediately {
                stream.saw_command_end = true;
                // The record closes the stream below; the deadline is for when that fails, so
                // the poll loop keeps trying and the stream is eventually abandoned and freed
                // instead of holding its events until the daemon exits.
                stream.pending_close = Some(PendingClose {
                    close_after: if close_immediately {
                        Instant::now()
                    } else {
                        close_after
                    },
                    event_time: parsed.event_time,
                });
            } else if stream.saw_command_end {
                // Keep extending the quiet-period deadline while tail events arrive.
                stream.pending_close = Some(PendingClose {
                    close_after,
                    event_time: parsed.event_time,
                });
            }
        }

        if !abandoned
            && self.streams[&parsed.invocation_id].pending_unacked.len() > self.max_unacked()
        {
            abandoned = !self.bound_unacked(&parsed.invocation_id);
        }
        if abandoned {
            if close_immediately {
                drop(
                    self.close_stream(&parsed.invocation_id, parsed.event_time)
                        .await,
                );
            }
            return if fail_fast {
                Err(buck2_error::buck2_error!(
                    ErrorTag::Tier0,
                    "BES stream for invocation {} was abandoned",
                    parsed.invocation_id
                ))
            } else {
                Ok(None)
            };
        }

        // A queued message never waits on the stream: while it is down, events collect in
        // `pending_unacked` and the first message after `next_attempt_at` tries again. A
        // priority message has a caller waiting on it, so it waits out the backoff and retries.
        let retries = if fail_fast {
            self.config.retry_attempts
        } else {
            0
        };
        let mut last_error: Option<Status> = None;

        for _ in 0..=retries {
            let Some(stream) = self
                .streams
                .get(&parsed.invocation_id)
                .filter(|stream| !stream.abandoned)
            else {
                break;
            };
            if let Some(wait) = stream.backoff_remaining(Instant::now()) {
                if !fail_fast {
                    return Ok(None);
                }
                tokio::time::sleep(wait).await;
            }
            match self.flush_stream(&parsed.invocation_id).await {
                Ok(()) => {
                    if close_immediately && !fail_fast {
                        // BuildBuddy acknowledges a stream only once it has taken the whole of
                        // it, so waiting here held every later command's events in the queue,
                        // where they were dropped: on 2026-10-08 a test's first 95 s sent
                        // nothing while the build before it was finalized. The stream finishes
                        // among `closing`, which `close_due_streams` reaps and a drain awaits.
                        match self
                            .half_close_stream(&parsed.invocation_id, parsed.event_time)
                            .await
                        {
                            Ok(closing) => {
                                self.closing.extend(closing);
                                self.counters.inc_success(parsed.payload_size as u64);
                                return Ok(None);
                            }
                            Err(status) => {
                                self.stream_failed(&parsed.invocation_id, &status);
                                last_error = Some(status);
                            }
                        }
                    } else if close_immediately {
                        match self
                            .close_stream(&parsed.invocation_id, parsed.event_time)
                            .await
                        {
                            Ok(()) => {
                                self.counters.inc_success(parsed.payload_size as u64);
                                return Ok(None);
                            }
                            Err(status) => {
                                self.stream_failed(&parsed.invocation_id, &status);
                                last_error = Some(status);
                            }
                        }
                    } else {
                        self.counters.inc_success(parsed.payload_size as u64);
                        return Ok(sequence_number.map(|sequence_number| {
                            (parsed.invocation_id.clone(), sequence_number)
                        }));
                    }
                }
                Err(status) => {
                    self.stream_failed(&parsed.invocation_id, &status);
                    last_error = Some(status);
                }
            }
        }

        if fail_fast {
            let reason = match last_error {
                Some(status) => {
                    format!(
                        "Failed to send BES event after retries: {} ({})",
                        status.message(),
                        status.code()
                    )
                }
                None => "Failed to send BES event after retries".to_owned(),
            };
            return Err(buck2_error::buck2_error!(ErrorTag::Tier0, "{reason}"));
        }

        Ok(None)
    }

    fn ensure_stream_exists(&mut self, parsed: &ParsedMessage) -> buck2_error::Result<()> {
        if self.streams.contains_key(&parsed.invocation_id) {
            return Ok(());
        }
        let upload_config = BazelArtifactUploadConfig::from_bes(&self.config, &self.connection)?;
        let mut stream = StreamState::new(
            parsed,
            &self.config.build_metadata,
            upload_config,
            self.config.upload_successful_action_events,
            self.counters.clone(),
            self.spill_target.clone(),
        );
        stream
            .bazel_converter
            .set_remote_services(self.config.remote_services);
        self.streams.insert(parsed.invocation_id.clone(), stream);
        Ok(())
    }

    async fn flush_stream(&mut self, invocation_id: &str) -> Result<(), Status> {
        // The Bazel converter holds back events that come before a command's start, and an
        // invocation's events that arrive after its stream closed start a new stream with only
        // those. A transport opened for no event is a stream the server sees open with no
        // first event: BuildBuddy cannot end one at shutdown (v2.310.0 server/build_event_protocol/
        // build_event_server/build_event_server.go:188-202), so it holds a replica's drain to
        // its deadline.
        if self
            .streams
            .get(invocation_id)
            .is_some_and(|stream| stream.sender.is_none() && !stream.has_unsent_events())
        {
            return Ok(());
        }
        self.ensure_stream_transport(invocation_id).await?;
        let Some(stream) = self.streams.get_mut(invocation_id) else {
            return Err(Status::unavailable(format!(
                "BES stream state missing for invocation {}",
                invocation_id
            )));
        };
        stream.flush_pending(self.config.grpc_timeout).await?;
        stream.failing = None;
        Ok(())
    }

    /// Brings a stream's `pending_unacked` back to `max_unacked` by spilling the oldest copies
    /// to disk, and returns whether the stream lives on. Without a spill it drops the oldest
    /// copies already sent instead. A stream that is down needs every copy to replay, and events
    /// never sent are the only copy, so without a spill either way it is abandoned.
    fn bound_unacked(&mut self, invocation_id: &str) -> bool {
        let max_unacked = self.max_unacked();
        let Some(stream) = self.streams.get_mut(invocation_id) else {
            return false;
        };
        stream.prune_acked_requests();
        if stream.pending_unacked.len() <= max_unacked {
            return true;
        }
        match stream.spill_oldest_replay_copies(max_unacked) {
            Some(Ok(())) => return true,
            Some(Err(refusal)) => {
                if !stream.give_up_spill(refusal) {
                    self.abandon_stream(
                        invocation_id,
                        "its replay spill held events never sent, and the spill was given up",
                    );
                    return false;
                }
            }
            None => {}
        }
        if stream.failing.is_some() {
            self.abandon_stream(
                invocation_id,
                "more events await acknowledgement than the stream can keep while it is down",
            );
            return false;
        }
        if stream.transport_needs_reopen() {
            // The server ended the stream since the last flush, and nothing has noticed yet.
            // These copies are what the reopen replays, so the flush that follows keeps them:
            // it either replays them or fails the stream, and the next event bounds it.
            return true;
        }
        let first_drop = stream.replay_copies_dropped == 0;
        if !stream.drop_oldest_replay_copies(max_unacked) {
            // Only one message that enqueues more than `max_unacked` events gets here, because
            // a live stream sends everything it holds on each flush.
            self.abandon_stream(
                invocation_id,
                "one message enqueued more events than the stream can keep unacknowledged",
            );
            return false;
        }
        if first_drop {
            tracing::info!(
                "More than {} events of invocation {} await acknowledgement on the BES stream; it keeps sending, and lets go of the oldest copies, so it cannot be replayed until the server acknowledges past them",
                max_unacked,
                invocation_id,
            );
        }
        true
    }

    fn stream_failed(&mut self, invocation_id: &str, status: &Status) {
        self.record_status_failure(status);
        // Fresh credentials do not grant a permission the server denied, and Bazel does not
        // retry PERMISSION_DENIED either.
        if status.code() == tonic::Code::PermissionDenied {
            self.refuse_credentials(status);
            return;
        }
        if status_rejects_credentials(status) {
            self.refuse_credentials(status);
            return;
        }
        if status.code() == tonic::Code::InvalidArgument {
            self.abandon_stream(
                invocation_id,
                "the server rejected the stream's requests as INVALID_ARGUMENT, which sending them again cannot change",
            );
            return;
        }
        let max_unacked = self.max_unacked();
        let Some(stream) = self.streams.get_mut(invocation_id) else {
            return;
        };
        stream.discard_transport();
        let replay_copies_dropped = stream.replay_copies_dropped;
        let replay_has_gap = stream.replay_has_gap();
        let now = Instant::now();
        let failing = stream.failing.get_or_insert_with(|| StreamFailure {
            since: now,
            next_attempt_at: now,
            attempts: 0,
            last_status: status.clone(),
        });
        failing.last_status = status.clone();
        // The last attempt falls on the window's edge rather than a whole backoff past it.
        failing.next_attempt_at = (now + backoff_for(&self.config.retry_backoff, failing.attempts))
            .min(failing.since + self.config.retry_window);
        failing.attempts += 1;
        if replay_has_gap {
            // A replay starts at the first unacknowledged event, whose copy is gone.
            self.abandon_stream(
                invocation_id,
                &format!(
                    "the stream failed after letting go of {replay_copies_dropped} sent but unacknowledged events to keep within {max_unacked}, so it cannot be replayed"
                ),
            );
        } else if now.duration_since(failing.since) >= self.config.retry_window {
            self.abandon_stream(
                invocation_id,
                "the stream failed for the whole retry window",
            );
        }
    }

    /// Turns this daemon's BES off for good after a refusal no retry can cure, dropping what the
    /// streams hold. A retry would redial with the same headers and be refused again; against one
    /// BuildBuddy deployment a daemon redialled 30 to 117 times in 10 to 15 s. The warning names
    /// the status code, never a header.
    fn refuse_credentials(&mut self, status: &Status) {
        if !self.credentials_refused {
            tracing::warn!(
                "The BES server refused this daemon's credentials ({:?}); it sends no build events until it restarts, because its `bes.header` values are fixed at startup and no credential helper can replace them",
                status.code(),
            );
        }
        self.credentials_refused = true;
        for stream in self.streams.values_mut() {
            self.counters.add_dropped(
                stream.pending_unacked.len() as u64
                    + stream.spill.as_ref().map_or(0, |spill| {
                        spill.unacked_len(stream.last_acked_sequence_number())
                    }),
            );
            stream.pending_unacked = VecDeque::new();
            stream.spill = None;
            stream.discard_transport();
            stream.failing = None;
            stream.abandoned = true;
        }
    }

    /// Events that arrive for an abandoned invocation are dropped without reconnecting; the
    /// next invocation starts afresh. A reporting sink must not cost the build its memory.
    ///
    /// The `dropped` counter takes the events still held here. Replay copies let go of earlier
    /// were counted as successes when they were sent, and nothing says which of them reached the
    /// server, so they stay out of it; the warning gives their number instead.
    fn abandon_stream(&mut self, invocation_id: &str, reason: &str) {
        let Some(stream) = self.streams.get_mut(invocation_id) else {
            return;
        };
        let dropped = stream.pending_unacked.len() as u64
            + stream.spill.as_ref().map_or(0, |spill| {
                spill.unacked_len(stream.last_acked_sequence_number())
            });
        tracing::warn!(
            "Giving up on the BES stream for invocation {}: {}{}; dropping {} unacknowledged events and every later one; last failure: {}",
            invocation_id,
            reason,
            stream
                .spill_refused
                .as_ref()
                .map_or_else(String::new, |refused| format!(
                    " (it stopped spilling to disk: {refused})"
                )),
            dropped,
            stream.failing.as_ref().map_or_else(
                || "none".to_owned(),
                |failing| failing.last_status.to_string()
            ),
        );
        self.counters.add_dropped(dropped);
        stream.pending_unacked = VecDeque::new();
        stream.spill = None;
        stream.discard_transport();
        stream.failing = None;
        stream.abandoned = true;
    }

    async fn ensure_stream_transport(&mut self, invocation_id: &str) -> Result<(), Status> {
        let needs_reopen = match self.streams.get(invocation_id) {
            Some(stream) => stream.transport_needs_reopen(),
            None => {
                return Err(Status::unavailable(format!(
                    "BES stream state missing for invocation {}",
                    invocation_id
                )));
            }
        };

        if !needs_reopen {
            return Ok(());
        }

        let stream = self
            .streams
            .get_mut(invocation_id)
            .expect("stream exists before reopen");
        if stream.replay_has_gap() {
            // The server ended the stream between flushes. Reopening would replay from the
            // first unacknowledged event, whose copy is gone, and leave a gap the server
            // rejects; failing here lets `stream_failed` abandon it.
            return Err(stream
                .finished_ack_task_status()
                .await
                .unwrap_or_else(|| Status::unavailable("BES stream closed")));
        }
        // A refused stream ends its ack task with UNAUTHENTICATED or PERMISSION_DENIED, and a
        // rejected one with INVALID_ARGUMENT. Reopening at once, as for a stream the server merely
        // closed, would redial on every event; the caller's `stream_failed` decides instead.
        if let Some(status) = stream.finished_ack_task_status().await
            && status_ends_stream_for_good(&status)
        {
            return Err(status);
        }

        self.discard_stream_transport(invocation_id);
        let last_acked_sequence_number = {
            let stream = self
                .streams
                .get(invocation_id)
                .expect("stream still exists before reopen");
            stream.last_acked_sequence_number.clone()
        };
        let transport = self
            .open_stream_transport(last_acked_sequence_number)
            .await?;
        let stream = self
            .streams
            .get_mut(invocation_id)
            .expect("stream still exists after reopen");
        stream.attach_transport(transport);
        Ok(())
    }

    async fn open_stream_transport(
        &self,
        last_acked_sequence_number: Arc<AtomicI64>,
    ) -> Result<StreamTransport, Status> {
        // Keep stream RPCs open for the duration of the build; use this value
        // only to bound connection establishment.
        let endpoint = endpoint_for(
            &self.connection.endpoint,
            self.config.grpc_timeout,
            &self.connection.tls,
            &self.config.channel,
        )?;
        let channel = connect_within(&endpoint, self.config.grpc_timeout).await?;
        let mut client = PublishBuildEventClient::new(channel);
        let (tx, rx) = mpsc::channel(self.config.buffer_size.max(1));
        let progress = Arc::new(TransportProgress {
            opened_at: Instant::now(),
            taken_sequence_number: AtomicI64::new(0),
            taken_at_millis: AtomicU64::new(0),
        });
        let outbound = {
            let progress = progress.clone();
            futures::StreamExt::inspect(ReceiverStream::new(rx), move |request| {
                progress.take(request_sequence_number(request));
            })
        };
        let mut request = tonic::Request::new(outbound);
        for (header_key, header_value) in &self.connection.headers {
            let metadata_key = MetadataKey::from_bytes(header_key.as_bytes())
                .map_err(|e| Status::invalid_argument(e.to_string()))?;
            let metadata_value = MetadataValue::try_from(header_value.as_str())
                .map_err(|e| Status::invalid_argument(e.to_string()))?;
            request.metadata_mut().insert(metadata_key, metadata_value);
        }

        let ack_sequence_for_task = last_acked_sequence_number;
        // Don't block stream creation on response headers; start sending events
        // immediately and handle response/ACK processing in the background task.
        let ack_task = tokio::spawn(async move {
            let response: tonic::Response<
                tonic::codec::Streaming<PublishBuildToolEventStreamResponse>,
            > = client.publish_build_tool_event_stream(request).await?;
            let mut inbound = response.into_inner();
            loop {
                match inbound.message().await {
                    Ok(Some(response)) => {
                        update_max_sequence_number(
                            &ack_sequence_for_task,
                            response.sequence_number,
                        );
                    }
                    Ok(None) => return Ok(()),
                    Err(e) => return Err(e),
                }
            }
        });

        Ok(StreamTransport {
            sender: tx,
            ack_task,
            progress,
        })
    }

    async fn close_due_streams(&mut self) {
        self.fail_stalled_streams();
        drop(self.reap_closing_streams().await);
        let now = Instant::now();
        let due = self
            .streams
            .iter()
            .filter(|(_, stream)| stream.backoff_remaining(now).is_none())
            .filter_map(|(invocation_id, stream)| {
                stream.pending_close.as_ref().and_then(|pending_close| {
                    (pending_close.close_after <= now)
                        .then(|| (invocation_id.clone(), pending_close.event_time))
                })
            })
            .collect::<Vec<_>>();

        for (invocation_id, event_time) in due {
            match self.half_close_stream(&invocation_id, event_time).await {
                Ok(Some(closing)) => self.closing.push(closing),
                Ok(None) => {}
                Err(status) => self.stream_failed(&invocation_id, &status),
            }
        }
    }

    async fn reap_closing_streams(&mut self) -> Vec<StreamDrain> {
        let now = Instant::now();
        let (ended, closing): (Vec<_>, Vec<_>) = std::mem::take(&mut self.closing)
            .into_iter()
            .partition(|closing| closing.ended() || closing.deadline <= now);
        self.closing = closing;
        let mut outcomes = Vec::with_capacity(ended.len());
        for closing in ended {
            let invocation_id = closing.invocation_id.clone();
            let outcome = match closing.finish().await {
                Ok(()) => StreamDrainOutcome::Acked,
                Err((status, events)) => {
                    self.record_status_failure(&status);
                    StreamDrainOutcome::Failed {
                        events,
                        error: status.to_string(),
                    }
                }
            };
            outcomes.push(StreamDrain {
                invocation_id,
                outcome,
            });
        }
        outcomes
    }

    /// A stream whose connection takes no event for `grpc_timeout` is reset and later replayed
    /// on a new connection, like a stream the server ended. Waiting longer would hold the stream
    /// open on the server with events it never gets, until the command ended and then for
    /// `close_ack_timeout` more.
    fn fail_stalled_streams(&mut self) {
        let now = Instant::now();
        let bound = self.config.grpc_timeout;
        let stalled = self
            .streams
            .iter()
            .filter(|(_, stream)| stream.transport_stalled(now, bound))
            .map(|(invocation_id, _)| invocation_id.clone())
            .collect::<Vec<_>>();
        for invocation_id in stalled {
            tracing::warn!(
                "BES sink: the stream of invocation {} took no event for {:?}; resetting it",
                invocation_id,
                bound
            );
            self.stream_failed(
                &invocation_id,
                &Status::deadline_exceeded(format!("BES stream took no event for {bound:?}")),
            );
        }
    }

    /// Closes the stream and waits for its server to end it, for up to `close_ack_timeout`.
    async fn close_stream(
        &mut self,
        invocation_id: &str,
        event_time: Option<Timestamp>,
    ) -> Result<(), Status> {
        match self.half_close_stream(invocation_id, event_time).await? {
            Some(closing) => closing.finish().await.map_err(|(status, _)| status),
            None => Ok(()),
        }
    }

    /// Sends the stream its finish and everything it holds, then half-closes it. `None` when
    /// there was no stream to close: it was never opened, or it was abandoned and is dropped.
    async fn half_close_stream(
        &mut self,
        invocation_id: &str,
        event_time: Option<Timestamp>,
    ) -> Result<Option<ClosingStream>, Status> {
        match self.streams.get(invocation_id) {
            None => return Ok(None),
            Some(stream) if stream.abandoned => {
                self.streams.remove(invocation_id);
                return Ok(None);
            }
            Some(_) => {}
        }

        {
            let stream = self
                .streams
                .get_mut(invocation_id)
                .expect("stream exists before close");
            if !stream.stream_finished_enqueued {
                let finish_event = BuildEvent {
                    event_time: event_time.or_else(|| Some(SystemTime::now().into())),
                    event: Some(build_event::Event::ComponentStreamFinished(
                        build_event::BuildComponentStreamFinished {
                            r#type:
                                build_event::build_component_stream_finished::FinishType::Finished
                                    as i32,
                        },
                    )),
                };
                stream.enqueue_raw_event(finish_event);
                stream.stream_finished_enqueued = true;
            }
        }

        self.flush_stream(invocation_id).await?;

        {
            let stream = self
                .streams
                .get_mut(invocation_id)
                .expect("stream exists after successful close flush");
            stream.pending_close = None;
        }

        let Some(mut stream) = self.streams.remove(invocation_id) else {
            return Ok(None);
        };
        drop(stream.sender.take());
        if stream.ack_task.is_none() {
            return Err(Status::unavailable(
                "BES stream was closed before finish acknowledgement",
            ));
        }
        let close_timeout = close_ack_timeout(self.config.grpc_timeout);
        Ok(Some(ClosingStream {
            invocation_id: invocation_id.to_owned(),
            stream,
            deadline: Instant::now() + close_timeout,
            close_timeout,
        }))
    }

    fn discard_stream_transport(&mut self, invocation_id: &str) {
        let Some(stream) = self.streams.get_mut(invocation_id) else {
            return;
        };
        stream.discard_transport();
    }

    /// Shutdown: a stream whose command never ended gets the final event the server keys on,
    /// marked interrupted, before the stream is finished. Without it the server has no
    /// `BuildFinished` and shows the build running forever.
    fn finish_interrupted_streams(&mut self) {
        if self.config.event_format != BesEventFormat::Bazel {
            return;
        }
        let now: Option<Timestamp> = Some(SystemTime::now().into());
        for stream in self.streams.values_mut() {
            if !stream.saw_command_end && !stream.stream_finished_enqueued {
                stream.enqueue_raw_event(BuildEvent {
                    event_time: now,
                    event: Some(build_event::Event::BazelEvent(encode_bep_event(
                        &interrupted_finish_event(now),
                    ))),
                });
                stream.saw_command_end = true;
            }
        }
    }

    /// Closes the streams `scope` names, sends the rest what they hold, and waits until the
    /// server has acknowledged every event, `deadline` passes or `cancelled` resolves. Sending
    /// is bounded by the deadline too: a stream whose send it cuts short is reset and replayed
    /// later, as after any failed send.
    async fn drain(
        &mut self,
        scope: DrainScope,
        deadline: Instant,
        cancelled: impl Future<Output = ()>,
    ) -> DrainReport {
        let mut report = DrainReport::default();
        if scope == DrainScope::Shutdown {
            self.finish_interrupted_streams();
        }
        let mut to_close = Vec::new();
        let mut open = Vec::new();
        for (invocation_id, stream) in &self.streams {
            if stream.abandoned {
                report.streams.push(StreamDrain {
                    invocation_id: invocation_id.clone(),
                    outcome: StreamDrainOutcome::Failed {
                        events: 0,
                        error: "the sink gave up on this stream earlier and dropped its events"
                            .to_owned(),
                    },
                });
            }
            if scope == DrainScope::Shutdown || stream.saw_command_end {
                to_close.push((
                    invocation_id.clone(),
                    stream
                        .pending_close
                        .as_ref()
                        .and_then(|close| close.event_time),
                ));
            } else if !stream.abandoned {
                open.push(invocation_id.clone());
            }
        }

        let tokio_deadline = tokio::time::Instant::from_std(deadline);
        for (invocation_id, event_time) in to_close {
            let sent = tokio::time::timeout_at(
                tokio_deadline,
                self.half_close_stream(&invocation_id, event_time),
            )
            .await;
            match sent {
                Ok(Ok(Some(closing))) => self.closing.push(closing),
                Ok(Ok(None)) => {}
                Ok(Err(status)) => self.drain_send_failed(&invocation_id, status, &mut report),
                Err(_) => self.drain_send_failed(
                    &invocation_id,
                    Status::deadline_exceeded("the drain's deadline passed while sending"),
                    &mut report,
                ),
            }
        }
        let mut ack_targets = BuckMutMap::default();
        for invocation_id in open {
            match tokio::time::timeout_at(tokio_deadline, self.flush_stream(&invocation_id)).await {
                Ok(Ok(())) => {
                    let sent = self.streams[&invocation_id].next_sequence_number - 1;
                    ack_targets.insert(invocation_id, sent);
                }
                Ok(Err(status)) => self.drain_send_failed(&invocation_id, status, &mut report),
                Err(_) => self.drain_send_failed(
                    &invocation_id,
                    Status::deadline_exceeded("the drain's deadline passed while sending"),
                    &mut report,
                ),
            }
        }

        let waited = async {
            while Instant::now() < deadline && !self.closing.iter().all(ClosingStream::ended) {
                tokio::time::sleep(COMMAND_END_CLOSE_POLL_INTERVAL).await;
            }
            for (invocation_id, sequence_number) in &ack_targets {
                drop(
                    self.wait_for_acks(
                        &BuckMutMap::from_iter([(invocation_id.clone(), *sequence_number)]),
                        deadline,
                    )
                    .await,
                );
            }
        };
        tokio::select! {
            () = waited => {}
            () = cancelled => {}
        }

        report.streams.extend(self.reap_closing_streams().await);
        for closing in &self.closing {
            report.streams.push(StreamDrain {
                invocation_id: closing.invocation_id.clone(),
                outcome: StreamDrainOutcome::Pending {
                    events: closing.stream.unacked_events(),
                },
            });
        }
        for (invocation_id, sequence_number) in ack_targets {
            let Some(stream) = self.streams.get(&invocation_id) else {
                continue;
            };
            let outcome = if stream.last_acked_sequence_number() >= sequence_number {
                StreamDrainOutcome::Acked
            } else {
                StreamDrainOutcome::Pending {
                    events: stream.unacked_events(),
                }
            };
            report.streams.push(StreamDrain {
                invocation_id,
                outcome,
            });
        }
        if scope == DrainScope::Shutdown {
            self.closed = true;
        }
        if !report.is_complete() {
            tracing::warn!(
                "BES sink: {} events of invocations {} were not acknowledged when the drain ended",
                report.unacked_events(),
                report.unacked_invocations().join(", ")
            );
        }
        report
    }

    fn drain_send_failed(&mut self, invocation_id: &str, status: Status, report: &mut DrainReport) {
        let events = self
            .streams
            .get(invocation_id)
            .map_or(0, StreamState::unacked_events);
        self.stream_failed(invocation_id, &status);
        report.streams.push(StreamDrain {
            invocation_id: invocation_id.to_owned(),
            outcome: StreamDrainOutcome::Failed {
                events,
                error: status.to_string(),
            },
        });
    }

    async fn wait_for_acks(
        &self,
        ack_targets: &BuckMutMap<String, i64>,
        deadline: Instant,
    ) -> Result<(), Status> {
        loop {
            let mut all_acked = true;
            for (invocation_id, target_sequence_number) in ack_targets {
                let Some(stream) = self.streams.get(invocation_id).or_else(|| {
                    self.closing
                        .iter()
                        .find(|closing| closing.invocation_id == *invocation_id)
                        .map(|closing| &closing.stream)
                }) else {
                    continue;
                };
                let acked = stream.last_acked_sequence_number();
                if acked >= *target_sequence_number {
                    continue;
                }
                if !stream.can_receive_more_acks() {
                    return Err(Status::unavailable(format!(
                        "BES stream closed before sequence {} was acknowledged for invocation {}",
                        target_sequence_number, invocation_id
                    )));
                }
                // Sequence numbers start at 1, so this stream was never acknowledged, and its
                // server may be one that acknowledges only at EOF.
                if acked == 0 {
                    continue;
                }
                all_acked = false;
            }

            if all_acked {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(Status::deadline_exceeded(
                    "Timed out waiting for BES acknowledgements",
                ));
            }

            tokio::time::sleep(COMMAND_END_CLOSE_POLL_INTERVAL).await;
        }
    }

    fn record_status_failure(&self, status: &Status) {
        match status.code() {
            tonic::Code::InvalidArgument | tonic::Code::FailedPrecondition => {
                self.counters.inc_failures_invalid_request();
            }
            tonic::Code::Unauthenticated | tonic::Code::PermissionDenied => {
                self.counters.inc_failures_unauthorized();
            }
            tonic::Code::ResourceExhausted => {
                self.counters.inc_failures_rate_limited();
            }
            tonic::Code::Unavailable => {
                self.counters.inc_failures_pushed_back();
            }
            tonic::Code::DeadlineExceeded => {
                self.counters.inc_failures_timed_out();
            }
            tonic::Code::Unknown
            | tonic::Code::Internal
            | tonic::Code::DataLoss
            | tonic::Code::Aborted
            | tonic::Code::OutOfRange
            | tonic::Code::Unimplemented => {
                self.counters.inc_failures_internal_error();
            }
            _ => {
                self.counters.inc_failures_unknown();
            }
        }
    }
}

struct StreamState {
    stream_id: StreamId,
    next_sequence_number: i64,
    last_acked_sequence_number: Arc<AtomicI64>,
    sender: Option<mpsc::Sender<PublishBuildToolEventStreamRequest>>,
    ack_task: Option<tokio::task::JoinHandle<Result<(), Status>>>,
    progress: Option<Arc<TransportProgress>>,
    oldest_untaken_handed_at: Option<Instant>,
    project_id: String,
    pending_unacked: VecDeque<PublishBuildToolEventStreamRequest>,
    bazel_converter: BazelEventConverter,
    bazel_artifact_uploader: Option<BazelArtifactUploader>,
    counters: Arc<CounterState>,
    last_sent_sequence_number: i64,
    saw_command_end: bool,
    pending_close: Option<PendingClose>,
    stream_finished_enqueued: bool,
    /// Set while the transport is down. A successful flush clears it.
    failing: Option<StreamFailure>,
    /// The sink gave up on this invocation: events are dropped and nothing reconnects.
    abandoned: bool,
    /// Sent events whose copies were dropped from `pending_unacked` before they were
    /// acknowledged, over the stream's life.
    replay_copies_dropped: u64,
    /// The sequence number of the newest dropped copy. Until the server acknowledges it, a
    /// replay would leave a gap, so a failure abandons the stream instead of retrying.
    newest_dropped_replay_copy: i64,
    /// Where copies past the in-memory bound go. `None` once spilling was refused, so a stream
    /// whose spill filled or failed does not start another that would only fill or fail again.
    spill_target: Option<SpillTarget>,
    spill: Option<ReplaySpill>,
    spill_refused: Option<String>,
}

/// What the HTTP/2 transport has taken from a stream's channel. hyper takes the next event
/// only once the previous one is on the wire, keeping one in hand while it waits for send
/// window (hyper 1.11.1 src/proto/h2/mod.rs:157-186), so an event left untaken means the
/// connection stopped carrying the stream.
struct TransportProgress {
    opened_at: Instant,
    taken_sequence_number: AtomicI64,
    taken_at_millis: AtomicU64,
}

impl TransportProgress {
    fn take(&self, sequence_number: i64) {
        self.taken_sequence_number
            .store(sequence_number, Ordering::Relaxed);
        self.taken_at_millis.store(
            u64::try_from(self.opened_at.elapsed().as_millis()).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
    }

    fn taken_at(&self) -> Instant {
        self.opened_at + Duration::from_millis(self.taken_at_millis.load(Ordering::Relaxed))
    }
}

struct StreamTransport {
    sender: mpsc::Sender<PublishBuildToolEventStreamRequest>,
    ack_task: tokio::task::JoinHandle<Result<(), Status>>,
    progress: Arc<TransportProgress>,
}

struct PendingClose {
    close_after: Instant,
    event_time: Option<Timestamp>,
}

/// A stream half-closed, whose `ack_task` runs until its server ends it.
struct ClosingStream {
    invocation_id: String,
    stream: StreamState,
    deadline: Instant,
    close_timeout: Duration,
}

impl ClosingStream {
    fn ended(&self) -> bool {
        self.stream
            .ack_task
            .as_ref()
            .is_none_or(|task| task.is_finished())
    }

    /// Waits for the server to end the stream, until the deadline. An error carries the
    /// number of events the server did not acknowledge.
    async fn finish(mut self) -> Result<(), (Status, u64)> {
        if let Some(uploader) = self.stream.bazel_artifact_uploader.as_mut() {
            uploader.finish_uploads(self.deadline).await;
        }
        let Some(ack_task) = self.stream.ack_task.as_mut() else {
            return Err((
                Status::unavailable("BES stream was closed before finish acknowledgement"),
                self.stream.unacked_events(),
            ));
        };
        let joined = tokio::time::timeout_at(
            tokio::time::Instant::from_std(self.deadline),
            &mut *ack_task,
        )
        .await;
        // Dropping the handle would leave the task, and the RPC with it, running: the server
        // would keep the stream open.
        ack_task.abort();
        let unacked = self.stream.unacked_events();
        let status = match joined {
            Ok(Ok(Ok(()))) if unacked == 0 => return Ok(()),
            Ok(Ok(Ok(()))) => Status::unavailable(format!(
                "the BES server ended the stream with {unacked} events unacknowledged"
            )),
            Ok(Ok(Err(status))) => status,
            Ok(Err(e)) => Status::internal(e.to_string()),
            Err(_) => Status::deadline_exceeded(format!(
                "Timed out waiting for BES stream acknowledgements after {:?}",
                self.close_timeout
            )),
        };
        Err((status, unacked))
    }
}

struct StreamFailure {
    since: Instant,
    next_attempt_at: Instant,
    attempts: usize,
    last_status: Status,
}

/// The disk the spill files of one sink share, so concurrent streams cannot together pass
/// `[bes] replay_spill_max_bytes`.
struct SpillBudget {
    max_bytes: u64,
    used_bytes: AtomicU64,
}

impl SpillBudget {
    fn try_reserve(&self, bytes: u64) -> bool {
        self.used_bytes
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(bytes)
                    .filter(|total| *total <= self.max_bytes)
            })
            .is_ok()
    }

    fn release(&self, bytes: u64) {
        self.used_bytes.fetch_sub(bytes, Ordering::Relaxed);
    }
}

#[derive(Clone)]
struct SpillTarget {
    dir: PathBuf,
    budget: Arc<SpillBudget>,
}

/// Why a stream stopped spilling. It then lets copies go as a stream without a spill does.
enum SpillRefusal {
    Full { max_bytes: u64 },
    Io(std::io::Error),
}

impl std::fmt::Display for SpillRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Full { max_bytes } => write!(
                f,
                "the replay spill files reached `bes.replay_spill_max_bytes` ({max_bytes} bytes)"
            ),
            Self::Io(e) => write!(f, "the replay spill file failed: {e}"),
        }
    }
}

/// The oldest unacknowledged copies of one stream, older than every copy in `pending_unacked`
/// and contiguous with them, as length-delimited `PublishBuildToolEventStreamRequest`s: the
/// framing Bazel's `--build_event_binary_file` uses. The file goes when the value does, which
/// is when the stream closes, is abandoned, or has every copy in it acknowledged.
struct ReplaySpill {
    path: PathBuf,
    file: std::fs::File,
    bytes: u64,
    first_sequence_number: i64,
    last_sequence_number: i64,
    /// The acknowledged prefix found by the last replay: the copies through this sequence number
    /// end at `acked_offset`, so the next replay starts reading there.
    acked_through: i64,
    acked_offset: u64,
    /// The copies through this sequence number, ending at `sent_offset`, went to the transport.
    /// A flush cut short by a send timeout resumes reading there instead of at `acked_offset`.
    sent_through: i64,
    sent_offset: u64,
    budget: Arc<SpillBudget>,
}

static NEXT_SPILL_FILE: AtomicU64 = AtomicU64::new(0);

impl ReplaySpill {
    fn create(target: &SpillTarget, invocation_id: &str) -> std::io::Result<Self> {
        std::fs::create_dir_all(&target.dir)?;
        // A stream that closed can be followed by a new one for the same invocation, whose file
        // must not be the old one's.
        let path = target.dir.join(format!(
            "{}-{}.bin",
            invocation_id,
            NEXT_SPILL_FILE.fetch_add(1, Ordering::Relaxed)
        ));
        let file = std::fs::File::options()
            .append(true)
            .create_new(true)
            .open(&path)?;
        Ok(Self {
            path,
            file,
            bytes: 0,
            first_sequence_number: 0,
            last_sequence_number: 0,
            acked_through: 0,
            acked_offset: 0,
            sent_through: 0,
            sent_offset: 0,
            budget: target.budget.clone(),
        })
    }

    fn append<'a>(
        &mut self,
        requests: impl Iterator<Item = &'a PublishBuildToolEventStreamRequest>,
    ) -> Result<(), SpillRefusal> {
        let mut encoded = Vec::new();
        let mut first = None;
        let mut last = 0;
        for request in requests {
            request
                .encode_length_delimited(&mut encoded)
                .map_err(|e| SpillRefusal::Io(std::io::Error::other(e)))?;
            let sequence_number = request_sequence_number(request);
            first.get_or_insert(sequence_number);
            last = sequence_number;
        }
        let Some(first) = first else {
            return Ok(());
        };
        let len = encoded.len() as u64;
        if !self.budget.try_reserve(len) {
            return Err(SpillRefusal::Full {
                max_bytes: self.budget.max_bytes,
            });
        }
        // Counted before the write, so a write that fails part way is still released on drop.
        self.bytes += len;
        std::io::Write::write_all(&mut self.file, &encoded).map_err(SpillRefusal::Io)?;
        if self.first_sequence_number == 0 {
            self.first_sequence_number = first;
        }
        self.last_sequence_number = last;
        Ok(())
    }

    fn unacked_len(&self, acked: i64) -> u64 {
        u64::try_from(self.last_sequence_number - acked.max(self.first_sequence_number - 1))
            .unwrap_or(0)
    }

    /// Reads from the furthest point before which every copy was sent on the current transport.
    /// A new transport sends again from the first unacknowledged copy (`attach_transport`), so a
    /// `sent_through` past `last_sent_sequence_number` belongs to an old one and is ignored.
    fn reader(&self, last_sent_sequence_number: i64) -> std::io::Result<SpillReader> {
        let offset = if self.sent_through > self.acked_through
            && self.sent_through <= last_sent_sequence_number
        {
            self.sent_offset
        } else {
            self.acked_offset
        };
        let mut file = std::fs::File::open(&self.path)?;
        std::io::Seek::seek(&mut file, std::io::SeekFrom::Start(offset))?;
        Ok(SpillReader {
            reader: std::io::BufReader::new(file),
            offset,
        })
    }
}

impl Drop for ReplaySpill {
    fn drop(&mut self) {
        self.budget.release(self.bytes);
        if let Err(e) = std::fs::remove_file(&self.path) {
            tracing::warn!(
                "BES sink: could not remove the replay spill file {}: {}",
                self.path.display(),
                e
            );
        }
    }
}

struct SpillReader {
    reader: std::io::BufReader<std::fs::File>,
    offset: u64,
}

impl SpillReader {
    fn next(&mut self) -> std::io::Result<Option<(PublishBuildToolEventStreamRequest, u64)>> {
        let mut len: u64 = 0;
        let mut header_len = 0;
        loop {
            let mut byte = [0u8; 1];
            if self.reader.read(&mut byte)? == 0 {
                if header_len == 0 {
                    return Ok(None);
                }
                return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof));
            }
            if header_len == 10 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "length prefix is not a varint",
                ));
            }
            len |= u64::from(byte[0] & 0x7f) << (7 * header_len);
            header_len += 1;
            if byte[0] & 0x80 == 0 {
                break;
            }
        }
        let mut encoded = vec![0u8; usize::try_from(len).map_err(std::io::Error::other)?];
        self.reader.read_exact(&mut encoded)?;
        let request = PublishBuildToolEventStreamRequest::decode(encoded.as_slice())
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        self.offset += header_len + len;
        Ok(Some((request, self.offset)))
    }
}

impl StreamState {
    fn new(
        parsed: &ParsedMessage,
        build_metadata: &[(String, String)],
        bazel_artifact_upload_config: Option<BazelArtifactUploadConfig>,
        upload_successful_action_events: bool,
        counters: Arc<CounterState>,
        spill_target: Option<SpillTarget>,
    ) -> Self {
        Self {
            stream_id: StreamId {
                build_id: parsed.build_id.clone(),
                invocation_id: parsed.invocation_id.clone(),
                component: stream_id::BuildComponent::Tool as i32,
            },
            next_sequence_number: 1,
            last_acked_sequence_number: Arc::new(AtomicI64::new(0)),
            sender: None,
            ack_task: None,
            progress: None,
            oldest_untaken_handed_at: None,
            project_id: parsed.project_id.clone(),
            pending_unacked: VecDeque::new(),
            bazel_converter: BazelEventConverter::new_with_options(
                build_metadata.iter().cloned(),
                upload_successful_action_events,
            ),
            bazel_artifact_uploader: bazel_artifact_upload_config
                .map(|config| BazelArtifactUploader::new(config, counters.clone())),
            counters,
            last_sent_sequence_number: 0,
            saw_command_end: false,
            pending_close: None,
            stream_finished_enqueued: false,
            failing: None,
            abandoned: false,
            replay_copies_dropped: 0,
            newest_dropped_replay_copy: 0,
            spill_target,
            spill: None,
            spill_refused: None,
        }
    }

    /// How long until the stream may be retried, or `None` when it may be flushed now.
    fn backoff_remaining(&self, now: Instant) -> Option<Duration> {
        self.failing
            .as_ref()
            .and_then(|failing| failing.next_attempt_at.checked_duration_since(now))
            .filter(|remaining| !remaining.is_zero())
    }

    async fn enqueue_event(
        &mut self,
        parsed: &ParsedMessage,
        event_format: BesEventFormat,
    ) -> Option<i64> {
        match event_format {
            BesEventFormat::Buck => Some(self.enqueue_raw_event(BuildEvent {
                event_time: parsed.event_time,
                event: Some(build_event::Event::ExperimentalBuildToolEvent(Any {
                    type_url: BUCK2_EVENT_TYPE_URL.to_owned(),
                    value: parsed.payload.clone(),
                })),
            })),
            BesEventFormat::Bazel => {
                if let Some(uploader) = self.bazel_artifact_uploader.as_mut() {
                    uploader.observe_buck_event(&parsed.buck_event);
                }
                let started = Instant::now();
                let events = self
                    .bazel_converter
                    .convert(self.next_sequence_number, &parsed.buck_event);
                CounterState::add_elapsed(&self.counters.worker_convert_us, started);
                if let Some(uploader) = self.bazel_artifact_uploader.as_mut() {
                    uploader.observe_bazel_events(&events);
                }
                let mut last_sequence_number = None;
                for mut event in events {
                    if let Some(uploader) = self.bazel_artifact_uploader.as_mut() {
                        let started = Instant::now();
                        uploader.upload_event_files(&mut event).await;
                        CounterState::add_elapsed(&self.counters.worker_upload_us, started);
                    }
                    last_sequence_number = Some(self.enqueue_raw_event(BuildEvent {
                        event_time: parsed.event_time,
                        event: Some(build_event::Event::BazelEvent(encode_bep_event(&event))),
                    }));
                }
                last_sequence_number
            }
        }
    }

    fn enqueue_raw_event(&mut self, event: BuildEvent) -> i64 {
        let seq = self.next_sequence_number;
        self.next_sequence_number += 1;

        let mut request = PublishBuildToolEventStreamRequest {
            ordered_build_event: Some(OrderedBuildEvent {
                stream_id: Some(self.stream_id.clone()),
                sequence_number: seq,
                event: Some(event),
            }),
            notification_keywords: Vec::new(),
            project_id: self.project_id.clone(),
            check_preceding_lifecycle_events_present: false,
        };
        if seq == 1 {
            request
                .notification_keywords
                .push("source=buck2".to_owned());
        }
        self.pending_unacked.push_back(request);
        seq
    }

    fn transport_needs_reopen(&self) -> bool {
        match (&self.sender, &self.ack_task) {
            (Some(_), Some(task)) => task.is_finished(),
            _ => true,
        }
    }

    fn attach_transport(&mut self, transport: StreamTransport) {
        self.counters
            .worker_transport_opens
            .fetch_add(1, Ordering::Relaxed);
        self.sender = Some(transport.sender);
        self.ack_task = Some(transport.ack_task);
        self.progress = Some(transport.progress);
        self.oldest_untaken_handed_at = None;
        self.prune_acked_requests();
        self.last_sent_sequence_number = self.last_acked_sequence_number();
    }

    fn has_unsent_events(&self) -> bool {
        self.pending_unacked
            .back()
            .map(request_sequence_number)
            .or(self.spill.as_ref().map(|spill| spill.last_sequence_number))
            .is_some_and(|newest| newest > self.last_sent_sequence_number)
    }

    fn transport_stalled(&self, now: Instant, bound: Duration) -> bool {
        let (Some(progress), Some(oldest_untaken_handed_at)) =
            (&self.progress, self.oldest_untaken_handed_at)
        else {
            return false;
        };
        if progress.taken_sequence_number.load(Ordering::Relaxed) >= self.last_sent_sequence_number
        {
            return false;
        }
        now.duration_since(oldest_untaken_handed_at.max(progress.taken_at())) >= bound
    }

    fn discard_transport(&mut self) {
        self.progress = None;
        self.oldest_untaken_handed_at = None;
        drop(self.sender.take());
        if let Some(ack_task) = self.ack_task.take() {
            if !ack_task.is_finished() {
                ack_task.abort();
            }
        }
    }

    async fn flush_pending(&mut self, send_timeout: Duration) -> Result<(), Status> {
        self.prune_acked_requests();
        let sender = match self.sender.clone() {
            Some(sender) => sender,
            None => {
                if let Some(status) = self.finished_ack_task_status().await {
                    return Err(status);
                }
                return Err(Status::unavailable("BES stream was not open"));
            }
        };

        self.replay_spill(&sender, send_timeout).await?;
        // `pending_unacked` is in sequence order and holds every copy until it is acknowledged,
        // which BuildBuddy does only at the end of the stream, so a scan of it on every flush
        // costs the square of the stream's length. The unsent copies are its tail.
        let first_unsent = self.pending_unacked.partition_point(|request| {
            request_sequence_number(request) <= self.last_sent_sequence_number
        });
        for index in first_unsent..self.pending_unacked.len() {
            let request = self.pending_unacked[index].clone();
            self.hand_to_transport(&sender, request, send_timeout)
                .await?;
        }
        Ok(())
    }

    async fn hand_to_transport(
        &mut self,
        sender: &mpsc::Sender<PublishBuildToolEventStreamRequest>,
        request: PublishBuildToolEventStreamRequest,
        send_timeout: Duration,
    ) -> Result<(), Status> {
        let sequence_number = request_sequence_number(&request);
        let caught_up = self.progress.as_ref().is_none_or(|progress| {
            progress.taken_sequence_number.load(Ordering::Relaxed) >= self.last_sent_sequence_number
        });
        if caught_up || self.oldest_untaken_handed_at.is_none() {
            self.oldest_untaken_handed_at = Some(Instant::now());
        }
        // A server that stays connected but stops reading fills the channel; without a
        // bound the worker thread would wait here for the rest of the daemon's life.
        let started = Instant::now();
        let sent = tokio::time::timeout(send_timeout, sender.send(request)).await;
        CounterState::add_elapsed(&self.counters.worker_send_wait_us, started);
        match sent {
            Ok(Ok(())) => {}
            Ok(Err(_)) => {
                if let Some(status) = self.finished_ack_task_status().await {
                    return Err(status);
                }
                return Err(Status::unavailable("BES stream was closed"));
            }
            Err(_) => {
                return Err(Status::deadline_exceeded(format!(
                    "BES stream accepted no event for {:?}",
                    send_timeout
                )));
            }
        }
        self.last_sent_sequence_number = sequence_number;
        Ok(())
    }

    /// Sends the spilled copies the transport has not had, read from disk in sequence order,
    /// ahead of the ones in memory, which all come after them. A copy that cannot be read
    /// leaves a gap, so the stream then fails as one whose copies were let go.
    async fn replay_spill(
        &mut self,
        sender: &mpsc::Sender<PublishBuildToolEventStreamRequest>,
        send_timeout: Duration,
    ) -> Result<(), Status> {
        let Some(spill) = &self.spill else {
            return Ok(());
        };
        let last_spilled = spill.last_sequence_number;
        if last_spilled <= self.last_sent_sequence_number {
            return Ok(());
        }
        let mut reader = match spill.reader(self.last_sent_sequence_number) {
            Ok(reader) => reader,
            Err(e) => return Err(self.lose_spill(SpillRefusal::Io(e))),
        };
        while self.last_sent_sequence_number < last_spilled {
            let (request, end_offset) = match reader.next() {
                Ok(Some(next)) => next,
                Ok(None) => {
                    return Err(self.lose_spill(SpillRefusal::Io(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        format!("the file ends before sequence number {last_spilled}"),
                    ))));
                }
                Err(e) => return Err(self.lose_spill(SpillRefusal::Io(e))),
            };
            let sequence_number = request_sequence_number(&request);
            if sequence_number <= self.last_acked_sequence_number() {
                if let Some(spill) = &mut self.spill {
                    spill.acked_through = sequence_number;
                    spill.acked_offset = end_offset;
                }
                continue;
            }
            if sequence_number <= self.last_sent_sequence_number {
                continue;
            }
            if sequence_number != self.last_sent_sequence_number + 1 {
                return Err(self.lose_spill(SpillRefusal::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "sequence number {sequence_number} follows {}",
                        self.last_sent_sequence_number
                    ),
                ))));
            }
            self.hand_to_transport(sender, request, send_timeout)
                .await?;
            if let Some(spill) = &mut self.spill {
                spill.sent_through = sequence_number;
                spill.sent_offset = end_offset;
            }
        }
        Ok(())
    }

    /// Moves the oldest copies past `max` from `pending_unacked` to the spill file. Spilled
    /// copies need not have been sent: the next flush sends them from the file.
    fn spill_oldest_replay_copies(&mut self, max: usize) -> Option<Result<(), SpillRefusal>> {
        let excess = self.pending_unacked.len().saturating_sub(max);
        if excess == 0 {
            return Some(Ok(()));
        }
        let target = self.spill_target.as_ref()?;
        if self.spill.is_none() {
            match ReplaySpill::create(target, &self.stream_id.invocation_id) {
                Ok(spill) => self.spill = Some(spill),
                Err(e) => return Some(Err(SpillRefusal::Io(e))),
            }
        }
        let spill = self.spill.as_mut().expect("spill was created");
        if let Err(refusal) = spill.append(self.pending_unacked.iter().take(excess)) {
            return Some(Err(refusal));
        }
        self.pending_unacked.drain(..excess);
        Some(Ok(()))
    }

    /// Stops spilling for good and deletes the file. Its copies count as copies let go, and
    /// the stream lives on as one without a spill only if the server has had every one of them.
    fn give_up_spill(&mut self, refusal: SpillRefusal) -> bool {
        let reason = refusal.to_string();
        self.spill_target = None;
        let lived_on = match self.spill.take() {
            None => true,
            Some(spill) => {
                let acked = self.last_acked_sequence_number();
                self.replay_copies_dropped += spill.unacked_len(acked);
                if spill.last_sequence_number > acked {
                    self.newest_dropped_replay_copy = self
                        .newest_dropped_replay_copy
                        .max(spill.last_sequence_number);
                }
                spill.last_sequence_number <= self.last_sent_sequence_number
            }
        };
        tracing::warn!(
            "BES sink: the stream of invocation {} stops spilling replay copies to disk: {}; it lets the oldest copies go, as it would without a spill, and cannot be replayed until the server acknowledges past them",
            self.stream_id.invocation_id,
            reason,
        );
        self.spill_refused = Some(reason);
        lived_on
    }

    fn lose_spill(&mut self, refusal: SpillRefusal) -> Status {
        let status = Status::data_loss(refusal.to_string());
        self.give_up_spill(refusal);
        status
    }

    /// Drops the oldest entries of `pending_unacked` down to `max`, provided they were all sent:
    /// a server that acknowledges at the end still acknowledges their sequence numbers. Returns
    /// false, dropping nothing, when the excess includes events never sent.
    fn drop_oldest_replay_copies(&mut self, max: usize) -> bool {
        let excess = self.pending_unacked.len().saturating_sub(max);
        if excess == 0 {
            return true;
        }
        // `pending_unacked` is in sequence order, so the newest entry to drop decides.
        let newest_dropped = request_sequence_number(&self.pending_unacked[excess - 1]);
        if newest_dropped > self.last_sent_sequence_number {
            return false;
        }
        self.pending_unacked.drain(..excess);
        self.replay_copies_dropped += excess as u64;
        self.newest_dropped_replay_copy = newest_dropped;
        true
    }

    /// Whether a replay from the first unacknowledged event would need a copy that is gone.
    fn replay_has_gap(&self) -> bool {
        self.last_acked_sequence_number() < self.newest_dropped_replay_copy
    }

    fn prune_acked_requests(&mut self) {
        let acked = self.last_acked_sequence_number();
        while self
            .pending_unacked
            .front()
            .is_some_and(|request| request_sequence_number(request) <= acked)
        {
            self.pending_unacked.pop_front();
        }
        if self.last_sent_sequence_number < acked {
            self.last_sent_sequence_number = acked;
        }
        if self
            .spill
            .as_ref()
            .is_some_and(|spill| spill.last_sequence_number <= acked)
        {
            self.spill = None;
        }
    }

    fn can_receive_more_acks(&self) -> bool {
        self.ack_task
            .as_ref()
            .is_some_and(|task| !task.is_finished())
    }

    fn last_acked_sequence_number(&self) -> i64 {
        self.last_acked_sequence_number.load(Ordering::Relaxed)
    }

    fn unacked_events(&self) -> u64 {
        u64::try_from(self.next_sequence_number - 1 - self.last_acked_sequence_number())
            .unwrap_or(0)
    }

    async fn finished_ack_task_status(&mut self) -> Option<Status> {
        let task = self.ack_task.as_ref()?;
        if !task.is_finished() {
            return None;
        }
        drop(self.sender.take());
        let task = self.ack_task.take()?;
        match task.await {
            Ok(Ok(())) => Some(Status::unavailable("BES stream closed")),
            Ok(Err(status)) => Some(status),
            Err(e) => Some(Status::internal(e.to_string())),
        }
    }
}

#[cfg(test)]
thread_local! {
    static SEQUENCE_NUMBER_READS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

fn request_sequence_number(request: &PublishBuildToolEventStreamRequest) -> i64 {
    #[cfg(test)]
    SEQUENCE_NUMBER_READS.with(|reads| reads.set(reads.get() + 1));
    request
        .ordered_build_event
        .as_ref()
        .map_or(0, |ordered| ordered.sequence_number)
}

struct ParsedMessage {
    build_id: String,
    invocation_id: String,
    project_id: String,
    event_time: Option<Timestamp>,
    buck_event: buck2_data::BuckEvent,
    payload: Vec<u8>,
    payload_size: usize,
    is_command_end: bool,
    is_invocation_record: bool,
    /// Sent by the daemon's own dispatcher under the nil trace ID, outside any command.
    is_daemon_scoped: bool,
}

impl ParsedMessage {
    // Normalize invocation IDs at parse time so every downstream path uses the
    // same stable key. This avoids random remapping and keeps stream routing
    // deterministic when trace IDs are malformed.
    //
    // For missing IDs, we intentionally generate a random UUID so emergency
    // standalone events don't collapse into a shared synthetic stream key.
    fn from_message(message: &Message) -> Result<Self, ()> {
        let event = buck2_data::BuckEvent::decode(message.message.as_slice()).map_err(|_| ())?;
        let event_id = if !event.trace_id.is_empty() {
            normalize_invocation_id(&event.trace_id)
        } else if let Some(message_key) = message.message_key {
            normalize_invocation_id(&message_key.to_string())
        } else {
            uuid::Uuid::new_v4().to_string()
        };

        let event_time = event.timestamp;
        let is_command_end = is_command_end(&event);
        let is_invocation_record = is_invocation_record(&event);
        let is_daemon_scoped =
            uuid::Uuid::parse_str(&event.trace_id).is_ok_and(|trace_id| trace_id.is_nil());

        Ok(Self {
            build_id: event_id.clone(),
            invocation_id: event_id,
            project_id: message.category.clone(),
            event_time,
            buck_event: event,
            payload_size: message.message.len(),
            payload: message.message.clone(),
            is_command_end,
            is_invocation_record,
            is_daemon_scoped,
        })
    }
}

fn update_max_sequence_number(slot: &AtomicI64, value: i64) {
    let mut current = slot.load(Ordering::Relaxed);
    while value > current {
        match slot.compare_exchange(current, value, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return,
            Err(actual) => current = actual,
        }
    }
}

fn backoff_for(initial_backoff: &Duration, attempt: usize) -> Duration {
    let capped = attempt.min(8);
    let multiplier = 1u32 << capped;
    initial_backoff
        .checked_mul(multiplier)
        .unwrap_or(*initial_backoff)
}

fn close_ack_timeout(grpc_timeout: Duration) -> Duration {
    let multiplied = grpc_timeout
        .checked_mul(CLOSE_ACK_TIMEOUT_MULTIPLIER)
        .unwrap_or(grpc_timeout);
    if multiplied < MIN_CLOSE_ACK_TIMEOUT {
        MIN_CLOSE_ACK_TIMEOUT
    } else {
        multiplied
    }
}

// The BES stream ID expects UUID-shaped IDs. We preserve valid UUIDs
// and map malformed IDs deterministically so the same malformed input always
// routes to the same stream.
fn normalize_invocation_id(invocation_id: &str) -> String {
    if let Ok(invocation_id) = uuid::Uuid::parse_str(invocation_id) {
        invocation_id.to_string()
    } else {
        deterministic_uuid_from(invocation_id).to_string()
    }
}

fn deterministic_uuid_from(input: &str) -> uuid::Uuid {
    // FNV-1a 128-bit. Good enough for stable buck2-internal ID normalization
    // without pulling in an additional hash dependency.
    const FNV_OFFSET_BASIS: u128 = 0x6c62272e07bb014262b821756295c58d;
    const FNV_PRIME: u128 = 0x0000000001000000000000000000013B;

    let mut hash = FNV_OFFSET_BASIS;
    for b in input.bytes() {
        hash ^= u128::from(b);
        hash = hash.wrapping_mul(FNV_PRIME);
    }

    let mut bytes = hash.to_be_bytes();
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    uuid::Uuid::from_bytes(bytes)
}

fn is_command_end(event: &buck2_data::BuckEvent) -> bool {
    match &event.data {
        Some(buck_event::Data::SpanEnd(span_end)) => {
            matches!(span_end.data, Some(span_end_event::Data::Command(_)))
        }
        _ => false,
    }
}

fn is_invocation_record(event: &buck2_data::BuckEvent) -> bool {
    match &event.data {
        Some(buck_event::Data::Record(record)) => {
            matches!(record.data, Some(record_event::Data::InvocationRecord(_)))
        }
        _ => false,
    }
}

/// True when no new attempt of a stream can succeed: the server refused this client
/// (UNAUTHENTICATED, a proxy's HTTP 401, or PERMISSION_DENIED), or rejected the stream's own
/// requests (INVALID_ARGUMENT). Bazel retries neither PERMISSION_DENIED nor INVALID_ARGUMENT
/// (NON_RETRYABLE_STATUS_CODES in its BuildEventServiceGrpcClient.java).
fn status_ends_stream_for_good(status: &Status) -> bool {
    status_rejects_credentials(status)
        || matches!(
            status.code(),
            tonic::Code::PermissionDenied | tonic::Code::InvalidArgument
        )
}

fn map_transport_error(err: tonic::transport::Error) -> Status {
    Status::unavailable(err.to_string())
}

/// The configured headers, as metadata on `request`.
fn attach_headers<T>(
    request: &mut tonic::Request<T>,
    headers: &[(String, String)],
) -> Result<(), Status> {
    let metadata = request.metadata_mut();
    for (header_key, header_value) in headers {
        let metadata_key = MetadataKey::from_bytes(header_key.as_bytes())
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
        let metadata_value = MetadataValue::try_from(header_value.as_str())
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
        metadata.insert(metadata_key, metadata_value);
    }
    Ok(())
}

fn endpoint_for(
    uri: &str,
    connect_timeout: Duration,
    tls: &BesTls,
    channel: &BesChannelSettings,
) -> Result<Endpoint, Status> {
    let mut endpoint = channel.apply(
        Endpoint::from_shared(uri.to_owned())
            .map_err(|e| Status::internal(e.to_string()))?
            .connect_timeout(connect_timeout),
    );
    if uri
        .split_once("://")
        .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("https"))
    {
        let mut tls_config = match &tls.ca_certs {
            Some(path) => {
                ClientTlsConfig::new().ca_certificate(Certificate::from_pem(read_pem(path)?))
            }
            None => ClientTlsConfig::new().with_enabled_roots(),
        };
        if let Some(path) = &tls.client_cert {
            // One file holds the certificate chain and the key, as for the remote execution
            // client's `tls_client_cert`.
            let pem = read_pem(path)?;
            tls_config = tls_config.identity(Identity::from_pem(&pem, &pem));
        }
        endpoint = endpoint
            .tls_config(tls_config)
            .map_err(|e| Status::internal(e.to_string()))?;
    }
    Ok(endpoint)
}

/// Tonic hands `connect_timeout` to the TCP connector alone (tonic 0.14.6
/// src/transport/channel/endpoint.rs:547), so a peer that accepts the connection and then says
/// nothing holds the TLS handshake for as long as TCP stays up. The whole connection gets the
/// same bound here.
async fn connect_within(endpoint: &Endpoint, timeout: Duration) -> Result<Channel, Status> {
    match tokio::time::timeout(timeout, endpoint.connect()).await {
        Ok(connected) => connected.map_err(map_transport_error),
        Err(_) => {
            tracing::warn!(
                "BES sink: no connection to {} within {:?}",
                endpoint.uri(),
                timeout
            );
            Err(Status::deadline_exceeded(format!(
                "No connection to {} within {:?}",
                endpoint.uri(),
                timeout
            )))
        }
    }
}

fn read_pem(path: &str) -> Result<Vec<u8>, Status> {
    let mut env = |name: &str| std::env::var(name).ok();
    let path = crate::env::expand_bes_config_env_vars_with(path, &mut env);
    std::fs::read(&path).map_err(|e| Status::internal(format!("reading `{path}`: {e}")))
}

fn bes_backend(configured_endpoint: Option<&str>) -> buck2_error::Result<String> {
    let endpoint = configured_endpoint
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            buck2_error::buck2_error!(
                ErrorTag::Input,
                "BES backend is not configured (set `[bes] backend`)"
            )
        })?;

    let (scheme, target) = endpoint.split_once("://").ok_or_else(|| {
        buck2_error::buck2_error!(
            ErrorTag::Input,
            "Invalid BES backend `{}` (expected `grpc://HOST[:PORT]` or `grpcs://HOST[:PORT]`)",
            endpoint
        )
    })?;

    let target = target.trim();
    if target.is_empty() {
        return Err(buck2_error::buck2_error!(
            ErrorTag::Input,
            "Invalid BES backend `{}` (missing target host)",
            endpoint
        ));
    }

    if scheme.eq_ignore_ascii_case("grpc") {
        Ok(format!("http://{target}"))
    } else if scheme.eq_ignore_ascii_case("grpcs") {
        Ok(format!("https://{target}"))
    } else {
        Err(buck2_error::buck2_error!(
            ErrorTag::Input,
            "Invalid BES backend `{}` (expected scheme `grpc://` or `grpcs://`)",
            endpoint
        ))
    }
}

/// Lower-case hex of a digest. The `digest` crate's output arrays no longer implement `LowerHex`.
fn lower_hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

/// True when `status` says the server rejected the request's credentials: UNAUTHENTICATED,
/// or the INTERNAL/UNKNOWN status tonic reports for a proxy's HTTP 401.
fn status_rejects_credentials(status: &Status) -> bool {
    match status.code() {
        tonic::Code::Unauthenticated => true,
        tonic::Code::Internal | tonic::Code::Unknown => status
            .message()
            .contains("while receiving response with status: 401"),
        _ => false,
    }
}

#[cfg(test)]
mod tests;
