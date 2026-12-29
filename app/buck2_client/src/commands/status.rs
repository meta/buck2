/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::io;
use std::time::Duration;

use buck2_cli_proto::StatusResponse;
use buck2_client_ctx::client_ctx::ClientCommandContext;
use buck2_client_ctx::common::BuckArgMatches;
use buck2_client_ctx::daemon::client::connect::BuckdConnectOptions;
use buck2_client_ctx::daemon::client::connect::buckd_connect_timeout;
use buck2_client_ctx::daemon::client::connect::connect_buckd;
use buck2_client_ctx::daemon::client::connect::existing_daemon_status;
use buck2_client_ctx::events_ctx::EventsCtx;
use buck2_client_ctx::subscribers::stdout_stderr_forwarder::StdoutStderrForwarder;
use buck2_common::daemon_dir::DaemonDir;
use buck2_core::soft_error;
use buck2_error::conversion::from_any_with_tag;
use buck2_error::internal_error;
use humantime::format_duration;
use walkdir::WalkDir;

#[derive(Debug, clap::Parser)]
#[clap(about = "Buckd status")]
pub struct StatusCommand {
    #[clap(long, help = "Whether to include a state snapshot in the output.")]
    snapshot: bool,
    #[clap(long, help = "Enable printing status for all running buckd")]
    all: bool,
    #[clap(long, help = "Enable printing metrics from the Tokio runtime")]
    include_tokio_runtime_metrics: bool,
}

impl StatusCommand {
    pub fn exec(
        self,
        _matches: BuckArgMatches<'_>,
        ctx: ClientCommandContext<'_>,
    ) -> buck2_error::Result<()> {
        ctx.with_runtime(|ctx| async move {
            let mut events_ctx = EventsCtx::new(None, vec![Box::new(StdoutStderrForwarder)]);
            if self.all {
                let mut daemon_dirs = Vec::new();
                let root = ctx.paths()?.roots.common_buckd_dir()?;
                let walker = WalkDir::new(&root).follow_links(false).into_iter();
                for entry in walker {
                    let entry = match entry {
                        Ok(entry) => entry,
                        // The directory is created by the first daemon, and a daemon's files go
                        // away as it exits, so a missing path means there is no daemon there.
                        Err(e)
                            if e.io_error()
                                .is_some_and(|e| e.kind() == io::ErrorKind::NotFound) =>
                        {
                            continue;
                        }
                        Err(e) => return Err(from_any_with_tag(e, buck2_error::ErrorTag::Tier0)),
                    };
                    if entry.file_type().is_dir() {
                        let dir = DaemonDir {
                            path: entry.into_path().try_into()?,
                        };

                        if dir.buckd_info().exists() {
                            daemon_dirs.push(dir);
                        }
                    }
                }

                let timeout = buckd_connect_timeout()?;
                let mut statuses = Vec::new();
                for dir in daemon_dirs {
                    let status = existing_daemon_status(
                        &dir,
                        timeout,
                        self.snapshot,
                        self.include_tokio_runtime_metrics,
                    )
                    .await;
                    match status {
                        Ok(status) => statuses.push(process_status(status)?),
                        Err(error) => {
                            tracing::debug!("No status from the daemon in `{}`: {:#}", dir, error)
                        }
                    }
                }

                buck2_client_ctx::println!("{}", serde_json::to_string_pretty(&statuses)?)?;
            } else {
                match connect_buckd(
                    BuckdConnectOptions::ExistingOnly,
                    &mut events_ctx,
                    ctx.paths()?,
                )
                .await
                {
                    Err(_) => {
                        buck2_client_ctx::eprintln!("no buckd running")?;
                        // Should this be an error?
                    }
                    Ok(mut client) => {
                        let json_status = process_status(
                            client
                                .with_flushing()
                                .status(
                                    &mut events_ctx,
                                    self.snapshot,
                                    self.include_tokio_runtime_metrics,
                                )
                                .await?,
                        )?;
                        buck2_client_ctx::println!(
                            "{}",
                            serde_json::to_string_pretty(&json_status)?
                        )?;
                    }
                }
            }

            Ok(())
        })
    }
}

