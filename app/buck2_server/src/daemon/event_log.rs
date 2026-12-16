/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! The event log of a command, written by the daemon for a client that asks it to and then
//! writes none itself.
//!
//! It holds every event of the command, which a log the client writes does not when the
//! daemon sends the client only some of them. It is where the client's would be.

use std::mem;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::SystemTime;

use async_trait::async_trait;
use buck2_cli_proto::ClientContext;
use buck2_cli_proto::DaemonEventLogRequest;
use buck2_common::argv::Argv;
use buck2_common::argv::ExpandedArgv;
use buck2_common::invocation_paths::TenantPaths;
use buck2_core::error::SoftErrorContext;
use buck2_core::error::with_soft_error_context;
use buck2_core::soft_error;
use buck2_error::BuckErrorOptionContext;
use buck2_error::buck2_error;
use buck2_event_log::write::EventLogFiles;
use buck2_event_log::write::WriteEventLog;
use buck2_events::BuckEvent;
use buck2_events::Event;
use buck2_events::EventSink;
use buck2_fs::paths::abs_norm_path::AbsNormPathBuf;
use buck2_fs::paths::abs_path::AbsPathBuf;
use buck2_fs::paths::forward_rel_path::ForwardRelativePath;
use buck2_fs::working_dir::AbsWorkingDir;
use buck2_settings::InvocationBuckSettings;
use buck2_wrapper_common::invocation_id::TraceId;
use dupe::Dupe;
use prost::Message;
use prost::encoding::encode_varint;
use prost::encoding::encoded_len_varint;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::oneshot;
use tokio::sync::watch;

/// How often the events written so far are flushed to the log, as the client does for its own.
const FLUSH_INTERVAL: Duration = Duration::from_millis(100);

/// How many bytes of events, as the log encodes them, wait to be written before the daemon
/// reports it. The queue has no bound: this is the memory a command's log takes from the
/// daemon when the writer falls behind.
const LARGE_QUEUE_BYTES: usize = 256 << 20;

/// How long a command's result waits for the log to be flushed, so that it can say how big
/// the log is. A writer that is further behind than this does not hold the result.
const RESULT_FLUSH_WAIT: Duration = Duration::from_secs(1);

/// What waits to be written.
enum Queued {
    /// An event, encoded as the log holds it. The thread that sends an event encodes it:
    /// the one task that writes a log then only has to compress it.
    Event(Vec<u8>),
    /// The command's result, which ends the log.
    Result(Box<buck2_cli_proto::CommandResult>),
    /// A request to flush the log once what was queued before this is written. It is
    /// answered when that is done.
    Flush(oneshot::Sender<()>),
}

impl Queued {
    /// What is queued for `event`. An event log does not hold a partial result.
    fn new(event: &Event) -> Option<Self> {
        match event {
            Event::Buck(event) => Some(Self::Event(encode_record(event.event()))),
            Event::CommandResult(result) => Some(Self::Result(result.clone())),
            Event::PartialResult(..) => None,
        }
    }

    /// How many bytes this counts for in the queue.
    fn bytes(&self) -> usize {
        match self {
            Self::Event(record) => record.len(),
            Self::Result(..) | Self::Flush(..) => 0,
        }
    }
}

/// `event` as a protobuf event log holds it: a length-delimited `CommandProgress` whose
/// `event` it is.
fn encode_record(event: &buck2_data::BuckEvent) -> Vec<u8> {
    let event_len = event.encoded_len();
    let progress_len = 1 + encoded_len_varint(event_len as u64) + event_len;
    let mut record = Vec::with_capacity(encoded_len_varint(progress_len as u64) + progress_len);
    encode_varint(progress_len as u64, &mut record);
    // Field 1 of `CommandProgress`, which is `event`, with a length.
    record.push(0x0a);
    encode_varint(event_len as u64, &mut record);
    event.encode_raw(&mut record);
    record
}

/// The event logs that the daemon is writing.
static ACTIVE_LOGS: LazyLock<watch::Sender<ActiveLogs>> =
    LazyLock::new(|| watch::Sender::new(ActiveLogs::default()));

#[derive(Default)]
struct ActiveLogs {
    logs: Vec<TraceId>,
    /// Why the daemon is shutting down, once it is.
    shutdown: Option<buck2_data::DaemonShutdown>,
}

/// Lists an event log among those that the daemon is writing, until this is dropped.
struct ActiveLog(TraceId);

impl ActiveLog {
    fn new(trace_id: &TraceId) -> Self {
        ACTIVE_LOGS.send_modify(|active| active.logs.push(trace_id.dupe()));
        Self(trace_id.dupe())
    }
}

impl Drop for ActiveLog {
    fn drop(&mut self) {
        ACTIVE_LOGS.send_modify(|active| {
            // One entry: commands can have the same trace id, and each has its own log.
            if let Some(i) = active.logs.iter().position(|log| *log == self.0) {
                active.logs.swap_remove(i);
            }
        });
    }
}

