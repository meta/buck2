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
use std::process::Stdio;
use std::time::Duration;

use buck2_e2e::prelude::*;
use nix::sys::signal::SigSet;
use nix::sys::signal::Signal;

#[buck_test]
async fn test_buck2_unblocks_inherited_sigchld(buck: &Buck) -> anyhow::Result<()> {
    let mut cmd = tokio::process::Command::new(buck.executable());
    cmd.current_dir(buck.cwd())
        .env_clear()
        .envs(buck.envs())
        .stdin(Stdio::null())
        .kill_on_drop(true);
    if let Some(prefix) = buck.isolation_prefix() {
        cmd.args(["--isolation-dir", prefix]);
    }
    cmd.args(["build", "root//:check_sigchld"]);

    // SAFETY: `SigSet::empty`, `SigSet::add`, and `SigSet::thread_block` wrap only
    // async-signal-safe libc calls (`sigemptyset`, `sigaddset`, `pthread_sigmask`),
    // and `io::Error::from(Errno)` does not allocate.
    unsafe {
        cmd.pre_exec(|| {
            let mut set = SigSet::empty();
            set.add(Signal::SIGCHLD);
            set.thread_block().map_err(io::Error::from)
        });
    }

    let output = tokio::time::timeout(Duration::from_secs(60), cmd.output()).await??;
    assert!(
        output.status.success(),
        "buck2 failed with SIGCHLD blocked at spawn:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    Ok(())
}
