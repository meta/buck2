/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::mem;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::SystemTime;

use buck2_cli_proto::*;
use buck2_common::argv::SanitizedArgv;
use buck2_core::soft_error;
use buck2_error::BuckErrorContext;
use buck2_error::internal_error;
use buck2_events::BuckEvent;
use buck2_fs::paths::abs_norm_path::AbsNormPathBuf;
use buck2_fs::paths::abs_path::AbsPath;
use buck2_fs::paths::abs_path::AbsPathBuf;
use buck2_fs::working_dir::AbsWorkingDir;
use buck2_wrapper_common::invocation_id::TraceId;
use futures::TryStreamExt;
use futures::future::Future;
use prost::Message;
use serde::Serialize;
use tokio::fs::OpenOptions;

use crate::FutureChildOutput;
use crate::file_names::get_logfile_name;
use crate::file_names::remove_old_logs;
use crate::read::EventLogPathBuf;
use crate::should_block_on_log_upload;
use crate::should_upload_log;
use crate::stream_value::StreamValue;
use crate::user_event_types::try_get_user_event;
use crate::utils::Encoding;
use crate::utils::EventLogErrors;
use crate::utils::Invocation;
use crate::writer::EventLogType;
use crate::writer::NamedEventLogWriter;
use crate::writer::SerializeForLog;
use crate::writer::ZSTD_LEVEL;
use crate::writer::ZSTD_LEVEL_BEFORE_UPLOAD;
use crate::writer_lock::WriterLock;

/// The files that a `WriteEventLog` writes.
pub enum EventLogFiles {
    /// The command's event log in `logdir`. The oldest logs in `logdir` are removed to leave
    /// `retained_event_logs` with this one.
    ///
    /// The writer holds the log's `WriterLock` while it writes it, for a process that uploads
    /// the log from its file: see `start_event_log_uploader`.
    Command {
        logdir: AbsNormPathBuf,
        command_name: String,
        retained_event_logs: usize,
        /// Whether the log is uploaded by a process that compresses it again. It is then
        /// written at a lower level of compression.
        recompressed_for_upload: bool,
    },
    /// Copies of the event log at paths the user chose: of all of it, and of its user events.
    Copies {
        event_log: Option<AbsPathBuf>,
        user_event_log: Option<AbsPathBuf>,
    },
}

enum LogWriterState {
    Unopened {
        files: EventLogFiles,
    },
    Opened {
        writers: Vec<NamedEventLogWriter>,
        /// Held if the command's event log is what is written.
        writer_lock: Option<WriterLock>,
    },
    Closed,
}

pub struct WriteEventLog {
    state: LogWriterState,
    sanitized_argv: SanitizedArgv,
    working_dir: AbsWorkingDir,
    start_time: SystemTime,
    /// Allocation cache. Must be cleaned before use.
    buf: Vec<u8>,
    log_size_counter_bytes: Option<Arc<AtomicU64>>,
}

impl WriteEventLog {
    pub fn new(
        files: EventLogFiles,
        working_dir: AbsWorkingDir,
        sanitized_argv: SanitizedArgv,
        start_time: SystemTime,
        log_size_counter_bytes: Option<Arc<AtomicU64>>,
    ) -> Self {
        Self {
            state: LogWriterState::Unopened { files },
            sanitized_argv,
            working_dir,
            start_time,
            buf: Vec::new(),
            log_size_counter_bytes,
        }
    }

    /// The file of the command's event log, once it is open, if that is what is written.
    pub fn command_log(&self) -> Option<&AbsPath> {
        match &self.state {
            LogWriterState::Opened { writer_lock, .. } => writer_lock.as_ref().map(|l| l.log()),
            LogWriterState::Unopened { .. } | LogWriterState::Closed => None,
        }
    }

    /// Get the command line arguments and cwd and serialize them for replaying later.
    async fn log_invocation(&mut self, trace_id: TraceId) -> buck2_error::Result<()> {
        let command_line_args = self.sanitized_argv.argv.clone();
        let expanded_command_line_args = self
            .sanitized_argv
            .expanded_argv
            .args()
            .map(|v| v.to_owned())
            .collect();
        let invocation = Invocation {
            command_line_args,
            expanded_command_line_args,
            working_dir: self.working_dir.to_string(),
            trace_id,
            start_time: Some(self.start_time),
        };
        self.write_ln(&[invocation]).await
    }

