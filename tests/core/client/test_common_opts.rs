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
use buck2_e2e::BuckCommand;
use buck2_e2e::InvocationRecord;
use buck2_e2e::prelude::*;

/// The `buck2 <cmd> <args>` command.
fn command<'a>(buck: &'a Buck, cmd: &str, args: &[&str]) -> BuckCommand<'a> {
    match cmd {
        "build" => buck.build(args),
        "targets" => buck.targets(args),
        "cquery" => buck.cquery(args),
        "bxl" => buck.bxl(args),
        "uquery" => buck.uquery(args),
        _ => unreachable!("no `{cmd}` command"),
    }
}

async fn test_write_uuid(buck: &Buck, tmp_path: &Path, cmd: &str) -> anyhow::Result<()> {
    let file = tmp_path.join("build_id");
    std::fs::File::create(&file)?;
    command(
        buck,
        cmd,
        &["--write-build-id", file.to_str().unwrap(), "a"],
    )
    .await
    .expect_failure();

    assert!(!std::fs::read(&file)?.is_empty());
    Ok(())
}

#[buck_test]
async fn test_write_uuid_build(buck: &Buck, tmp_path: &Path) -> anyhow::Result<()> {
    test_write_uuid(buck, tmp_path, "build").await
}

#[buck_test]
async fn test_write_uuid_targets(buck: &Buck, tmp_path: &Path) -> anyhow::Result<()> {
    test_write_uuid(buck, tmp_path, "targets").await
}

#[buck_test]
async fn test_write_uuid_cquery(buck: &Buck, tmp_path: &Path) -> anyhow::Result<()> {
    test_write_uuid(buck, tmp_path, "cquery").await
}

#[buck_test]
async fn test_write_uuid_bxl(buck: &Buck, tmp_path: &Path) -> anyhow::Result<()> {
    test_write_uuid(buck, tmp_path, "bxl").await
}

#[buck_test]
async fn test_write_uuid_uquery(buck: &Buck, tmp_path: &Path) -> anyhow::Result<()> {
    test_write_uuid(buck, tmp_path, "uquery").await
}

async fn test_ban_cell_override(buck: &Buck, cmd: &str) {
    command(buck, cmd, &["--config", "repositories.foo=bar", "a"])
        .await
        .expect_failure();
    command(buck, cmd, &["--config", "cells.foo=bar", "a"])
        .await
        .expect_failure();
}

#[buck_test]
async fn test_ban_cell_override_build(buck: &Buck) {
    test_ban_cell_override(buck, "build").await
}

#[buck_test]
async fn test_ban_cell_override_targets(buck: &Buck) {
    test_ban_cell_override(buck, "targets").await
}

#[buck_test]
async fn test_ban_cell_override_cquery(buck: &Buck) {
    test_ban_cell_override(buck, "cquery").await
}

#[buck_test]
async fn test_ban_cell_override_bxl(buck: &Buck) {
    test_ban_cell_override(buck, "bxl").await
}

#[buck_test]
async fn test_ban_cell_override_uquery(buck: &Buck) {
    test_ban_cell_override(buck, "uquery").await
}

fn soft_error_categories(record: &InvocationRecord) -> anyhow::Result<Vec<String>> {
    let Some(soft_errors) = record.get("soft_error_categories") else {
        return Ok(Vec::new());
    };
    soft_errors
        .as_array()
        .context("`soft_error_categories` is not a list")?
        .iter()
        .map(|e| {
            e.get("category")
                .and_then(|category| category.as_str())
                .map(str::to_owned)
                .with_context(|| format!("No `category` in {e}"))
        })
        .collect()
}

#[buck_test(allow_soft_errors = true, write_invocation_record = true)]
async fn test_invalid_isolation_dir_warns_and_logs(buck: &mut Buck) -> anyhow::Result<()> {
    buck.set_isolation_prefix("test\u{2009}run");
    let res = buck.build(&[]).await?;
    assert!(
        res.stderr.contains("Warning \"invalid_isolation_dir\":"),
        "expected user-facing warning on stderr, got:\n{}",
        res.stderr
    );
    let record = res.invocation_record()?;
    let categories = soft_error_categories(&record)?;
    assert!(
        categories.contains(&"invalid_isolation_dir".to_owned()),
        "expected `invalid_isolation_dir` in soft_error_categories, got: {categories:?}"
    );
    Ok(())
}

#[buck_test]
async fn test_isolation_dir_starting_with_dash(buck: &mut Buck) -> anyhow::Result<()> {
    buck.set_isolation_prefix("-dash");
    buck.build(&["//:local_action"]).await?;
    Ok(())
}

#[buck_test(skip_for_os = ["windows", "darwin"], share_daemon = true)]
async fn test_isolation_dir_starting_with_dash_under_sharing(
    buck: &mut Buck,
) -> anyhow::Result<()> {
    buck.set_isolation_prefix("-dash");
    buck.build(&["//:local_action"]).await?;
    Ok(())
}
