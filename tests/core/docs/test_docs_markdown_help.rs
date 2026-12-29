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

fn usage<'a>(page: &'a str, heading: &str) -> &'a str {
    page.lines()
        .skip_while(|line| *line != heading)
        .find(|line| line.starts_with("**Usage**:"))
        .expect("Expected a usage line under the command heading")
}

#[buck_test(skip_final_kill = true)]
async fn test_overridden_usage(buck: &Buck) -> anyhow::Result<()> {
    let page = buck.docs(&["markdown-help-doc", "run"]).await?;
    golden(usage(&page.stdout, "## `buck2 run`"), "run.golden");
    Ok(())
}

#[buck_test(skip_final_kill = true)]
async fn test_nested_usage(buck: &Buck) -> anyhow::Result<()> {
    let page = buck.docs(&["markdown-help-doc", "log"]).await?;
    golden(
        usage(&page.stdout, "## `buck2 log what-ran`"),
        "what-ran.golden",
    );
    Ok(())
}