/// Has every event log that the daemon writes say that the daemon is shutting down, and why:
/// those it is writing, and those it starts to write from now on. The client is otherwise
/// told outside the command's events. From then on a writer flushes what it writes at once:
/// a daemon that is shutting down may be killed before it ends a log.
///
/// A writer learns of this when it next writes to its log or flushes it, and not through
/// its queue: it writes this ahead of what is queued, as the client is told ahead of the
/// events on their way to it.
pub(crate) fn shutting_down(shutdown: &buck2_data::DaemonShutdown) {
    ACTIVE_LOGS.send_modify(|active| {
        // A daemon says that it is shutting down more than once. The first reason stands.
        active.shutdown.get_or_insert_with(|| shutdown.clone());
    });
}

/// Waits for the event logs that the daemon is writing to be ended, though not past
/// `deadline`. A log is ended after its command's result is sent, so a daemon whose commands
/// are over may still be writing their logs.
pub(crate) async fn end_logs(deadline: tokio::time::Instant) {
    let mut logs = ACTIVE_LOGS.subscribe();
    let ended = logs.wait_for(|active| active.logs.is_empty());
    let _ignored = tokio::time::timeout_at(deadline, ended).await;
}

/// What the two ends of the queue of events to write share.
struct Queue {
    /// How many bytes of events are queued and not written yet.
    queued_bytes: AtomicUsize,
    /// The most that `queued_bytes` has been.
    peak_queued_bytes: AtomicUsize,
    /// How many bytes of the log, compressed, are in its file.
    written_bytes: Arc<AtomicU64>,
}

/// Gives a command's events to the task that writes them to the daemon's event log.
pub(crate) struct DaemonEventLogSender {
    events: UnboundedSender<Queued>,
    queue: Arc<Queue>,
}

/// The events of a command that are to be written to the daemon's event log.
pub(crate) struct DaemonEventLogEvents {
    events: UnboundedReceiver<Queued>,
    queue: Arc<Queue>,
    /// The writer reports it once more than this many bytes have waited to be written.
    large_queue_bytes: usize,
    /// When the queue was made, which is before the command's first event. It is the start
    /// time in the log's header.
    started: SystemTime,
    /// The soft error policy of the command. What goes wrong with the log is reported under
    /// it, so that the report goes to the command and counts towards the command's limit:
    /// the task that writes the log is not one of the command's.
    soft_errors: Arc<SoftErrorContext>,
}

/// Has the task that writes a command's event log flush it.
pub(crate) struct DaemonEventLogFlusher {
    events: UnboundedSender<Queued>,
}

impl DaemonEventLogFlusher {
    /// Has the writer write what is queued and flush the log, and waits for that, though no
    /// longer than `RESULT_FLUSH_WAIT`. A command does this before it sends its result, which
    /// says how much of the log is in its file.
    pub(crate) async fn flush(&self) {
        let (flushed, wait) = oneshot::channel();
        if self.events.send(Queued::Flush(flushed)).is_ok() {
            let _ignored = tokio::time::timeout(RESULT_FLUSH_WAIT, wait).await;
        }
    }
}

pub(crate) fn daemon_event_log(
    soft_errors: Arc<SoftErrorContext>,
) -> (DaemonEventLogSender, DaemonEventLogEvents) {
    queue(LARGE_QUEUE_BYTES, soft_errors)
}

fn queue(
    large_queue_bytes: usize,
    soft_errors: Arc<SoftErrorContext>,
) -> (DaemonEventLogSender, DaemonEventLogEvents) {
    let (send, recv) = tokio::sync::mpsc::unbounded_channel();
    let queue = Arc::new(Queue {
        queued_bytes: AtomicUsize::new(0),
        peak_queued_bytes: AtomicUsize::new(0),
        written_bytes: Arc::new(AtomicU64::new(0)),
    });
    (
        DaemonEventLogSender {
            events: send,
            queue: queue.dupe(),
        },
        DaemonEventLogEvents {
            events: recv,
            queue,
            large_queue_bytes,
            started: SystemTime::now(),
            soft_errors,
        },
    )
}

impl DaemonEventLogSender {
    /// A sink that sends every event to `sink`, and queues a copy of those that an event log
    /// holds.
    pub(crate) fn tee(self, sink: Arc<dyn EventSink>) -> DaemonEventLogSink {
        DaemonEventLogSink { sender: self, sink }
    }

    pub(crate) fn flusher(&self) -> DaemonEventLogFlusher {
        DaemonEventLogFlusher {
            events: self.events.clone(),
        }
    }

