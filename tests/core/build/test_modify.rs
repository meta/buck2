/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::io::Write;
use std::time::Duration;
use std::time::Instant;

use buck2_e2e::prelude::*;
use buck2_e2e::utils::random_string;

async fn build_writer(buck: &Buck) -> anyhow::Result<String> {
    let result = buck.build(&["//:writer"]).await?;
    let output = result.build_report()?.output_for_target("root//:writer")?;
    Ok(tokio::fs::read_to_string(output).await?)
}

async fn modify_genrule(
    buck: &Buck,
    stale_output_retry_window: Option<Duration>,
) -> anyhow::Result<()> {
    assert_eq!(build_writer(buck).await?, "HELLO\n");

    // Change "HELLO" in TARGETS to "GOODBYE"
    let targets = buck.cwd().join("TARGETS.fixture");
    let content = tokio::fs::read_to_string(&targets).await?;
    tokio::fs::write(&targets, content.replace("HELLO", "GOODBYE")).await?;

    let deadline = stale_output_retry_window.map(|window| Instant::now() + window);
    let interval = Duration::from_millis(200);
    let mut output = build_writer(buck).await?;
    while output == "HELLO\n"
        && deadline.is_some_and(|deadline| Instant::now() + interval < deadline)
    {
        tokio::time::sleep(interval).await;
        output = build_writer(buck).await?;
    }
    assert_eq!(output, "GOODBYE\n");
    Ok(())
}

#[buck_test(data_dir = "modify")]
async fn test_modify_genrule(buck: &Buck) -> anyhow::Result<()> {
    modify_genrule(buck, None).await
}

#[buck_test(data_dir = "modify")]
async fn test_modify_src(buck: &Buck) -> anyhow::Result<()> {
    let result = buck.build(&["//:mysrcrule"]).await?;
    let output = result
        .build_report()?
        .output_for_target("root//:mysrcrule")?;
    assert_eq!(std::fs::read_to_string(output)?, "HELLO\n");

    std::fs::write(buck.cwd().join("src.txt"), "GOODBYE\n")?;
    let result = buck.build(&["//:mysrcrule"]).await?;
    let output = result
        .build_report()?
        .output_for_target("root//:mysrcrule")?;
    assert_eq!(std::fs::read_to_string(output)?, "GOODBYE\n");
    Ok(())
}

#[buck_test(data_dir = "modify")]
async fn test_modify_genrule_notify(buck: &Buck) -> anyhow::Result<()> {
    std::fs::OpenOptions::new()
        .append(true)
        .open(buck.cwd().join(".buckconfig"))?
        .write_all(b"\n[buck2]\nfile_watcher = notify")?;
    buck.kill().await?; // Ensure the config gets picked up
    // FSEvents may deliver the edit after the first post-edit build starts.
    let retry_window = cfg!(target_os = "macos").then_some(Duration::from_secs(5));
    modify_genrule(buck, retry_window).await
}

#[buck_test(data_dir = "modify")]
async fn test_modify_directory(buck: &Buck) -> anyhow::Result<()> {
    // Test for the bug reported in T99593442
    std::fs::create_dir(buck.cwd().join("a_dir"))?;
    std::fs::write(buck.cwd().join("a_dir").join("test.txt"), "test")?;
    buck.build(&["//:writer"]).await?;
    // Remove a directory, and change a file, so the file gets spotted,
    // and we'd better note that the directory no longer exists
    std::fs::remove_file(buck.cwd().join("a_dir").join("test.txt"))?;
    std::fs::remove_dir(buck.cwd().join("a_dir"))?;
    buck.build(&["//:writer"]).await?;
    Ok(())
}

#[buck_test(
    data_dir = "modify_file_during_build",
    meta_only = "remote execution: the change is caught when buck2 uploads the file to RE"
)]
async fn test_modify_file_during_build(buck: &Buck) -> anyhow::Result<()> {
    // We need to write some random stuff to the file first so that Buck will
    // have to attempt to upload it to RE (which will fail because by that time
    // we will have overwritten it with other content).
    std::fs::write(buck.cwd().join("text"), random_string())?;

    buck.build(&["//:check"])
        .await
        .expect_failure()
        .assert_stderr_matches("modified files while the build was in progress");
    Ok(())
}

#[buck_test(
    data_dir = "modify_file_during_build",
    meta_only = "remote execution: the change is caught when buck2 uploads the file to RE"
)]
async fn test_file_notify(buck: &Buck) -> anyhow::Result<()> {
    // We need to write some random stuff to the file first so that Buck will
    // have to attempt to upload it to RE (which will fail because by that time
    // we will have overwritten it with other content).
    std::fs::write(buck.cwd().join("text"), random_string())?;

    buck.build(&["//:check"])
        .await
        .expect_failure()
        .assert_stderr_matches("modified files while the build was in progress");
    Ok(())
}
