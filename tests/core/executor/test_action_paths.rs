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

use anyhow::Context;
use buck2_e2e::prelude::*;
use buck2_e2e::utils::filter_events;
use buck2_e2e::utils::is_open_source;
use serde_json::Value;

async fn local_action_digest(buck: &Buck) -> anyhow::Result<String> {
    let commands = filter_events(
        buck,
        &[
            "Event",
            "data",
            "SpanStart",
            "data",
            "ExecutorStage",
            "stage",
            "Local",
            "stage",
            "Execute",
            "command",
        ],
    )
    .await?;
    anyhow::ensure!(
        commands.len() == 1,
        "Expected one local command: {commands:?}"
    );
    Ok(commands[0]["action_digest"]
        .as_str()
        .context("Missing digest in the local command event")?
        .to_owned())
}

#[buck_test(skip_for_os = ["windows"])]
async fn test_mapped_paths_local(buck: &Buck) -> anyhow::Result<()> {
    let build = buck
        .build(&["//:example", "--local-only", "--no-remote-cache"])
        .await?;
    let output = build.build_report()?.output_for_target("//:example")?;
    assert!(output.ends_with("__example__/result.txt"));
    assert_eq!(std::fs::read(&output)?, b"first\nsecond\n");
    let original = local_action_digest(buck).await?;
    if is_open_source() {
        // Independently encoded Command and input tree: work/inputs/{first,second},
        // an empty work/outputs, and no other files, directories or environment variables.
        assert_eq!(
            original,
            "0079b55c5d686556ede1204df6da839067c86814be9bff8b866dbc436e5cc991:143",
        );
    }
    for target in ["//:wrong_mapping", "//:injected_scratch"] {
        buck.build(&[target, "--local-only", "--no-remote-cache"])
            .await
            .expect_failure();
        assert_ne!(local_action_digest(buck).await?, original);
    }
    Ok(())
}

#[buck_test(meta_only = "remote execution", skip_for_os = ["windows"])]
async fn test_mapped_paths_remote(buck: &Buck) -> anyhow::Result<()> {
    let build = buck
        .build(&[
            "//:pair",
            "//:pair[dir]",
            "--remote-only",
            "--no-remote-cache",
        ])
        .await?;
    let report = build.build_report()?;
    let file = report.output_for_target("//:pair")?;
    let directory = report.output_for_sub_target("//:pair", "dir")?;
    assert!(file.ends_with("__pair__/a.txt"));
    assert!(directory.ends_with("__pair__/z-dir"));
    assert_eq!(std::fs::read(file)?, b"first\n");
    assert_eq!(std::fs::read(directory.join("data.txt"))?, b"second\n");
    Ok(())
}

#[buck_test(skip_for_os = ["windows"])]
async fn test_local_mapped_outputs_keep_their_artifact_identity(buck: &Buck) -> anyhow::Result<()> {
    let build = buck
        .build(&[
            "//:pair",
            "//:pair[dir]",
            "--local-only",
            "--no-remote-cache",
        ])
        .await?;
    let report = build.build_report()?;
    let file = report.output_for_target("//:pair")?;
    let directory = report.output_for_sub_target("//:pair", "dir")?;
    assert!(file.ends_with("__pair__/a.txt"));
    assert!(directory.ends_with("__pair__/z-dir"));
    assert_eq!(std::fs::read(file)?, b"first\n");
    assert_eq!(std::fs::read(directory.join("data.txt"))?, b"second\n");
    buck.build(&[
        "//:pair_missing_directory[dir]",
        "--local-only",
        "--no-remote-cache",
    ])
    .await
    .expect_failure()
    .assert_stderr_matches("Action failed to produce outputs:.*z-dir");
    Ok(())
}

#[buck_test(skip_for_os = ["windows"])]
async fn test_mapped_path_only_argument_needs_a_declared_input(buck: &Buck) -> anyhow::Result<()> {
    buck.aquery(&["//:path_only"])
        .await
        .expect_failure()
        .assert_stderr_matches("must also be declared as an input");
    let build = buck
        .build(&["//:path_and_contents", "--local-only"])
        .await?;
    let output = build
        .build_report()?
        .output_for_target("//:path_and_contents")?;
    assert_eq!(std::fs::read(output)?, b"first\nsecond\n");
    Ok(())
}

