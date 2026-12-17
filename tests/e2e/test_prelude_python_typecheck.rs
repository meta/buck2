/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! Runs `prelude//python/typecheck/batch.bxl`, which type checking tools run to read type
//! checker reports, over stand-ins for `python_library` (`defs.bzl`).

use std::collections::BTreeMap;

use buck2_e2e::prelude::*;
use serde_json::Value;

/// The reports `batch.bxl` returns for `targets`, by target, read from their paths.
async fn reports(buck: &Buck, targets: &[&str]) -> anyhow::Result<BTreeMap<String, Vec<Value>>> {
    let mut args = vec!["prelude//python/typecheck/batch.bxl:run", "--"];
    for target in targets {
        args.extend(["--target", target]);
    }
    let output = buck.bxl(&args).await?;
    let json: Value = serde_json::from_str(&output.stdout)?;
    let root = std::path::PathBuf::from(json["root"].as_str().unwrap_or_default());
    json["artifacts"]
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("no `artifacts` in {json}"))?
        .iter()
        .map(|(target, paths)| {
            let reports = paths
                .as_array()
                .into_iter()
                .flatten()
                .map(|path| {
                    let path = root.join(path.as_str().unwrap_or_default());
                    Ok(serde_json::from_str(&std::fs::read_to_string(path)?)?)
                })
                .collect::<anyhow::Result<Vec<Value>>>()?;
            Ok((target.clone(), reports))
        })
        .collect()
}

fn error_count(report: &Value) -> usize {
    report["errors"].as_array().map_or(0, Vec::len)
}

#[buck_test(inplace = false)]
async fn test_building_a_target_runs_its_failing_validation(buck: &Buck) {
    buck.build(&["root//:validated_with_errors"])
        .await
        .expect_failure()
        .assert_stderr_matches("Validation for .+ failed");
}

#[buck_test(inplace = false)]
async fn test_reports_a_clean_target(buck: &Buck) -> anyhow::Result<()> {
    let reports = reports(buck, &["root//:clean"]).await?;
    assert_eq!(reports.len(), 1, "{reports:?}");
    assert_eq!(error_count(&reports["root//:clean"][0]), 0);
    Ok(())
}

#[buck_test(inplace = false)]
async fn test_reports_errors_of_a_target_whose_validation_fails(buck: &Buck) -> anyhow::Result<()> {
    let reports = reports(
        buck,
        &[
            "root//:validated_with_errors",
            "root//:depends_on_validated_with_errors",
        ],
    )
    .await?;
    // Building the targets would run their validations and fail; their reports are
    // read without building them.
    assert_eq!(error_count(&reports["root//:validated_with_errors"][0]), 1);
    assert_eq!(
        error_count(&reports["root//:depends_on_validated_with_errors"][0]),
        0
    );
    Ok(())
}

#[buck_test(inplace = false)]
async fn test_a_target_without_a_report_does_not_fail_the_others(
    buck: &Buck,
) -> anyhow::Result<()> {
    let reports = reports(
        buck,
        &[
            "root//:clean",
            "root//:checker_fails",
            "root//:analysis_fails",
            "root//:no_srcs",
        ],
    )
    .await?;
    assert_eq!(error_count(&reports["root//:clean"][0]), 0);
    // A target whose type checker or analysis fails has an entry without reports.
    assert_eq!(reports["root//:checker_fails"], Vec::<Value>::new());
    assert_eq!(reports["root//:analysis_fails"], Vec::<Value>::new());
    // A target without sources is not type checked.
    assert!(!reports.contains_key("root//:no_srcs"), "{reports:?}");
    Ok(())
}
