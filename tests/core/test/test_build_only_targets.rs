/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use buck2_e2e::ansi::remove_ansi_escape_sequences;
use buck2_e2e::prelude::*;
use serde_json::Value;

#[buck_test(meta_only = "tpx")]
async fn test_exclude_targets_respects_build_filtered(buck: &Buck) -> anyhow::Result<()> {
    let excluded = ["root//:build_only", "root//:internal_build_only"];
    tokio::fs::write(
        buck.cwd().join("excluded.args"),
        format!(
            "--exclude-targets={}\n--exclude-targets\n{}\nroot//:build_only_sibling\n",
            excluded[1], excluded[0]
        ),
    )
    .await?;
    for build_filtered in [false, true] {
        let mut args = vec![
            excluded[0],
            excluded[1],
            "--build-default-info",
            "--build-report",
            "build-report.json",
            "@excluded.args",
        ];
        if build_filtered {
            args.push("--build-filtered");
        }
        args.extend(["--", "--disallow-network"]);
        let output = buck.test(&args).await?;
        let stderr = remove_ansi_escape_sequences(&output.stderr);
        assert!(stderr.contains("Tests finished: Pass 1."), "{stderr}");
        assert!(stderr.contains("Omit 0."), "{stderr}");

        let report: Value = serde_json::from_str(
            &tokio::fs::read_to_string(buck.cwd().join("build-report.json")).await?,
        )?;
        let results = report["results"].as_object().unwrap();
        for target in excluded {
            if build_filtered {
                let outcome = &results[target];
                assert_eq!(outcome["success"], "SUCCESS");
                assert!(
                    outcome["outputs"]["DEFAULT"]
                        .as_array()
                        .is_some_and(|outputs| !outputs.is_empty())
                );
            } else {
                assert!(!results.contains_key(target), "{target} should not build");
            }
        }
    }
    Ok(())
}

#[buck_test(meta_only = "tpx")]
async fn test_target_exclusions_preserve_non_test_builds(buck: &Buck) -> anyhow::Result<()> {
    let non_test = "root//:non_test";
    for flag in ["--build-default-info", "--build-run-info"] {
        buck.test(&[
            non_test,
            "root//:build_only_sibling",
            "--exclude-targets",
            non_test,
            flag,
            "--build-report",
            "non-test-build-report.json",
            "--",
            "--disallow-network",
        ])
        .await?;
        let report: Value = serde_json::from_str(
            &tokio::fs::read_to_string(buck.cwd().join("non-test-build-report.json")).await?,
        )?;
        let outcome = &report["results"][non_test];
        assert_eq!(outcome["success"], "SUCCESS", "{flag}: {report}");
        if flag == "--build-default-info" {
            assert!(
                outcome["outputs"]["DEFAULT"]
                    .as_array()
                    .is_some_and(|outputs| !outputs.is_empty())
            );
        }
    }
    Ok(())
}

#[buck_test]
async fn test_exclude_targets_requires_fully_qualified_literals(buck: &Buck) {
    for (target, error) in [
        ("//:build_only", "Expected a fully qualified target"),
        ("root//...", "Required a target literal"),
    ] {
        let result = buck
            .test(&["root//:build_only", "--exclude-targets", target])
            .await
            .expect_failure();
        assert!(result.stderr.contains(error), "{}", result.stderr);
    }
}
