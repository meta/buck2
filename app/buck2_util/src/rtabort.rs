/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::fmt::Arguments;
use std::io;
use std::process;

/// Like `panic!`, but aborts the process instead of unwinding.
///
/// Although we compile buck2 with `panic=abort`, this is safer because
/// others may copy-paste code.
#[macro_export]
macro_rules! rtabort {
    ($($t:tt)*) => {
        $crate::rtabort::rtabort_impl(
            file!(),
            line!(),
            format_args!($($t)*),
        )
    };
}

#[cold]
pub fn rtabort_impl(file: &str, line: u32, msg: Arguments) -> ! {
    // Make sure we abort even if formatting panics.
    let _abort = AbortOnDrop;

    // `eprintln!` followed by `abort` does not print anything in tests.
    io::Write::write_fmt(
        &mut io::stderr(),
        format_args!("{file}:{line}: abort: {msg}\n"),
    )
    .ok();

    // Tell the compiler that we never return.
    process::abort();
}

pub struct AbortOnDrop;

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        process::abort();
    }
}

#[cfg(test)]
mod tests {
    fn _test_compiles_fixed_string() {
        rtabort!("test");
    }

    fn _test_compiles_with_format_args() {
        rtabort!("test {}", 17);
    }

    #[test]
    fn test_rtabort() {
        // Uncomment to test.
        // rtabort!("test {}", 17);
        // rtabort!("test {}", { panic!(); 17 });
    }

    // Re-runs the test binary as a subprocess, which Miri cannot.
    #[cfg(not(miri))]
    mod message {
        use crate::process::background_command;

        const HELPER_ENV: &str = "BUCK2_UTIL_RTABORT_MESSAGE_HELPER";

        /// Aborts, but only in the subprocess spawned by `names_a_captured_variable`.
        #[test]
        fn helper() {
            if std::env::var_os(HELPER_ENV).is_none() {
                return;
            }
            let reason = "out of luck";
            rtabort!("gave up: {reason}");
        }

        #[test]
        fn names_a_captured_variable() {
            let output = background_command(std::env::current_exe().unwrap())
                .args(["--exact", "rtabort::tests::message::helper", "--nocapture"])
                .env(HELPER_ENV, "1")
                .output()
                .unwrap();
            // The test harness may run the helper in a child of its own and report the child's
            // fate in its own output, so look at everything.
            let report = format!(
                "{:?}\n{}\n{}",
                output.status,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(!output.status.success(), "{report}");
            assert!(report.contains("abort: gave up: out of luck"), "{report}");
        }
    }
}
