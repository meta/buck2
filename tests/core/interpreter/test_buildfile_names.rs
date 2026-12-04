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
