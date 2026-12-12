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

/// Each package's build file loads a `.bzl` file that loads a data file which is not valid
/// Starlark.
#[buck_test]
async fn test_audit_includes_toml_json(buck: &Buck) -> anyhow::Result<()> {
    for (package, expected) in [
        ("toml", ["config.toml", "prelude.bzl", "uses_toml.bzl"]),
        ("json", ["config.json", "prelude.bzl", "uses_json.bzl"]),
    ] {
        let output = buck
            .audit(&["includes", "--json", &format!("{package}/TARGETS.fixture")])
            .await?;
        let paths: Vec<String> = serde_json::from_str(&output.stdout)?;
        let mut names: Vec<&str> = paths
            .iter()
            .map(|path| path.rsplit(['/', '\\']).next().unwrap_or(path))
            .collect();
        names.sort();
        assert_eq!(names, expected, "{package}/TARGETS.fixture");
    }
    Ok(())
}