    /// Queues a copy of `event`. The command's result is first told how much of the log is
    /// in its file by now and the most that has waited to be written to it, which is how
    /// the client learns them of a log it does not write.
    fn send(&self, event: &mut Event) {
        if let Event::CommandResult(result) = event {
            result.event_log_size_bytes = Some(self.queue.written_bytes.load(Ordering::Relaxed));
            result.event_log_peak_queued_bytes =
                Some(self.queue.peak_queued_bytes.load(Ordering::Relaxed) as u64);
        }
        // The log ends at the command's result, and events can follow it.
        if self.events.is_closed() {
            return;
        }
        let Some(queued) = Queued::new(event) else {
            return;
        };
        let bytes = queued.bytes();
        let queued_bytes = self.queue.queued_bytes.fetch_add(bytes, Ordering::Relaxed) + bytes;
        self.queue
            .peak_queued_bytes
            .fetch_max(queued_bytes, Ordering::Relaxed);
        let _ignored = self.events.send(queued);
    }
}

pub(crate) struct DaemonEventLogSink {
    sender: DaemonEventLogSender,
    sink: Arc<dyn EventSink>,
}

#[async_trait]
impl EventSink for DaemonEventLogSink {
    fn send(&self, mut event: Event) {
        self.sender.send(&mut event);
        self.sink.send(event);
    }

    async fn send_now(&self, mut event: Event) {
        self.sender.send(&mut event);
        self.sink.send_now(event).await;
    }
}

impl DaemonEventLogEvents {
    /// Opens the command's event log under the tenant's output directory, and the copies of
    /// it that `request` asks for, and starts writing the events to them. Returns the event
    /// that tells the client where the log is.
    ///
    /// A command that asks for copies fails if one of the files cannot be opened. A command
    /// that does not runs without an event log, which is `None`.
    pub(crate) async fn write(
        self,
        client_ctx: &ClientContext,
        request: &DaemonEventLogRequest,
        paths: &TenantPaths,
    ) -> buck2_error::Result<Option<buck2_data::DaemonEventLog>> {
        let soft_errors = self.soft_errors.dupe();
        let has_copies = request.event_log_copy.is_some() || request.user_event_log_copy.is_some();
        match self.open(client_ctx, request, paths).await {
            Ok(event_log) => Ok(Some(event_log)),
            Err(e) if has_copies => Err(e),
            Err(e) => {
                report_incomplete(&soft_errors, e);
                Ok(None)
            }
        }
    }

    async fn open(
        self,
        client_ctx: &ClientContext,
        request: &DaemonEventLogRequest,
        paths: &TenantPaths,
    ) -> buck2_error::Result<buck2_data::DaemonEventLog> {
        let trace_id: TraceId = client_ctx.trace_id.parse()?;
        let active = ActiveLog::new(&trace_id);
        let start_time = self.started;
        // A command that sends no settings has their defaults.
        let settings =
            InvocationBuckSettings::from_request(client_ctx.invocation_settings.as_deref())?;
        // The copies come first: they are then ended before the log is, whose writer lock
        // tells the client that all of the files are written.
        let mut logs = Vec::new();
        let copy = |path: &Option<String>| path.as_ref().map(AbsPathBuf::new).transpose();
        let event_log = copy(&request.event_log_copy)?;
        let user_event_log = copy(&request.user_event_log_copy)?;
        if event_log.is_some() || user_event_log.is_some() {
            let copies = EventLogFiles::Copies {
                event_log,
                user_event_log,
            };
            logs.push(writer(copies, client_ctx, request, start_time, None)?);
        }
        // The writer is the one task that every event of the command waits for, so it
        // compresses less, and the client is told to have the log's uploader compress it again.
        let recompressed_for_upload = true;
        let log = EventLogFiles::Command {
            logdir: paths
                .buck_out_path()
                .join(ForwardRelativePath::unchecked_new("log")),
            command_name: client_ctx.command_name.clone(),
            retained_event_logs: settings.event_log.retained_logs(),
            recompressed_for_upload,
        };
        let written_bytes = Some(self.queue.written_bytes.dupe());
        logs.push(writer(log, client_ctx, request, start_time, written_bytes)?);

        // The log is opened first, and the copies after it: opening the log removes the old
        // logs of its directory, and that is every file there, so a copy in that directory
        // has to be created after.
        for i in (0..logs.len()).rev() {
            if let Err(e) = logs[i].open(trace_id.dupe(), start_time).await {
                // The files that are open have their header. They are ended there.
                for log in &mut logs[i + 1..] {
                    log.exit().await;
                }
                return Err(e);
            }
        }
        let path = logs
            .last()
            .and_then(|log| log.command_log())
            .internal_error("The command's event log is open")?
            .display()
            .to_string();
        let logs = Logs::new(logs, &self.soft_errors);
        let writer = Writer::new(logs, &self.queue, &trace_id);
        tokio::spawn(write_events(writer, self, active));

        Ok(buck2_data::DaemonEventLog {
            path,
            recompressed_for_upload,
        })
    }

