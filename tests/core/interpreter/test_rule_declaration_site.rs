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
async fn test_rule_outside_bzl_file(buck: &Buck) {
    for function in ["rule", "anon_rule"] {
        let error = format!("`{function}` can only be declared in bzl files");
        for file in ["build_file", "package_file"] {
            buck.targets(&[&format!("//{file}/{function}:")])
                .await
                .expect_failure()
                .assert_stderr_matches(&error)
                .assert_exit_code(ExitCode::UserError);
        }
        buck.bxl(&[&format!("//{function}.bxl:main")])
            .await
            .expect_failure()
            .assert_stderr_matches(&error)
            .assert_exit_code(ExitCode::UserError);
    }
}

#[buck_test]
async fn test_bxl_anon_rule_outside_bxl_file(buck: &Buck) {
    for package in [
        "bzl",
        "build_file/bxl_anon_rule",
        "package_file/bxl_anon_rule",
    ] {
        buck.targets(&[&format!("//{package}:")])
            .await
            .expect_failure()
            .assert_stderr_matches(r"`bxl\.anon_rule` can only be declared in bxl files")
            .assert_exit_code(ExitCode::UserError);
    }
}
