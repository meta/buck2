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

/// The fixture's cell sets `buildfile.name = TARGETS.fixture,OTHER.fixture`.
#[buck_test]
async fn test_first_listed_name_wins(buck: &Buck) -> anyhow::Result<()> {
    buck.targets(&["//first:"])
        .await?
        .assert_stdout_matches("^root//first:from_targets$");
    buck.targets(&["//second:"])
        .await?
        .assert_stdout_matches("^root//second:from_other$");
    Ok(())
}

/// The fixture's `defaulted` cell sets no `buildfile.name`.
#[buck_test]
async fn test_default_name_is_buck(buck: &Buck) -> anyhow::Result<()> {
    let cell = buck.cwd().join("defaulted");
    std::fs::copy(buck.cwd().join("defs.bzl"), cell.join("defs.bzl"))?;
    for (build_file, target) in [
        ("both/BUCK", "from_buck"),
        ("both/BUCK.v2", "from_v2"),
        ("only_v2/BUCK.v2", "from_v2"),
    ] {
        let build_file = cell.join(build_file);
        std::fs::create_dir_all(build_file.parent().unwrap())?;
        std::fs::write(
            build_file,
            format!("load(\"//:defs.bzl\", \"my_rule\")\n\nmy_rule(name = \"{target}\")\n"),
        )?;
    }

    buck.targets(&["defaulted//both:"])
        .await?
        .assert_stdout_matches("^defaulted//both:from_buck$");
    buck.targets(&["defaulted//only_v2:"])
        .await
        .expect_failure()
        .assert_stderr_matches("missing `BUCK` file");
    Ok(())
}

#[buck_test]
async fn test_name_with_v2_suffix_is_not_a_build_file(buck: &Buck) {
    buck.targets(&["//dot_v2:"])
        .await
        .expect_failure()
        .assert_stderr_matches("missing `TARGETS.fixture` file");
}

#[buck_test]
async fn test_name_v2_is_deprecated(buck: &Buck) {
    buck.targets(&["-c", "buildfile.name_v2=OTHER.fixture", "//second:"])
        .await
        .expect_failure()
        .assert_stderr_matches("Buckconfig `buildfile.name_v2` is deprecated");
}
