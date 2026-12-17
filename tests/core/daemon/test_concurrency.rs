/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::io::ErrorKind;
use std::path::Path;
use std::time::Duration;

use anyhow::Context;
use buck2_e2e::prelude::*;
use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;
use tokio::net::TcpStream;
use tokio::task::JoinSet;
use tokio::time::timeout;

/// The tests wait on events. This only ends one that would otherwise hang.
const WATCHDOG: Duration = Duration::from_secs(300);

/// What the action of `:long_running_target` sends when it has connected.
const GREETING: &[u8] = b"long_running_target\n";

/// What the daemon does with a command that comes in while another one is running.
#[derive(Debug)]
enum Admission<'a> {
    /// The incoming command fails: the daemon is busy.
    RejectIncoming,
    /// The running command fails: it was preempted.
    PreemptRunning,
    /// The incoming command runs to its end while the other is still running.
    RunTogether,
    /// The incoming command waits for the running one. Its event log goes to the path.
    QueueIncoming(&'a Path),
}

fn state(same: bool) -> &'static str {
    if same { "foo.bar=1" } else { "foo.bar=2" }
}

/// Starts a build with `running_flags` whose action runs until the test lets it go, then a
/// build with `incoming_flags`, and checks that the daemon does `expected` with the two.
async fn check_admission(
    buck: &Buck,
    running_flags: &[&str],
    incoming_flags: &[&str],
    expected: Admission<'_>,
) -> anyhow::Result<()> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let port = format!("test.port={}", listener.local_addr()?.port());
    let build = |target: &str, flags: &[&str]| {
        let mut args = vec![target, "--local-only", "--no-remote-cache", "-c", &port];
        args.extend_from_slice(flags);
        buck.build(&args).spawn()
    };

    let first = build(":long_running_target", running_flags).wait();
    tokio::pin!(first);
    // Only the admitted action sends the greeting. Holding its socket open keeps the command
    // active.
    let gate = tokio::select! {
        connection = timeout(WATCHDOG, accept_action(listener)) => {
            connection.context("Timed out waiting for the first action to connect")??
        },
        result = &mut first => {
            result?;
            anyhow::bail!("First build finished without connecting")
        },
    };

    let mut args = incoming_flags.to_vec();
    if let Admission::QueueIncoming(log) = expected {
        args.extend(["--event-log", log.to_str().unwrap()]);
    }
    let second = build(":short_running_target", &args).wait();
    tokio::pin!(second);
    let outcome = async {
        match expected {
            Admission::RejectIncoming => {
                second
                    .await
                    .expect_failure()
                    .assert_exit_code(ExitCode::DaemonIsBusy)
                    .assert_stderr_matches("daemon is busy");
                drop(gate);
                first.await?;
            }
            Admission::PreemptRunning => {
                first
                    .await
                    .expect_failure()
                    .assert_exit_code(ExitCode::DaemonPreempted)
                    .assert_stderr_matches("daemon preempted");
                drop(gate);
                second.await?;
            }
            Admission::RunTogether => {
                tokio::select! {
                    biased;
                    result = &mut first => {
                        result?;
                        anyhow::bail!("First build finished before release")
                    },
                    result = &mut second => { result?; },
                }
                drop(gate);
                first.await?;
            }
            Admission::QueueIncoming(log) => {
                tokio::select! {
                    result = wait_until_blocked(log) => result?,
                    result = &mut first => {
                        result?;
                        anyhow::bail!("First build finished before release")
                    },
                    result = &mut second => {
                        result?;
                        anyhow::bail!("Second build finished without queuing")
                    },
                }
                drop(gate);
                first.await?;
                second.await?;
            }
        }
        anyhow::Ok(())
    };
    timeout(WATCHDOG, outcome).await.with_context(|| {
        format!(
            "Timed out waiting for {expected:?} (running: {running_flags:?}; incoming: \
             {incoming_flags:?})"
        )
    })?
}

/// The connection of the action, which is the one that opens with [`GREETING`].
///
/// Others connect too: the port may have been a buck2 daemon's until a moment ago, and a client
/// that still has that daemon's address tries it. Those are closed, and so is the listener once
/// the action is in.
async fn accept_action(listener: TcpListener) -> anyhow::Result<TcpStream> {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            connection = listener.accept() => {
                let (mut stream, _) = connection?;
                connections.spawn(async move {
                    let mut greeting = [0; GREETING.len()];
                    let greeted = stream.read_exact(&mut greeting).await.is_ok();
                    (greeted && greeting == GREETING).then_some(stream)
                });
            }
            Some(connection) = connections.join_next() => {
                if let Some(stream) = connection? {
                    return Ok(stream);
                }
            }
        }
    }
}

