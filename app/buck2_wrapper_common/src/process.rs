/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::ffi::OsStr;
use std::path::PathBuf;
use std::process::Command;

#[cfg(unix)]
use nix::sys::signal::SigSet;
#[cfg(unix)]
use nix::sys::signal::Signal;

/// Creates a command that does not show a window on Windows.
pub fn background_command<S: AsRef<OsStr>>(program: S) -> Command {
    // ast-grep-ignore: rust/buck2-no-command-new
    let mut command = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    }
    command.env_remove(crate::BUCK_WRAPPER_UUID_ENV_VAR);
    command.env_remove(crate::BUCK_WRAPPER_PID_ENV_VAR);
    command
}

/// Creates a `tokio::process::Command` that does not show a window on Windows.
pub fn async_background_command<S: AsRef<OsStr>>(program: S) -> tokio::process::Command {
    background_command(program).into()
}

/// Lets the child that `command` spawns inherit `fd`, and returns the number it has there. The
/// descriptor stays close-on-exec in this process, whose other children do not get it.
///
/// The command is spawned with fork + exec instead of `posix_spawn`.
#[cfg(unix)]
pub fn inherit_across_exec(command: &mut Command, fd: std::os::fd::OwnedFd) -> std::os::fd::RawFd {
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;

    use nix::fcntl::FcntlArg;
    use nix::fcntl::FdFlag;

    let number = fd.as_raw_fd();
    // SAFETY: the hook only calls `fcntl`, which is async-signal-safe.
    unsafe {
        command.pre_exec(move || {
            nix::fcntl::fcntl(&fd, FcntlArg::F_SETFD(FdFlag::empty()))?;
            Ok(())
        });
    }
    number
}

/// The program to exec to run this binary again.
///
/// On Linux this is `/proc/self/exe` itself, which execs the running binary's inode even after
/// the file has been unlinked. `std::env::current_exe()` is only the text of that link, and
/// names a path that no longer exists (` (deleted)` appended) once a cache cleaner or an upgrade
/// has removed a long-running daemon's binary.
pub fn current_exe_for_exec() -> std::io::Result<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        Ok(PathBuf::from("/proc/self/exe"))
    }
    #[cfg(not(target_os = "linux"))]
    {
        std::env::current_exe()
    }
}

/// Gives this process back the kernel name (`comm`) it had before a launch through
/// [`current_exe_for_exec`] or through a descriptor. The kernel names a process after the
/// basename of the path it was exec'd by, so one started through `/proc/self/exe` is called `exe`
/// and one started through `/proc/self/fd` is called by a number; this renames it after its
/// binary's file name, minus the ` (deleted)` suffix of an unlinked binary. A process with any
/// other name is left alone.
pub fn restore_process_name_after_exec() {
    #[cfg(target_os = "linux")]
    {
        let named_by_exec_path = process_name().is_some_and(|name| {
            name == "exe" || (!name.is_empty() && name.bytes().all(|byte| byte.is_ascii_digit()))
        });
        if !named_by_exec_path {
            return;
        }
        let Ok(exe) = std::env::current_exe() else {
            return;
        };
        let Some(name) = exe.file_name().and_then(|name| name.to_str()) else {
            return;
        };
        set_process_name(name.strip_suffix(" (deleted)").unwrap_or(name));
    }
}

/// Unblocks `SIGCHLD` on the calling thread.
///
/// Call while the process is still single-threaded so worker threads and child processes inherit
/// an unblocked `SIGCHLD`. On macOS, `tokio::process` waits for `SIGCHLD` to reap children, and
/// callers on GCD workqueues (such as XPC services or Swift concurrency) spawn children with
/// `SIGCHLD` blocked.
pub fn unblock_sigchld() {
    #[cfg(unix)]
    {
        let mut set = SigSet::empty();
        set.add(Signal::SIGCHLD);
        let _ignored = set.thread_unblock();
    }
}

/// The calling thread's `comm`.
#[cfg(target_os = "linux")]
fn process_name() -> Option<String> {
    let mut name = [0u8; 16];
    // SAFETY: `PR_GET_NAME` writes at most 16 bytes, NUL-terminated, into the buffer.
    if unsafe { nix::libc::prctl(nix::libc::PR_GET_NAME, name.as_mut_ptr()) } != 0 {
        return None;
    }
    let end = name
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(name.len());
    Some(String::from_utf8_lossy(&name[..end]).into_owned())
}

/// Sets the calling thread's `comm`; the kernel keeps the first 15 bytes.
#[cfg(target_os = "linux")]
fn set_process_name(name: &str) {
    let Ok(name) = std::ffi::CString::new(name) else {
        return;
    };
    // SAFETY: the pointer is to a NUL-terminated string that outlives the call.
    unsafe { nix::libc::prctl(nix::libc::PR_SET_NAME, name.as_ptr()) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_exe_for_exec_runs_this_binary() {
        let output = background_command(current_exe_for_exec().unwrap())
            .arg("--list")
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stdout)
                .contains("current_exe_for_exec_runs_this_binary")
        );
    }

    /// `comm` is per thread, and each test runs on a thread of its own.
    #[cfg(target_os = "linux")]
    #[test]
    fn restore_process_name_after_exec_renames_only_exec_path_names() {
        for other in ["other", "7z", ""] {
            set_process_name(other);
            restore_process_name_after_exec();
            assert_eq!(process_name().as_deref(), Some(other));
        }

        let exe = std::env::current_exe().unwrap();
        let file_name = exe.file_name().unwrap().to_str().unwrap();
        let expected = &file_name[..file_name.len().min(15)];
        for named_by_exec_path in ["exe", "7", "123"] {
            set_process_name(named_by_exec_path);
            restore_process_name_after_exec();
            assert_eq!(process_name().as_deref(), Some(expected));
        }
    }
}