    /// Whether more than `large_queue_bytes` have waited at one time to be written.
    fn is_queue_large(&self) -> bool {
        self.queue.peak_queued_bytes.load(Ordering::Relaxed) > self.large_queue_bytes
    }

    /// Waits for what is queued and appends it to `batch`. Returns false once no more can be
    /// queued.
    async fn recv(&mut self, batch: &mut Vec<Queued>) -> bool {
        self.events.recv_many(batch, 1000).await != 0
    }
}

/// A writer of `files` for the command of `client_ctx`. The client's time of starting the
/// command does not reach the daemon: the header has `start_time`.
fn writer(
    files: EventLogFiles,
    client_ctx: &ClientContext,
    request: &DaemonEventLogRequest,
    start_time: SystemTime,
    written_bytes: Option<Arc<AtomicU64>>,
) -> buck2_error::Result<WriteEventLog> {
    let expanded_argv = request.expanded_command_line_args.clone();
    Ok(WriteEventLog::new(
        files,
        AbsWorkingDir::unchecked_new(AbsNormPathBuf::try_from(client_ctx.working_dir.clone())?),
        Argv {
            argv: request.command_line_args.clone(),
            expanded_argv: ExpandedArgv::from_literals(expanded_argv),
        }
        .no_need_to_sanitize(),
        start_time,
        written_bytes,
    ))
}

/// The event log of a command and its copies. Each is written on its own: one that cannot be
/// written is reported and not written to again, and the others go on. So a copy on a disk
/// that is full does not cut the log short.
struct Logs {
    /// The copies, if any, and then the log, each with whether it failed.
    logs: Vec<(WriteEventLog, bool)>,
    soft_errors: Arc<SoftErrorContext>,
}