#[buck_test(skip_for_os = ["windows"])]
async fn test_mapped_executable_has_relative_argv0(buck: &Buck) -> anyhow::Result<()> {
    let build = buck.build(&["//:argv0", "--local-only"]).await?;
    let output = build.build_report()?.output_for_target("//:argv0")?;
    assert_eq!(std::fs::read(output)?, b"./bin/shell\n");
    Ok(())
}

#[buck_test(skip_for_os = ["windows"])]
async fn test_projected_mapped_input_and_relative_to(buck: &Buck) -> anyhow::Result<()> {
    let build = buck.build(&["//:projected", "--local-only"]).await?;
    let output = build.build_report()?.output_for_target("//:projected")?;
    assert_eq!(std::fs::read(output)?, b"first\n");
    Ok(())
}

#[buck_test(skip_for_os = ["windows"])]
async fn test_mapped_transitive_set_input_requirements(buck: &Buck) -> anyhow::Result<()> {
    let failure = buck
        .build(&["//:salted_tset", "--local-only"])
        .await
        .expect_failure();
    failure.assert_stderr_matches("`artifact_paths` cannot be used with `salt_hidden`");
    let build = buck.build(&["//:tset", "--local-only"]).await?;
    let output = build.build_report()?.output_for_target("//:tset")?;
    assert_eq!(std::fs::read(output)?, b"first\nsecond\n");
    Ok(())
}

#[buck_test(skip_for_os = ["windows"])]
async fn test_concurrent_actions_reuse_mapped_names(
    buck: &Buck,
    tmp_path: &Path,
) -> anyhow::Result<()> {
    let rendezvous = tmp_path.canonicalize()?;
    let rendezvous_config = format!(
        "fixture.parallel_rendezvous={}",
        rendezvous
            .to_str()
            .context("Rendezvous directory must be UTF-8")?
    );
    let build = buck
        .build(&[
            "//:parallel_a",
            "//:parallel_b",
            "--local-only",
            "--no-remote-cache",
            "--num-threads=2",
            "-c",
            &rendezvous_config,
        ])
        .await?;
    let report = build.build_report()?;
    let a = report.output_for_target("//:parallel_a")?;
    let b = report.output_for_target("//:parallel_b")?;
    assert_ne!(a, b);
    assert_eq!(std::fs::read(a)?, b"first\nsecond\n");
    assert_eq!(std::fs::read(b)?, b"second\nfirst\n");
    for role in ["a", "b"] {
        assert!(
            rendezvous.join(format!("{role}.ready")).is_file(),
            "Local child {role} did not signal entry"
        );
    }

    let log = buck.log(&["show"]).await?;
    let mut active = Vec::new();
    let mut starts = 0;
    let mut overlapped = false;
    for line in log.stdout.lines() {
        let event: Value = serde_json::from_str(line)?;
        let event = &event["Event"];
        let data = &event["data"];
        if !data["SpanStart"]["data"]["ExecutorStage"]["stage"]["Local"]["stage"]["Execute"]
            .is_null()
        {
            active.push(
                event["span_id"]
                    .as_u64()
                    .context("Missing execute span ID")?,
            );
            starts += 1;
            overlapped |= active.len() > 1;
        } else if !data["SpanEnd"].is_null()
            && let Some(span_id) = event["span_id"].as_u64()
        {
            active.retain(|id| *id != span_id);
        }
    }
    assert_eq!(starts, 2, "Expected two local executions");
    assert!(active.is_empty(), "Execution intervals must have an end");
    assert!(overlapped, "Fixture actions did not execute concurrently");
    Ok(())
}

#[buck_test(skip_for_os = ["windows"])]
async fn test_conflicting_paths_are_rejected(buck: &Buck) -> anyhow::Result<()> {
    for (case, reason) in [
        ("absolute", "expected a normalized relative path"),
        ("escape", "expected a normalized relative path"),
        ("duplicate", "Duplicate or empty action path"),
        ("ancestor", "Conflicting action paths"),
        ("unmapped", "Missing `artifact_paths` entry"),
        ("duplicate_artifact", "Duplicate `artifact_paths` entry"),
    ] {
        let failure = buck
            .build(&[&format!("//:{case}"), "--local-only"])
            .await
            .expect_failure();
        failure.assert_stderr_matches(reason);
    }
    Ok(())
}

#[buck_test(skip_for_os = ["windows"])]
async fn test_a_missing_mapped_output_is_not_materialized(buck: &Buck) -> anyhow::Result<()> {
    let failure = buck
        .build(&["//:missing_output", "--local-only"])
        .await
        .expect_failure();
    failure.assert_stderr_matches("Action failed to produce outputs:.*result.txt");
    Ok(())
}

