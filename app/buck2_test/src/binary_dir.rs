/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! Executables in the directory of the buck2 binary.

#[cfg(target_os = "linux")]
use std::sync::LazyLock;
#[cfg(target_os = "linux")]
use std::sync::Mutex;

use buck2_error::BuckErrorContext;
use buck2_error::BuckErrorOptionContext;
use buck2_error::ErrorTag;
use buck2_fs::error::IoResultExt;
use buck2_fs::fs_util;
#[cfg(target_os = "linux")]
use buck2_fs::fs_util::PinnedExecutable;
use buck2_fs::paths::abs_path::AbsPathBuf;
#[cfg(target_os = "linux")]
use buck2_hash::BuckMutMap;

use crate::executor_launcher::ExecutorProgram;

/// Executables of a directory that stay runnable once resolved, by their path in the directory.
#[cfg(target_os = "linux")]
#[derive(Default)]
struct PinnedExecutables(Mutex<BuckMutMap<String, PinnedExecutable>>);

#[cfg(target_os = "linux")]
impl PinnedExecutables {
    /// `dir` is only asked for the directory of an executable not resolved before.
    fn program(
        &self,
        path: &str,
        dir: impl FnOnce() -> buck2_error::Result<AbsPathBuf>,
    ) -> buck2_error::Result<ExecutorProgram> {
        let mut pinned = self
            .0
            .lock()
            .expect("should not be poisoned: nothing panics with the lock held");
        if let Some(executable) = pinned.get(path) {
            return Ok(ExecutorProgram {
                path: executable.path().to_path_buf(),
                program: executable.program(),
            });
        }
        let file = dir()?.join(path);
        // What cannot be opened is left for the spawn to report.
        let Ok(executable) = fs_util::pin_executable(&file) else {
            return Ok(ExecutorProgram::at(file.into_path_buf()));
        };
        let program = executable.program();
        pinned.insert(path.to_owned(), executable);
        Ok(ExecutorProgram {
            path: file.into_path_buf(),
            program,
        })
    }
}

#[cfg(target_os = "linux")]
static PINNED_EXECUTABLES: LazyLock<PinnedExecutables> = LazyLock::new(PinnedExecutables::default);

/// The directory of the buck2 binary, while the binary is still in it. Once the binary is
/// removed, what is at its path may belong to another version.
fn binary_dir() -> buck2_error::Result<AbsPathBuf> {
    let exe = AbsPathBuf::new(
        std::env::current_exe().buck_error_context("Cannot get Buck2 executable")?,
    )?;
    // On Linux, /proc/self/exe appends " (deleted)" to the path when the
    // binary has been removed from disk (e.g. after a buck2 upgrade).
    if exe.as_path().to_string_lossy().ends_with(" (deleted)") {
        return Err(buck2_error::buck2_error!(
            ErrorTag::BuckdExeDeleted,
            "The buck2 daemon's binary has been deleted from disk. \
             Run `buck2 kill` to restart the daemon with the current binary."
        ));
    }
    let exe = fs_util::canonicalize(&exe)
        .categorize_tagged(ErrorTag::BuckdExeDeleted)
        .buck_error_context(
            "Failed to canonicalize path to Buck2 executable. Try running `buck2 kill`.",
        )?;

    Ok(exe
        .as_abs_path()
        .parent()
        .internal_error("Buck2 executable directory has no parent")?
        .to_owned())
}

/// The program to exec to run the executable at `path` in the directory of the buck2 binary.
///
/// On Linux, an executable resolved once stays runnable for the rest of this process, whatever
/// becomes of its file and of the binary.
pub(crate) fn program(path: &str) -> buck2_error::Result<ExecutorProgram> {
    #[cfg(target_os = "linux")]
    {
        PINNED_EXECUTABLES.program(path, binary_dir)
    }
    #[cfg(not(target_os = "linux"))]
    {
        Ok(ExecutorProgram::at(binary_dir()?.join(path).to_path_buf()))
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use buck2_util::process::background_command;

    use super::*;

    fn removed() -> buck2_error::Result<AbsPathBuf> {
        Err(buck2_error::buck2_error!(
            ErrorTag::BuckdExeDeleted,
            "Removed"
        ))
    }

    #[test]
    fn test_resolved_executable_outlives_its_directory() -> buck2_error::Result<()> {
        let dir = tempfile::tempdir()?;
        let dir_path = AbsPathBuf::new(dir.path())?;
        fs_util::copy(AbsPathBuf::new("/bin/sh")?, dir_path.join("sh")).categorize_internal()?;
        let pinned = PinnedExecutables::default();

        let runs = |executable: ExecutorProgram| -> bool {
            let status = background_command(executable.program)
                .args(["-c", "exit 7"])
                .status();
            status.is_ok_and(|status| status.code() == Some(7))
        };

        let sh = pinned.program("sh", || Ok(dir_path.clone()))?;
        assert_eq!(sh.path, dir.path().join("sh"));
        assert!(runs(sh));
        assert_eq!(
            pinned.program("missing", || Ok(dir_path.clone()))?.program,
            dir.path().join("missing"),
            "An executable that cannot be opened should resolve to its path"
        );

        drop(dir);
        assert!(runs(pinned.program("sh", removed)?));
        assert!(
            pinned.program("missing", removed).is_err(),
            "An executable not resolved before should need the directory"
        );
        Ok(())
    }
}
