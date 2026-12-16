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
async fn test_read_root_config(buck: &Buck) -> anyhow::Result<()> {
    let output = buck.build(&["//:"]).await?;
    assert!(output.stderr.contains("<<root=regular>>"));
    assert!(output.stderr.contains("<<root_ignore_default=regular>>"));
    assert!(output.stderr.contains("<<root_use_default=predict>>"));
    assert!(output.stderr.contains("<<local=regular>>"));

    let output = buck.build(&["other//:"]).await?;
    assert!(output.stderr.contains("{{root=regular}}"));
    assert!(output.stderr.contains("{{root_ignore_default=regular}}"));
    assert!(output.stderr.contains("{{root_use_default=quantity}}"));
    assert!(output.stderr.contains("{{local=guerrilla}}"));
    Ok(())
}

#[buck_test(write_invocation_record = true)]
async fn test_read_root_config_tracks_executed_branch(buck: &Buck) -> anyhow::Result<()> {
    let targets = ["//reads:value", "//skips:value"];
    let initial = buck
        .audit(&["providers", "-p", "RootConfigInfo", targets[0], targets[1]])
        .await?;
    initial
        .assert_stdout_matches(r#"//reads:value[^\n]*\n\s*RootConfigInfo\( value="fallback" \)"#);
    initial.assert_stdout_matches(r#"//skips:value[^\n]*\n\s*RootConfigInfo\( value="skipped" \)"#);

    let unrelated = buck
        .audit(&[
            "providers",
            "-p",
            "RootConfigInfo",
            targets[0],
            targets[1],
            "-c",
            "root_config.unrelated=changed",
        ])
        .await?;
    assert_eq!(unrelated.stdout, initial.stdout);
    assert_eq!(unrelated.invocation_record()?["load_count"], 0);
    assert_eq!(unrelated.invocation_record()?["analysis_count"], 0);

    for value in ["alpha", "beta"] {
        let config = format!("root_config.value={value}");
        let changed = buck
            .audit(&[
                "providers",
                "-p",
                "RootConfigInfo",
                targets[0],
                targets[1],
                "-c",
                "root_config.unrelated=changed",
                "-c",
                &config,
            ])
            .await?;
        changed.assert_stdout_matches(&format!(
            r#"//reads:value[^\n]*\n\s*RootConfigInfo\( value="{value}" \)"#,
        ));
        changed.assert_stdout_matches(
            r#"//skips:value[^\n]*\n\s*RootConfigInfo\( value="skipped" \)"#,
        );
        let record = changed.invocation_record()?;
        assert_eq!(record["load_count"], 1, "only the reading package reloads");
        assert_eq!(
            record["analysis_count"], 1,
            "only the reading target is reanalyzed"
        );
    }
    Ok(())
}

#[buck_test]
async fn test_read_root_config_unavailable_during_analysis(buck: &Buck) -> anyhow::Result<()> {
    let failure = buck
        .audit(&["providers", "//late:value"])
        .await
        .expect_failure();
    failure.assert_stderr_matches("This function is unavailable during analysis");
    failure.assert_stderr_matches("_late_impl");
    Ok(())
}
