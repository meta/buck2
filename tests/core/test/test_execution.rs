/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use buck2_e2e::prelude::*;
use buck2_e2e::utils::random_string;
use buck2_e2e::utils::read_what_ran;
use serde_json::Value;

/// The `test.run` entries of what the last command ran.
async fn test_runs(buck: &Buck, args: &[&str]) -> anyhow::Result<Vec<Value>> {
    Ok(read_what_ran(buck, args)
        .await?
        .into_iter()
        .filter(|entry| entry["reason"] == "test.run")
        .collect())
}

/// The files named `name` under `dir`, at any depth.
fn find_files(dir: &Path, name: &str, found: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            find_files(&entry.path(), name, found)?;
        } else if entry.file_name() == name {
            found.push(entry.path());
        }
    }
    Ok(())
}

#[buck_test(meta_only = "remote execution")]
async fn test_stable_action_digest_with_deterministic_paths(buck: &Buck) -> anyhow::Result<()> {
    let args = [
        "-c",
        "test.local_enabled=false",
        "-c",
        "test.remote_enabled=true",
        "//:test",
    ];

    buck.test(&args).await?;
    let first_digests: Vec<Value> = test_runs(buck, &[])
        .await?
        .iter()
        .map(|entry| {
            entry
                .pointer("/reproducer/details/digest")
                .unwrap_or_else(|| panic!("No digest in {entry}"))
                .clone()
        })
        .collect();
    assert_eq!(first_digests.len(), 1, "Expected one test.run entry");

    buck.test(&args).await?;
    let second_digests: Vec<Value> = test_runs(buck, &[])
        .await?
        .iter()
        .map(|entry| {
            entry
                .pointer("/reproducer/details/digest")
                .unwrap_or_else(|| panic!("No digest in {entry}"))
                .clone()
        })
        .collect();
    assert_eq!(second_digests.len(), 1, "Expected one test.run entry");

    assert_eq!(
        first_digests[0], second_digests[0],
        "Test action digests differ between runs: {} vs {}",
        first_digests[0], second_digests[0]
    );
    Ok(())
}

#[buck_test(meta_only = "tpx")]
async fn test_stress_runs_have_different_action_digests(buck: &Buck) -> anyhow::Result<()> {
    buck.test(&[
        "-c",
        "test.local_enabled=false",
        "-c",
        "test.remote_enabled=true",
        "//:test",
        "--",
        "--stress-runs",
        "2",
    ])
    .await?;
    let test_runs = test_runs(buck, &[]).await?;
    assert_eq!(
        test_runs.len(),
        2,
        "Expected exactly 2 test.run entries for stress runs, got {}",
        test_runs.len()
    );

    let digests: Vec<&Value> = test_runs
        .iter()
        .map(|entry| {
            entry
                .pointer("/reproducer/details/digest")
                .unwrap_or_else(|| panic!("No digest in {entry}"))
        })
        .collect();
    assert_ne!(
        digests[0], digests[1],
        "Stress run action digests should differ but were both: {}",
        digests[0]
    );
    Ok(())
}

#[buck_test(meta_only = "remote execution")]
async fn test_remote_test_execution_cached(buck: &Buck) -> anyhow::Result<()> {
    let args = [
        "-c",
        "test.local_enabled=false",
        "-c",
        "test.remote_enabled=true",
        "//:cacheable_test",
    ];

    buck.test(&args).await?;

    buck.test(&args).await?;
    let second_test_runs: Vec<Value> = test_runs(buck, &["--emit-cache-queries"])
        .await?
        .into_iter()
        .filter(|entry| entry["reproducer"]["executor"] == "Cache")
        .collect();
    assert_eq!(
        second_test_runs.len(),
        1,
        "Expected exactly one cached test.run entry, got {}",
        second_test_runs.len()
    );
    Ok(())
}