async fn wait_until_blocked(log: &Path) -> anyhow::Result<()> {
    const EVENT: &[u8] = b"\"DiceBlockConcurrentCommand\"";
    loop {
        match tokio::fs::read(log).await {
            Ok(bytes) if bytes.windows(EVENT.len()).any(|window| window == EVENT) => return Ok(()),
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[buck_test]
async fn test_exit_when_different_state(buck: &Buck) -> anyhow::Result<()> {
    check_admission(
        buck,
        &["-c", "foo.bar=1", "--exit-when=differentstate"],
        &["-c", "foo.bar=2", "--exit-when=differentstate"],
        Admission::RejectIncoming,
    )
    .await
}

async fn exit_when_preemptible_always(buck: &Buck, same_state: bool) -> anyhow::Result<()> {
    check_admission(
        buck,
        &["-c", "foo.bar=1", "--preemptible=always"],
        &["-c", state(same_state), "--preemptible=always"],
        Admission::PreemptRunning,
    )
    .await
}

#[buck_test]
#[expect(
    non_snake_case,
    reason = "named like the Python harness's parametrized case"
)]
async fn test_exit_when_preemptible_always_True(buck: &Buck) -> anyhow::Result<()> {
    exit_when_preemptible_always(buck, true).await
}

#[buck_test]
#[expect(
    non_snake_case,
    reason = "named like the Python harness's parametrized case"
)]
async fn test_exit_when_preemptible_always_False(buck: &Buck) -> anyhow::Result<()> {
    exit_when_preemptible_always(buck, false).await
}

#[buck_test(write_invocation_record = true)]
async fn test_preemptible_logged(buck: &Buck) -> anyhow::Result<()> {
    let res = buck.targets(&["--preemptible=always", ":"]).await?;
    let record = res.invocation_record()?;
    assert_eq!(record["preemptible"], "ALWAYS");
    Ok(())
}

async fn exit_when_preemptible_on_different_state(
    buck: &Buck,
    same_state: bool,
) -> anyhow::Result<()> {
    check_admission(
        buck,
        &["-c", "foo.bar=1", "--preemptible=ondifferentstate"],
        &["-c", state(same_state), "--preemptible=ondifferentstate"],
        if same_state {
            Admission::RunTogether
        } else {
            Admission::PreemptRunning
        },
    )
    .await
}

#[buck_test]
#[expect(
    non_snake_case,
    reason = "named like the Python harness's parametrized case"
)]
async fn test_exit_when_preemptible_on_different_state_True(buck: &Buck) -> anyhow::Result<()> {
    exit_when_preemptible_on_different_state(buck, true).await
}

#[buck_test]
#[expect(
    non_snake_case,
    reason = "named like the Python harness's parametrized case"
)]
async fn test_exit_when_preemptible_on_different_state_False(buck: &Buck) -> anyhow::Result<()> {
    exit_when_preemptible_on_different_state(buck, false).await
}

async fn exit_when_not_idle_does_not_start_when_daemon_busy(
    buck: &Buck,
    same_state: bool,
) -> anyhow::Result<()> {
    check_admission(
        buck,
        &["-c", "foo.bar=1"],
        &["-c", state(same_state), "--exit-when=notidle"],
        Admission::RejectIncoming,
    )
    .await
}

#[buck_test]
#[expect(
    non_snake_case,
    reason = "named like the Python harness's parametrized case"
)]
async fn test_exit_when_not_idle_does_not_start_when_daemon_busy_True(
    buck: &Buck,
) -> anyhow::Result<()> {
    exit_when_not_idle_does_not_start_when_daemon_busy(buck, true).await
}

#[buck_test]
#[expect(
    non_snake_case,
    reason = "named like the Python harness's parametrized case"
)]
async fn test_exit_when_not_idle_does_not_start_when_daemon_busy_False(
    buck: &Buck,
) -> anyhow::Result<()> {
    exit_when_not_idle_does_not_start_when_daemon_busy(buck, false).await
}