    async fn write_ln<'b, T, I>(&'b mut self, events: I) -> buck2_error::Result<()>
    where
        T: SerializeForLog + 'b,
        I: IntoIterator<Item = &'b T> + Clone + 'b,
    {
        match &mut self.state {
            LogWriterState::Opened { writers, .. } => {
                for writer in writers {
                    self.buf.clear();

                    writer.write_events(&mut self.buf, &events).await?;

                    if self.buf.len() > 1_000_000 {
                        // Make sure we don't keep too much memory if encountered one large event.
                        self.buf = Vec::new();
                    }
                }
                Ok(())
            }
            LogWriterState::Unopened { .. } | LogWriterState::Closed => {
                self.buf.clear();
                if let Some(event) = events.into_iter().next() {
                    event.serialize_to_json(&mut self.buf)?;
                } else {
                    // Unreachable.
                }
                Err(EventLogErrors::LogNotOpen {
                    serialized_event: String::from_utf8(mem::take(&mut self.buf))
                        .buck_error_context("Failed to serialize event for debug")?,
                }
                .into())
            }
        }
    }

    /// Opens the log files and writes their header. The files are of the command `trace_id`,
    /// and `timestamp` goes into the name of the command's log. `write_events` does this
    /// with its first event, for a log that is not open by then.
    pub async fn open(
        &mut self,
        trace_id: TraceId,
        timestamp: SystemTime,
    ) -> buck2_error::Result<()> {
        let LogWriterState::Unopened { files } = &self.state else {
            return Err(internal_error!("Event log is opened once"));
        };
        let mut writer_lock = None;
        let writers = match files {
            EventLogFiles::Command {
                logdir,
                command_name,
                retained_event_logs,
                recompressed_for_upload,
            } => {
                tokio::fs::create_dir_all(logdir)
                    .await
                    .with_buck_error_context(|| {
                        format!("Error creating event log directory: `{logdir}`")
                    })?;
                remove_old_logs(logdir, *retained_event_logs).await;

                let encoding = Encoding::PROTO_ZSTD;
                let file_name = &get_logfile_name(timestamp, &trace_id, encoding, command_name)?;
                let path = EventLogPathBuf {
                    path: logdir.as_abs_path().join(file_name),
                    encoding,
                };
                let lock = WriterLock::acquire(path.path.clone()).await?;
                let counter = self.log_size_counter_bytes.clone();
                let level = if *recompressed_for_upload {
                    ZSTD_LEVEL_BEFORE_UPLOAD
                } else {
                    ZSTD_LEVEL
                };
                match open_event_log_for_writing(path, counter, EventLogType::System, level).await {
                    Ok(writer) => {
                        writer_lock = Some(lock);
                        vec![writer]
                    }
                    Err(e) => {
                        // Nothing else removes the lock file of a log that does not exist.
                        lock.release().await;
                        return Err(e);
                    }
                }
            }
            EventLogFiles::Copies {
                event_log,
                user_event_log,
            } => {
                let mut writers = Vec::new();
                // Gzipped JSON if the path has no extension that says otherwise.
                if let Some(event_log) = event_log {
                    writers.push(
                        open_event_log_for_writing(
                            EventLogPathBuf::infer_opt(event_log)?.unwrap_or_else(|| {
                                EventLogPathBuf {
                                    path: event_log.clone(),
                                    encoding: Encoding::JSON_GZIP,
                                }
                            }),
                            self.log_size_counter_bytes.clone(),
                            EventLogType::System,
                            ZSTD_LEVEL,
                        )
                        .await?,
                    );
                }
                // JSON lines with no compression if the path has no extension that says
                // otherwise.
                if let Some(user_event_log) = user_event_log {
                    writers.push(
                        open_event_log_for_writing(
                            EventLogPathBuf::infer_opt(user_event_log)?.unwrap_or_else(|| {
                                EventLogPathBuf {
                                    path: user_event_log.clone(),
                                    encoding: Encoding::JSON,
                                }
                            }),
                            self.log_size_counter_bytes.clone(),
                            EventLogType::User,
                            ZSTD_LEVEL,
                        )
                        .await?,
                    );
                }
                writers
            }
        };

        self.state = LogWriterState::Opened {
            writers,
            writer_lock,
        };
        self.log_invocation(trace_id).await
    }

    pub fn exit(&mut self) -> impl Future<Output = ()> + 'static + Send + Sync + use<> {
        // Shut down writers, flush all our files before exiting.
        let state = std::mem::replace(&mut self.state, LogWriterState::Closed);

        async move {
            let (mut writers, writer_lock) = match state {
                LogWriterState::Opened {
                    writers,
                    writer_lock,
                } => (writers, writer_lock),
                LogWriterState::Unopened { .. } | LogWriterState::Closed => {
                    // Nothing to do in this case, though this should be unreachable
                    // since we just did a write_ln.
                    return;
                }
            };

            for writer in writers.iter_mut() {
                writer.shutdown().await
            }
            if let Some(writer_lock) = writer_lock {
                writer_lock.release().await;
            }
        }
    }
}

