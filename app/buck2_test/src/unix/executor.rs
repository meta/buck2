/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::ffi::CString;
use std::io;
use std::os::unix::io::AsRawFd as _;
use std::process::Stdio;

use buck2_core::buck2_env;
use buck2_error::BuckErrorContext as _;
use buck2_events::metadata::username;
use tokio::net::UnixStream;

use crate::executor_launcher::ExecutorFuture;
use crate::executor_launcher::ExecutorProgram;

/// Environment variable used to pass the actual username from Buck2 client to the test executor.
/// This is necessary because in some scenarios buck2d may run as a different user than the user who invoked `buck2 test`.
const BUCK2_TEST_EXECUTOR_USER_ENV_VAR: &str = "BUCK2_TEST_EXECUTOR_USER";

/// The markers a test can use to hold the executor between `fork` and `exec`.
///
/// With `BUCK2_TEST_EXECUTOR_FORK_GATE` set to a path, the child creates
/// `<path>.started` and waits for `<path>.release`. Forking a large daemon
/// holds a child in that window on its own, copying page tables, and a test
/// of what the child inherits there should not need a large daemon.
fn fork_gate() -> buck2_error::Result<Option<(CString, CString)>> {
    let Some(gate) = buck2_env!("BUCK2_TEST_EXECUTOR_FORK_GATE", applicability = testing)? else {
        return Ok(None);
    };
    Ok(Some((
        CString::new(format!("{gate}.started"))?,
        CString::new(format!("{gate}.release"))?,
    )))
}

pub(crate) async fn spawn(
    executable: &ExecutorProgram,
    args: Vec<String>,
    tpx_args: Vec<String>,
) -> buck2_error::Result<(ExecutorFuture, UnixStream, UnixStream)> {
    let (executor_client_async_io, executor_server_async_io) =
        UnixStream::pair().buck_error_context("Failed to create executor channel")?;

    let (orchestrator_client_async_io, orchestrator_server_async_io) =
        UnixStream::pair().buck_error_context("Failed to create orchestrator channel")?;

    let executor_client_io = executor_client_async_io;
    let executor_server_io = executor_server_async_io
        .into_std()
        .buck_error_context("Failed to convert executor_server_io to std")?;
    let executor_server_fd = executor_server_io.as_raw_fd().to_string();

    let orchestrator_server_io = orchestrator_server_async_io;
    let orchestrator_client_io = orchestrator_client_async_io
        .into_std()
        .buck_error_context("Failed to convert orchestrator_client_io to std")?;
    let orchestrator_client_fd = orchestrator_client_io.as_raw_fd().to_string();

    let mut command = executable.command();
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .args(args)
        .arg("--executor-fd")
        .arg(executor_server_fd)
        .arg("--orchestrator-fd")
        .arg(orchestrator_client_fd)
        .arg("--")
        .args(tpx_args);

    // Pass the actual username from Buck2 client to the executor.
    if let Ok(Some(user)) = username() {
        command.env(BUCK2_TEST_EXECUTOR_USER_ENV_VAR, user);
    }

    let gate = fork_gate()?;
    let fds = [
        executor_server_io.as_raw_fd(),
        orchestrator_client_io.as_raw_fd(),
    ];

    unsafe {
        command.pre_exec(move || {
            // Clear CLOEXEC on the 2 FDs we intend to pass. It's better to set CLOEXEC and
            // clear it specifically here since that ensure that if we spawn anything else
            // concurrently, those FDs will be released on exec.

            for fd in &fds {
                let flags = libc::fcntl(*fd, libc::F_GETFD);
                if flags < 0 {
                    return Err(io::Error::last_os_error());
                }

                if libc::fcntl(*fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                    return Err(io::Error::last_os_error());
                }
            }

            if let Some((started, release)) = &gate {
                // Only async-signal-safe calls may run here, so the paths were
                // built before the fork and this polls with `access`.
                let fd = libc::open(started.as_ptr(), libc::O_CREAT | libc::O_WRONLY, 0o644);
                if fd < 0 {
                    return Err(io::Error::last_os_error());
                }
                libc::close(fd);
                let pause = libc::timespec {
                    tv_sec: 0,
                    tv_nsec: 10_000_000,
                };
                // A test that never releases the gate gets a failed launch
                // after two minutes rather than a wedged daemon.
                for _ in 0..12_000 {
                    if libc::access(release.as_ptr(), libc::F_OK) == 0 {
                        return Ok(());
                    }
                    libc::nanosleep(&pause, std::ptr::null_mut());
                }
                return Err(io::Error::from_raw_os_error(libc::ETIMEDOUT));
            }

            Ok(())
        });
    }

    let proc = command.spawn().with_buck_error_context(|| {
        format!(
            "Failed to start {} for OutOfProcessTestExecutor",
            executable.path.display()
        )
    })?;

    Ok((
        ExecutorFuture::new(proc),
        executor_client_io,
        orchestrator_server_io,
    ))
}