async fn exit_when_not_idle_does_not_gets_preempted(
    buck: &Buck,
    same_state: bool,
    tmp_path: &Path,
) -> anyhow::Result<()> {
    let log = tmp_path.join("incoming.json-lines");
    check_admission(
        buck,
        &["-c", "foo.bar=1", "--exit-when=notidle"],
        &["-c", state(same_state)],
        if same_state {
            Admission::RunTogether
        } else {
            Admission::QueueIncoming(&log)
        },
    )
    .await
}

#[buck_test]
#[expect(
    non_snake_case,
    reason = "named like the Python harness's parametrized case"
)]
async fn test_exit_when_not_idle_does_not_gets_preempted_True(
    buck: &Buck,
    tmp_path: &Path,
) -> anyhow::Result<()> {
    exit_when_not_idle_does_not_gets_preempted(buck, true, tmp_path).await
}

#[buck_test]
#[expect(
    non_snake_case,
    reason = "named like the Python harness's parametrized case"
)]
async fn test_exit_when_not_idle_does_not_gets_preempted_False(
    buck: &Buck,
    tmp_path: &Path,
) -> anyhow::Result<()> {
    exit_when_not_idle_does_not_gets_preempted(buck, false, tmp_path).await
}

async fn preemptible_exit_when_not_idle_gets_preempted(
    buck: &Buck,
    same_state: bool,
) -> anyhow::Result<()> {
    check_admission(
        buck,
        &[
            "-c",
            "foo.bar=1",
            "--exit-when=notidle",
            "--preemptible=always",
        ],
        &["-c", state(same_state)],
        Admission::PreemptRunning,
    )
    .await
}

#[buck_test]
#[expect(
    non_snake_case,
    reason = "named like the Python harness's parametrized case"
)]
async fn test_preemptible_exit_when_not_idle_gets_preempted_True(
    buck: &Buck,
) -> anyhow::Result<()> {
    preemptible_exit_when_not_idle_gets_preempted(buck, true).await
}

#[buck_test]
#[expect(
    non_snake_case,
    reason = "named like the Python harness's parametrized case"
)]
async fn test_preemptible_exit_when_not_idle_gets_preempted_False(
    buck: &Buck,
) -> anyhow::Result<()> {
    preemptible_exit_when_not_idle_gets_preempted(buck, false).await
}

async fn multiple_exit_when_not_idle_commands(buck: &Buck, same_state: bool) -> anyhow::Result<()> {
    check_admission(
        buck,
        &["-c", "foo.bar=1", "--exit-when=notidle"],
        &["-c", state(same_state), "--exit-when=notidle"],
        Admission::RejectIncoming,
    )
    .await
}

#[buck_test]
#[expect(
    non_snake_case,
    reason = "named like the Python harness's parametrized case"
)]
async fn test_multiple_exit_when_not_idle_commands_True(buck: &Buck) -> anyhow::Result<()> {
    multiple_exit_when_not_idle_commands(buck, true).await
}

#[buck_test]
#[expect(
    non_snake_case,
    reason = "named like the Python harness's parametrized case"
)]
async fn test_multiple_exit_when_not_idle_commands_False(buck: &Buck) -> anyhow::Result<()> {
    multiple_exit_when_not_idle_commands(buck, false).await
}

async fn exit_when_not_idle_after_command_exits(
    buck: &Buck,
    same_state: bool,
) -> anyhow::Result<()> {
    buck.build(&[
        "-c",
        "foo.bar=1",
        ":short_running_target",
        "--local-only",
        "--no-remote-cache",
    ])
    .await?;
    buck.build(&[
        "-c",
        state(same_state),
        "--exit-when=notidle",
        ":short_running_target",
        "--local-only",
        "--no-remote-cache",
    ])
    .await?;
    Ok(())
}

#[buck_test]
#[expect(
    non_snake_case,
    reason = "named like the Python harness's parametrized case"
)]
async fn test_exit_when_not_idle_after_command_exits_True(buck: &Buck) -> anyhow::Result<()> {
    exit_when_not_idle_after_command_exits(buck, true).await
}

#[buck_test]
#[expect(
    non_snake_case,
    reason = "named like the Python harness's parametrized case"
)]
async fn test_exit_when_not_idle_after_command_exits_False(buck: &Buck) -> anyhow::Result<()> {
    exit_when_not_idle_after_command_exits(buck, false).await
}
