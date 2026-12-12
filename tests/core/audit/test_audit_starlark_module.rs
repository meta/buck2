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

/// Neither data file is valid Starlark.
#[buck_test]
async fn test_audit_starlark_module_data_file(buck: &Buck) -> anyhow::Result<()> {
    for data_file in ["data.toml", "data.json"] {
        buck.audit(&["starlark", "module", &format!("root//:{data_file}")])
            .await?
            .assert_stdout_matches(&format!("root//{data_file}.*Imports:.*enabled"));
    }
    Ok(())
}
