/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use anyhow::Context;
use buck2_e2e::prelude::*;

fn cfg_of<'a>(stdout: &'a str, target: &str) -> anyhow::Result<&'a str> {
    let line = stdout
        .lines()
        .find(|line| line.starts_with(target))
        .with_context(|| format!("No `{target}` in:\n{stdout}"))?;
    line.split_whitespace()
        .nth(1)
        .map(|cfg| cfg.trim_matches(['(', ')']))
        .with_context(|| format!("No configuration in `{line}`"))
}

#[buck_test(inplace = false)]
async fn test_named_constraint_settings(buck: &Buck) -> anyhow::Result<()> {
    let plain = buck.cquery(&["root//:plain"]).await?;
    let plain_cfg = cfg_of(&plain.stdout, "root//:plain ")?;

    // The listed settings appear in the listed order, for a unified constraint
    // and a legacy one alike, and the unlisted plumbing constraint does not.
    assert!(
        plain_cfg.starts_with("cfg:release-linux#"),
        "unexpected configuration {plain_cfg}"
    );

    // A transition reaching the same constraints has to produce the same
    // configuration, hash included, rather than a second copy of it.
    let deps = buck.cquery(&["deps(root//:parent, 1)"]).await?;
    assert_eq!(plain_cfg, cfg_of(&deps.stdout, "root//:child ")?);
    Ok(())
}

#[buck_test(inplace = false)]
async fn test_duplicate_named_constraint_setting(buck: &Buck) {
    let result = buck
        .cquery(&["root//:plain", "-c", "testing.duplicate_named_setting=true"])
        .await
        .expect_failure();
    assert!(
        result
            .stderr
            .contains("`named_constraint_settings` lists `root//:build_mode` more than once"),
        "unexpected stderr:\n{}",
        result.stderr
    );
}
