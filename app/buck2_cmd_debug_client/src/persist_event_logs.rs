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

use buck2_client_ctx::client_ctx::ClientCommandContext;
use buck2_client_ctx::common::BuckArgMatches;
use buck2_client_ctx::events_ctx::EventsCtx;
use buck2_client_ctx::exit_result::ExitResult;
use buck2_common::chunk_reader::ChunkReader;
use buck2_common::manifold;
use buck2_common::manifold::BucketsConfig;
use buck2_common::manifold::ManifoldChunkedUploader;
use buck2_common::manifold::ManifoldClient;
use buck2_core::buck2_env;
use buck2_core::soft_error_or_panic;
use buck2_data::InstantEvent;
use buck2_data::PersistEventLogSubprocess;
use buck2_data::instant_event::Data;
use buck2_error::BuckErrorContext;
use buck2_event_log::recompress::Recompressor;
use buck2_event_log::ttl::manifold_event_log_ttl;
use buck2_event_log::writer_lock::is_writer_finished;
use buck2_events::BuckEvent;
use buck2_events::daemon_id::DaemonId;
use buck2_events::sink::remote::RemoteEventSink;
use buck2_events::sink::remote::ScribeConfig;
use buck2_events::sink::remote::new_remote_event_sink_if_enabled;
use buck2_fs::paths::abs_path::AbsPathBuf;
use buck2_wrapper_common::invocation_id::TraceId;
use tokio::fs::File;
use tokio::io;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncSeekExt;
use tokio::time::Duration;
use tokio::time::Instant;
use tokio::time::sleep;

const MAX_WAIT: Duration = Duration::from_mins(5);

#[derive(Debug, buck2_error::Error)]
#[buck2(tag = Tier0)]
pub(crate) enum PersistEventLogError {
    #[error("Read more bytes than are available")]
    ReadBytesOverflow,
}

/// Upload to Manifold the binary event log that another process writes to disk, while it is
/// written: until that process releases the log's writer lock. The log is this command's
/// stdin: the process that starts it opens the log, which can be removed before this starts.
///
/// This command is launched by the buck client to continue log streaming
/// after client command finishes. It is not intended to be used directly.
#[derive(Debug, clap::Parser)]
pub struct PersistEventLogsCommand {
    #[clap(long, help = "Name this log will take in Manifold")]
    manifold_name: String,
    #[clap(
        long,
        help = "Where this log is written to on disk, which says where its writer lock is"
    )]
    local_path: String,
    #[clap(
        long,
        help = "UUID of invocation that called this subcommand for logging purposes"
    )]
    trace_id: TraceId,
    #[clap(
        long,
        help = "Compress the log again for the upload, at the level that event logs are compressed at"
    )]
    recompress: bool,
}

impl PersistEventLogsCommand {
    pub fn exec(
        self,
        _matches: BuckArgMatches<'_>,
        ctx: ClientCommandContext<'_>,
        events_ctx: &mut EventsCtx,
    ) -> ExitResult {
        buck2_core::facebook_only();
        events_ctx.log_invocation_record = false;
        let sink = create_scribe_sink(&ctx)?;
        let trace_id = self.trace_id.clone();
        let buckets_config = ctx.buckets_config()?;

        ctx.with_runtime(|_ctx| async move {
            let (local_result, remote_result, progress) =
                self.read_and_upload(buckets_config).await;

            let (local_error_messages, local_error_category, local_success) =
                status_from_result(local_result);
            let (remote_error_messages, remote_error_category, remote_success) =
                status_from_result(remote_result);

            let event_to_send = PersistEventLogSubprocess {
                local_error_messages,
                local_error_category,
                local_success,
                remote_error_messages,
                remote_error_category,
                remote_success,
                metadata: buck2_events::metadata::collect(&DaemonId::null()),
                read_bytes: Some(progress.read_bytes),
                uploaded_bytes: Some(progress.uploaded_bytes),
            };
            if let Ok(Some(path)) = buck2_env!(
                "BUCK2_TEST_PERSIST_EVENT_LOG_REPORT",
                applicability = testing
            ) && let Ok(report) = serde_json::to_string(&event_to_send)
            {
                let _ignored = std::fs::write(path, report);
            }
            dispatch_event_to_scribe(sink.as_ref(), &trace_id, event_to_send).await;
        });
        ExitResult::success()
    }

