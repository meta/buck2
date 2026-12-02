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
use std::sync::atomic::AtomicU64;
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
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::oneshot;

/// How often the events written so far are flushed to the log, as the client does for its own.
const FLUSH_INTERVAL: Duration = Duration::from_millis(100);

/// How long a command's result waits for the log to be flushed, so that it can say how big
/// the log is. A writer that is further behind than this does not hold the result.
const RESULT_FLUSH_WAIT: Duration = Duration::from_secs(1);

/// What waits to be written.
enum Queued {
    /// An event or the command's result.
    Event(Event),
    /// A request to flush the log once what was queued before this is written. It is
    /// answered when that is done.
    Flush(oneshot::Sender<()>),
}

/// Gives a command's events to the task that writes them to the daemon's event log.
pub(crate) struct DaemonEventLogSender {
    events: UnboundedSender<Queued>,
    /// How many bytes of the log, compressed, are in its file.
    written_bytes: Arc<AtomicU64>,
}

/// The events of a command that are to be written to the daemon's event log.
pub(crate) struct DaemonEventLogEvents {
    events: UnboundedReceiver<Queued>,
    /// Where the writer counts the bytes of the log, compressed, that are in its file.
    written_bytes: Arc<AtomicU64>,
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
    let (send, recv) = tokio::sync::mpsc::unbounded_channel();
    let written_bytes = Arc::new(AtomicU64::new(0));
    (
        DaemonEventLogSender {
            events: send,
            written_bytes: written_bytes.dupe(),
        },
        DaemonEventLogEvents {
            events: recv,
            written_bytes,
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
    /// in its file by now, which is how the client learns the size of a log it does not
    /// write.
    fn send(&self, event: &mut Event) {
        match event {
            Event::Buck(..) => {}
            Event::CommandResult(result) => {
                result.event_log_size_bytes = Some(self.written_bytes.load(Ordering::Relaxed));
            }
            Event::PartialResult(..) => return,
        }
        // The log ends at the command's result, and events can follow it.
        if self.events.is_closed() {
            return;
        }
        let _ignored = self.events.send(Queued::Event(event.clone()));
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
        let log = EventLogFiles::Command {
            logdir: paths
                .buck_out_path()
                .join(ForwardRelativePath::unchecked_new("log")),
            command_name: client_ctx.command_name.clone(),
            retained_event_logs: settings.event_log.retained_logs(),
        };
        let written_bytes = Some(self.written_bytes.dupe());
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
        tokio::spawn(write_events(logs, self));

        Ok(buck2_data::DaemonEventLog { path })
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
    Events(&'a [Arc<BuckEvent>]),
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
                Write::Events(events) => log.write_events(events).await,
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

/// Writes `batch` to `logs`. Returns false once they hold the command's result.
async fn write_batch(logs: &mut Logs, batch: Vec<Queued>) -> bool {
    let mut buck_events = Vec::with_capacity(batch.len());
    for queued in batch {
        match queued {
            Queued::Event(Event::Buck(event)) => buck_events.push(Arc::new(event)),
            Queued::Event(Event::PartialResult(..)) => {}
            Queued::Event(Event::CommandResult(result)) => {
                logs.write(Write::Events(&buck_events)).await;
                logs.write(Write::Result(&result)).await;
                return false;
            }
            Queued::Flush(flushed) => {
                logs.write(Write::Events(&mem::take(&mut buck_events)))
                    .await;
                logs.write(Write::Flush).await;
                let _ignored = flushed.send(());
            }
        }
    }
    logs.write(Write::Events(&buck_events)).await;
    true
}

/// Writes events to `logs` up to the command's result, or until no more can be queued or
/// none of `logs` can be written.
async fn write_events(mut logs: Logs, mut events: DaemonEventLogEvents) {
    let mut flush = tokio::time::interval(FLUSH_INTERVAL);
    let mut batch = Vec::new();
    while !logs.all_failed() {
        tokio::select! {
            more = events.recv(&mut batch) => {
                if !more || !write_batch(&mut logs, mem::take(&mut batch)).await {
                    break;
                }
            }
            _ = flush.tick() => logs.write(Write::Flush).await,
        }
    }
    logs.exit().await;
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
    use buck2_events::source::ChannelEventSource;

    use super::*;

    fn event(message: &str) -> Event {
        let message = buck2_data::ConsoleMessage {
            message: message.to_owned(),
        };
        Event::Buck(BuckEvent::new(
            SystemTime::now(),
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

    /// The sink of a queue, the queue, and what the sink also sends every event to.
    fn sink() -> (DaemonEventLogSink, DaemonEventLogEvents, ChannelEventSource) {
        let soft_errors = Arc::new(SoftErrorContext::new("", "").unwrap());
        let (sender, events) = daemon_event_log(soft_errors);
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
                Queued::Event(event) => Some(event),
                Queued::Flush(..) => None,
            })
            .collect()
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

    #[tokio::test]
    async fn test_queue_holds_what_an_event_log_holds() {
        let (sink, mut events, mut client) = sink();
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
        let (sink, mut events, mut client) = sink();
        events.written_bytes.store(42, Ordering::Relaxed);
        sink.send(Event::CommandResult(Box::default()));

        let size = |event: Option<Event>| match event {
            Some(Event::CommandResult(result)) => result.event_log_size_bytes,
            event => panic!("Not a result: {event:?}"),
        };
        assert_eq!(size(client.try_receive()), Some(42));
        assert_eq!(size(queued_events(&mut events).await.pop()), Some(42));
    }

    /// A flush puts what is queued in the log's file, so that the size of the log that the
    /// result then carries is the size of the file.
    #[tokio::test]
    async fn test_flush_writes_what_is_queued_to_the_file() -> buck2_error::Result<()> {
        let dir = tempfile::tempdir()?;
        let (sink, events, _client) = sink();
        let flusher = sink.sender.flusher();
        let written_bytes = events.written_bytes.dupe();
        let files = EventLogFiles::Command {
            logdir: AbsNormPathBuf::try_from(dir.path().canonicalize()?)?,
            command_name: "build".to_owned(),
            retained_event_logs: 2,
        };
        let client_ctx = ClientContext {
            working_dir: dir.path().canonicalize()?.to_str().unwrap().to_owned(),
            ..Default::default()
        };
        let log = writer(
            files,
            &client_ctx,
            &DaemonEventLogRequest::default(),
            SystemTime::now(),
            Some(written_bytes.dupe()),
        )?;
        let logs = Logs::new(vec![log], &events.soft_errors);
        tokio::spawn(write_events(logs, events));
        sink.send(event("a"));

        flusher.flush().await;

        let logs: Vec<_> = std::fs::read_dir(dir.path())?
            .filter_map(|entry| Some(entry.ok()?.path()))
            .filter(|path| path.is_file())
            .collect();
        let [log] = logs.as_slice() else {
            panic!("Not one log: {logs:?}");
        };
        let file_bytes = log.metadata()?.len();
        assert!(file_bytes > 0);
        assert_eq!(written_bytes.load(Ordering::Relaxed), file_bytes);
        Ok(())
    }
}
