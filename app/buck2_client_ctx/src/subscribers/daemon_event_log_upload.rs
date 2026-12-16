/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use buck2_core::soft_error;
use buck2_error::ExitCode;
use buck2_error::buck2_error;
use buck2_event_log::FutureChildOutput;
use buck2_event_log::wait_for_child_and_log;
use buck2_event_log::write::start_event_log_uploader;
use buck2_event_log::writer_lock::wait_for_writer;
use buck2_events::BuckEvent;
use buck2_fs::paths::abs_path::AbsPathBuf;

use crate::exit_result::ExitResult;
use crate::subscribers::subscriber::EventSubscriber;

/// Has the event log of a command uploaded when the daemon writes it, and has the command wait
/// for the daemon to finish it. The client starts the process that uploads it, as it does for
/// a log it writes itself, so that the upload does not end with the daemon.
#[derive(Default)]
pub(crate) struct DaemonEventLogUpload {
    /// The log, once the daemon has said where it is.
    log: Option<AbsPathBuf>,
    /// The process that uploads the log.
    uploader: Option<FutureChildOutput>,
    /// Whether the command was interrupted, as Ctrl-C does.
    interrupted: bool,
}

/// How long the client waits, when its command ends, for the daemon to finish the log.
const WRITER_LIMIT: Duration = Duration::from_secs(10);

#[async_trait]
impl EventSubscriber for DaemonEventLogUpload {
    fn name(&self) -> &'static str {
        "daemon event log upload"
    }

    async fn handle_events(&mut self, events: &[Arc<BuckEvent>]) -> buck2_error::Result<()> {
        for event in events {
            if let buck2_data::buck_event::Data::Instant(instant) = event.data()
                && let Some(buck2_data::instant_event::Data::DaemonEventLog(log)) = &instant.data
            {
                let path = AbsPathBuf::new(&log.path)?;
                // Kept first: the command waits for the log also if its upload cannot start.
                self.log = Some(path.clone());
                self.uploader = start_event_log_uploader(
                    &path,
                    &event.trace_id()?,
                    log.recompressed_for_upload,
                )?;
            }
        }
        Ok(())
    }

    fn handle_exit_result(&mut self, result: &ExitResult) {
        self.interrupted = matches!(result.exit_code(), Some(ExitCode::SignalInterrupt));
    }

    async fn finalize(self: Box<Self>) -> buck2_error::Result<()> {
        // An interrupted command does not wait: its user is waiting for it to exit, and a
        // daemon that does not respond is a reason to interrupt it. The daemon ends the log
        // of a command whose client is gone on its own, and the uploader reads it until then.
        if self.interrupted {
            return Ok(());
        }
        // The daemon finishes the log after it has sent the command's result. The command
        // returns once the log is whole, so that what reads the log next finds all of it.
        let finished = match &self.log {
            Some(log) => wait_for_writer(log, WRITER_LIMIT).await,
            None => Ok(true),
        };
        // Reported before the wait for the uploader, which may take what is left of the time
        // that the client's subscribers have to finish in.
        match &finished {
            Ok(true) => {}
            Ok(false) => {
                soft_error!(
                    "daemon_event_log_unfinished",
                    buck2_error!(
                        buck2_error::ErrorTag::Tier0,
                        "The daemon did not finish the event log within {}s of the command's end",
                        WRITER_LIMIT.as_secs()
                    )
                );
            }
            Err(e) => {
                soft_error!("daemon_event_log_unfinished", e.clone());
            }
        }
        // The uploader reads the log until its writer is finished: there is nothing to wait
        // for while it is not.
        if matches!(finished, Ok(true))
            && let Some(uploader) = self.uploader
        {
            wait_for_child_and_log(uploader, "Event Log").await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use buck2_common::argv::Argv;
    use buck2_common::argv::ExpandedArgv;
    use buck2_event_log::write::EventLogFiles;
    use buck2_event_log::write::WriteEventLog;
    use buck2_fs::paths::abs_norm_path::AbsNormPathBuf;
    use buck2_fs::working_dir::AbsWorkingDir;
    use buck2_wrapper_common::invocation_id::TraceId;

    use super::*;

    /// A command that was interrupted does not wait for a log that the daemon is still
    /// writing.
    #[tokio::test]
    async fn test_interrupted_command_does_not_wait_for_the_log() -> buck2_error::Result<()> {
        let dir = tempfile::tempdir()?;
        let dir = AbsNormPathBuf::try_from(dir.path().canonicalize()?)?;
        // The daemon's writer, which holds the log's writer lock until it ends the log.
        let mut writer = WriteEventLog::new(
            EventLogFiles::Command {
                logdir: dir.clone(),
                command_name: "build".to_owned(),
                retained_event_logs: 2,
                recompressed_for_upload: true,
            },
            AbsWorkingDir::unchecked_new(dir),
            Argv {
                argv: Vec::new(),
                expanded_argv: ExpandedArgv::from_literals(Vec::new()),
            }
            .no_need_to_sanitize(),
            SystemTime::now(),
            None,
        );
        writer.open(TraceId::new(), SystemTime::now()).await?;
        let log = writer.command_log().expect("the log is open").to_owned();
        let mut upload = Box::new(DaemonEventLogUpload {
            log: Some(log),
            ..Default::default()
        });

        upload.handle_exit_result(&ExitResult::signal_interrupt());
        let finalized = tokio::time::timeout(Duration::from_secs(2), upload.finalize()).await;

        assert!(finalized.is_ok(), "The command waited for the log");
        writer.exit().await;
        Ok(())
    }
}
