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

use buck2_error::BuckErrorContext;
use buck2_error::BuckErrorOptionContext;
use buck2_error::ErrorTag;
use buck2_fs::error::IoResultExt;
use buck2_fs::fs_util;
use buck2_fs::paths::abs_path::AbsPathBuf;

use crate::executor_launcher::ExecutorProgram;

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
pub(crate) fn program(path: &str) -> buck2_error::Result<ExecutorProgram> {
    Ok(ExecutorProgram::at(binary_dir()?.join(path).to_path_buf()))
}
