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
use buck2_e2e::utils::is_open_source;

#[buck_test]
async fn test_fail_fast(buck: &Buck) -> anyhow::Result<()> {
    let mut args = vec![
        "root//:mixed",
        "root//:slow",
        "--build-default-info",
        "--local-only",
        "--no-remote-cache",
    ];
    if !is_open_source() {
        args.extend(["--", "--no-record-results"]);
    }
    let exc = buck.test(&args).await.expect_failure();

    assert!(exc.stderr.contains("fast_default_output"));
    assert!(exc.stderr.contains("slow_default_output"));
    assert!(exc.stderr.contains("slow_other_output"));

    let mut fail_fast_args = vec![
        "root//:mixed",
        "root//:slow",
        "--build-default-info",
        "--local-only",
        "--no-remote-cache",
        "--fail-fast",
    ];
    if !is_open_source() {
        fail_fast_args.extend(["--", "--no-record-results"]);
    }
    let exc = buck.test(&fail_fast_args).await.expect_failure();

    assert!(exc.stderr.contains("fast_default_output"));
    assert!(!exc.stderr.contains("slow_default_output"));
    assert!(!exc.stderr.contains("slow_other_output"));
    Ok(())
}
