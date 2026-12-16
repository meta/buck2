/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

#![cfg(test)]
#![cfg(target_os = "linux")]
#![feature(exit_status_error)]

use std::ffi::OsStr;
use std::ffi::OsString;
use std::fs::File;
use std::io::Seek;
use std::os::fd::AsRawFd;
use std::os::fd::RawFd;
use std::os::unix::process::CommandExt;
use std::process::Command;

use anyhow::Context;
use buck2_miniperf_proto::MiniperfOutput;

fn miniperf_path() -> anyhow::Result<OsString> {
    std::env::var_os("MINIPERF").context("$MINIPERF is not set")
}

/// Miniperf, writing its output to `output`.
fn miniperf(output: &File) -> anyhow::Result<Command> {
    Ok(miniperf_exec_by(miniperf_path()?, output)?.0)
}

/// Miniperf exec'd by the path `program`, writing its output to `output`, and the number of the
/// descriptor it gets for that.
fn miniperf_exec_by(program: impl AsRef<OsStr>, output: &File) -> anyhow::Result<(Command, RawFd)> {
    // ast-grep-ignore: rust/buck2-no-command-new
    let mut cmd = Command::new(program);
    let fd = buck2_wrapper_common::inherit_across_exec(&mut cmd, output.try_clone()?.into());
    cmd.arg(fd.to_string());
    Ok((cmd, fd))
}

fn read_output(mut output: File) -> anyhow::Result<MiniperfOutput> {
    let mut out = Vec::new();
    output.rewind()?;
    std::io::copy(&mut output, &mut out).context("Failed to read")?;
    let (out, _) =
        bincode::serde::decode_from_slice::<MiniperfOutput, _>(&out, bincode::config::legacy())
            .context("Failed to deserialize")?;
    Ok(out)
}

#[test]
fn test_miniperf() -> anyhow::Result<()> {
    let output = tempfile::tempfile()?;

    let mut cmd = miniperf(&output)?;
    cmd.arg(
        std::env::var_os("THREE_BILLION_INSTRUCTIONS")
            .context("$THREE_BILLION_INSTRUCTIONS is not set")?,
    );
    cmd.status()?.exit_ok()?;

    let out = read_output(output)?;
    assert_eq!(out.execution_isa, std::env::consts::ARCH);

    // Check that we're within 5%
    assert!(
        out.counters
            .as_ref()
            .unwrap()
            .user_instructions
            .adjusted_count()
            > 2850000000
    );
    assert!(
        out.counters
            .as_ref()
            .unwrap()
            .user_instructions
            .adjusted_count()
            < 3150000000
    );

    Ok(())
}

#[test]
fn test_miniperf_forwards_sigterm() -> anyhow::Result<()> {
    use std::io::BufRead;
    use std::io::BufReader;
    use std::os::unix::process::ExitStatusExt;
    use std::process::Stdio;
    use std::time::Duration;
    use std::time::Instant;

    let temp_dir = tempfile::tempdir()?;
    let output = tempfile::tempfile()?;
    let marker = temp_dir.path().join("got_sigterm");

    let mut cmd = miniperf(&output)?;
    cmd.args(["sh", "-c"])
        .arg("trap 'touch \"$MARKER\"; kill $!; exit 3' TERM; echo ready; sleep 1000 & wait")
        .env("MARKER", &marker)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0);
    let mut miniperf = cmd.spawn()?;
    let pid = miniperf.id() as i32;
    // Kills what is left of the group if an assertion fails, so that it does not hold the test's
    // output open. Dropped while miniperf is unreaped, so the group id is still its own.
    let cleanup = buck2_process_kill::KillGroupOnDrop::new(pid);

    let mut ready = String::new();
    BufReader::new(miniperf.stdout.take().context("no stdout")?).read_line(&mut ready)?;
    assert_eq!(ready.trim(), "ready");

    buck2_process_kill::terminate(pid)?;

    let start = Instant::now();
    while buck2_process_kill::child_state(pid) == buck2_process_kill::ChildState::Running {
        assert!(
            Instant::now() - start < Duration::from_secs(30),
            "miniperf should exit once the command it forwarded SIGTERM to exits"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    drop(cleanup);
    miniperf.wait()?.exit_ok()?;
    assert!(
        marker.exists(),
        "the wrapped command should receive SIGTERM"
    );

    let out = read_output(output)?;
    let raw = out.raw_exit_code.map_err(anyhow::Error::msg)?;
    assert_eq!(
        std::process::ExitStatus::from_raw(raw).code(),
        Some(3),
        "miniperf should report the exit status of the wrapped command"
    );

    Ok(())
}

#[test]
fn test_miniperf_keeps_its_output_from_the_command() -> anyhow::Result<()> {
    let output = tempfile::tempfile()?;

    let (mut cmd, fd) = miniperf_exec_by(miniperf_path()?, &output)?;
    cmd.args(["sh", "-c"])
        .arg(format!("test ! -e /proc/self/fd/{fd}"));
    cmd.status()?.exit_ok()?;

    let raw = read_output(output)?
        .raw_exit_code
        .map_err(anyhow::Error::msg)?;
    assert_eq!(
        raw, 0,
        "the wrapped command should not inherit miniperf's output descriptor"
    );

    Ok(())
}

#[test]
fn test_miniperf_accepts_output_path() -> anyhow::Result<()> {
    use std::os::unix::process::ExitStatusExt;

    let temp_dir = tempfile::tempdir()?;
    let output_path = temp_dir.path().join("perf-counters");

    // Spawners that cannot pass a descriptor and can only set argv pass a path instead.
    // ast-grep-ignore: rust/buck2-no-command-new
    let mut cmd = Command::new(miniperf_path()?);
    cmd.arg(&output_path);
    cmd.args(["sh", "-c", "exit 3"]);
    cmd.status()?.exit_ok()?;

    let out = read_output(File::open(&output_path)?)?;
    assert_eq!(out.execution_isa, std::env::consts::ARCH);
    let raw = out.raw_exit_code.map_err(anyhow::Error::msg)?;
    assert_eq!(
        std::process::ExitStatus::from_raw(raw).code(),
        Some(3),
        "miniperf should run the wrapped command and report its exit status"
    );

    Ok(())
}

#[test]
fn test_miniperf_names_itself() -> anyhow::Result<()> {
    use std::os::unix::process::ExitStatusExt;

    let output = tempfile::tempfile()?;

    // Exec'd as the forkserver does, by a path whose last component is a number.
    let exe = File::open(miniperf_path()?)?;
    let (mut cmd, _) = miniperf_exec_by(format!("/proc/self/fd/{}", exe.as_raw_fd()), &output)?;
    cmd.args(["sh", "-c", "test \"$(cat /proc/$PPID/comm)\" = miniperf"]);
    cmd.status()?.exit_ok()?;

    let raw = read_output(output)?
        .raw_exit_code
        .map_err(anyhow::Error::msg)?;
    assert_eq!(
        std::process::ExitStatus::from_raw(raw).code(),
        Some(0),
        "miniperf should be named `miniperf` however it was exec'd"
    );

    Ok(())
}
