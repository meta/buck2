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
use buck2_e2e::utils::random_string;

/// tpx ends a run early on an infra error, which `:ends_run_early` causes at once, and reports a
/// pass, since an infra failure is not a test failure. buck2 is then still building
/// `:slow_to_build`, so tpx is gone before buck2 can send it that test or end-of-tests.
#[buck_test(meta_only = "tpx", write_invocation_record = true)]
async fn test_tests_not_sent_to_executor_that_ended_run_early_are_cancelled(
    buck: &Buck,
) -> anyhow::Result<()> {
    let seed = format!("test.seed={}", random_string());
    let output = buck
        .test(&["-c", &seed, "//:ends_run_early", "//:slow_to_build"])
        .await
        .expect_failure();
    assert!(
        !output.stderr.contains("Failed to notify test executor"),
        "Requests tpx no longer takes are not errors of the run:\n{}",
        output.stderr
    );
    output.assert_stderr_matches("Tests finished: ");
    assert_eq!(
        output.exit_code(),
        Some(2),
        "The run ends with what tpx reported, as one with cancelled tests"
    );

    // tpx ended the run because buck2 could not run `:ends_run_early`, and the run is categorized
    // by that error: as a user error, since a test that only runs locally was given a remote
    // executor.
    let record = output.invocation_record()?;
    let errors = record["errors"]
        .as_array()
        .expect("The record lists errors");
    assert_eq!(errors.len(), 1, "{errors:?}");
    let message = errors[0]["message"].as_str().unwrap_or_default();
    assert!(
        message.starts_with(
            "Test executor ended the run early\n\nCaused by:\n    \
             Trying to execute a `local_only = True` action on remote executor"
        ),
        "{message}"
    );
    assert_eq!(errors[0]["category"], "USER");
    Ok(())
}

/// An executor that reports nothing has given the run no outcome. The run then fails with the
/// request that the executor did not take, not as one that ended early.
#[buck_test(skip_for_os = ["windows"], write_invocation_record = true)]
async fn test_request_not_taken_fails_a_run_that_the_executor_reports_nothing_for(
    buck: &Buck,
) -> anyhow::Result<()> {
    let executor = buck.cwd().join("reports_nothing.py");
    let executor = format!("test.v2_test_executor={}", executor.display());
    let output = buck
        .test(&["-c", &executor, "//:ends_run_early"])
        .await
        .expect_failure();
    output.assert_stderr_matches("Failed to notify test executor of a new test");

    let record = output.invocation_record()?;
    let errors = record["errors"]
        .as_array()
        .expect("The record lists errors");
    assert_eq!(errors.len(), 1, "{errors:?}");
    let message = errors[0]["message"].as_str().unwrap_or_default();
    assert!(
        message.starts_with("Failed to notify test executor of a new test"),
        "{message}"
    );
    Ok(())
}