/// What is written to each of [`Logs`].
#[derive(Clone, Copy)]
enum Write<'a> {
    /// Events, each encoded as `Queued::Event` holds it, one after the other.
    Events(&'a [u8]),
    Result(&'a buck2_cli_proto::CommandResult),
    Flush,
}

impl Logs {
    fn new(logs: Vec<WriteEventLog>, soft_errors: &Arc<SoftErrorContext>) -> Self {
        Self {
            logs: logs.into_iter().map(|log| (log, false)).collect(),
            soft_errors: soft_errors.dupe(),
        }
    }

    async fn write(&mut self, write: Write<'_>) {
        for (log, failed) in &mut self.logs {
            if *failed {
                continue;
            }
            let written = match write {
                Write::Events(events) => log.write_encoded_events(events).await,
                Write::Result(result) => log.write_result(result).await,
                Write::Flush => log.flush_files().await,
            };
            if let Err(e) = written {
                *failed = true;
                report_incomplete(&self.soft_errors, e);
            }
        }
    }

    /// Whether none is left to write to.
    fn all_failed(&self) -> bool {
        self.logs.iter().all(|(_, failed)| *failed)
    }

    /// Ends them, in their order, so the log last: its writer lock tells the client that
    /// all of the files are written. One that failed is closed as it is: what it holds
    /// cannot be written, and that is reported already.
    async fn exit(self) {
        for (mut log, failed) in self.logs {
            if !failed {
                log.exit().await;
            }
        }
    }
}

/// Writes what is queued for a command's event log to the log and to its copies.
struct Writer {
    logs: Logs,
    queue: Arc<Queue>,
    trace_id: TraceId,
    /// Whether the log says that the daemon is shutting down. It is then flushed after every
    /// batch.
    shutting_down: bool,
}

impl Writer {
    fn new(logs: Logs, queue: &Arc<Queue>, trace_id: &TraceId) -> Self {
        Self {
            logs,
            queue: queue.dupe(),
            trace_id: trace_id.dupe(),
            shutting_down: false,
        }
    }

    /// Writes to the log that the daemon is shutting down, once the daemon says so, and
    /// flushes it.
    async fn write_shutdown(&mut self) {
        if self.shutting_down {
            return;
        }
        let Some(shutdown) = ACTIVE_LOGS.borrow().shutdown.clone() else {
            return;
        };
        self.shutting_down = true;
        let shutdown = buck2_data::InstantEvent {
            data: Some(shutdown.into()),
        };
        let event = BuckEvent::new(
            SystemTime::now(),
            self.trace_id.dupe(),
            None,
            None,
            shutdown.into(),
        );
        let event = encode_record(event.event());
        self.logs.write(Write::Events(&event)).await;
        self.logs.write(Write::Flush).await;
    }

    /// Writes `batch` to the log. Returns false once the log holds the command's result.
    async fn write_batch(&mut self, batch: Vec<Queued>) -> bool {
        self.write_shutdown().await;
        let mut events = Vec::with_capacity(batch.iter().map(Queued::bytes).sum());
        for queued in batch {
            match queued {
                Queued::Event(record) => events.extend_from_slice(&record),
                Queued::Result(result) => {
                    self.write(&events, false).await;
                    self.logs.write(Write::Result(&result)).await;
                    return false;
                }
                Queued::Flush(flushed) => {
                    self.write(&mem::take(&mut events), true).await;
                    let _ignored = flushed.send(());
                }
            }
        }
        self.write(&events, self.shutting_down).await;
        true
    }

    /// Writes `events`, each encoded as `Queued::Event` holds it, to the log, and flushes
    /// it if `flush`. They are queued until then.
    async fn write(&mut self, events: &[u8], flush: bool) {
        self.logs.write(Write::Events(events)).await;
        self.queue
            .queued_bytes
            .fetch_sub(events.len(), Ordering::Relaxed);
        if flush {
            self.logs.write(Write::Flush).await;
        }
    }

    async fn end(self) {
        self.logs.exit().await;
    }
}

/// Writes events to the log up to its end, and ends the log. `_active` lists the log as one
/// that the daemon is writing until then.
async fn write_events(mut writer: Writer, mut events: DaemonEventLogEvents, _active: ActiveLog) {
    let mut flush = tokio::time::interval(FLUSH_INTERVAL);
    let mut batch = Vec::new();
    let mut reported_large_queue = false;
    while !writer.logs.all_failed() {
        tokio::select! {
            more = events.recv(&mut batch) => {
                if !more || !writer.write_batch(mem::take(&mut batch)).await {
                    break;
                }
            }
            _ = flush.tick() => {
                writer.write_shutdown().await;
                writer.write(&[], true).await;
                if !reported_large_queue && events.is_queue_large() {
                    reported_large_queue = true;
                    report_large_queue(&events.soft_errors);
                }
            }
        }
    }
    writer.end().await;
}

/// Reports to a command that the writer of the daemon's event log of it has fallen far
/// behind.
fn report_large_queue(soft_errors: &Arc<SoftErrorContext>) {
    with_soft_error_context(Some(soft_errors.dupe()), || {
        let _unused: buck2_error::Result<()> = try {
            soft_error!(
                "daemon_event_log_queue_large",
                buck2_error!(
                    buck2_error::ErrorTag::Tier0,
                    "More than {LARGE_QUEUE_BYTES} bytes of events waited to be written to the \
                    daemon's event log of this command"
                )
            );
        };
    })
}

/// Reports to a command that the daemon's event log of it lacks events, or does not exist.
fn report_incomplete(soft_errors: &Arc<SoftErrorContext>, e: buck2_error::Error) {
    with_soft_error_context(Some(soft_errors.dupe()), || {
        let _unused: buck2_error::Result<()> = try {
            soft_error!("daemon_event_log_incomplete", e);
        };
    })
}

#[cfg(test)]
mod tests {
    use buck2_event_log::read::EventLogPathBuf;
    use buck2_event_log::stream_value::StreamValue;
    use buck2_event_log::write::StreamValueForWrite;
    use buck2_events::source::ChannelEventSource;
    use buck2_fs::paths::abs_norm_path::AbsNormPathBuf;
    use buck2_fs::paths::abs_path::AbsPathBuf;
    use futures::TryStreamExt;

    use super::*;
    use crate::active_commands::REGISTRY_TEST_LOCK;

    /// Takes the daemon's list of logs for a test, with the daemon not shutting down.
    fn active_logs_test(
        guard: tokio::sync::MutexGuard<'static, ()>,
    ) -> tokio::sync::MutexGuard<'static, ()> {
        ACTIVE_LOGS.send_modify(|active| active.shutdown = None);
        guard
    }

    fn event(message: &str) -> Event {
        let message = buck2_data::ConsoleMessage {
            message: message.to_owned(),
        };
        Event::Buck(BuckEvent::new(
            // One time for all of them: how big an event is depends on its time, and a queue's
            // large size is given here as a number of these events.
            SystemTime::UNIX_EPOCH,
            TraceId::null(),
            None,
            None,
            buck2_data::InstantEvent {
                data: Some(message.into()),
            }
            .into(),
        ))
    }

    fn message(event: &Event) -> &str {
        use buck2_data::buck_event::Data;
        use buck2_data::instant_event;

        match event {
            Event::Buck(event) => match event.data() {
                Data::Instant(buck2_data::InstantEvent {
                    data: Some(instant_event::Data::ConsoleMessage(message)),
                }) => &message.message,
                data => panic!("Unexpected event: {data:?}"),
            },
            Event::CommandResult(..) => "result",
            Event::PartialResult(..) => "partial result",
        }
    }

    /// The writer of a command's log in `dir`, which is open.
    async fn open_writer(
        dir: &tempfile::TempDir,
        events: &DaemonEventLogEvents,
        trace_id: &TraceId,
    ) -> buck2_error::Result<Writer> {
        let dir = AbsNormPathBuf::try_from(dir.path().canonicalize()?)?;
        let client_ctx = ClientContext {
            working_dir: dir.to_string(),
            ..Default::default()
        };
        let files = EventLogFiles::Command {
            logdir: dir,
            command_name: "build".to_owned(),
            retained_event_logs: 2,
            recompressed_for_upload: true,
        };
        let written_bytes = Some(events.queue.written_bytes.dupe());
        let request = DaemonEventLogRequest::default();
        let mut log = writer(
            files,
            &client_ctx,
            &request,
            SystemTime::now(),
            written_bytes,
        )?;
        log.open(trace_id.dupe(), SystemTime::now()).await?;
        let logs = Logs::new(vec![log], &events.soft_errors);
        Ok(Writer::new(logs, &events.queue, trace_id))
    }

    /// The one log in `dir`.
    fn log_file(dir: &tempfile::TempDir) -> std::path::PathBuf {
        let logs: Vec<_> = std::fs::read_dir(dir.path().canonicalize().unwrap())
            .unwrap()
            .filter_map(|entry| Some(entry.ok()?.path()))
            .filter(|path| path.is_file())
            .collect();
        let [log] = logs.as_slice() else {
            panic!("Not one log: {logs:?}");
        };
        log.clone()
    }

    /// How many bytes `event` counts for in a queue.
    fn queued_bytes(event: &Event) -> usize {
        Queued::new(event).unwrap().bytes()
    }

    /// The sink of a queue that is large with more than `large_queue_events` of
    /// `event("..")`, the queue, and what the sink also sends every event to.
    fn sink(
        large_queue_events: usize,
    ) -> (DaemonEventLogSink, DaemonEventLogEvents, ChannelEventSource) {
        let soft_errors = Arc::new(SoftErrorContext::new("", "").unwrap());
        let (sender, events) = queue(large_queue_events * queued_bytes(&event("a")), soft_errors);
        let (source, client) = buck2_events::create_source_sink_pair();
        (sender.tee(Arc::new(client)), events, source)
    }

    async fn queued_events(events: &mut DaemonEventLogEvents) -> Vec<Event> {
        let mut received = Vec::new();
        while !events.events.is_empty() {
            assert!(events.recv(&mut received).await);
        }
        received
            .into_iter()
            .filter_map(|queued| match queued {
                Queued::Event(record) => {
                    let progress =
                        buck2_cli_proto::CommandProgress::decode_length_delimited(&*record);
                    match progress.unwrap().progress {
                        Some(buck2_cli_proto::command_progress::Progress::Event(event)) => {
                            Some(Event::Buck(event.try_into().unwrap()))
                        }
                        progress => panic!("Not an event: {progress:?}"),
                    }
                }
                Queued::Result(result) => Some(Event::CommandResult(result)),
                Queued::Flush(..) => None,
            })
            .collect()
    }

    /// Has `writer` write what is queued.
    async fn write_queued(writer: &mut Writer, events: &mut DaemonEventLogEvents) {
        let mut batch = Vec::new();
        while !events.events.is_empty() {
            assert!(events.recv(&mut batch).await);
        }
        assert!(writer.write_batch(batch).await);
    }

    async fn queued(events: &mut DaemonEventLogEvents) -> Vec<String> {
        let events = queued_events(events).await;
        events.iter().map(|e| message(e).to_owned()).collect()
    }

    fn sent_on(source: &mut ChannelEventSource) -> Vec<String> {
        std::iter::from_fn(|| source.try_receive())
            .map(|e| message(&e).to_owned())
            .collect()
    }

    #[test]
    fn test_event_is_queued_as_an_event_log_holds_it() -> buck2_error::Result<()> {
        let event = event("a");
        let event = event.unpack_buck().unwrap().event();
        let mut expected = Vec::new();
        StreamValueForWrite::Event(event).encode_for_protobuf_log(&mut expected)?;

        assert_eq!(encode_record(event), expected);
        Ok(())
    }

    #[tokio::test]
    async fn test_queue_holds_what_an_event_log_holds() {
        let (sink, mut events, mut client) = sink(10);
        sink.send(event("a"));
        sink.send(Event::PartialResult(Default::default()));
        sink.send(Event::CommandResult(Box::default()));

        assert_eq!(queued(&mut events).await, ["a", "result"]);
        assert_eq!(sent_on(&mut client), ["a", "partial result", "result"]);
    }

    /// The command's result says how much of the log is in its file when it is sent, to the
    /// client and in the log.
    #[tokio::test]
    async fn test_result_has_the_size_of_the_log_so_far() {
        let (sink, mut events, mut client) = sink(10);
        events.queue.written_bytes.store(42, Ordering::Relaxed);
        sink.send(Event::CommandResult(Box::default()));

        let size = |event: Option<Event>| match event {
            Some(Event::CommandResult(result)) => result.event_log_size_bytes,
            event => panic!("Not a result: {event:?}"),
        };
        assert_eq!(size(client.try_receive()), Some(42));
        assert_eq!(size(queued_events(&mut events).await.pop()), Some(42));
    }

    /// The command's result says the most that waited at one time to be written, to the
    /// client and in the log, though less than that waits when it is sent.
    #[tokio::test]
    async fn test_result_has_the_most_that_waited() -> buck2_error::Result<()> {
        let _guard = active_logs_test(REGISTRY_TEST_LOCK.lock().await);
        let dir = tempfile::tempdir()?;
        let (sink, mut events, mut client) = sink(10);
        let mut writer = open_writer(&dir, &events, &TraceId::new()).await?;
        sink.send(event("a"));
        sink.send(event("b"));
        write_queued(&mut writer, &mut events).await;
        sink.send(event("c"));
        sink.send(Event::CommandResult(Box::default()));

        let peak = |event: Option<Event>| match event {
            Some(Event::CommandResult(result)) => result.event_log_peak_queued_bytes,
            event => panic!("Not a result: {event:?}"),
        };
        let two_events = 2 * queued_bytes(&event("a")) as u64;
        let sent = std::iter::from_fn(|| client.try_receive()).last();
        assert_eq!(peak(sent), Some(two_events));
        assert_eq!(
            peak(queued_events(&mut events).await.pop()),
            Some(two_events)
        );
        Ok(())
    }

    /// A flush puts what is queued in the log's file, so that the size of the log that the
    /// result then carries is the size of the file.
    #[tokio::test]
    async fn test_flush_writes_what_is_queued_to_the_file() -> buck2_error::Result<()> {
        let _guard = active_logs_test(REGISTRY_TEST_LOCK.lock().await);
        let dir = tempfile::tempdir()?;
        let (sink, events, _client) = sink(10);
        let flusher = sink.sender.flusher();
        let written_bytes = events.queue.written_bytes.dupe();
        let trace_id = TraceId::new();
        let active = ActiveLog::new(&trace_id);
        let writing = tokio::spawn(write_events(
            open_writer(&dir, &events, &trace_id).await?,
            events,
            active,
        ));
        sink.send(event("a"));

        flusher.flush().await;

        let file_bytes = log_file(&dir).metadata()?.len();
        assert!(file_bytes > 0);
        assert_eq!(written_bytes.load(Ordering::Relaxed), file_bytes);
        // The log ends once nothing can queue more for it.
        drop(flusher);
        drop(sink);
        writing.await?;
        Ok(())
    }

    /// The names of what the log in `dir` holds, once it is ended.
    async fn written(dir: &tempfile::TempDir) -> buck2_error::Result<Vec<String>> {
        let log = EventLogPathBuf::infer(AbsPathBuf::new(log_file(dir))?)?;
        let (_invocation, values) = log.unpack_stream().await?;
        let values: Vec<StreamValue> = values.try_collect().await?;
        let written = values.iter().map(|value| match value {
            StreamValue::Event(event) => match &event.data {
                Some(buck2_data::buck_event::Data::Instant(instant)) => match &instant.data {
                    Some(buck2_data::instant_event::Data::ConsoleMessage(message)) => {
                        message.message.clone()
                    }
                    Some(buck2_data::instant_event::Data::DaemonShutdown(shutdown)) => {
                        format!("shutdown: {}", shutdown.reason)
                    }
                    data => panic!("Unexpected event: {data:?}"),
                },
                data => panic!("Unexpected event: {data:?}"),
            },
            StreamValue::Result(..) => "result".to_owned(),
            StreamValue::PartialResult(..) => "partial result".to_owned(),
        });
        Ok(written.collect())
    }

    fn shutdown(reason: &str) -> buck2_data::DaemonShutdown {
        buck2_data::DaemonShutdown {
            reason: reason.to_owned(),
            ..Default::default()
        }
    }

    /// A daemon that shuts down says so in the logs that it is writing, once, ahead of what
    /// is queued for them.
    #[tokio::test]
    async fn test_shutdown_is_written_ahead_of_what_is_queued() -> buck2_error::Result<()> {
        let _guard = active_logs_test(REGISTRY_TEST_LOCK.lock().await);
        let dir = tempfile::tempdir()?;
        let (_sink, events, _client) = sink(10);
        let trace_id = TraceId::new();
        let _active = ActiveLog::new(&trace_id);
        let mut writer = open_writer(&dir, &events, &trace_id).await?;
        let queued = |event| Queued::new(&event).unwrap();
        let batch = vec![queued(event("a"))];
        writer.write_batch(batch).await;

        shutting_down(&shutdown("A test"));
        // A daemon says so more than once: when it is killed, and when it starts to shut down.
        shutting_down(&shutdown("Again"));
        let result = Event::CommandResult(Box::default());
        let batch = vec![queued(event("b")), queued(result)];
        writer.write_batch(batch).await;
        writer.end().await;

        assert_eq!(
            written(&dir).await?,
            ["a", "shutdown: A test", "b", "result"]
        );
        Ok(())
    }

    /// Commands can have the same trace id. The log of one stays listed when the log of the
    /// other is ended.
    #[tokio::test]
    async fn test_log_stays_listed_when_another_ends() {
        let _guard = active_logs_test(REGISTRY_TEST_LOCK.lock().await);
        let trace_id = TraceId::new();
        let listed = || {
            let active = ACTIVE_LOGS.borrow();
            active.logs.iter().filter(|log| **log == trace_id).count()
        };
        let first = ActiveLog::new(&trace_id);
        let _second = ActiveLog::new(&trace_id);
        assert_eq!(listed(), 2);

        drop(first);

        assert_eq!(listed(), 1);
    }

    /// `end_logs` waits for the logs that the daemon is writing to be ended.
    #[tokio::test]
    async fn test_logs_are_ended_before_the_daemon_exits() -> buck2_error::Result<()> {
        let _guard = active_logs_test(REGISTRY_TEST_LOCK.lock().await);
        let dir = tempfile::tempdir()?;
        let (sink, events, _client) = sink(10);
        let trace_id = TraceId::new();
        let active = ActiveLog::new(&trace_id);
        tokio::spawn(write_events(
            open_writer(&dir, &events, &trace_id).await?,
            events,
            active,
        ));

        sink.send(event("a"));
        sink.send(Event::CommandResult(Box::default()));
        end_logs(tokio::time::Instant::now() + Duration::from_secs(60)).await;

        assert_eq!(written(&dir).await?, ["a", "result"]);
        Ok(())
    }

    /// Once the daemon is shutting down, what is written to a log is in its file at once.
    #[tokio::test]
    async fn test_log_is_flushed_after_every_batch_once_shutting_down() -> buck2_error::Result<()> {
        let _guard = active_logs_test(REGISTRY_TEST_LOCK.lock().await);
        let dir = tempfile::tempdir()?;
        let (_sink, events, _client) = sink(10);
        let written_bytes = events.queue.written_bytes.dupe();
        let mut writer = open_writer(&dir, &events, &TraceId::new()).await?;
        let queued = |event| Queued::new(&event).unwrap();
        let file_bytes = || log_file(&dir).metadata().unwrap().len();

        writer.write(&[], true).await;
        let before = file_bytes();
        // Not flushed: the file is as it was.
        writer.write_batch(vec![queued(event("a"))]).await;
        assert_eq!(file_bytes(), before);

        shutting_down(&shutdown("A test"));
        writer.write_batch(Vec::new()).await;
        let at_shutdown = file_bytes();
        assert!(at_shutdown > before);

        writer.write_batch(vec![queued(event("b"))]).await;
        assert!(file_bytes() > at_shutdown);
        assert_eq!(written_bytes.load(Ordering::Relaxed), file_bytes());
        Ok(())
    }

    /// The queue has no bound. It says when more than its large size has waited in it, and
    /// takes the events past that.
    #[tokio::test]
    async fn test_queue_takes_events_past_its_large_size() {
        let (sink, mut events, _client) = sink(2);
        sink.send(event("a"));
        sink.send(event("b"));
        assert!(!events.is_queue_large());

        sink.send(event("c"));
        assert!(events.is_queue_large());
        assert_eq!(queued(&mut events).await, ["a", "b", "c"]);
    }

    /// Events that the writer has taken to write still count towards the large size.
    #[tokio::test]
    async fn test_received_events_wait_until_written() {
        let (sink, mut events, _client) = sink(2);
        sink.send(event("a"));
        sink.send(event("b"));
        assert_eq!(queued(&mut events).await, ["a", "b"]);
        assert!(!events.is_queue_large());

        sink.send(event("c"));
        assert!(events.is_queue_large());
    }

    /// Events that have been written no longer count towards the large size.
    #[tokio::test]
    async fn test_written_events_no_longer_wait() -> buck2_error::Result<()> {
        let _guard = active_logs_test(REGISTRY_TEST_LOCK.lock().await);
        let dir = tempfile::tempdir()?;
        let (sink, mut events, _client) = sink(2);
        let mut writer = open_writer(&dir, &events, &TraceId::new()).await?;
        sink.send(event("a"));
        sink.send(event("b"));
        write_queued(&mut writer, &mut events).await;

        sink.send(event("c"));
        sink.send(event("d"));
        assert!(!events.is_queue_large());
        Ok(())
    }
}
