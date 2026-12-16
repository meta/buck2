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
use std::time::Instant;

use buck2_wrapper_common::win::winapi_handle::WinapiHandle;
use windows_sys::Win32::Foundation::FALSE;
use windows_sys::Win32::Foundation::NTSTATUS;
use windows_sys::Win32::Foundation::STATUS_ACCESS_VIOLATION;
use windows_sys::Win32::Foundation::STATUS_COMMITMENT_LIMIT;
use windows_sys::Win32::Foundation::STATUS_HEAP_CORRUPTION;
use windows_sys::Win32::Foundation::STATUS_NO_MEMORY;
use windows_sys::Win32::Foundation::STATUS_STACK_BUFFER_OVERRUN;
use windows_sys::Win32::Foundation::STATUS_STACK_OVERFLOW;
use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
use windows_sys::Win32::Foundation::WAIT_TIMEOUT;
use windows_sys::Win32::System::Threading::GetExitCodeProcess;
use windows_sys::Win32::System::Threading::OpenProcess;
use windows_sys::Win32::System::Threading::PROCESS_QUERY_LIMITED_INFORMATION;
use windows_sys::Win32::System::Threading::PROCESS_SYNCHRONIZE;
use windows_sys::Win32::System::Threading::WaitForSingleObject;

/// How long a daemon whose connection failed is given to exit.
const EXIT_WAIT: Duration = Duration::from_secs(2);

/// Reads the exit code of a process once it exits.
///
/// The process must be alive when this is created. It does not have to be a child of this
/// process, and its exit code stays readable for as long as this is held.
pub(crate) struct DaemonExitMonitor {
    /// A handle to the process that had the PID when this was created, not to one that reuses
    /// the PID later.
    process: WinapiHandle,
}

impl DaemonExitMonitor {
    pub(crate) fn try_new(pid: i64) -> io::Result<Self> {
        let pid = u32::try_from(pid)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "Invalid daemon PID"))?;
        // SAFETY: `OpenProcess` takes no pointers.
        let handle = unsafe {
            OpenProcess(
                PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
                FALSE,
                pid,
            )
        };
        // SAFETY: Nothing else has the handle that `OpenProcess` returned, so it is closed once.
        let process = unsafe { WinapiHandle::new(handle) }.ok_or_else(io::Error::last_os_error)?;
        Ok(Self { process })
    }

    /// The exit code if the process has exited, without blocking.
    fn try_exit_code(&self) -> io::Result<Option<u32>> {
        // A process can exit with the code that `GetExitCodeProcess` gives for a running one,
        // so it is the wait that tells whether it has exited.
        // SAFETY: The handle is open and has the right to be waited on.
        match unsafe { WaitForSingleObject(self.process.handle(), 0) } {
            WAIT_OBJECT_0 => {}
            WAIT_TIMEOUT => return Ok(None),
            _ => return Err(io::Error::last_os_error()),
        }
        let mut exit_code = 0;
        // SAFETY: The handle is open and has the right to be queried, and `exit_code` is valid
        // for the write.
        if unsafe { GetExitCodeProcess(self.process.handle(), &mut exit_code) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Some(exit_code))
    }

    /// The exit code once the process exits, if it does within `timeout`.
    async fn wait_for_exit(&self, timeout: Duration) -> Option<u32> {
        let deadline = Instant::now() + timeout;
        loop {
            match self.try_exit_code() {
                Ok(Some(exit_code)) => return Some(exit_code),
                Ok(None) if Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Ok(None) => return None,
                Err(error) => {
                    tracing::debug!("Failed to read daemon exit code: {error}");
                    return None;
                }
            }
        }
    }

    /// How the process exited, if it has by a moment from now and not with success.
    pub(crate) async fn abnormal_exit(&self) -> Option<String> {
        // A connection can fail while the daemon lives on, and a daemon that is going down is
        // not gone at once, so wait for the exit, but not for long.
        describe_abnormal_exit(self.wait_for_exit(EXIT_WAIT).await?)
    }
}