    /// Returns what became of reading the log, what became of uploading it, and how far
    /// both got.
    async fn read_and_upload(
        self,
        buckets_config: Option<BucketsConfig>,
    ) -> (buck2_error::Result<()>, buck2_error::Result<()>, Progress) {
        let mut progress = Progress::default();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let (file, watched) = match log_from_stdin().await {
            Ok(files) => files,
            Err(e) => {
                return (
                    Err(e),
                    Err(buck2_error::buck2_error!(
                        buck2_error::ErrorTag::Tier0,
                        "Not tried"
                    )),
                    progress,
                );
            }
        };
        let watch = watch_task(&self.local_path, watched, tx);
        let upload = upload_task(
            file,
            rx,
            buckets_config,
            self.manifold_name,
            self.recompress,
            &mut progress,
        );

        // Wait for both tasks to finish.
        let (local_result, remote_result) = tokio::join!(watch, upload);
        (local_result, remote_result, progress)
    }
}

/// How many bytes of the log's file the uploader read, and how many bytes it uploaded.
#[derive(Default)]
struct Progress {
    read_bytes: u64,
    uploaded_bytes: u64,
}

/// How often the size of the log is looked at.
const WATCH_INTERVAL: Duration = Duration::from_millis(100);

/// Reports how much of the log at `local_path` its writer has written, until the writer no
/// longer writes it. The size is that of `file`, the open log, and not of what is at the path:
/// a log is removed as soon as it is written, to make room for newer logs.
async fn watch_task(
    local_path: &str,
    file: File,
    tx: tokio::sync::mpsc::UnboundedSender<u64>,
) -> buck2_error::Result<()> {
    let local_path = AbsPathBuf::new(local_path)?;
    let mut reported = 0;
    loop {
        // Asked before the size is read: a writer that is finished has written all of the log.
        let finished = is_writer_finished(&local_path).await?;
        let len = file.metadata().await?.len();
        if len > reported {
            let _ignored = tx.send(len - reported); // If this errors, that means the upload task died.
            reported = len;
        }
        if finished {
            return Ok(());
        }
        sleep(WATCH_INTERVAL).await;
    }
}

/// The log, which is this process's stdin, to upload it and to watch its size.
async fn log_from_stdin() -> Result<(File, File), buck2_error::Error> {
    let stdin = std::io::stdin();
    #[cfg(unix)]
    let log = std::os::fd::AsFd::as_fd(&stdin).try_clone_to_owned();
    #[cfg(windows)]
    let log = std::os::windows::io::AsHandle::as_handle(&stdin).try_clone_to_owned();
    let log = log.buck_error_context("Failed to take the event log from stdin")?;
    let file = File::from_std(std::fs::File::from(log));
    let watched = file.try_clone().await?;
    Ok((file, watched))
}

async fn upload_task(
    file: File,
    mut rx: tokio::sync::mpsc::UnboundedReceiver<u64>,
    buckets_config: Option<BucketsConfig>,
    manifold_name: String,
    recompress: bool,
    progress: &mut Progress,
) -> buck2_error::Result<()> {
    let manifold_client = ManifoldClient::new_with_config(buckets_config).await?;
    // No need to do more work if we don't have an endpoint configured (default
    // in OSS)
    if !manifold_client.will_upload() {
        return Ok(());
    }
    let manifold_path = format!("flat/{manifold_name}");
    let mut uploader = Uploader::new(file, &manifold_path, &manifold_client, recompress)?;
    let result = upload_while_written(&mut uploader, &mut rx).await;
    *progress = uploader.progress();
    result
}

/// Uploads the log for as long as `rx` says that more of it is written, and then the rest.
async fn upload_while_written(
    uploader: &mut Uploader<'_>,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<u64>,
) -> buck2_error::Result<()> {
    loop {
        tokio::select! {
            res = rx.recv() => {
                match res {
                    Some(n) => {
                        uploader.bump_total_bytes(n);
                        uploader.upload_full_chunks().await?;
                    },
                    // This indicates that we have finished writing to the log file
                    None => break
                }
            }
            _ = sleep(uploader.wait()) => {
                // We have waited enough since the last upload
                uploader.upload_what_there_is().await?;
            }
        }
    }

    // When tx gets dropped, rx will return None
    uploader.upload_rest().await
}

