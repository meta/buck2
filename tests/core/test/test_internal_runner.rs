/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use buck2_e2e::ansi::remove_ansi_escape_sequences;
use buck2_e2e::prelude::*;
use buck2_e2e::utils::filter_events;
use buck2_e2e::utils::read_what_ran;
use serde_json::Value;
use serde_json::json;

/// An empty test executor forces the internal test executor to be used.
fn use_internal_test_executor(buck: &mut Buck) {
    buck.set_env("BUCK2_TPX", "");
}

async fn test_runs(buck: &Buck) -> anyhow::Result<Vec<Value>> {
    Ok(read_what_ran(buck, &[])
        .await?
        .into_iter()
        .filter(|entry| entry["reason"] == "test.run")
        .map(|entry| entry["extra"]["testcases"].clone())
        .collect())
}

#[buck_test(env = [("BUCK2_ALLOW_INTERNAL_TEST_RUNNER_DO_NOT_USE", "1")])]
async fn test_internal_test_executor(buck: &mut Buck) -> anyhow::Result<()> {
    use_internal_test_executor(buck);
    buck.test(&[":trivial_pass"]).await?;
    Ok(())
}

#[buck_test(env = [
    ("TEST_VAR", "BAD_VALUE"),
    ("BUCK2_ALLOW_INTERNAL_TEST_RUNNER_DO_NOT_USE", "1"),
])]
async fn test_internal_test_executor_env(buck: &mut Buck) -> anyhow::Result<()> {
    use_internal_test_executor(buck);
    buck.test(&[":check_env", "--", "--env", "TEST_VAR=TEST_VALUE"])
        .await?;
    Ok(())
}

#[buck_test(env = [("BUCK2_ALLOW_INTERNAL_TEST_RUNNER_DO_NOT_USE", "1")])]
async fn test_internal_test_executor_timeout(buck: &mut Buck) {
    use_internal_test_executor(buck);
    buck.test(&[":timeout", "--", "--timeout", "1"])
        .await
        .expect_failure()
        .assert_stderr_matches("Timeout: ");
}

#[buck_test(env = [("BUCK2_ALLOW_INTERNAL_TEST_RUNNER_DO_NOT_USE", "1")])]
async fn test_listing_preset_skip_is_reported_without_running(
    buck: &mut Buck,
) -> anyhow::Result<()> {
    use_internal_test_executor(buck);
    let output = buck.test(&[":preset_skip"]).await?;
    let stderr = remove_ansi_escape_sequences(&output.stderr);
    assert!(stderr.contains("Pass 1."), "{stderr}");
    assert!(stderr.contains("Skip 1."), "{stderr}");

    let discovered: Vec<Value> = filter_events(
        buck,
        &[
            "Event",
            "data",
            "Instant",
            "data",
            "TestDiscovery",
            "data",
            "Tests",
        ],
    )
    .await?
    .into_iter()
    .map(|tests| tests["test_names"].clone())
    .collect();
    assert_eq!(discovered, vec![json!(["run_me", "skip_me"])]);

    let skipped: Vec<Value> =
        filter_events(buck, &["Event", "data", "Instant", "data", "TestResult"])
            .await?
            .into_iter()
            .filter(|result| result["name"] == "skip_me")
            .collect();
    assert_eq!(skipped.len(), 1, "{skipped:#?}");
    assert_eq!(skipped[0]["msg"]["msg"], "skipped by listing");

    assert_eq!(test_runs(buck).await?, vec![json!(["run_me"])]);
    Ok(())
}

#[buck_test(env = [("BUCK2_ALLOW_INTERNAL_TEST_RUNNER_DO_NOT_USE", "1")])]
async fn test_listing_preset_skip_for_every_test_runs_nothing(
    buck: &mut Buck,
) -> anyhow::Result<()> {
    use_internal_test_executor(buck);
    let output = buck.test(&[":all_skipped"]).await?;
    let stderr = remove_ansi_escape_sequences(&output.stderr);
    assert!(stderr.contains("Skip 2."), "{stderr}");

    assert_eq!(test_runs(buck).await?, Vec::<Value>::new());
    Ok(())
}
