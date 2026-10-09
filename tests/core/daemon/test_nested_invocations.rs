/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::ffi::OsString;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;
use buck2_e2e::prelude::*;
use serde_json::Value;

/// The `-c nested.buck2_path=...` value that points the nested invocation at the buck2 under test.
fn nested_buck2_path(buck: &Buck) -> String {
    let executable = buck
        .env_var("TEST_EXECUTABLE")
        .expect("the test fixture sets `TEST_EXECUTABLE`");
    format!("nested.buck2_path={}", executable.to_string_lossy())
}

/// The id of the daemon serving `buck`.
async fn daemon_id(buck: &Buck) -> anyhow::Result<String> {
    let status: Value = serde_json::from_str(&buck.status(&[]).await?.stdout)?;
    status
        .pointer("/daemon_constraints/daemon_id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .context("No `daemon_constraints.daemon_id` in `buck2 status`")
}

#[buck_test(allow_soft_errors = true)]
async fn test_same_state(buck: &Buck) -> anyhow::Result<()> {
    buck.build(&["root//:nested_normal", "-c", &nested_buck2_path(buck)])
        .env("SANDCASTLE_ID", "")
        .await?;
    Ok(())
}

#[buck_test(allow_soft_errors = true)]
async fn test_same_state_without_user_version(buck: &mut Buck) -> anyhow::Result<()> {
    // The daemon has no user version while the nested client's action sets `SANDCASTLE_ID`;
    // the nested client must take the daemon's absence of one rather than compute its own.
    let user_version_vars: Vec<OsString> = buck
        .envs()
        .map(|(name, _)| name.to_owned())
        .filter(|name| {
            let name = name.to_string_lossy();
            name.starts_with("SANDCASTLE_") || name.starts_with("SKYCASTLE_")
        })
        .collect();
    for name in user_version_vars {
        buck.remove_env(name);
    }
    buck.build(&["root//:nested_normal", "-c", &nested_buck2_path(buck)])
        .await?;
    Ok(())
}

#[buck_test(allow_soft_errors = true)]
async fn test_same_state_different_user_version(buck: &Buck) -> anyhow::Result<()> {
    // The nested client runs with `SANDCASTLE_ID` empty; it must still use the daemon that
    // runs its action rather than restart it.
    buck.build(&["root//:nested_normal", "-c", &nested_buck2_path(buck)])
        .env("SANDCASTLE_ID", "12345")
        .await?;
    Ok(())
}

#[buck_test(allow_soft_errors = true)]
async fn test_different_state_error(buck: &Buck, tmp_path: &Path) -> anyhow::Result<()> {
    // FIXME(JakobDegen): Nested invocations seem to have buggy behavior around writing the event
    // logs, so `log show` and friends don't work without this
    let log = tmp_path.join("logfile.json-lines");
    let log = log.to_str().unwrap();
    buck.build(&[
        "-c",
        "some.config=Val",
        "root//:nested_normal",
        "--event-log",
        log,
        "-c",
        &nested_buck2_path(buck),
    ])
    .env("SANDCASTLE_ID", "")
    .await
    .expect_failure()
    .assert_stderr_matches("Failed to build 'root//:nested_normal");
    let res = buck
        .log(&["what-ran", "--failed", "--show-std-err", log])
        .await?;
    assert!(
        res.stdout
            .contains("Recursive invocation of Buck, with a different state")
    );
    Ok(())
}

#[buck_test(allow_soft_errors = true)]
async fn test_different_user_version_and_state(buck: &Buck, tmp_path: &Path) -> anyhow::Result<()> {
    let log = tmp_path.join("logfile.json-lines");
    let log = log.to_str().unwrap();
    buck.build(&[
        "-c",
        "some.config=Val",
        "root//:nested_normal",
        "--event-log",
        log,
        "-c",
        &nested_buck2_path(buck),
    ])
    // Set a `SANDCASTLE_ID`; this affects the daemon constraints
    .env("SANDCASTLE_ID", "12345")
    .await
    .expect_failure()
    .assert_stderr_matches("Failed to build 'root//:nested_normal");
    let res = buck
        .log(&["what-ran", "--failed", "--show-std-err", log])
        .await?;
    assert!(
        res.stdout
            .contains("Recursive invocation of Buck, with a different state")
    );
    Ok(())
}

/// A daemon-less invocation inside a build action of the same isolation dir would either wait
/// forever on the daemon-less slot its own build holds, or kill the daemon running the action; the
/// nested client refuses instead.
async fn assert_no_buckd_in_action_fails_fast(
    buck: &Buck,
    tmp_path: &Path,
    outer_args: &[&str],
) -> anyhow::Result<()> {
    let log = tmp_path.join("logfile.json-lines");
    let log = log.to_str().unwrap();
    let nested_buck2_path = nested_buck2_path(buck);
    let mut args = vec![
        "root//:nested_no_buckd",
        "--event-log",
        log,
        "-c",
        &nested_buck2_path,
    ];
    args.extend_from_slice(outer_args);
    buck.build(&args)
        .env("SANDCASTLE_ID", "")
        .await
        .expect_failure()
        .assert_stderr_matches("Failed to build 'root//:nested_no_buckd");
    let res = buck
        .log(&["what-ran", "--failed", "--show-std-err", log])
        .await?;
    assert!(res.stdout.contains("cannot be used inside a build action"));
    Ok(())
}

#[buck_test(allow_soft_errors = true)]
async fn test_no_buckd_in_action_fails_fast(buck: &Buck, tmp_path: &Path) -> anyhow::Result<()> {
    assert_no_buckd_in_action_fails_fast(buck, tmp_path, &[]).await
}

#[buck_test(allow_soft_errors = true)]
async fn test_no_buckd_in_no_buckd_action_fails_fast(
    buck: &Buck,
    tmp_path: &Path,
) -> anyhow::Result<()> {
    assert_no_buckd_in_action_fails_fast(buck, tmp_path, &["--no-buckd"]).await
}

// The refusal does not depend on reaching the daemon. Only Linux isolates the network of local
// actions.
#[buck_test(allow_soft_errors = true, skip_for_os = ["windows", "darwin"])]
async fn test_no_buckd_in_action_without_network_fails_fast(
    buck: &Buck,
    tmp_path: &Path,
) -> anyhow::Result<()> {
    assert_no_buckd_in_action_fails_fast(
        buck,
        tmp_path,
        &[
            "-c",
            "build.execution_platforms=root//:platforms_without_network",
        ],
    )
    .await
}

#[buck_test(allow_soft_errors = true)]
async fn test_no_buckd_in_action_of_other_isolation_dir(buck: &Buck) -> anyhow::Result<()> {
    // A daemon in the nested invocation's isolation dir, which is not the one running the action,
    // so the nested invocation replaces it.
    let mut other = buck.clone();
    other.set_isolation_prefix("other");
    other
        .targets(&["root//:", "-c", &nested_buck2_path(buck)])
        .await?;
    buck.build(&[
        "root//:nested_no_buckd_other_isolation",
        "-c",
        &nested_buck2_path(buck),
    ])
    .env("SANDCASTLE_ID", "")
    .await?;
    Ok(())
}

#[buck_test(allow_soft_errors = true)]
async fn test_trace_io_mismatch(buck: &Buck, tmp_path: &Path) -> anyhow::Result<()> {
    let log = tmp_path.join("logfile.json-lines");
    let log = log.to_str().unwrap();
    buck.build(&[
        "root//:nested_trace",
        "--event-log",
        log,
        "-c",
        &nested_buck2_path(buck),
    ])
    .await
    .expect_failure()
    .assert_stderr_matches("Failed to build 'root//:nested_trace");
    let res = buck
        .log(&["what-ran", "--failed", "--show-std-err", log])
        .await?;
    assert!(
        res.stdout
            .contains("daemon constraint mismatch during nested invocation: Trace IO mismatch")
    );
    Ok(())
}

/// Builds an action that runs without network access, where the nested client it runs cannot
/// reach the daemon. The build completing shows that the daemon outlived the nested client.
async fn check_unreachable_daemon_is_not_killed(buck: &Buck) -> anyhow::Result<()> {
    let result = buck
        .build(&[
            "root//:nested_unreachable_daemon",
            "-c",
            &nested_buck2_path(buck),
            "-c",
            "build.execution_platforms=root//:platforms_without_network",
        ])
        .await?;
    let nested = result
        .build_report()?
        .output_for_target("root//:nested_unreachable_daemon")?;
    let nested = std::fs::read_to_string(nested)?;
    // The exit code of a user error.
    assert!(nested.starts_with("exit code: 3\n"), "{nested}");
    assert!(
        nested.contains("it cannot reach that daemon (Could not connect to daemon)"),
        "{nested}"
    );
    // Neither killed the daemon nor told the reader to.
    assert!(!nested.contains("killing daemon"), "{nested}");
    assert!(!nested.contains("killall"), "{nested}");
    Ok(())
}

#[buck_test(skip_for_os = ["windows", "darwin"])]
async fn test_unreachable_daemon_is_not_killed(buck: &Buck) -> anyhow::Result<()> {
    check_unreachable_daemon_is_not_killed(buck).await
}

#[buck_test(skip_for_os = ["windows", "darwin"], share_daemon = true)]
async fn test_unreachable_daemon_is_not_killed_under_sharing(buck: &Buck) -> anyhow::Result<()> {
    check_unreachable_daemon_is_not_killed(buck).await
}

#[buck_test]
async fn test_user_version_mismatch(buck: &Buck) -> anyhow::Result<()> {
    buck.server(&[]).await?;
    let daemon = daemon_id(buck).await?;
    // What a client run by one of the daemon's actions sees, except for a user version the
    // daemon does not have.
    let nested = buck
        .targets(&["root//:trivial", "-c", &nested_buck2_path(buck)])
        .env("BUCK2_DAEMON_UUID", &daemon)
        .env("BUCK2_DAEMON_USER_VERSION", "another-job")
        .await
        .expect_failure();
    nested.assert_stderr_matches(
        "constraint mismatch during nested invocation: User version mismatch",
    );
    assert_eq!(daemon_id(buck).await?, daemon);
    Ok(())
}

/// Builds run by an action in an isolation dir other than the action's own are not nested in the
/// daemon they reach: where they differ in state they take turns.
async fn check_different_states_in_another_isolation_dir(buck: &Buck) -> anyhow::Result<()> {
    let result = buck
        .build(&[
            "root//:nested_other_isolation_dir",
            "-c",
            &nested_buck2_path(buck),
        ])
        .env("SANDCASTLE_ID", "")
        .await;
    let mut nested = buck.clone();
    nested.set_isolation_prefix("nested");
    nested.kill().await?;
    result?;
    Ok(())
}

#[buck_test(allow_soft_errors = true)]
async fn test_different_states_in_another_isolation_dir(buck: &Buck) -> anyhow::Result<()> {
    check_different_states_in_another_isolation_dir(buck).await
}

#[buck_test(allow_soft_errors = true, skip_for_os = ["windows", "darwin"], share_daemon = true)]
async fn test_different_states_in_another_isolation_dir_under_sharing(
    buck: &Buck,
) -> anyhow::Result<()> {
    check_different_states_in_another_isolation_dir(buck).await
}

#[buck_test(allow_soft_errors = true, skip_for_os = ["windows", "darwin"], share_daemon = true)]
async fn test_same_state_under_sharing(buck: &Buck) -> anyhow::Result<()> {
    // A buck2 run by an action reads the same user-level config as its parent, so under a
    // sharing rollout it is a client of the same shared daemon and tenant.
    buck.build(&["root//:nested_normal", "-c", &nested_buck2_path(buck)])
        .env("SANDCASTLE_ID", "")
        .await?;
    let result = buck
        .build(&["root//:nested_daemon_dir", "-c", &nested_buck2_path(buck)])
        .env("SANDCASTLE_ID", "")
        .await?;
    let nested = result
        .build_report()?
        .output_for_target("root//:nested_daemon_dir")?;
    let nested = PathBuf::from(std::fs::read_to_string(nested)?.trim());
    assert_eq!(nested, buck.daemon_dir().await?);
    assert!(nested.iter().any(|part| part == ".unidaemons"));
    Ok(())
}