/// What was read from the log's file and is not uploaded, as it is to be uploaded.
enum Pending {
    /// The bytes of the file.
    AsWritten(Vec<u8>),
    /// The data of the file, compressed again.
    Recompressed(Recompressor),
}

impl Pending {
    /// Takes what `file` has. Returns how many bytes of the file that is.
    async fn read(&mut self, mut file: impl AsyncRead + Unpin) -> buck2_error::Result<usize> {
        let read_error = "Error reading chunk";
        match self {
            Self::AsWritten(bytes) => file.read_to_end(bytes).await.buck_error_context(read_error),
            Self::Recompressed(recompressor) => {
                let mut piece = Vec::new();
                let len = file
                    .read_to_end(&mut piece)
                    .await
                    .buck_error_context(read_error)?;
                recompressor.write(&piece).await?;
                Ok(len)
            }
        }
    }

    /// Has all of what was taken be in `bytes`.
    async fn flush(&mut self) -> buck2_error::Result<()> {
        match self {
            Self::AsWritten(..) => Ok(()),
            Self::Recompressed(recompressor) => recompressor.flush().await,
        }
    }

    /// Has the end of what is uploaded be in `bytes`, once the file has no more.
    async fn finish(&mut self) -> buck2_error::Result<()> {
        match self {
            Self::AsWritten(..) => Ok(()),
            Self::Recompressed(recompressor) => recompressor.finish().await,
        }
    }

    /// What is to upload next, for the uploader to take from.
    fn bytes(&mut self) -> &mut Vec<u8> {
        match self {
            Self::AsWritten(bytes) => bytes,
            Self::Recompressed(recompressor) => recompressor.output(),
        }
    }
}

/// Provides methods to:
/// - decide when to upload a chunk of the log file
/// - do the actual upload, which is mostly managed by `ManifoldChunkedUploader`
struct Uploader<'a> {
    file: File,
    manifold: ManifoldChunkedUploader<'a>,
    chunk_size: usize,
    pending: Pending,
    /// How many bytes the file has, and how many of them were read.
    total_bytes: u64,
    read_bytes: u64,
    last_upload_attempt: Instant,
}

impl<'a> Uploader<'a> {
    fn new(
        file: File,
        manifold_path: &'a str,
        manifold_client: &'a ManifoldClient,
        recompress: bool,
    ) -> buck2_error::Result<Self> {
        let manifold = manifold_client.start_chunked_upload(
            manifold::Bucket::EVENT_LOGS,
            manifold_path,
            manifold_event_log_ttl()?,
        );

        Ok(Self {
            file,
            manifold,
            chunk_size: usize::try_from(ChunkReader::new()?.chunk_size())?,
            pending: if recompress {
                Pending::Recompressed(Recompressor::new())
            } else {
                Pending::AsWritten(Vec::new())
            },
            total_bytes: 0,
            read_bytes: 0,
            last_upload_attempt: Instant::now(),
        })
    }

    /// Reads from the file until a chunk is pending or the file has no more. Returns whether
    /// a chunk is pending.
    async fn fill_chunk(&mut self) -> buck2_error::Result<bool> {
        loop {
            let pending = self.pending.bytes().len();
            if pending >= self.chunk_size {
                return Ok(true);
            }
            let unread = self
                .total_bytes
                .checked_sub(self.read_bytes)
                .ok_or(PersistEventLogError::ReadBytesOverflow)?;
            if unread == 0 {
                return Ok(false);
            }
            let wanted = u64::try_from(self.chunk_size - pending)?.min(unread);
            self.file
                .seek(io::SeekFrom::Start(self.read_bytes))
                .await
                .buck_error_context("Failed to seek log file")?;
            let len = self.pending.read((&mut self.file).take(wanted)).await?;
            if len == 0 {
                // The file is shorter than its size was said to be.
                return Err(PersistEventLogError::ReadBytesOverflow.into());
            }
            self.read_bytes += u64::try_from(len)?;
        }
    }

    /// Uploads at most 'chunk size' bytes of what is pending to Manifold.
    async fn upload_chunk(&mut self) -> buck2_error::Result<()> {
        let pending = self.pending.bytes();
        let chunk: Vec<u8> = pending
            .drain(..self.chunk_size.min(pending.len()))
            .collect();
        self.last_upload_attempt = Instant::now();
        self.manifold.write(chunk.into()).await
    }