#[buck_test(meta_only = "tpx")]
async fn test_remote_test_execution_not_cached_for_stress_runs(buck: &Buck) -> anyhow::Result<()> {
    let args = [
        "-c",
        "test.local_enabled=false",
        "-c",
        "test.remote_enabled=true",
        "//:cacheable_test",
        "--",
        "--stress-runs",
        "2",
    ];

    buck.test(&args).await?;

    buck.test(&args).await?;
    let test_runs = test_runs(buck, &[]).await?;
    assert_eq!(
        test_runs.len(),
        2,
        "Expected exactly 2 test.run entries for stress runs, got {}",
        test_runs.len()
    );

    // Stress runs disable caching — even on the second invocation, both runs
    // should execute remotely rather than hitting the cache.
    for entry in &test_runs {
        let executor = entry["reproducer"]["executor"].as_str().unwrap_or_default();
        assert_eq!(
            executor, "Re",
            "Expected Re executor for stress runs, got: {executor}"
        );
    }
    Ok(())
}

#[buck_test]
async fn test_local_test_execution_not_cached(buck: &Buck) -> anyhow::Result<()> {
    let seed = format!("test.seed={}", random_string());
    let args = [
        "-c",
        "test.local_enabled=true",
        "-c",
        "test.remote_enabled=false",
        "-c",
        &seed,
        "//:cacheable_test",
    ];

    buck.test(&args).await?;

    buck.test(&args).await?;
    let second_test_runs = test_runs(buck, &[]).await?;
    assert_eq!(
        second_test_runs.len(),
        1,
        "Expected exactly one test.run entry, got {}",
        second_test_runs.len()
    );
    assert_eq!(
        second_test_runs[0]["reproducer"]["executor"], "Local",
        "Expected test to run locally, not be cached!"
    );
    Ok(())
}

#[buck_test(meta_only = "remote execution")]
async fn test_remote_test_execution_not_cached_with_no_remote_cache(
    buck: &Buck,
) -> anyhow::Result<()> {
    let args = [
        "-c",
        "test.local_enabled=false",
        "-c",
        "test.remote_enabled=true",
        "--no-remote-cache",
        "//:cacheable_test",
    ];

    buck.test(&args).await?;

    buck.test(&args).await?;
    let second_test_runs = test_runs(buck, &[]).await?;
    assert_eq!(
        second_test_runs.len(),
        1,
        "Expected exactly one test.run entry, got {}",
        second_test_runs.len()
    );
    assert_eq!(
        second_test_runs[0]["reproducer"]["executor"], "Re",
        "Expected test to run remotely, not be cached!"
    );
    Ok(())
}

#[buck_test(meta_only = "tpx")]
async fn test_remote_test_execution_not_cached_with_disable_flag(
    buck: &Buck,
) -> anyhow::Result<()> {
    let args = [
        "-c",
        "test.local_enabled=false",
        "-c",
        "test.remote_enabled=true",
        "//:cacheable_test",
        "--",
        "--disable-test-execution-caching",
    ];

    buck.test(&args).await?;

    buck.test(&args).await?;
    let second_test_runs = test_runs(buck, &[]).await?;
    assert_eq!(
        second_test_runs.len(),
        1,
        "Expected exactly one test.run entry, got {}",
        second_test_runs.len()
    );
    assert_eq!(
        second_test_runs[0]["reproducer"]["executor"], "Re",
        "Expected test to run remotely, not be cached!"
    );
    Ok(())
}

#[buck_test(meta_only = "tpx")]
async fn test_outputs_of_a_local_run_are_on_disk(buck: &Buck) -> anyhow::Result<()> {
    // The test runner reads a test's outputs out of process, so after a local run Buck asks
    // the materializer for them by value; the only copy of what the test wrote is the one on
    // disk.
    buck.test(&[
        "-c",
        "test.local_enabled=true",
        "-c",
        "test.remote_enabled=false",
        "//:writes_output",
    ])
    .await?;
    let mut paths = Vec::new();
    find_files(
        &buck.cwd().join("buck-out").join("v2").join("test"),
        "written_by_test",
        &mut paths,
    )?;
    let mut written = paths
        .iter()
        .map(std::fs::read_to_string)
        .collect::<std::io::Result<Vec<_>>>()?;
    written.sort();
    assert_eq!(written, ["list", "run"]);
    Ok(())
}