fn timestamp_to_string(seconds: i64, nanos: i32) -> buck2_error::Result<String> {
    Ok(jiff::Timestamp::new(seconds, nanos)
        .map_err(|_| internal_error!("Incorrect seconds/nanos argument"))?
        .strftime("%Y-%m-%dT%H:%M:%SZ")
        .to_string())
}

fn duration_to_string(duration: Duration) -> String {
    let duration = Duration::from_secs(duration.as_secs());
    format_duration(duration).to_string()
}

pub(crate) fn process_status(status: StatusResponse) -> buck2_error::Result<serde_json::Value> {
    let timestamp = match status.start_time {
        None => "unknown".to_owned(),
        Some(timestamp) => timestamp_to_string(timestamp.seconds, timestamp.nanos)?,
    };
    let uptime = match status.uptime {
        None => "unknown".to_owned(),
        Some(uptime) => {
            // Saturating: this is display-only, and the daemon shouldn't be trusted to
            // report a well-formed value.
            if uptime.seconds < 0 || !(0..=999_999_999).contains(&uptime.nanos) {
                soft_error!(
                    "daemon_status_invalid_uptime",
                    internal_error!(
                        "Daemon reported out-of-range uptime: {}s {}ns",
                        uptime.seconds,
                        uptime.nanos
                    )
                );
            }
            let uptime = Duration::new(
                uptime.seconds.max(0) as u64,
                uptime.nanos.clamp(0, 999_999_999) as u32,
            );
            duration_to_string(uptime)
        }
    };

    let mut process_info = serde_json::to_value(status.process_info)?;
    if let Some(info) = process_info.as_object_mut() {
        // Status output is logged and pasted around; the daemon's auth secret must not go with it.
        info.remove("auth_token");
    }

    let mut value = serde_json::json!({
        "start_time": timestamp,
        "uptime": uptime,
        "process_info": process_info,
        "daemon_constraints": serde_json::to_value(status.daemon_constraints)?,
        "snapshot": serde_json::to_value(status.snapshot)?,
        "project_root": status.project_root,
        "isolation_dir": status.isolation_dir,
        "forkserver_pid": serde_json::to_value(status.forkserver_pid)?,
        "supports_vpnless": status.supports_vpnless.unwrap_or_default(),
        "http2": status.http2,
        "io_provider": status.io_provider,
        "allprocs_cgroup_path": status.allprocs_cgroup_path,
        "active_commands": serde_json::to_value(status.active_commands)?,
    });

    if let Some(tokio_runtime_metrics) = status.tokio_runtime_metrics {
        value["tokio_runtime_metrics"] = serde_json::to_value(tokio_runtime_metrics)?;
    }

    if let Some(valid_working_directory) = status.valid_working_directory {
        value["valid_working_directory"] = serde_json::to_value(valid_working_directory)?;
    }

    if let Some(valid_buck_out_mount) = status.valid_buck_out_mount {
        value["valid_buck_out_mount"] = serde_json::to_value(valid_buck_out_mount)?;
    }

    Ok(value)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use buck2_cli_proto::DaemonProcessInfo;
    use buck2_cli_proto::StatusResponse;

    use crate::commands::status::duration_to_string;
    use crate::commands::status::process_status;
    use crate::commands::status::timestamp_to_string;

    #[test]
    fn test_timestamp_to_string() {
        // Check with `TZ=UTC date -r 1662516832 -Iseconds`.
        assert_eq!(
            "2022-09-07T02:13:52Z",
            timestamp_to_string(1662516832, 123).unwrap(),
        );
    }

    #[test]
    fn test_duration_to_string() {
        assert_eq!(
            "1h 2m 3s",
            duration_to_string(Duration::new(3600 + 120 + 3, 123456789))
        );
    }

    #[test]
    fn test_process_status_omits_auth_token() {
        let status = StatusResponse {
            process_info: Some(DaemonProcessInfo {
                pid: 123,
                endpoint: "tcp:1".to_owned(),
                version: "version".to_owned(),
                auth_token: "secret-token".to_owned(),
                pid_start_time: 0,
                ..Default::default()
            }),
            ..Default::default()
        };

        let value = process_status(status).unwrap();

        assert_eq!(value["process_info"]["pid"], 123);
        assert!(
            value["process_info"].get("auth_token").is_none(),
            "status output must not contain the daemon auth token: {}",
            value["process_info"]
        );
    }
}
