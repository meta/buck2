/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::path::Path;

use buck2_e2e::manifold::Bucket;
use buck2_e2e::prelude::*;

fn output_path(tmp_path: &Path) -> String {
    tmp_path.join("index.html").to_string_lossy().into_owned()
}

#[buck_test]
async fn test_dummy_to_make_this_file_not_empty_on_windows(_buck: &Buck) {}

#[buck_test(skip_for_os = ["windows"], meta_only = "buck2 explain")]
async fn test_explain(buck: &Buck, tmp_path: &Path) -> anyhow::Result<()> {
    let output = output_path(tmp_path);
    buck.build(&["//:simple"]).await?;
    let res = buck.explain(&["--output", &output]).await?;
    assert!(
        res.stderr
            .contains("Using last build invocation `buck2 build //:simple")
    );

    // check we wrote something
    assert!(std::fs::read(&output)?.len() >= 10);
    Ok(())
}

#[buck_test(skip_for_os = ["windows"])]
async fn test_explain_alias(buck: &Buck, tmp_path: &Path) -> anyhow::Result<()> {
    let output = output_path(tmp_path);
    buck.build(&["other_alias"]).await?;
    buck.explain(&["--output", &output]).await?;
    Ok(())
}

#[buck_test(skip_for_os = ["windows"])]
async fn test_explain_no_cell(buck: &Buck, tmp_path: &Path) -> anyhow::Result<()> {
    let output = output_path(tmp_path);
    buck.build(&[":simple"]).await?;
    buck.explain(&["--output", &output]).await?;
    Ok(())
}

#[buck_test(skip_for_os = ["windows"], meta_only = "buck2 explain")]
async fn test_explain_universe(buck: &Buck, tmp_path: &Path) -> anyhow::Result<()> {
    let output = output_path(tmp_path);
    // check no universe fails for both
    buck.build(&["//:doesnt_exist"])
        .await
        .expect_failure()
        .assert_stderr_matches("Unknown target `doesnt_exist` from package");
    buck.explain(&["--output", &output])
        .await
        .expect_failure()
        .assert_stderr_matches("Unknown target `doesnt_exist` from package");

    // both don't fail with universe
    buck.build(&["//:doesnt_exist", "-u", ":simple"]).await?;
    buck.explain(&["--output", &output]).await?;
    Ok(())
}

#[buck_test(skip_for_os = ["windows"])]
async fn test_explain_only_builds(buck: &Buck, tmp_path: &Path) -> anyhow::Result<()> {
    let output = output_path(tmp_path);

    buck.uquery(&["//:simple"]).await?;
    buck.explain(&["--output", &output])
        .await
        .expect_failure()
        .assert_stderr_matches("No recent build commands found");

    buck.build(&["//:simple"]).await?;
    buck.explain(&["--output", &output]).await?;
    buck.explain(&["--output", &output]).await?;
    Ok(())
}

#[buck_test(
    skip_for_os = ["windows"],
    // 1 day
    env = [("BUCK2_TEST_MANIFOLD_TTL_S", "84000")],
    meta_only = "Manifold, where `buck2 explain --upload` uploads",
)]
async fn test_explain_upload(buck: &Buck) -> anyhow::Result<()> {
    let uuid = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
    buck.build(&["//:simple"])
        .env("BUCK_WRAPPER_UUID", uuid)
        .await?;
    buck.explain(&[]).env("BUCK_WRAPPER_UUID", uuid).await?;

    assert!(
        Bucket::new("buck2_logs", "buck2_logs-key")
            .exists(&format!("flat/{uuid}-explain.html"))
            .await?
    );
    Ok(())
}

#[buck_test(skip_for_os = ["windows"])]
async fn test_explain_target_platform(buck: &Buck, tmp_path: &Path) -> anyhow::Result<()> {
    // no config fails
    buck.build(&[":foo"])
        .await
        .expect_failure()
        .assert_stderr_matches("Unknown target `foo`");

    // with config works and so does `explain`
    buck.build(&[":foo", "--config=test.config=foo"]).await?;
    let output = output_path(tmp_path);
    buck.explain(&["--output", &output]).await?;
    Ok(())
}