const CODING_AGENT_METADATA: &str = "CODING_AGENT_METADATA";

/// Takes the `CODING_AGENT_METADATA` values that local test runs recorded since the last call.
fn take_recorded_coding_agent_metadata(buck: &Buck) -> anyhow::Result<Vec<String>> {
    let mut paths = Vec::new();
    find_files(
        &buck.cwd().join("buck-out").join("v2").join("test"),
        "coding_agent_metadata",
        &mut paths,
    )?;
    let mut recorded = paths
        .iter()
        .map(|path| {
            let value = std::fs::read_to_string(path)?;
            std::fs::remove_file(path)?;
            Ok(value)
        })
        .collect::<std::io::Result<Vec<_>>>()?;
    recorded.sort();
    Ok(recorded)
}

/// The pid of the daemon that serves `buck`.
async fn daemon_pid(buck: &Buck) -> anyhow::Result<Value> {
    let status: Value = serde_json::from_str(&buck.status(&[]).await?.stdout)?;
    Ok(status["process_info"]["pid"].clone())
}

#[buck_test(meta_only = "tpx")]
async fn test_local_tests_inherit_the_coding_agent_metadata_of_each_command(
    buck: &Buck,
) -> anyhow::Result<()> {
    let mut buck = buck.clone();
    buck.remove_env(CODING_AGENT_METADATA);
    let args = [
        "--setting",
        "test.inherit_client_coding_agent_metadata=true",
        "-c",
        "test.local_enabled=true",
        "-c",
        "test.remote_enabled=false",
        "//:records_coding_agent_metadata",
    ];
    // The daemon keeps the environment of the first command, so each value must come per command.
    let mut pids = Vec::new();
    for metadata in ["id=agent,session_id=first", "id=agent,session_id=second"] {
        buck.test(&args)
            .env(CODING_AGENT_METADATA, metadata)
            .await?;
        assert_eq!(take_recorded_coding_agent_metadata(&buck)?, [metadata]);
        pids.push(daemon_pid(&buck).await?);
    }
    buck.test(&args).await?;
    assert_eq!(take_recorded_coding_agent_metadata(&buck)?, ["<unset>"]);
    pids.push(daemon_pid(&buck).await?);
    assert!(pids[0].is_u64(), "No daemon pid in `buck2 status`");
    assert!(
        pids.iter().all(|pid| *pid == pids[0]),
        "Daemon pids differ: {pids:?}"
    );
    Ok(())
}

#[buck_test(meta_only = "tpx")]
async fn test_local_tests_inherit_no_coding_agent_metadata_by_default(
    buck: &Buck,
) -> anyhow::Result<()> {
    buck.test(&[
        "-c",
        "test.local_enabled=true",
        "-c",
        "test.remote_enabled=false",
        "//:records_coding_agent_metadata",
    ])
    .env(CODING_AGENT_METADATA, "id=agent,session_id=first")
    .await?;
    assert_eq!(take_recorded_coding_agent_metadata(buck)?, ["<unset>"]);
    Ok(())
}

#[buck_test(meta_only = "tpx")]
async fn test_test_env_overrides_the_clients_coding_agent_metadata(
    buck: &Buck,
) -> anyhow::Result<()> {
    buck.test(&[
        "--setting",
        "test.inherit_client_coding_agent_metadata=true",
        "-c",
        "test.local_enabled=true",
        "-c",
        "test.remote_enabled=false",
        "//:sets_coding_agent_metadata",
    ])
    .env(CODING_AGENT_METADATA, "id=agent,session_id=first")
    .await?;
    assert_eq!(take_recorded_coding_agent_metadata(buck)?, ["id=rule"]);
    Ok(())
}

