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
async fn test_not_bxl(buck: &Buck) {
    buck.bxl(&["//not_bxl.bxl:not_bxl"])
        .await
        .expect_failure()
        .assert_stderr_matches("Expected value of type `bxl` but got `function");
}

#[buck_test(write_invocation_record = true)]
async fn test_missing_function(buck: &Buck) -> anyhow::Result<()> {
    let res = buck.bxl(&["//not_bxl.bxl:missing"]).await.expect_failure();
    res.assert_stderr_matches("Module has no symbol `missing`");
    res.assert_exit_code(ExitCode::UserError);
    let record = res.invocation_record()?;
    let error = record.single_error();
    assert_eq!(error["category"], "USER");
    assert_eq!(error["category_key"], "buck2_bxl/src/bxl/eval.rs");
    Ok(())
}

#[buck_test]
async fn test_not_allowed_now(buck: &Buck) {
    buck.build(&[":"])
        .await
        .expect_failure()
        .assert_stderr_matches("This function can only be called from Bxl");
}