/// Starts a process that uploads the event log at `path` of the command `trace_id` while its
/// writer writes it. It reads the log until the writer releases the log's `WriterLock`, and
/// so does not end with the process that starts it.
///
/// The process is given the log open, as its stdin, and does not open `path`: a log is
/// removed to make room for newer ones once its writer is done with it, and the writer of a
/// short command is done before the process has started.
///
/// `recompress` is whether the log was written to be compressed again for the upload: see
/// `EventLogFiles::Command`.
///
/// Returns the process, for the caller to report its failure when the command ends. Starts
/// none if event logs are not uploaded, or if the log cannot be opened, which is reported.
pub fn start_event_log_uploader(
    path: &AbsPath,
    trace_id: &TraceId,
    recompress: bool,
) -> buck2_error::Result<Option<FutureChildOutput>> {
    if !should_upload_log()? {
        return Ok(None);
    }
    let log = std::fs::File::open(path).with_buck_error_context(|| {
        format!(
            "Failed to open the event log at `{}` to upload it",
            path.display()
        )
    });
    let log = match log {
        Ok(log) => log,
        Err(e) => {
            // The command goes on without the upload, as it does without a log that cannot
            // be written.
            soft_error!("event_log_upload_open_failed", e);
            return Ok(None);
        }
    };
    let current_exe = std::env::current_exe().buck_error_context("No current_exe")?;
    let mut command = buck2_util::process::async_background_command(current_exe);
    // @oss-disable: #[cfg(unix)]
    #[cfg(all(tokio_unstable, unix))] // @oss-enable
    {
        // Ensure that if we get CTRL-C, the persist-event-logs process does not get it.
        command.process_group(0);
    }
    let manifold_name = &format!("{trace_id}{}", Encoding::PROTO_ZSTD.extensions[0]);
    // TODO T184566736: detach subprocess
    command
        .args(["debug", "persist-event-logs"])
        .args(["--manifold-name", manifold_name])
        .args(["--local-path".as_ref(), path.as_os_str()])
        .args(["--trace-id", &trace_id.to_string()]);
    if recompress {
        command.arg("--recompress");
    }
    command.stdin(Stdio::from(log)).stdout(Stdio::null());

    let block = should_block_on_log_upload()?;
    if block {
        command.stderr(Stdio::piped());
    } else {
        command.stderr(Stdio::null());
    }

    let child = command.spawn().with_buck_error_context(|| {
        format!(
            "Failed to start the upload of the event log at `{}`",
            path.display()
        )
    })?;
    Ok(Some(FutureChildOutput::new(child, block)))
}

async fn open_event_log_for_writing(
    path: EventLogPathBuf,
    bytes_written: Option<Arc<AtomicU64>>,
    event_log_type: EventLogType,
    zstd_level: i32,
) -> buck2_error::Result<NamedEventLogWriter> {
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path.path)
        .await
        .with_buck_error_context(|| {
            format!(
                "Failed to open event log for writing at `{}`",
                path.path.display()
            )
        })?;

    Ok(NamedEventLogWriter::new(
        path,
        file,
        bytes_written,
        event_log_type,
        zstd_level,
    ))
}

impl WriteEventLog {
    pub async fn write_events(&mut self, events: &[Arc<BuckEvent>]) -> buck2_error::Result<()> {
        let Some(first) = events.first() else {
            return Ok(());
        };
        if let LogWriterState::Unopened { .. } = &self.state {
            self.open(first.trace_id()?, first.timestamp()).await?;
        }

        let event_refs: Vec<_> = events
            .iter()
            .map(|event| StreamValueForWrite::Event(event.event()))
            .collect();

        self.write_ln(&event_refs).await
    }

    pub async fn write_result(
        &mut self,
        result: &buck2_cli_proto::CommandResult,
    ) -> buck2_error::Result<()> {
        match &self.state {
            LogWriterState::Opened { .. } | LogWriterState::Closed => {}
            LogWriterState::Unopened { .. } => {
                // This is a bit wonky. We can receive a CommandResult before we opened log files
                // if the command crashed before it started. That can happen if the daemon
                // initialization is what fails, since we need the daemon to initialize in order to
                // access request metadata, which we need for the command start event. To keep
                // things simple, just tolerate this happening.
                return Ok(());
            }
        }

        let event = StreamValueForWrite::Result(result);

        self.write_ln(&[event]).await
    }

