/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! `other//defs.bzl` is loaded by a build file in its own cell and by one in the root cell.
//! Each build file records what the top level of `defs.bzl` saw of the cell it was evaluated
//! for, and what a function of `defs.bzl` sees when the build file calls it.

use buck2_e2e::prelude::*;

/// `defs.bzl` is evaluated once, for the cell it is in. Functions see the cell of the build
/// file that calls them.
#[buck_test]
async fn test_bzl_evaluated_once_for_own_cell(buck: &Buck) -> anyhow::Result<()> {
    let output = buck
        .uquery(&[
            "--json",
            "--output-attribute=^buck\\.type$",
            "--output-attribute=^cells$",
            "set(root//:top_level root//:in_function other//:top_level other//:in_function)",
        ])
        .await?;
    assert_eq!(1, output.stderr.matches("evaluating defs.bzl").count());
    golden(&output.stdout, "golden/own_cell.golden.json");
    Ok(())
}
