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

#[buck_test]
async fn test_bxl_build_fail_fast(buck: &Buck) -> anyhow::Result<()> {
    let result = buck
        .bxl(&[
            "//fail_fast.bxl:build_targets",
            "--local-only",
            "--no-remote-cache",
        ])
        .await?;

    assert!(result.stdout.contains("fast_default_output"));
    assert!(result.stdout.contains("slow_default_output"));
    assert!(result.stdout.contains("slow_other_output"));

    let result = buck
        .bxl(&[
            "//fail_fast.bxl:build_targets",
            "--local-only",
            "--no-remote-cache",
            "--fail-fast",
        ])
        .await?;

    assert!(result.stdout.contains("fast_default_output"));
    assert!(!result.stdout.contains("slow_default_output"));
    assert!(!result.stdout.contains("slow_other_output"));
    Ok(())
}

#[buck_test]
async fn test_bxl_build_fail_fast_does_not_poison_cache(buck: &Buck) -> anyhow::Result<()> {
    let result = buck
        .bxl(&[
            "//fail_fast.bxl:build_targets",
            "--local-only",
            "--no-remote-cache",
            "--fail-fast",
        ])
        .await?;

    assert!(result.stdout.contains("fast_default_output"));
    assert!(!result.stdout.contains("slow_default_output"));
    assert!(!result.stdout.contains("slow_other_output"));

    let result = buck
        .bxl(&[
            "//fail_fast.bxl:build_targets",
            "--local-only",
            "--no-remote-cache",
        ])
        .await?;

    assert!(result.stdout.contains("fast_default_output"));
    assert!(result.stdout.contains("slow_default_output"));
    assert!(result.stdout.contains("slow_other_output"));
    Ok(())
}

#[buck_test]
async fn test_bxl_ensure_fail_fast(buck: &Buck) -> anyhow::Result<()> {
    let exc = buck
        .bxl(&[
            "//fail_fast.bxl:ensure_targets",
            "--local-only",
            "--no-remote-cache",
        ])
        .await
        .expect_failure();

    assert!(exc.stderr.contains("fast_default_output"));
    assert!(exc.stderr.contains("slow_default_output"));
    assert!(exc.stderr.contains("slow_other_output"));

    let exc = buck
        .bxl(&[
            "//fail_fast.bxl:ensure_targets",
            "--local-only",
            "--no-remote-cache",
            "--fail-fast",
        ])
        .await
        .expect_failure();

    assert!(exc.stderr.contains("fast_default_output"));
    assert!(!exc.stderr.contains("slow_default_output"));
    assert!(!exc.stderr.contains("slow_other_output"));
    Ok(())
}