    /// Writes the events of `records`, which holds them one after the other as a protobuf
    /// event log does: see `StreamValueForWrite::encode_for_protobuf_log`. A file of
    /// another format is written the events that `records` decodes to.
    pub async fn write_encoded_events(&mut self, records: &[u8]) -> buck2_error::Result<()> {
        if records.is_empty() {
            return Ok(());
        }
        let LogWriterState::Opened { writers, .. } = &mut self.state else {
            return Err(internal_error!("Event log is not open"));
        };
        let mut decoded = None;
        for writer in writers {
            if writer.holds_protobuf_records() {
                writer.write_all(records).await?;
                continue;
            }
            let events = match &decoded {
                Some(events) => events,
                None => decoded.insert(decode_records(records)?),
            };
            let events: Vec<_> = events.iter().map(StreamValueForWrite::Event).collect();
            self.buf.clear();
            writer.write_events(&mut self.buf, &&events).await?;
        }
        Ok(())
    }

    pub async fn flush_files(&mut self) -> buck2_error::Result<()> {
        let writers = match &mut self.state {
            LogWriterState::Opened { writers, .. } => writers,
            LogWriterState::Unopened { .. } | LogWriterState::Closed => return Ok(()),
        };

        for writer in writers {
            writer.flush().await?;
        }

        Ok(())
    }
}

/// The events of `records`, which holds them as a protobuf event log does.
fn decode_records(mut records: &[u8]) -> buck2_error::Result<Vec<buck2_data::BuckEvent>> {
    let mut events = Vec::new();
    while !records.is_empty() {
        let progress = CommandProgress::decode_length_delimited(&mut records)?;
        if let Some(command_progress::Progress::Event(event)) = progress.progress {
            events.push(*event);
        }
    }
    Ok(events)
}

impl SerializeForLog for Invocation {
    fn serialize_to_json(&self, buf: &mut Vec<u8>) -> buck2_error::Result<()> {
        serde_json::to_writer(buf, &self.clone().to_proto())
            .buck_error_context("Failed to serialize event")
    }

    fn serialize_to_protobuf_length_delimited(&self, buf: &mut Vec<u8>) -> buck2_error::Result<()> {
        self.clone().to_proto().encode_length_delimited(buf)?;
        Ok(())
    }

    // Always log invocation record to user event log for `buck2 log show` compatibility
    fn maybe_serialize_user_event(&self, buf: &mut Vec<u8>) -> buck2_error::Result<bool> {
        serde_json::to_writer(buf, &self.clone().to_proto())
            .buck_error_context("Failed to serialize event")?;
        Ok(true)
    }
}

#[derive(Serialize)]
pub enum StreamValueForWrite<'a> {
    Result(&'a CommandResult),
    Event(&'a buck2_data::BuckEvent),
}

impl StreamValueForWrite<'_> {
    /// Appends this value to `buf` as an uncompressed protobuf event log (`.pb`) holds it.
    pub fn encode_for_protobuf_log(&self, buf: &mut Vec<u8>) -> buck2_error::Result<()> {
        self.serialize_to_protobuf_length_delimited(buf)
    }
}

impl SerializeForLog for StreamValueForWrite<'_> {
    fn serialize_to_json(&self, buf: &mut Vec<u8>) -> buck2_error::Result<()> {
        serde_json::to_writer(buf, &self).buck_error_context("Failed to serialize event")
    }

    fn serialize_to_protobuf_length_delimited(&self, buf: &mut Vec<u8>) -> buck2_error::Result<()> {
        // We use `CommandProgressForWrite` here to avoid cloning `BuckEvent`.
        // `CommandProgressForWrite` serialization is bitwise identical to `CommandProgress`.
        // See the protobuf spec
        // https://developers.google.com/protocol-buffers/docs/encoding#length-types
        // for the details about protobuf wire format.
        let progress = match self {
            Self::Event(e) => command_progress_for_write::Progress::Event(e.encode_to_vec()),
            Self::Result(res) => command_progress_for_write::Progress::Result((*res).clone()),
        };
        let stream_val = buck2_cli_proto::CommandProgressForWrite {
            progress: Some(progress),
        };
        stream_val.encode_length_delimited(buf)?;
        Ok(())
    }

    fn maybe_serialize_user_event(&self, buf: &mut Vec<u8>) -> buck2_error::Result<bool> {
        if let StreamValueForWrite::Event(event) = self {
            if let Some(user_event) = try_get_user_event(event)? {
                serde_json::to_writer(buf, &user_event)
                    .buck_error_context("Failed to serialize event")?;
                return Ok(true);
            }
        }

        Ok(false)
    }
}

