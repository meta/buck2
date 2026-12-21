/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::time::Duration;
use std::time::Instant;

use buck2_cli_proto::daemon_api_client::*;
use buck2_cli_proto::*;
use buck2_data::error::ErrorTag;
use buck2_error::buck2_error;
use buck2_wrapper_common::kill;
use buck2_wrapper_common::pid::Pid;
use sysinfo::ProcessRefreshKind;
use sysinfo::ProcessesToUpdate;
use sysinfo::System;
use sysinfo::UpdateKind;
use tonic::Request;
use tonic::codegen::InterceptedService;
use tonic::transport::Channel;

use crate::daemon::client::BuckdLifecycleLock;
#[cfg(unix)]
use crate::daemon::client::BuckdStartupLock;
use crate::daemon::client::connect::BuckAddAuthTokenInterceptor;
use crate::daemon::client::connect::BuckdProcessInfo;
use crate::daemon::client::connect::buckd_connect_timeout;
use crate::startup_deadline::StartupDeadline;

mod unidaemon;
pub use unidaemon::TenantShutdownCommand;
pub use unidaemon::kill_unidaemon_tenant;
pub(crate) use unidaemon::stop_unidaemon;

const GRACEFUL_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(4);
/// Kill request does not wait for the process to exit.
const KILL_REQUEST_TIMEOUT: Duration = Duration::from_secs(3);
const FORCE_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

pub async fn kill_command_impl(
    lifecycle_lock: &BuckdLifecycleLock,
    reason: &str,
    quiet: bool,
) -> buck2_error::Result<()> {
    #[cfg(unix)]
    BuckdStartupLock::wait_and_fence_in_flight_startup_with_lifecycle(
        lifecycle_lock,
        StartupDeadline::duration_from_now(buckd_connect_timeout()?.max(Duration::from_secs(10)))?,
    )
    .await?;

    let process = match BuckdProcessInfo::load_if_exists(lifecycle_lock.daemon_dir()) {
        Ok(Some(p)) => p,
        Ok(None) => {
            if !quiet {
                crate::eprintln!("no buckd server running")?;
            }
            return Ok(());
        }
        Err(e) => {
            tracing::debug!("No BuckdProcessInfo: {:#}", e);
            crate::eprintln!("no buckd server running")?;
            return Ok(());
        }
    };

    let buckd = tokio::time::timeout(buckd_connect_timeout()?, async {
        let channel = process.create_channel().await.map_err(|e| (e, false))?;
        channel.upgrade().await.map_err(|e| (e, true))
    })
    .await;

    let pid = match buckd {
        Ok(Ok(mut buckd)) => {
            crate::eprintln!("killing buckd server")?;
            Some(buckd.kill(reason).await?)
        }
        Ok(Err((e, connected))) => {
            // No time out: we just errored out. This is likely indicative that there is no
            // buckd (i.e. our connection got rejected), so let's check for this and then
            // provide some information.

            // TODO(minglunli): Look into checking for explicit 'Connection Refused' or something more
            // concretely pointing to `no server running` instead of all transport errors
            if e.has_tag(ErrorTag::ServerTransportError) {
                // OK, looks like the server
                tracing::debug!("Connect failed with a Tonic error: {:#}", e);
                crate::eprintln!("no buckd server running")?;
                None
            } else {
                crate::eprintln!(
                    "unexpected error connecting to Buck2: {:#} \
                            (no buckd server running?)",
                    e
                )?;
                // A daemon that accepted the connection but cannot be talked to still holds its
                // tenant's disk lock, so stop it for `clean` to proceed; but only the daemon
                // that wrote this record, never whatever now has its pid or its port.
                if connected && process.recorded_daemon_is_running() {
                    match process.hard_kill().await {
                        Ok(()) => Some(process.pid()?),
                        Err(error) => {
                            tracing::warn!("Could not stop the unreachable daemon: {error:#}");
                            None
                        }
                    }
                } else {
                    None
                }
            }
        }
        Err(e) => {
            tracing::debug!("Connect timed out: {:#}", e);

            // If we timeout, then considering the generous timeout we give ourselves, then
            // that must mean we're not getting a reply back from Buck, but that we did
            // succeed in opening a connection to it (because if we didn't, we'd have
            // errored out).
            //
            // This means the socket is probably open. We can reasonably got and kill this
            // process if both the PID and the port exist.
            crate::eprintln!("killing unresponsive buckd server")?;
            process.hard_kill().await?;
            Some(process.pid()?)
        }
    };

    if let Some(pid) = pid {
        crate::eprintln!("Buck2 daemon pid {} has exited", pid)?;
    }

    Ok(())
}

pub(crate) async fn kill(
    client: &mut DaemonApiClient<InterceptedService<Channel, BuckAddAuthTokenInterceptor>>,
    info: &DaemonProcessInfo,
    reason: &str,
) -> buck2_error::Result<()> {
    kill_with_timeout(client, info, reason, GRACEFUL_SHUTDOWN_TIMEOUT).await
}

