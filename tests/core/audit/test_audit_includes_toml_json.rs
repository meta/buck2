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

/// Records a bug (T297546142): each package's build file loads a `.bzl` file that loads a data
/// file which is not valid Starlark, and `audit includes` fails because it evaluates the data
/// file as Starlark.
#[buck_test]
async fn test_audit_includes_toml_json(buck: &Buck) {
    for data_file in ["toml/config.toml", "json/config.json"] {
        let package = data_file.split('/').next().expect("has a package");
        buck.audit(&["includes", "--json", &format!("{package}/TARGETS.fixture")])
            .await
            .expect_failure()
            .assert_stderr_matches(&format!(
                "Error evaluating module: .root//{data_file}.*Variable .true. not found"
            ));
    }
}
