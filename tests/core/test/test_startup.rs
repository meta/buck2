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

use anyhow::Context;
use buck2_e2e::prelude::*;
use serde_json::Value;

#[buck_test(env = [("BUCK2_TEST_TPX_USE_TCP", "true")])]
async fn test_tcp_startup_fail(buck: &mut Buck) {
    // Python is a binary that will just fail when we give it our executor args
    // but works on any platform. It's a bit dumb but it'll do
    buck.set_env("BUCK2_TPX", "fbpython");
    buck.test(&["..."])
        .await
        .expect_failure()
        .assert_stderr_matches("Executor exited before connecting");
}

async fn daemon_pid(buck: &Buck) -> anyhow::Result<u64> {
    let status: Value = serde_json::from_str(&buck.status(&[]).await?.stdout)?;
    status["process_info"]["pid"]
        .as_u64()
        .context("No `process_info.pid` in the status")
}

/// A cache cleaner removes the directory of the daemon's binary whole, the test executor beside
/// it included, while the daemon lives on.
#[buck_test(skip_for_os = ["windows", "darwin"], meta_only = "tpx")]
async fn test_executor_runs_after_binary_directory_is_removed(
    buck: &mut Buck,
    tmp_path: &Path,
) -> anyhow::Result<()> {
    let installed = buck.executable().to_owned();
    let installed_dir = installed.parent().context("No directory")?;
    let artifact_dir = tmp_path.join("artifact");
    std::fs::create_dir(&artifact_dir)?;
    for entry in std::fs::read_dir(installed_dir)? {
        let entry = entry?;
        if std::fs::metadata(entry.path())?.is_file() {
            std::fs::copy(entry.path(), artifact_dir.join(entry.file_name()))?;
        }
    }
    buck.set_executable(artifact_dir.join(installed.file_name().context("No file name")?));
    buck.targets(&["//:ok"]).await?;
    let daemon = daemon_pid(buck).await?;
    assert!(
        std::fs::read_link(format!("/proc/{daemon}/exe"))?.starts_with(&artifact_dir),
        "the daemon should run from the copy"
    );
    std::fs::remove_dir_all(&artifact_dir)?;

    // Clients run the installed binary, as DotSlash re-fetches a client's binary on demand.
    buck.set_executable(installed);
    buck.test(&["//:ok"]).await?;
    assert_eq!(daemon_pid(buck).await?, daemon);
    Ok(())
}