/// Read every event from `input`, drop those for which `keep` returns false, and write the
/// survivors to `output_path`. The output file is written using the same encoding (mode +
/// compression) as the input — the caller is expected to choose `output_path`'s extension
/// accordingly. Errors if `output_path`'s extension does not resolve to an encoding that is
/// equivalent to the input's.
///
/// `keep` is only consulted for `StreamValue::Event` items. The invocation header,
/// `StreamValue::Result`, and `StreamValue::PartialResult` are always passed through.
pub async fn rewrite_event_log<F>(
    input: &EventLogPathBuf,
    output_path: AbsPathBuf,
    mut keep: F,
) -> buck2_error::Result<()>
where
    F: FnMut(&buck2_data::BuckEvent) -> bool,
{
    let output_log = EventLogPathBuf::infer(output_path)?;
    if !input.encoding.equivalent_to(&output_log.encoding) {
        return Err(buck2_error::buck2_error!(
            buck2_error::ErrorTag::Input,
            "Output path encoding does not match input. Expected an extension matching `{}`",
            input.extension(),
        ));
    }

    let (invocation, mut events) = input.unpack_stream().await?;

    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&output_log.path)
        .await
        .with_buck_error_context(|| {
            format!(
                "Failed to open event log for writing at `{}`",
                output_log.path.display()
            )
        })?;

    let mut writer =
        NamedEventLogWriter::new(output_log, file, None, EventLogType::System, ZSTD_LEVEL);

    let mut buf = Vec::new();
    writer.write_events(&mut buf, &[&invocation]).await?;

    while let Some(stream_value) = events.try_next().await? {
        if let StreamValue::Event(e) = &stream_value {
            if !keep(e) {
                continue;
            }
        }
        buf.clear();
        let value = OwnedStreamValueForWrite(stream_value);
        writer.write_events(&mut buf, &[&value]).await?;
    }

    writer.flush().await?;
    writer.shutdown().await;
    Ok(())
}

/// Owned counterpart to `StreamValueForWrite` that also supports `PartialResult`. Used by
/// `rewrite_event_log` to round-trip every variant the reader can produce.
struct OwnedStreamValueForWrite(StreamValue);

impl SerializeForLog for OwnedStreamValueForWrite {
    fn serialize_to_json(&self, buf: &mut Vec<u8>) -> buck2_error::Result<()> {
        serde_json::to_writer(buf, &self.0).buck_error_context("Failed to serialize event")
    }

    fn serialize_to_protobuf_length_delimited(&self, buf: &mut Vec<u8>) -> buck2_error::Result<()> {
        match &self.0 {
            StreamValue::Event(e) => {
                buck2_cli_proto::CommandProgressForWrite {
                    progress: Some(command_progress_for_write::Progress::Event(
                        e.encode_to_vec(),
                    )),
                }
                .encode_length_delimited(buf)?;
            }
            StreamValue::Result(r) => {
                CommandProgress {
                    progress: Some(command_progress::Progress::Result(r.clone())),
                }
                .encode_length_delimited(buf)?;
            }
            StreamValue::PartialResult(p) => {
                CommandProgress {
                    progress: Some(command_progress::Progress::PartialResult(p.clone())),
                }
                .encode_length_delimited(buf)?;
            }
        }
        Ok(())
    }