/// Asks the daemon to shut down, giving it `graceful` to exit on its own before it is killed. The
/// request carries `graceful` too, so a tenant proxy knows how long its eviction may take.
pub(crate) async fn kill_with_timeout(
    client: &mut DaemonApiClient<InterceptedService<Channel, BuckAddAuthTokenInterceptor>>,
    info: &DaemonProcessInfo,
    reason: &str,
    graceful: Duration,
) -> buck2_error::Result<()> {
    let pid = Pid::from_i64(info.pid)?;
    let callers = get_callers_for_kill();

    tracing::debug!("Killing daemon with PID {}", pid);

    let request_fut = client.kill(Request::new(KillRequest {
        reason: reason.to_owned(),
        timeout: Some(graceful.try_into()?),
        callers,
    }));
    let time_to_kill = graceful + FORCE_SHUTDOWN_TIMEOUT;
    let time_req_sent = Instant::now();
    // First we send a Kill request. A tenant proxy answers once its daemon has accepted the
    // eviction, or once its accept window within `graceful` has passed and it has forced the
    // daemon, so the answer may take up to `graceful`.
    match tokio::time::timeout(KILL_REQUEST_TIMEOUT.max(graceful), request_fut).await {
        Ok(inner_result) => {
            match inner_result {
                Ok(_) => loop {
                    if kill::leader_exited(pid)? {
                        return Ok(());
                    }
                    if Instant::now() - time_req_sent > graceful {
                        crate::eprintln!(
                            "Timed out waiting for graceful shutdown of buck2 daemon pid {}",
                            pid
                        )?;
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                },
                Err(e) => {
                    // The kill request can fail if the server is in a bad state and we cannot
                    // authenticate to it.
                    crate::eprintln!(
                        "Error requesting graceful shutdown of buck2 daemon pid {}: {}",
                        pid,
                        e
                    )?;
                }
            }
        }
        Err(e) => {
            let _assert_type: tokio::time::error::Elapsed = e;
            crate::eprintln!(
                "Timed out requesting graceful shutdown of buck2 daemon pid {}",
                pid
            )?;
        }
    };

    hard_kill_impl(pid, time_req_sent, time_to_kill).await
}

pub(crate) async fn hard_kill(info: &DaemonProcessInfo) -> buck2_error::Result<()> {
    let pid = Pid::from_i64(info.pid)?;

    hard_kill_impl(pid, Instant::now(), FORCE_SHUTDOWN_TIMEOUT).await
}

pub(crate) async fn hard_kill_until(
    info: &DaemonProcessInfo,
    deadline: &StartupDeadline,
) -> buck2_error::Result<()> {
    let pid = Pid::from_i64(info.pid)?;

    let deadline = deadline.down_deadline()?.deadline();

    let now = Instant::now();
    hard_kill_impl(pid, now, deadline.saturating_duration_since(now)).await
}

async fn hard_kill_impl(
    pid: Pid,
    start_at: Instant,
    deadline: Duration,
) -> buck2_error::Result<()> {
    tracing::info!(
        "Killing PID {} with status {}",
        pid,
        kill::get_sysinfo_status(pid)
            .map(|s| s.to_string())
            .as_deref()
            .unwrap_or("<unknown>")
    );

    let Some(handle) = kill::kill(pid)? else {
        return Ok(());
    };
    let timestamp_after_kill = Instant::now();
    while Instant::now() - start_at < deadline {
        if handle.has_exited()? || kill::leader_exited(pid)? {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // Last chance: we do logging this time.
    let status = kill::get_sysinfo_status(pid).map(|s| s.to_string());
    let status = status.unwrap_or_else(|| "<unknown>".to_owned());
    if handle.has_exited()? || kill::leader_exited(pid)? {
        return Ok(());
    }

    let elapsed_s = (Instant::now() - timestamp_after_kill).as_secs_f32();
    Err(buck2_error!(
        ErrorTag::DaemonWontDieFromKill,
        "Daemon pid {pid} did not die after kill within {elapsed_s:.1}s (status: {status})"
    ))
}

fn get_callers_for_kill() -> Vec<String> {
    let refresh_kind = ProcessRefreshKind::nothing().with_cmd(UpdateKind::OnlyIfNotSet);

    /// Add a process to our parts and return its parent PID.
    fn push_process(
        pid: sysinfo::Pid,
        creation_time: Duration,
        system: &mut System,
        process_tree: &mut Vec<String>,
        refresh_kind: ProcessRefreshKind,
    ) -> Option<(sysinfo::Pid, Duration)> {
        // Specifics about this process need to be refreshed by this time.
        let proc = system.process(pid)?;
        let title = shlex::try_join(proc.cmd().iter().filter_map(|s| s.to_str()))
            .expect("Null byte unexpected");
        let title = if title.is_empty() {
            proc.name().to_str().unwrap_or("<unknown>").to_owned()
        } else {
            title
        };
        process_tree.push(title);
        let parent_pid = proc.parent()?;
        system.refresh_processes_specifics(
            ProcessesToUpdate::Some(&[parent_pid]),
            true,
            refresh_kind,
        );
        let parent_proc = system.process(parent_pid)?;
        let parent_creation_time = kill::process_creation_time(parent_proc)?;
        if parent_creation_time <= creation_time {
            Some((parent_pid, parent_creation_time))
        } else {
            None
        }
    }

    let mut system = System::new().expect("should be supported on this platform");
    let mut process_tree = Vec::new();

    let pid = sysinfo::Pid::from_u32(std::process::id());
    system.refresh_processes_specifics(ProcessesToUpdate::Some(&[pid]), true, refresh_kind);
    let mut curr = system
        .process(pid)
        .and_then(|proc| Some((pid, kill::process_creation_time(proc)?)));
    while let Some((pid, creation_time)) = curr {
        curr = push_process(
            pid,
            creation_time,
            &mut system,
            &mut process_tree,
            refresh_kind,
        );
    }

    process_tree.into_iter().rev().collect()
}

#[cfg(all(test, unix))]
mod stalled_startup_fence_tests {
    use buck2_common::daemon_dir::DaemonDir;
    use buck2_fs::paths::abs_norm_path::AbsNormPathBuf;

    use super::*;
    use crate::daemon::client::BuckdLaunchRecord;
    use crate::daemon::client::write_buckd_launch_record;

    #[tokio::test]
    async fn wait_and_fence_fails_closed_on_timeout_without_signalling_and_revokes_once_released() {
        let tmp = tempfile::tempdir().unwrap();
        let daemon_dir = DaemonDir {
            path: AbsNormPathBuf::new(tmp.path().join("stalled-daemon")).unwrap(),
        };
        std::fs::create_dir_all(&daemon_dir.path).unwrap();

        let lifecycle = BuckdLifecycleLock::lock_with_timeout(
            daemon_dir.clone(),
            StartupDeadline::duration_from_now(Duration::from_secs(5)).unwrap(),
        )
        .await
        .unwrap();
        let held_startup = BuckdStartupLock::try_lock(daemon_dir.clone())
            .await
            .unwrap()
            .expect("uncontended startup lock");

        let mut innocent_child = buck2_util::process::background_command("sleep")
            .arg("60")
            .spawn()
            .expect("spawn innocent child");
        let innocent_pid = innocent_child.id();
        let innocent_start = kill::process_start_time(Pid::from_u32(innocent_pid).ok());
        write_buckd_launch_record(
            &daemon_dir,
            &BuckdLaunchRecord {
                daemon_id: "stalled-timeout".to_owned(),
                launcher_pid: Some(innocent_pid),
                launcher_start_time: innocent_start,
                daemon_pid: Some(innocent_pid),
                daemon_start_time: innocent_start,
            },
        )
        .unwrap();

        // 1. While `BuckdStartupLock` is held past the deadline, fencing must fail closed WITHOUT
        // sending any signal to recorded PIDs.
        let err = BuckdStartupLock::wait_and_fence_in_flight_startup_with_lifecycle(
            &lifecycle,
            StartupDeadline::duration_from_now(Duration::from_millis(80)).unwrap(),
        )
        .await
        .expect_err("contended BuckdStartupLock must time out fail-closed");
        assert!(
            format!("{err:#}").contains("Timed out waiting for in-flight buckd startup"),
            "unexpected timeout error: {err:#}"
        );
        assert!(
            innocent_child.try_wait().unwrap().is_none(),
            "timeout must never signal any recorded PID"
        );
        assert!(
            daemon_dir.buckd_launch().exists(),
            "buckd.launch must stay intact until BuckdStartupLock is actually acquired"
        );

        // 2. Once `BuckdStartupLock` is released, fencing succeeds and authoritatively revokes
        // `buckd.launch` while still leaving recorded PIDs untouched.
        drop(held_startup);
        BuckdStartupLock::wait_and_fence_in_flight_startup_with_lifecycle(
            &lifecycle,
            StartupDeadline::duration_from_now(Duration::from_secs(2)).unwrap(),
        )
        .await
        .expect("fence must succeed once startup lock is released");
        assert!(!daemon_dir.buckd_launch().exists());
        assert!(innocent_child.try_wait().unwrap().is_none());

        // 3. Non-timeout unlink I/O failure (directory at `buckd.launch`) must fail closed.
        std::fs::create_dir_all(daemon_dir.buckd_launch().as_path().join("blocker")).unwrap();
        let io_err = BuckdStartupLock::wait_and_fence_in_flight_startup_with_lifecycle(
            &lifecycle,
            StartupDeadline::duration_from_now(Duration::from_secs(2)).unwrap(),
        )
        .await
        .expect_err("unlink I/O error must propagate fail-closed");
        assert!(
            format!("{io_err:#}").contains("Failed to revoke buckd launch record"),
            "unexpected unlink error: {io_err:#}"
        );

        drop(innocent_child.kill());
        drop(innocent_child.wait());
    }
}