/// Pins the current Materializer v2 AB-BA deadlock when two concurrent `buck2 test` commands on
/// one daemon run overlapping targets with different outputs. A deterministic barrier runner
/// completes session 1's `concurrent_a` and session 2's `concurrent_b` (so each `TestSession`
/// holds its first target's `ReadLease` on the shared deterministic output root) before either
/// session executes the other target. Under Materializer v2, both sessions then block forever on
/// each other's held lease; under the deferred materializer, both commands finish cleanly.
#[buck_test(env = [("BUCK2_TEST_TPX_USE_TCP", "true")])]
async fn test_concurrent_test_sessions_with_overlapping_targets(buck: &Buck) -> anyhow::Result<()> {
    let mut buck = buck.clone();
    let runner = std::env::var("TEST_BARRIER_RUNNER")
        .map_err(|e| anyhow::anyhow!("`TEST_BARRIER_RUNNER` is not set: {e}"))?;
    let runner = std::env::current_dir()?.join(runner);
    buck.set_env("BUCK2_TPX", runner);

    // Start the daemon and build both targets before launching the two concurrent test commands.
    buck.build(&["//:concurrent_a", "//:concurrent_b"]).await?;

    let barrier_dir = buck.cwd().join("barrier");
    tokio::fs::create_dir_all(&barrier_dir).await?;
    let barrier_arg = barrier_dir.to_string_lossy().into_owned();

    let cmd1 = buck
        .test(&[
            "-c",
            "test.local_enabled=true",
            "-c",
            "test.remote_enabled=false",
            "//:concurrent_a",
            "//:concurrent_b",
            "--",
            "--first",
            "concurrent_a",
            "--second",
            "concurrent_b",
            "--role",
            "1",
            "--peer-role",
            "2",
            "--barrier-dir",
            &barrier_arg,
        ])
        .spawn();
    let cmd2 = buck
        .test(&[
            "-c",
            "test.local_enabled=true",
            "-c",
            "test.remote_enabled=false",
            "//:concurrent_a",
            "//:concurrent_b",
            "--",
            "--first",
            "concurrent_b",
            "--second",
            "concurrent_a",
            "--role",
            "2",
            "--peer-role",
            "1",
            "--barrier-dir",
            &barrier_arg,
        ])
        .spawn();

    // Wait until both sessions confirm their first `execute2` returned (so both hold their first
    // lease) before checking for the deadlock on the second target.
    let wait_for_barrier = async {
        let ready1 = barrier_dir.join("1.ready");
        let ready2 = barrier_dir.join("2.ready");
        loop {
            if tokio::fs::try_exists(&ready1).await? && tokio::fs::try_exists(&ready2).await? {
                return anyhow::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };

    if buck.disk_state_materializer() {
        let mut cmd1_fut = std::pin::pin!(cmd1.wait());
        let mut cmd2_fut = std::pin::pin!(cmd2.wait());

        tokio::time::timeout(Duration::from_secs(30), async {
            tokio::select! {
                res = wait_for_barrier => res,
                res = &mut cmd1_fut => anyhow::bail!("cmd1 exited before reaching barrier: {res:?}"),
                res = &mut cmd2_fut => anyhow::bail!("cmd2 exited before reaching barrier: {res:?}"),
            }
        })
        .await
        .map_err(|_| anyhow::anyhow!("Timed out waiting for both sessions to reach barrier"))??;

        // Both sessions now hold their first target's lease and are executing their second target.
        // Under the deadlock, neither command exits.
        let outcome = tokio::time::timeout(Duration::from_secs(15), async {
            tokio::select! {
                res = &mut cmd1_fut => ("cmd1", res),
                res = &mut cmd2_fut => ("cmd2", res),
            }
        })
        .await;

        assert!(
            outcome.is_err(),
            "Expected both concurrent buck2 test commands to deadlock under Materializer v2, but one exited: {outcome:?}"
        );
    } else {
        let (res1, res2) = tokio::time::timeout(Duration::from_secs(60), async {
            tokio::join!(cmd1.wait(), cmd2.wait())
        })
        .await
        .map_err(|_| anyhow::anyhow!("Concurrent buck2 test commands timed out"))?;
        res1?;
        res2?;
    }
    Ok(())
}