#[buck_test(skip_for_os = ["windows"])]
async fn test_default_action_digest_is_unchanged(buck: &Buck) -> anyhow::Result<()> {
    let target = "//:default_layout";
    let normal = buck
        .build(&[target, "--local-only", "--no-remote-cache"])
        .await?;
    let output = normal.build_report()?.output_for_target(target)?;
    assert_eq!(std::fs::read(output)?, b"first\nsecond\n");
    let original = local_action_digest(buck).await?;
    if is_open_source() {
        // Captured with the unmodified binary on this fixture.
        assert_eq!(
            original,
            "fc8099afd469b398925fa952a0f2d6fd50bc4b8c9ef136e551c57032649f7087:144"
        );
    }
    let failure = buck
        .build(&[
            target,
            "--local-only",
            "--no-remote-cache",
            "-c",
            "fixture.disable_scratch=true",
        ])
        .await
        .expect_failure();
    failure.assert_stderr_matches("Failed to build");
    assert_ne!(local_action_digest(buck).await?, original);
    Ok(())
}

#[buck_test(skip_for_os = ["windows"])]
async fn test_mapped_root_excludes_the_project_build_file(buck: &Buck) -> anyhow::Result<()> {
    buck.build(&[
        "//:project_root_control",
        "--local-only",
        "--no-remote-cache",
    ])
    .await
    .expect_failure()
    .assert_stderr_matches(
        r"(?m-s)^[^\r\n]*Stderr:[ \t\r\n]*fixture build file is visible[ \t\r]*$",
    );

    let target = "//:private_root";
    let build = buck
        .build(&[target, "--local-only", "--no-remote-cache"])
        .await?;
    let output = build.build_report()?.output_for_target(target)?;
    assert_eq!(std::fs::read(output)?, b"private root\n");
    Ok(())
}

async fn copy_projection_digest(buck: &Buck, target: &str) -> anyhow::Result<String> {
    let build = buck
        .build(&[target, "--local-only", "--no-remote-cache"])
        .await?;
    let output = build.build_report()?.output_for_target(target)?;
    assert_eq!(std::fs::read(output)?, b"first\nsecond\n", "{target}");
    local_action_digest(buck).await
}

#[buck_test(skip_for_os = ["windows"])]
async fn test_projected_paths_match_flat_paths(buck: &Buck) -> anyhow::Result<()> {
    let flat = copy_projection_digest(buck, "//:projection_flat").await?;
    let stdout = buck
        .aquery(&["//:projection_shared", "-a", "^cmd$"])
        .await?
        .stdout;
    let query: Value = serde_json::from_str(&stdout)?;
    let commands: Vec<_> = query
        .as_object()
        .context("Expected an object in aquery output")?
        .values()
        .filter_map(|node| node["cmd"].as_str())
        .collect();
    anyhow::ensure!(commands.len() == 1, "Expected one queried command: {query}");
    assert!(
        commands[0].ends_with(", copy, inputs/first, outputs/result.txt]"),
        "Expected the projected-only argv element to use its mapped path: {commands:?}"
    );
    let shared = copy_projection_digest(buck, "//:projection_shared").await?;
    assert_eq!(flat, shared);
    Ok(())
}

async fn assert_projection_output(
    buck: &Buck,
    target: &str,
    extra_args: &[&str],
    expected: &[u8],
) -> anyhow::Result<()> {
    let mut args = vec![target, "--local-only", "--no-remote-cache"];
    args.extend_from_slice(extra_args);
    let build = buck.build(&args).await?;
    let output = build.build_report()?.output_for_target(target)?;
    assert_eq!(std::fs::read(output)?, expected, "{target} {extra_args:?}");
    Ok(())
}

async fn projection_daemon_pid(buck: &Buck) -> anyhow::Result<u64> {
    let status: Value = serde_json::from_str(&buck.status(&[]).await?.stdout)?;
    status["process_info"]["pid"]
        .as_u64()
        .context("Missing daemon PID in status")
}