    /// Uploads the chunks that the file fills.
    async fn upload_full_chunks(&mut self) -> buck2_error::Result<()> {
        while self.fill_chunk().await? {
            self.upload_chunk().await?;
        }
        Ok(())
    }

    /// Uploads a chunk of what the file has, though it may not fill one.
    async fn upload_what_there_is(&mut self) -> buck2_error::Result<()> {
        self.last_upload_attempt = Instant::now();
        self.fill_chunk().await?;
        self.pending.flush().await?;
        if !self.pending.bytes().is_empty() {
            self.upload_chunk().await?;
        }
        Ok(())
    }

    /// Uploads what is left of the file, which is no longer written.
    async fn upload_rest(&mut self) -> buck2_error::Result<()> {
        self.upload_full_chunks().await?;
        self.pending.finish().await?;
        while self.pending.bytes().len() > self.chunk_size {
            self.upload_chunk().await?;
        }
        // The last chunk, which can be smaller than the others.
        self.upload_chunk().await
    }

    fn progress(&self) -> Progress {
        Progress {
            read_bytes: self.read_bytes,
            uploaded_bytes: self.manifold.position(),
        }
    }

    fn bump_total_bytes(&mut self, n: u64) {
        self.total_bytes += n
    }

    fn wait(&self) -> Duration {
        MAX_WAIT.saturating_sub(Instant::now() - self.last_upload_attempt)
    }
}

fn status_from_result(res: buck2_error::Result<()>) -> (Vec<String>, Option<String>, bool) {
    // Returns a tuple of error messages, error category, and success/failure
    if let Err(e) = res {
        let status = (
            vec![e.to_string()],
            Some(categorize_error(&e).to_owned()),
            false,
        );
        soft_error_or_panic!(categorize_error(&e), e);
        status
    } else {
        (vec![], None, true)
    }
}

fn categorize_error(err: &buck2_error::Error) -> &'static str {
    // This is for internal error tracking in `logview buck2`
    // Each category should point to 1 root cause
    // In case any of this is to be changed, just give a heads up
    // to anybody who may be actively tracking these errors
    let err_msg = format!("{err:#}");
    if err_msg.contains("CertificateRequired") {
        "persist_log_certificate_required"
    } else if err_msg.contains("No space left on device") {
        "persist_log_no_space_on_device"
    } else if err_msg.contains("Timed out while making request") {
        "persist_log_http_write_timeout"
    } else if err_msg.contains("Input/output error") {
        "persist_log_input_output_error"
    } else if err_msg.contains("failed to lookup address information") {
        "persist_log_dns_failed_lookup"
    } else if err_msg.contains("BadCertificate") {
        "persist_log_bad_certificate"
    } else if err_msg.contains("connection reset") {
        "persist_log_connection_reset"
    } else if err_msg.contains("Broken pipe") {
        "persist_log_broken_pipe"
    } else if err_msg.contains("Error loading system root certificates") {
        "persist_log_error_loading_system_root_certs"
    } else {
        "persist_log_other"
    }
}

async fn dispatch_event_to_scribe(
    sink: Option<&RemoteEventSink>,
    invocation_id: &TraceId,
    result: PersistEventLogSubprocess,
) {
    let data = Some(Data::PersistEventLogSubprocess(result));
    let event = InstantEvent { data };
    if let Some(sink) = sink {
        let _res = sink
            .send_now(BuckEvent::new(
                SystemTime::now(),
                invocation_id.to_owned(),
                None,
                None,
                event.into(),
            ))
            .await;
    }
}

fn create_scribe_sink(ctx: &ClientCommandContext) -> buck2_error::Result<Option<RemoteEventSink>> {
    new_remote_event_sink_if_enabled(ctx.fbinit(), ScribeConfig::default())
}

#[cfg(test)]
mod tests {
    use buck2_error::buck2_error;

    use super::*;

    #[test]
    fn test_categorize_error() {
        let err = buck2_error!(buck2_error::ErrorTag::Environment, "CertificateRequired");
        assert_eq!(categorize_error(&err), "persist_log_certificate_required");

        let err = buck2_error!(buck2_error::ErrorTag::Tier0, "Some other error");
        assert_eq!(categorize_error(&err), "persist_log_other");
    }
}
