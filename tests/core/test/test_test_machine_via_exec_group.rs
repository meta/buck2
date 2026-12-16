/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! The example of `docs/rule_authors/execution_groups/test_machine.md`, which shows the fixture's
//! `rules.bzl` and `TARGETS.fixture`: keep them in step. Both tests run on the Linux RE platform,
//! and `linux_local` is the default execution platform.

use std::collections::BTreeMap;

use buck2_e2e::prelude::*;
use buck2_e2e::utils::read_what_ran;
use serde_json::Value;

/// `run_on` holds a constraint, which needs a target platform to resolve.
const TARGET_PLATFORM: &str = "--target-platforms=root//config:linux_local";

/// Strips the configuration hash from a platform reported by cquery.
fn platform(platform: &str) -> &str {
    platform.split_once('#').map_or(platform, |(p, _)| p)
}

/// Runs the test, then returns the executors of its `test.run` entries in `buck2 log what-ran`.
async fn test_run_executors(buck: &Buck, target: &str) -> anyhow::Result<Vec<String>> {
    buck.test(&[target, TARGET_PLATFORM, "--no-remote-cache"])
        .await?;
    Ok(read_what_ran(buck, &[])
        .await?
        .iter()
        .filter(|entry| entry["reason"] == "test.run")
        .map(|entry| {
            entry["reproducer"]["executor"]
                .as_str()
                .expect("an executor")
                .to_owned()
        })
        .collect())
}

/// The execution platform that the test's tool is configured for, without its hash.
async fn tool_platform(buck: &Buck, target: &str) -> anyhow::Result<String> {
    let result = buck
        .cquery(&[&format!("kind(tool, deps({target}))"), TARGET_PLATFORM])
        .await?;
    // `root//:tool (root//config:linux_local#<hash>)`
    let (_, configuration) = result
        .stdout
        .trim()
        .split_once(" (")
        .expect("a configured target");
    Ok(platform(configuration.trim_end_matches(')')).to_owned())
}

// The hand-written `default_executor` moves the test to RE, but its tool is still configured for
// the default platform.
#[buck_test(meta_only = "remote execution")]
async fn test_executor_override(buck: &Buck) -> anyhow::Result<()> {
    assert_eq!(
        test_run_executors(buck, "root//:override_test").await?,
        ["Re"]
    );
    assert_eq!(
        tool_platform(buck, "root//:override_test").await?,
        "root//config:linux_local"
    );
    Ok(())
}

// The `Run` group resolves to `linux_remote`: the test runs with that platform's executor, and the
// tool is configured for it.
#[buck_test(meta_only = "remote execution")]
async fn test_exec_group(buck: &Buck) -> anyhow::Result<()> {
    assert_eq!(test_run_executors(buck, "root//:group_test").await?, ["Re"]);
    assert_eq!(
        tool_platform(buck, "root//:group_test").await?,
        "root//config:linux_remote"
    );

    let result = buck
        .cquery(&[
            "--output-attribute=buck.exec_group_platforms",
            TARGET_PLATFORM,
            "root//:group_test",
        ])
        .await?;
    let nodes: BTreeMap<String, Value> = serde_json::from_str(&result.stdout)?;
    let [node] = nodes.values().collect::<Vec<_>>()[..] else {
        panic!("Expected one node: {nodes:?}");
    };
    let platforms: BTreeMap<&str, &str> = node["buck.exec_group_platforms"]
        .as_object()
        .expect("a `buck.exec_group_platforms`")
        .iter()
        .map(|(group, p)| (group.as_str(), platform(p.as_str().expect("a platform"))))
        .collect();
    assert_eq!(
        platforms,
        BTreeMap::from([("Run", "root//config:linux_remote")])
    );
    Ok(())
}