#[buck_test(skip_for_os = ["windows"])]
async fn test_projected_replay_preserves_incremental_actions(buck: &Buck) -> anyhow::Result<()> {
    let category = &[
        "Event",
        "data",
        "SpanEnd",
        "data",
        "ActionExecution",
        "name",
        "category",
    ];
    let target = "//:projection_replay";
    assert_projection_output(buck, target, &[], b"first\nassociated\n").await?;
    let first = filter_events(buck, category).await?;
    assert_eq!(
        first
            .iter()
            .filter(|event| event.as_str() == Some("projection_replay"))
            .count(),
        1
    );
    let pid = projection_daemon_pid(buck).await?;

    assert_projection_output(buck, target, &[], b"first\nassociated\n").await?;
    let second = filter_events(buck, category).await?;
    assert!(
        !second
            .iter()
            .any(|event| event.as_str() == Some("projection_replay")),
        "No-change build reran a replay-supported action: {second:?}"
    );
    assert_eq!(projection_daemon_pid(buck).await?, pid);
    Ok(())
}

async fn fresh_flat_projection_digest(
    buck: &Buck,
    target: &str,
    args: &[&str],
    expected: &[u8],
) -> anyhow::Result<String> {
    let mut reference = buck.clone();
    reference.set_isolation_prefix("flat-projection-reference");
    reference.set_daemon_routing(false)?;
    let result = async {
        assert_projection_output(&reference, target, args, expected).await?;
        local_action_digest(&reference).await
    }
    .await;
    reference.kill().await?;
    result
}

#[buck_test(skip_for_os = ["windows"])]
async fn test_projected_paths_coalesce_equal_bindings(buck: &Buck) -> anyhow::Result<()> {
    // The command reads the third binding, which is present only in the right
    // branch of the diamond, and the digest checks the entire action.
    let flat = copy_projection_digest(buck, "//:projection_overlap_flat").await?;
    for target in [
        "//:projection_diamond",
        "//:projection_independent_roots",
        "//:projection_explicit",
    ] {
        assert_eq!(
            copy_projection_digest(buck, target).await?,
            flat,
            "{target}"
        );
    }

    // Change just the alias, then just staged bytes, without changing the
    // projected target or its projection index. The command is unchanged and
    // reads the alias from the staged directory, not from its arguments.
    let target = "//:projection_overlap_mutation";
    let flat = "//:projection_overlap_mutation_flat";
    let before = b"inputs/alias-before\nfirst\nsecond\nthird\n";
    assert_projection_output(buck, target, &[], before).await?;
    let original = local_action_digest(buck).await?;
    let pid = projection_daemon_pid(buck).await?;
    assert_eq!(
        original,
        fresh_flat_projection_digest(buck, flat, &[], before).await?
    );
    assert_projection_output(buck, target, &[], before).await?;
    assert_eq!(projection_daemon_pid(buck).await?, pid);

    let alias_args = ["-c", "test.projection_third_alias=inputs/alias-after"];
    let after_alias = b"inputs/alias-after\nfirst\nsecond\nthird\n";
    assert_projection_output(buck, target, &alias_args, after_alias).await?;
    let aliased = local_action_digest(buck).await?;
    assert_ne!(aliased, original, "the alias must change the Action digest");
    assert_eq!(
        aliased,
        fresh_flat_projection_digest(buck, flat, &alias_args, after_alias).await?
    );
    assert_eq!(projection_daemon_pid(buck).await?, pid);

    std::fs::write(buck.cwd().join("a.txt"), b"changed\n")?;
    let after_bytes = b"inputs/alias-after\nchanged\nsecond\nthird\n";
    assert_projection_output(buck, target, &alias_args, after_bytes).await?;
    let changed = local_action_digest(buck).await?;
    assert_ne!(
        changed, aliased,
        "staged bytes must change the Action digest"
    );
    assert_eq!(
        changed,
        fresh_flat_projection_digest(buck, flat, &alias_args, after_bytes).await?
    );
    assert_eq!(projection_daemon_pid(buck).await?, pid);
    Ok(())
}

#[buck_test(skip_for_os = ["windows"])]
async fn test_projected_directory_matches_flat_path(buck: &Buck) -> anyhow::Result<()> {
    let bytes = b"mapped directory descendant\n";
    assert_projection_output(buck, "//:projection_directory_shared", &[], bytes).await?;
    assert_eq!(
        local_action_digest(buck).await?,
        fresh_flat_projection_digest(buck, "//:projection_directory_flat", &[], bytes).await?
    );
    Ok(())
}