/// What to tell the user about an exit with `exit_code`, unless that is success.
fn describe_abnormal_exit(exit_code: u32) -> Option<String> {
    if exit_code == 0 {
        return None;
    }
    // A process that dies of an exception exits with the exception's code.
    let meaning = match exit_code as NTSTATUS {
        // The code of a fast fail, which is how `abort` ends the process.
        STATUS_STACK_BUFFER_OVERRUN => " (aborted)",
        STATUS_ACCESS_VIOLATION => " (access violation)",
        STATUS_STACK_OVERFLOW => " (stack overflow)",
        STATUS_HEAP_CORRUPTION => " (heap corruption)",
        STATUS_NO_MEMORY => " (no memory)",
        STATUS_COMMITMENT_LIMIT => " (commit limit reached)",
        _ => "",
    };
    Some(format!(
        "Buck2 daemon exited with code {exit_code:#X}{meaning}"
    ))
}

#[cfg(test)]
mod tests {
    use std::process::Command;
    use std::process::Stdio;

    use buck2_util::process::background_command;
    use buck2_wrapper_common::kill::process_exists;
    use buck2_wrapper_common::pid::Pid;

    use super::*;

    fn command_interpreter() -> Command {
        background_command(
            std::env::var_os("COMSPEC").expect("`COMSPEC` should name the command interpreter"),
        )
    }

    #[test]
    fn test_process_that_cannot_be_monitored() {
        for pid in [-1, 0, i64::MAX] {
            assert_eq!(
                DaemonExitMonitor::try_new(pid).err().map(|e| e.kind()),
                Some(io::ErrorKind::InvalidInput),
                "PID {pid}"
            );
        }
    }

    #[tokio::test]
    async fn test_exit_code_of_a_process_that_exits() {
        let mut child = command_interpreter()
            .args(["/c", "exit 42"])
            .spawn()
            .unwrap();
        let pid = child.id();
        let monitor = DaemonExitMonitor::try_new(pid as i64).unwrap();
        assert_eq!(
            monitor.wait_for_exit(Duration::from_secs(60)).await,
            Some(42)
        );
        assert_eq!(child.wait().unwrap().code(), Some(42));
        // The code outlives every other handle to the process.
        drop(child);
        assert_eq!(monitor.try_exit_code().unwrap(), Some(42));
        // The handle keeps the PID in use, which is not to be taken for a running process.
        assert!(!process_exists(Pid::from_u32(pid).unwrap()).unwrap());
    }

    #[tokio::test]
    async fn test_wait_for_a_running_process_is_bounded() {
        // The command interpreter runs until its input ends.
        let mut child = command_interpreter()
            .arg("/k")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let monitor = DaemonExitMonitor::try_new(child.id() as i64).unwrap();
        let bounded_wait = monitor.wait_for_exit(Duration::from_millis(100));
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(30), bounded_wait).await,
            Ok(None)
        );
        assert_eq!(monitor.try_exit_code().unwrap(), None);

        // `kill` ends the process with code 1.
        child.kill().unwrap();
        assert_eq!(
            monitor.wait_for_exit(Duration::from_secs(60)).await,
            Some(1)
        );
        child.wait().unwrap();
    }

    #[test]
    fn test_abnormal_exits_are_described() {
        assert_eq!(describe_abnormal_exit(0), None);
        assert_eq!(
            describe_abnormal_exit(1).as_deref(),
            Some("Buck2 daemon exited with code 0x1")
        );
        for (exit_code, code_and_meaning) in [
            (0xC0000409, "0xC0000409 (aborted)"),
            (0xC0000005, "0xC0000005 (access violation)"),
            (0xC00000FD, "0xC00000FD (stack overflow)"),
            (0xC0000374, "0xC0000374 (heap corruption)"),
            (0xC0000017, "0xC0000017 (no memory)"),
            (0xC000012D, "0xC000012D (commit limit reached)"),
        ] {
            assert_eq!(
                describe_abnormal_exit(exit_code),
                Some(format!("Buck2 daemon exited with code {code_and_meaning}"))
            );
        }
    }
}