    fn maybe_serialize_user_event(&self, _buf: &mut Vec<u8>) -> buck2_error::Result<bool> {
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;
    use std::time::SystemTime;

    use buck2_common::argv::Argv;
    use buck2_common::argv::ExpandedArgv;
    use buck2_data::LoadBuildFileStart;
    use buck2_data::SpanStartEvent;
    use buck2_events::span::SpanId;
    use futures::TryStreamExt;
    use tempfile::TempDir;

    use super::*;
    use crate::tail::TailOptions;
    use crate::tail::WriterState;
    use crate::utils::Compression;
    use crate::writer_lock::is_writer_finished;

    impl WriteEventLog {
        async fn new_test(log: EventLogPathBuf) -> buck2_error::Result<Self> {
            Ok(Self {
                state: LogWriterState::Opened {
                    writers: vec![
                        open_event_log_for_writing(log, None, EventLogType::System, ZSTD_LEVEL)
                            .await?,
                    ],
                    writer_lock: None,
                },
                sanitized_argv: sanitized_argv(),
                working_dir: AbsWorkingDir::current_dir()?,
                start_time: SystemTime::UNIX_EPOCH,
                buf: Vec::new(),
                log_size_counter_bytes: None,
            })
        }
    }

    fn sanitized_argv() -> SanitizedArgv {
        Argv {
            argv: vec!["buck2".to_owned()],
            expanded_argv: ExpandedArgv::from_literals(vec!["buck2".to_owned()]),
        }
        .no_need_to_sanitize()
    }

    fn make_event() -> BuckEvent {
        BuckEvent::new(
            SystemTime::now(),
            TraceId::new(),
            Some(SpanId::next()),
            None,
            buck2_data::buck_event::Data::SpanStart(SpanStartEvent {
                data: Some(buck2_data::span_start_event::Data::Load(
                    LoadBuildFileStart {
                        module_id: "foo".to_owned(),
                        cell: "bar".to_owned(),
                    },
                )),
            }),
        )
    }

    /// A log that is not protobuf holds events that are given as a protobuf log holds
    /// them just as it holds the events themselves.
    #[tokio::test]
    async fn test_encoded_events_in_a_json_log() -> buck2_error::Result<()> {
        let tmp_dir = TempDir::new()?;
        let events = [Arc::new(make_event()), Arc::new(make_event())];
        let mut records = Vec::new();
        for event in &events {
            StreamValueForWrite::Event(event.event()).encode_for_protobuf_log(&mut records)?;
        }

        let mut written = Vec::new();
        for encoded in [false, true] {
            let log = EventLogPathBuf {
                path: AbsPathBuf::try_from(tmp_dir.path().join(format!("log-{encoded}"))).unwrap(),
                encoding: Encoding::JSON,
            };
            let mut write_event_log = WriteEventLog::new_test(log.clone()).await?;
            if encoded {
                write_event_log.write_encoded_events(&records).await?;
            } else {
                write_event_log.write_events(&events).await?;
            }
            write_event_log.exit().await;
            written.push(std::fs::read_to_string(&log.path)?);
        }

        assert_eq!(written[0].lines().count(), 2);
        assert_eq!(written[0], written[1]);
        Ok(())
    }

    #[tokio::test]
    async fn test_protobuf_decoding_gzip() -> buck2_error::Result<()> {
        test_protobuf_decoding(Encoding::PROTO_GZIP).await
    }

    #[tokio::test]
    async fn test_protobuf_decoding_zstd() -> buck2_error::Result<()> {
        test_protobuf_decoding(Encoding::PROTO_ZSTD).await
    }

    async fn test_protobuf_decoding(encoding: Encoding) -> buck2_error::Result<()> {
        //Create log dir
        let tmp_dir = TempDir::new()?;

        //Create mock event
        let event = make_event();

        // Create event log
        let log = EventLogPathBuf {
            path: AbsPathBuf::try_from(tmp_dir.path().join("log")).unwrap(),
            encoding,
        };

        let mut write_event_log = WriteEventLog::new_test(log.clone()).await?;

        //Log event
        let value = StreamValueForWrite::Event(event.event());
        write_event_log.log_invocation(event.trace_id()?).await?;
        write_event_log.write_ln(&[value]).await?;
        write_event_log.exit().await;

        //Get and decode log
        let (_invocation, mut events) = log.unpack_stream().await?;

        //Get event
        let retrieved_event = match events.try_next().await?.expect("Failed getting log") {
            StreamValue::Event(e) => BuckEvent::try_from(e),
            _ => panic!("expected event"),
        }?;

        //Assert it's the same event created in the beginning
        assert_eq!(retrieved_event.timestamp(), event.timestamp());
        assert_eq!(
            retrieved_event.trace_id().unwrap(),
            event.trace_id().unwrap()
        );
        assert_eq!(retrieved_event.span_id().unwrap(), event.span_id().unwrap());
        assert_eq!(retrieved_event.data(), event.data());

        assert!(
            events.try_next().await.unwrap().is_none(),
            "expecting no more events"
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_tick_makes_valid_log_zstd() -> buck2_error::Result<()> {
        test_tick_makes_valid_log(Encoding::PROTO_ZSTD).await
    }

    async fn test_tick_makes_valid_log(encoding: Encoding) -> buck2_error::Result<()> {
        if cfg!(windows) {
            // Do not want to deal with exclusivity issues on Windows.
            return Ok(());
        }

        let tmp_dir = TempDir::new()?;

        let log = EventLogPathBuf {
            path: AbsPathBuf::try_from(tmp_dir.path().join("test_tick_makes_valid_log.pb.gz"))
                .unwrap(),
            encoding,
        };

        let mut write_event_log = WriteEventLog::new_test(log.clone()).await?;

        let event = make_event();
        let value = StreamValueForWrite::Event(event.event());
        write_event_log.log_invocation(event.trace_id()?).await?;
        write_event_log.write_ln(&[value]).await?;

        assert!(
            log.unpack_stream().await.is_err(),
            "Sanity check: gzip was not flushed, so the log is invalid"
        );

        // Now flush the gzip stream.
        write_event_log.flush_files().await?;

        // Do not close the log, and open it.
        let (_invocation, mut events) = log.unpack_stream().await?;

        let retrieved_event = match events.try_next().await?.expect("Failed getting log") {
            StreamValue::Event(e) => BuckEvent::try_from(e).unwrap(),
            _ => panic!("expecting event"),
        };

        assert_eq!(retrieved_event.timestamp(), event.timestamp());
        assert_eq!(
            retrieved_event.trace_id().unwrap(),
            event.trace_id().unwrap()
        );
        assert_eq!(retrieved_event.span_id(), event.span_id());
        assert_eq!(retrieved_event.data(), event.data());

        match encoding.compression {
            Compression::Gzip | Compression::Zstd => {
                // `tick` does not write compression footer, so even
                // after `tick` the generated file is not a valid
                // compressed file. However, the reader now gracefully
                // handles truncated streams by treating them as
                // end-of-stream.
                assert!(
                    events.try_next().await.unwrap().is_none(),
                    "expecting no more events"
                );
                let (_invocation, frames) = log.unpack_protobuf_frames().await?;
                let frames: Vec<_> = frames.try_collect().await?;
                assert_eq!(
                    frames.len(),
                    1,
                    "the undecoded records also end at the cut-off, without an error"
                );
            }
            Compression::None => unreachable!(),
        }

        Ok(())
    }

    #[tokio::test]
    async fn test_tail_reads_growing_log() -> buck2_error::Result<()> {
        if cfg!(windows) {
            // Do not want to deal with exclusivity issues on Windows.
            return Ok(());
        }

        let tmp_dir = TempDir::new()?;

        let log = EventLogPathBuf {
            path: AbsPathBuf::try_from(tmp_dir.path().join("test_tail_reads_growing_log.pb.zst"))
                .unwrap(),
            encoding: Encoding::PROTO_ZSTD,
        };

        let mut write_event_log = WriteEventLog::new_test(log.clone()).await?;

        let event1 = make_event();
        write_event_log.log_invocation(event1.trace_id()?).await?;
        write_event_log
            .write_ln(&[StreamValueForWrite::Event(event1.event())])
            .await?;
        write_event_log.flush_files().await?;

        let (_invocation, mut events) = log
            .unpack_stream_tailing(TailOptions {
                poll_interval: Duration::from_millis(10),
                idle_timeout: Some(Duration::from_secs(10)),
                writer_state: None,
            })
            .await?;

        let retrieved_event = match events.try_next().await?.expect("Failed getting log") {
            StreamValue::Event(e) => BuckEvent::try_from(e).unwrap(),
            _ => panic!("expecting event"),
        };
        assert_eq!(
            retrieved_event.timestamp(),
            event1.timestamp(),
            "Tailing reader should see the event written before it started"
        );

        // The reader is at the end of the file now; write more and check it comes through.
        let event2 = make_event();
        write_event_log
            .write_ln(&[StreamValueForWrite::Event(event2.event())])
            .await?;
        write_event_log.flush_files().await?;

        let retrieved_event = match events.try_next().await?.expect("Failed getting log") {
            StreamValue::Event(e) => BuckEvent::try_from(e).unwrap(),
            _ => panic!("expecting event"),
        };
        assert_eq!(
            retrieved_event.timestamp(),
            event2.timestamp(),
            "Tailing reader should see an event written after it caught up"
        );

        // Closing the log writes the compression footer, which ends the tail without
        // waiting for the idle timeout.
        write_event_log.exit().await;
        assert!(
            events.try_next().await.unwrap().is_none(),
            "expecting no more events after the log is closed"
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_tail_ends_when_writer_reported_finished() -> buck2_error::Result<()> {
        if cfg!(windows) {
            // Do not want to deal with exclusivity issues on Windows.
            return Ok(());
        }

        let tmp_dir = TempDir::new()?;

        let log = EventLogPathBuf {
            path: AbsPathBuf::try_from(
                tmp_dir
                    .path()
                    .join("test_tail_ends_when_writer_reported_finished.pb.zst"),
            )
            .unwrap(),
            encoding: Encoding::PROTO_ZSTD,
        };

        let mut write_event_log = WriteEventLog::new_test(log.clone()).await?;

        let event = make_event();
        write_event_log.log_invocation(event.trace_id()?).await?;
        write_event_log
            .write_ln(&[StreamValueForWrite::Event(event.event())])
            .await?;
        write_event_log.flush_files().await?;

        // A short idle timeout that the running-writer hint must override: a quiet but
        // known-live writer is not end-of-file.
        let (writer_state_tx, writer_state_rx) = tokio::sync::watch::channel(WriterState::Running);
        let (_invocation, mut events) = log
            .unpack_stream_tailing(TailOptions {
                poll_interval: Duration::from_millis(10),
                idle_timeout: Some(Duration::from_millis(50)),
                writer_state: Some(writer_state_rx),
            })
            .await?;

        let retrieved_event = match events.try_next().await?.expect("Failed getting log") {
            StreamValue::Event(e) => BuckEvent::try_from(e).unwrap(),
            _ => panic!("expecting event"),
        };
        assert_eq!(
            retrieved_event.timestamp(),
            event.timestamp(),
            "Tailing reader should catch up on the already-written event"
        );

        // The writer never closes the log and the idle timeout has long passed, but the
        // writer is reported running: the stream must keep waiting rather than end.
        let quiet = tokio::time::timeout(Duration::from_millis(300), events.try_next()).await;
        assert!(
            quiet.is_err(),
            "a quiet but running writer should not end the stream at the idle timeout"
        );

        // Reporting the writer finished must end the stream after the grace period
        // instead of tailing forever.
        writer_state_tx.send(WriterState::Finished).unwrap();
        assert!(
            events.try_next().await.unwrap().is_none(),
            "expecting the stream to end after the writer is reported finished"
        );

        Ok(())
    }

    /// The size of the window of the zstd stream in `log`, as its power of two. A stream has a
    /// larger window the higher the level it is compressed at.
    fn zstd_window_log(log: &AbsPath) -> buck2_error::Result<u8> {
        let log = std::fs::read(log)?;
        // After the magic number and the frame header descriptor. A stream that is written
        // without its size being known ahead says the size of its window.
        Ok(10 + (log[5] >> 3))
    }

    /// A log that its uploader compresses again is written at a lower level of compression,
    /// and holds the same events.
    #[tokio::test]
    async fn test_log_that_is_recompressed_for_upload() -> buck2_error::Result<()> {
        let events: Vec<_> = (0..100).map(|_| Arc::new(make_event())).collect();
        let mut windows = Vec::new();
        for recompressed_for_upload in [false, true] {
            let dir = TempDir::new()?;
            let files = EventLogFiles::Command {
                logdir: AbsNormPathBuf::try_from(dir.path().canonicalize()?)?,
                command_name: "build".to_owned(),
                retained_event_logs: 2,
                recompressed_for_upload,
            };
            let mut log = WriteEventLog::new(
                files,
                AbsWorkingDir::current_dir()?,
                sanitized_argv(),
                SystemTime::UNIX_EPOCH,
                None,
            );
            log.write_events(&events).await?;
            let path = log.command_log().unwrap().to_owned();
            log.exit().await;

            windows.push(zstd_window_log(&path)?);
            let (_invocation, read) = EventLogPathBuf::infer(path)?.unpack_stream().await?;
            let read: Vec<StreamValue> = read.try_collect().await?;
            assert_eq!(read.len(), events.len());
        }

        assert!(windows[1] < windows[0], "{windows:?}");
        Ok(())
    }

    /// The writer of a command's event log holds the log's writer lock from when it opens the
    /// log until it has written all of it.
    #[tokio::test]
    async fn test_writer_lock_is_held_while_the_log_is_written() -> buck2_error::Result<()> {
        let dir = TempDir::new()?;
        let files = EventLogFiles::Command {
            logdir: AbsNormPathBuf::try_from(dir.path().canonicalize()?)?,
            command_name: "build".to_owned(),
            retained_event_logs: 2,
            recompressed_for_upload: false,
        };
        let mut log = WriteEventLog::new(
            files,
            AbsWorkingDir::current_dir()?,
            sanitized_argv(),
            SystemTime::UNIX_EPOCH,
            None,
        );
        assert!(log.command_log().is_none());

        log.write_events(&[Arc::new(make_event())]).await?;
        let path = log.command_log().unwrap().to_owned();
        assert!(path.exists());
        assert!(!is_writer_finished(&path).await?);

        log.exit().await;
        assert!(is_writer_finished(&path).await?);
        Ok(())
    }

    #[test]
    fn test_stream_value_serialize_to_protobuf_length_delimited() {
        let event = make_event();
        let mut actual = Vec::new();
        StreamValueForWrite::Event(event.event())
            .serialize_to_protobuf_length_delimited(&mut actual)
            .unwrap();
        let expected = buck2_cli_proto::CommandProgress {
            progress: Some(command_progress::Progress::Event(event.into())),
        }
        .encode_length_delimited_to_vec();
        assert_eq!(expected, actual);
    }
}