#[buck_test(skip_for_os = ["windows"])]
async fn test_projected_paths_reject_invalid_bindings(buck: &Buck) -> anyhow::Result<()> {
    // Warm the valid action first. The second target has the same command and
    // aliases, but a second artifact identity with the same bytes at inputs/first.
    let warm = "//:projection_warm_valid";
    let build = buck.build(&[warm, "--local-only"]).await?;
    let output = build.build_report()?.output_for_target(warm)?;
    assert_eq!(std::fs::read(output)?, b"first\n");
    let pid = projection_daemon_pid(buck).await?;
    buck.build(&["//:projection_warm_conflict", "--local-only"])
        .await
        .expect_failure()
        .assert_stderr_matches("Duplicate or empty action path `inputs/first`");
    assert_eq!(projection_daemon_pid(buck).await?, pid);

    assert_projection_output(buck, "//:projection_internal_symlink", &[], b"first\n").await?;

    let malformed =
        r"Expected artifact_path_projections node to contain \(bound input artifact, path\) pairs";
    let missing_mapping = r"Missing `artifact_paths` entry for artifact [^\r\n]*b\.txt";
    for (case, reason) in [
        ("malformed_node", malformed),
        ("malformed_row", malformed),
        ("malformed_artifact", malformed),
        ("malformed_path", malformed),
        ("projected_output", malformed),
        (
            "absolute",
            "Invalid `artifact_path_projections` path `/inputs/first`: expected a normalized relative path",
        ),
        (
            "parent",
            r"Invalid `artifact_path_projections` path `\.\./first`: expected a normalized relative path",
        ),
        ("empty_path", "requires a nonempty path for each artifact"),
        ("two_paths", "Conflicting mapped paths for artifact"),
        (
            "equal_bytes",
            "Duplicate or empty action path `inputs/first`",
        ),
        (
            "ancestor",
            "Conflicting action paths `inputs/first` and `inputs/first/child`",
        ),
        (
            "directory_first",
            "Conflicting action paths `inputs/tree` and `inputs/tree/new-child`",
        ),
        (
            "directory_last",
            "Conflicting action paths `inputs/tree` and `inputs/tree/new-child`",
        ),
        (
            "output_collision",
            "Duplicate or empty action path `inputs/first`",
        ),
        (
            "escaping_symlink",
            "Symlink `link` escapes its mapped artifact `inputs/tree`",
        ),
        ("digest_only", "cannot be used with `salt_hidden`"),
        ("unmapped_input", missing_mapping),
        ("explicit_duplicate", "Duplicate `artifact_paths` entry"),
        (
            "explicit_duplicate_with_projection",
            "Duplicate `artifact_paths` entry",
        ),
    ] {
        buck.build(&[&format!("//:projection_{case}"), "--local-only"])
            .await
            .expect_failure()
            .assert_stderr_matches(reason);
    }
    // Each fault fails on its own above. With both present, staging must
    // preserve the replay diagnostic rather than report the symlink first.
    let two_faults = buck
        .build(&[
            "//:projection_unmapped_input_with_escaping_symlink",
            "--local-only",
        ])
        .await
        .expect_failure();
    two_faults.assert_stderr_matches(missing_mapping);
    assert!(
        !two_faults.stderr.contains("escapes its mapped artifact"),
        "{}",
        two_faults.stderr
    );

    buck.aquery(&["//:projection_output_collision", "-a", "^cmd$"])
        .await
        .expect_failure()
        .assert_stderr_matches("Duplicate or empty action path `inputs/first`");
    Ok(())
}

#[buck_test(skip_for_os = ["windows"])]
async fn test_projected_paths_only_render_declared_content(buck: &Buck) -> anyhow::Result<()> {
    let reason = r"Path-only mapped artifact .*generated\.txt.* must also be declared as an input";
    buck.aquery(&["//:projection_path_only", "-a", "^cmd$"])
        .await
        .expect_failure()
        .assert_stderr_matches(reason);
    buck.build(&["//:projection_path_only", "--local-only"])
        .await
        .expect_failure()
        .assert_stderr_matches(reason);

    let target = "//:projection_path_and_contents";
    let build = buck.build(&[target, "--local-only"]).await?;
    let output = build.build_report()?.output_for_target(target)?;
    assert_eq!(std::fs::read(output)?, b"first\n");
    Ok(())
}

#[buck_test(skip_for_os = ["windows"])]
async fn test_projected_paths_still_need_an_explicit_output(buck: &Buck) -> anyhow::Result<()> {
    // A projection activates mapped mode, but it cannot declare or map an output.
    buck.build(&["//:projection_no_outputs", "--local-only"])
        .await
        .expect_failure()
        .assert_stderr_matches("expected at least one output artifact, did not get any");
    buck.build(&["//:projection_unmapped_output", "--local-only"])
        .await
        .expect_failure()
        .assert_stderr_matches(r"Missing `artifact_paths` entry for artifact .*result\.txt");
    Ok(())
}
