/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::fs;

use buck2_e2e::prelude::*;

fn write_package(buck: &Buck, directory: &str, contents: &str) -> anyhow::Result<()> {
    let directory = buck.cwd().join(directory);
    fs::create_dir_all(&directory)?;
    fs::write(directory.join("PACKAGE"), contents)?;
    Ok(())
}

#[buck_test]
async fn test_get_package_path(buck: &Buck) -> anyhow::Result<()> {
    buck.bxl(&["//package.bxl:get_package_path"]).await?;
    Ok(())
}

#[buck_test]
async fn test_read_package_value(buck: &Buck) -> anyhow::Result<()> {
    buck.bxl(&["//package.bxl:read_package_value"]).await?;
    Ok(())
}

#[buck_test]
async fn test_read_package_value_from_string(buck: &Buck) -> anyhow::Result<()> {
    buck.bxl(&["//package.bxl:read_package_value_from_string"])
        .await?;
    Ok(())
}

#[buck_test]
async fn test_read_override_package_value(buck: &Buck) -> anyhow::Result<()> {
    buck.bxl(&["//package.bxl:read_override_package_value"])
        .await?;
    Ok(())
}

#[buck_test]
async fn test_read_package_value_not_found(buck: &Buck) -> anyhow::Result<()> {
    buck.bxl(&["//package.bxl:read_package_value_not_found"])
        .await?;
    Ok(())
}

#[buck_test]
async fn test_read_package_visibility(buck: &Buck) -> anyhow::Result<()> {
    buck.bxl(&["//package.bxl:read_package_visibility"]).await?;
    Ok(())
}

#[buck_test]
async fn test_read_package_within_view(buck: &Buck) -> anyhow::Result<()> {
    buck.bxl(&["//package.bxl:read_package_within_view"])
        .await?;
    Ok(())
}

#[buck_test]
async fn test_read_package_visibility_cap(buck: &Buck) -> anyhow::Result<()> {
    buck.bxl(&["//package.bxl:read_package_visibility_cap"])
        .await?;
    Ok(())
}

#[buck_test]
async fn test_read_package_within_view_cap(buck: &Buck) -> anyhow::Result<()> {
    buck.bxl(&["//package.bxl:read_package_within_view_cap"])
        .await?;
    Ok(())
}

#[buck_test]
async fn test_read_package_visibility_intersection(buck: &Buck) -> anyhow::Result<()> {
    buck.bxl(&["//package.bxl:read_package_visibility_intersection"])
        .await?;
    Ok(())
}

#[buck_test]
async fn test_lazy_read_package_path(buck: &Buck) -> anyhow::Result<()> {
    buck.bxl(&["//package.bxl:lazy_read_package_path"]).await?;
    Ok(())
}

#[buck_test]
async fn test_lazy_read_without_buck_file(buck: &Buck) -> anyhow::Result<()> {
    fs::write(
        buck.cwd().join("TARGETS.fixture"),
        "fail('BUCK must not be loaded')",
    )?;
    buck.bxl(&["//package.bxl:lazy_read_strings"]).await?;
    Ok(())
}

#[buck_test]
async fn test_lazy_creation_defers_evaluation(buck: &Buck) -> anyhow::Result<()> {
    write_package(buck, "broken", "fail('broken leaf PACKAGE')")?;
    buck.bxl(&["//package.bxl:lazy_create"]).await?;
    Ok(())
}

#[buck_test]
async fn test_lazy_package_error_propagates(buck: &Buck) -> anyhow::Result<()> {
    write_package(buck, "broken", "fail('broken leaf PACKAGE')")?;
    buck.bxl(&["//package.bxl:lazy_read_uncaught"])
        .await
        .expect_failure()
        .assert_stderr_matches("broken leaf PACKAGE");
    Ok(())
}

#[buck_test]
async fn test_lazy_mixed_package_reads(buck: &Buck) -> anyhow::Result<()> {
    write_package(buck, "broken", "fail('broken leaf PACKAGE')")?;
    write_package(buck, "broken_parent", "fail('broken parent PACKAGE')")?;
    fs::create_dir_all(buck.cwd().join("broken_parent/child"))?;
    buck.bxl(&["//package.bxl:lazy_mixed_batch"]).await?;
    Ok(())
}

#[buck_test]
async fn test_read_absolute_package_paths(buck: &Buck) -> anyhow::Result<()> {
    buck.bxl(&["//package.bxl:read_absolute_paths"]).await?;
    Ok(())
}

#[buck_test]
async fn test_read_absolute_path_outside_project(buck: &Buck) -> anyhow::Result<()> {
    for target in [
        "//package.bxl:read_outside_path",
        "//package.bxl:lazy_read_outside_path",
    ] {
        buck.bxl(&[target])
            .await
            .expect_failure()
            .assert_stderr_matches("relativize path");
    }
    Ok(())
}
