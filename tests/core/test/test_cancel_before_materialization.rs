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
use serde_json::Value;

const TOKENS: [&str; 2] = ["sleeper_a_token", "sleeper_b_token"];

/// The `LocalStage` spans of kind `stage` that the last command's event log started.
async fn local_stage_spans(buck: &Buck, stage: &str) -> anyhow::Result<Vec<Value>> {
    filter_events(
        buck,
        &[
            "Event",
            "data",
            "SpanStart",
            "data",
            "ExecutorStage",
            "stage",
            "Local",
            "stage",
            stage,
        ],
    )
    .await
}

/// How many of the two tests had their command spawned, by the token in each test's script.
fn tests_spawned(execute_spans: &[Value]) -> usize {
    TOKENS
        .iter()
        .filter(|token| execute_spans.iter().any(|s| s.to_string().contains(*token)))
        .count()
}

/// Regression test for a superseded local test action. With `-j 1` the two tests share the one
/// local slot, so whichever runs second waits in the local queue while the first sleeps. The
/// `--overall-timeout` deadline then ends the test session's liveliness: the running test is
/// killed and the queued one leaves the queue with nobody left to read its result.
///
/// The superseded test must report Cancelled before it materializes its inputs or spawns its
/// command: only the test that held the slot pays materialization. Without the
/// cancel-before-materialization check in the local executor's `exec_request`, the queued test
/// still materializes its inputs and spawns its command (killed at once).
#[buck_test(skip_for_os = ["windows"], meta_only = "tpx")]
async fn test_superseded_queued_test_skips_materialization(buck: &Buck) -> anyhow::Result<()> {
    buck.test(&[
        "-j",
        "1",
        "--local-only",
        "--overall-timeout",
        "20s",
        ":sleeper_a",
        ":sleeper_b",
    ])
    .await
    .expect_failure()
    .assert_stderr_matches("exceeded the deadline");

    let queued = local_stage_spans(buck, "Queued").await?;
    let materialize = local_stage_spans(buck, "MaterializeInputs").await?;
    let execute = local_stage_spans(buck, "Execute").await?;

    assert_eq!(
        queued.len(),
        2,
        "test setup: both tests must reach the local queue before the deadline: {queued:#?}"
    );
    assert_eq!(
        materialize.len(),
        1,
        "the superseded queued test must not materialize its inputs: {materialize:#?}"
    );
    assert_eq!(
        tests_spawned(&execute),
        1,
        "the superseded queued test must not spawn its command: {execute:#?}"
    );
    Ok(())
}
