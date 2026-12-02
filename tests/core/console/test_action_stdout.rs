/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use buck2_e2e::prelude::*;
use buck2_e2e::utils::filter_events;

const STDOUT_LINE: &str = "hello from action stdout";
const STDERR_LINE: &str = "hello from action stderr";

/// The stdout of every command of every action in the last command's event log.
async fn logged_stdout(buck: &Buck) -> anyhow::Result<String> {
    let actions = filter_events(
        buck,
        &["Event", "data", "SpanEnd", "data", "ActionExecution"],
    )
    .await?;
    Ok(actions
        .iter()
        .flat_map(|action| action["commands"].as_array().cloned().unwrap_or_default())
        .filter_map(|command| command["details"]["stdout"].as_str().map(str::to_owned))
        .collect())
}

#[buck_test(skip_for_os = ["windows"])]
async fn test_stdout_of_successful_action_is_dropped_by_default(buck: &Buck) -> anyhow::Result<()> {
    let res = buck
        .build(&["--console=simplenotty", "-v", "1,stderr", "//:chatty"])
        .await?;
    assert!(res.stderr.contains(STDERR_LINE), "{}", res.stderr);
    assert!(!res.stderr.contains(STDOUT_LINE), "{}", res.stderr);
    assert!(!logged_stdout(buck).await?.contains(STDOUT_LINE));
    Ok(())
}

#[buck_test(skip_for_os = ["windows"])]
async fn test_stdout_verbosity_prints_and_logs_stdout(buck: &Buck) -> anyhow::Result<()> {
    let res = buck
        .build(&["--console=simplenotty", "-v", "1,stdout", "//:chatty"])
        .await?;
    let header_at = res.stderr.find("stdout:");
    let line_at = res.stderr.find(STDOUT_LINE);
    assert!(
        matches!((header_at, line_at), (Some(header), Some(line)) if header < line),
        "stdout is printed under a `stdout:` header: {}",
        res.stderr
    );
    assert!(!res.stderr.contains(STDERR_LINE), "{}", res.stderr);
    assert!(logged_stdout(buck).await?.contains(STDOUT_LINE));
    Ok(())
}

#[buck_test(skip_for_os = ["windows"])]
async fn test_stdout_and_stderr_verbosity_print_both(buck: &Buck) -> anyhow::Result<()> {
    let res = buck
        .build(&[
            "--console=simplenotty",
            "-v",
            "1,stdout,stderr",
            "//:chatty",
        ])
        .await?;
    let stdout_at = res.stderr.find(STDOUT_LINE);
    let stderr_at = res.stderr.find(STDERR_LINE);
    assert!(
        matches!((stdout_at, stderr_at), (Some(out), Some(err)) if out < err),
        "stdout is printed, then stderr: {}",
        res.stderr
    );
    Ok(())
}

#[buck_test(skip_for_os = ["windows"])]
async fn test_success_stdout_setting_only_logs_stdout(buck: &Buck) -> anyhow::Result<()> {
    let res = buck
        .build(&[
            "--console=simplenotty",
            "--setting",
            "event_log.success_stdout=true",
            "//:chatty",
        ])
        .await?;
    assert!(!res.stderr.contains(STDOUT_LINE), "{}", res.stderr);
    assert!(logged_stdout(buck).await?.contains(STDOUT_LINE));
    Ok(())
}
