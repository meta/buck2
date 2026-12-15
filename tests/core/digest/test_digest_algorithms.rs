/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! Builds under the digest algorithms open source buck2 can be configured with: `BLAKE3`, and
//! `SHA256`, its default. Every action of the fixture runs locally.

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::Context;
use buck2_e2e::BuildReport;
use buck2_e2e::prelude::*;
use buck2_e2e::utils::expect_exec_count;
use buck2_e2e::utils::filter_events;
use buck2_e2e::utils::is_open_source;
use buck2_e2e::utils::read_what_ran;
use serde_json::Value;
use serde_json::json;
use sha2::Digest;

/// What the fixture's `hello.txt` holds.
const HELLO: &[u8] = b"hello\n";

/// What the fixture's `constant.txt` holds.
const CONSTANT: &[u8] = b"constant\n";

/// The BLAKE3 hash of no bytes, from the BLAKE3 test vectors.
const BLAKE3_OF_NOTHING: &str = "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262";

// `ActionExecutionKind` of `buck2_data`, which the event log gives by number.
const EXECUTED_LOCALLY: i64 = 1;
const LOCAL_DEP_FILE_HIT: i64 = 7;
const LOCAL_ACTION_CACHE_HIT: i64 = 10;

#[derive(Clone, Copy, Debug)]
enum Algorithm {
    Sha1,
    Sha256,
    Blake3,
}

impl Algorithm {
    fn name(self) -> &'static str {
        match self {
            Self::Sha1 => "SHA1",
            Self::Sha256 => "SHA256",
            Self::Blake3 => "BLAKE3",
        }
    }

    fn hex(self, content: &[u8]) -> String {
        match self {
            Self::Sha1 => hex::encode(sha1::Sha1::digest(content)),
            Self::Sha256 => hex::encode(sha2::Sha256::digest(content)),
            Self::Blake3 => blake3::hash(content).to_hex().to_string(),
        }
    }

    /// The digest of `content` as buck2 prints it.
    fn digest(self, content: &[u8]) -> String {
        format!("{}:{}", self.hex(content), content.len())
    }

    /// What `//:digest_config` writes when this is the one algorithm of the daemon.
    fn digest_config(self) -> Value {
        let name = self.name();
        json!({
            "allows_blake3": matches!(self, Self::Blake3),
            "allows_blake3_keyed": false,
            "allows_sha1": matches!(self, Self::Sha1),
            "allows_sha256": matches!(self, Self::Sha256),
            "display": format!("CasDigestConfig(preferred = {name}, source preferred = {name})"),
        })
    }
}

/// Sets `[buck2]` keys for the commands that follow, for the tests that change the algorithms
/// as they go; the others name theirs in `extra_buck_config`.
fn configure(buck: &Buck, config: &str) -> anyhow::Result<()> {
    std::fs::write(
        buck.cwd().join(".buckconfig.local"),
        format!("[buck2]\n{config}\n"),
    )?;
    Ok(())
}

fn write_hello(buck: &Buck, content: impl AsRef<[u8]>) -> anyhow::Result<()> {
    std::fs::write(buck.cwd().join("hello.txt"), content)?;
    Ok(())
}

async fn daemon_pid(buck: &Buck) -> anyhow::Result<u64> {
    let status: Value = serde_json::from_str(&buck.status(&[]).await?.stdout)?;
    status["process_info"]["pid"]
        .as_u64()
        .context("No daemon pid in the status")
}

/// The path of the one output of `target`, as action metadata and the materializer have it.
fn output_path(report: &BuildReport, target: &str) -> anyhow::Result<String> {
    let outputs = report.outputs_for_target_rel(target, "DEFAULT")?;
    let [output] = outputs.as_slice() else {
        anyhow::bail!("`{target}` has {} outputs", outputs.len());
    };
    Ok(output
        .to_str()
        .context("A non-UTF-8 output path")?
        .to_owned())
}

/// Builds `//:copy_of_copy` and `//:copy_of_same`, four actions, and gives the output of the
/// first, a copy of `hello.txt`.
async fn build_copies(buck: &Buck) -> anyhow::Result<PathBuf> {
    let report = buck
        .build(&["//:copy_of_copy", "//:copy_of_same"])
        .await?
        .build_report()?;
    assert_eq!(
        std::fs::read(report.output_for_target("//:copy_of_same")?)?,
        CONSTANT
    );
    report.output_for_target("//:copy_of_copy")
}

/// Builds `//:dep_file` and gives the execution kinds of its one action.
async fn dep_file_execution(buck: &Buck) -> anyhow::Result<Vec<i64>> {
    buck.build(&["//:dep_file"]).await?;
    let path = [
        "Event",
        "data",
        "SpanEnd",
        "data",
        "ActionExecution",
        "execution_kind",
    ];
    filter_events(buck, &path)
        .await?
        .iter()
        .map(|kind| kind.as_i64().context("A non-integer `execution_kind`"))
        .collect()
}

/// Builds `//:incremental` and gives the number of lines of its output: one for each run in a
/// row that had the output of the run before it.
async fn incremental_lines(buck: &Buck) -> anyhow::Result<usize> {
    let target = "//:incremental";
    let report = buck.build(&[target]).await?.build_report()?;
    Ok(std::fs::read_to_string(report.output_for_target(target)?)?
        .lines()
        .count())
}

/// The paths the materializer has a record of.
async fn materializer_paths(buck: &Buck) -> anyhow::Result<Vec<String>> {
    let list = buck.audit(&["deferred-materializer", "list"]).await?;
    Ok(list
        .stdout
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .map(|(path, _state)| path.to_owned())
        .collect())
}

async fn rebuild_and_clean(buck: &Buck) -> anyhow::Result<()> {
    assert_eq!(std::fs::read(build_copies(buck).await?)?, HELLO);
    expect_exec_count(buck, 4).await?;

    build_copies(buck).await?;
    expect_exec_count(buck, 0).await?;

    // `same` runs again and gives the output it gave before, so `copy_of_same` does not run.
    write_hello(buck, "changed\n")?;
    assert_eq!(std::fs::read(build_copies(buck).await?)?, b"changed\n");
    expect_exec_count(buck, 3).await?;

    // `hello.txt` is the input the dep file leaves out.
    assert_eq!(dep_file_execution(buck).await?, [EXECUTED_LOCALLY]);
    write_hello(buck, "changed again\n")?;
    assert_eq!(dep_file_execution(buck).await?, [LOCAL_DEP_FILE_HIT]);

    let output = build_copies(buck).await?;
    buck.clean(&[]).await?;
    assert!(!output.exists());
    assert_eq!(
        std::fs::read(build_copies(buck).await?)?,
        b"changed again\n"
    );
    expect_exec_count(buck, 4).await?;
    Ok(())
}

#[buck_test(extra_buck_config = [("buck2", "digest_algorithms", "BLAKE3")])]
async fn test_rebuild_and_clean_blake3(buck: &Buck) -> anyhow::Result<()> {
    rebuild_and_clean(buck).await
}

#[buck_test(extra_buck_config = [("buck2", "digest_algorithms", "SHA256")])]
async fn test_rebuild_and_clean_sha256(buck: &Buck) -> anyhow::Result<()> {
    rebuild_and_clean(buck).await
}

/// A daemon reads the state the one before it stored, digests included: the materializer's, the
/// dep files' and the incremental actions'.
async fn restart(buck: &Buck) -> anyhow::Result<()> {
    assert_eq!(incremental_lines(buck).await?, 1);
    write_hello(buck, "changed\n")?;
    assert_eq!(incremental_lines(buck).await?, 2);
    assert_eq!(dep_file_execution(buck).await?, [EXECUTED_LOCALLY]);
    let target = "//:copy_of_copy";
    let output = output_path(&buck.build(&[target]).await?.build_report()?, target)?;

    buck.kill().await?;

    let paths = materializer_paths(buck).await?;
    assert!(paths.contains(&output), "`{output}` is not in {paths:?}");
    // Its inputs are the ones the action ran with.
    assert_eq!(dep_file_execution(buck).await?, [LOCAL_ACTION_CACHE_HIT]);
    write_hello(buck, "changed again\n")?;
    assert_eq!(incremental_lines(buck).await?, 3);
    assert_eq!(
        std::fs::read(build_copies(buck).await?)?,
        b"changed again\n"
    );
    Ok(())
}

#[buck_test(
    extra_buck_config = [("buck2", "digest_algorithms", "BLAKE3")],
    // The reloaded dep-file entry is served out of the outputs the previous daemon left on disk.
    strict_leases = false,
)]
async fn test_restart_blake3(buck: &Buck) -> anyhow::Result<()> {
    restart(buck).await
}

#[buck_test(
    extra_buck_config = [("buck2", "digest_algorithms", "SHA256")],
    // As above: the reloaded dep-file entry is served out of outputs left on disk.
    strict_leases = false,
)]
async fn test_restart_sha256(buck: &Buck) -> anyhow::Result<()> {
    restart(buck).await
}

/// What `ctx.actions.digest_config()` says in an analysis.
async fn digest_config(buck: &Buck, args: &[&str]) -> anyhow::Result<Value> {
    let target = "//:digest_config";
    let mut command = vec![target];
    command.extend(args);
    let report = buck.build(&command).await?.build_report()?;
    Ok(serde_json::from_slice(&std::fs::read(
        report.output_for_target(target)?,
    )?)?)
}

/// The digests buck2 gave the action of `target`, a `metadata` rule, for its inputs, by path.
fn action_metadata(report: &BuildReport, target: &str) -> anyhow::Result<BTreeMap<String, String>> {
    let metadata: Value =
        serde_json::from_slice(&std::fs::read(report.output_for_target(target)?)?)?;
    metadata["digests"]
        .as_array()
        .with_context(|| format!("No digests in {metadata}"))?
        .iter()
        .map(|entry| {
            let field = |name: &str| {
                entry[name]
                    .as_str()
                    .map(str::to_owned)
                    .with_context(|| format!("No `{name}` in {entry}"))
            };
            Ok((field("path")?, field("digest")?))
        })
        .collect()
}

fn digest_of(digests: &BTreeMap<String, String>, path: &str) -> anyhow::Result<String> {
    digests
        .get(path)
        .cloned()
        .with_context(|| format!("No digest of `{path}` in {digests:?}"))
}

/// The digests buck2 gives `//:metadata`'s action for its inputs, in its action metadata.
struct InputDigests {
    /// `hello.txt`'s.
    source: String,
    /// `empty.txt`'s.
    empty_source: String,
    /// That of `//:copy`'s output, a copy of `hello.txt`.
    built: String,
}

async fn input_digests(buck: &Buck) -> anyhow::Result<InputDigests> {
    let report = buck
        .build(&["//:metadata", "//:copy"])
        .await?
        .build_report()?;
    let digests = action_metadata(&report, "//:metadata")?;
    Ok(InputDigests {
        source: digest_of(&digests, "hello.txt")?,
        empty_source: digest_of(&digests, "empty.txt")?,
        built: digest_of(&digests, &output_path(&report, "//:copy")?)?,
    })
}

/// The digests of the files of `//:tree`'s output: `a`, a copy of `hello.txt`, and `sub/b`, one
/// of `constant.txt`.
async fn tree_digests(buck: &Buck) -> anyhow::Result<(String, String)> {
    let report = buck
        .build(&["//:metadata_of_tree", "//:tree"])
        .await?
        .build_report()?;
    let digests = action_metadata(&report, "//:metadata_of_tree")?;
    let tree = output_path(&report, "//:tree")?;
    Ok((
        digest_of(&digests, &format!("{tree}/a"))?,
        digest_of(&digests, &format!("{tree}/sub/b"))?,
    ))
}

/// Builds `//:content_based` and gives the content-based path its action read, which is that of
/// an output with the content `hello\n`.
async fn content_based_path(buck: &Buck) -> anyhow::Result<String> {
    buck.build(&["//:content_based"]).await?;
    let what_ran = read_what_ran(buck, &[]).await?;
    let [action] = what_ran.as_slice() else {
        anyhow::bail!("Expected one action to run, not {what_ran:#?}");
    };
    action["reproducer"]["details"]["command"][2]
        .as_str()
        .map(str::to_owned)
        .with_context(|| format!("No input path in {action}"))
}

/// A content-based path names the first 16 hex digits of the content's digest.
fn assert_content_based_path(path: &str, algorithm: Algorithm) {
    let expected = format!("/{}/written", &algorithm.hex(HELLO)[..16]);
    assert!(
        path.replace('\\', "/").ends_with(&expected),
        "`{path}` does not end with `{expected}`"
    );
}

/// Checks what a daemon whose one algorithm is `algorithm` says of its digests, and the digests
/// it gives for content whose hash the test computes. Gives those of `//:metadata`'s inputs.
async fn check_digests(buck: &Buck, algorithm: Algorithm) -> anyhow::Result<InputDigests> {
    assert_eq!(digest_config(buck, &[]).await?, algorithm.digest_config());

    let inputs = input_digests(buck).await?;
    assert_eq!(inputs.source, algorithm.digest(HELLO));
    assert_eq!(inputs.empty_source, algorithm.digest(b""));
    assert_eq!(inputs.built, algorithm.digest(HELLO));

    assert_eq!(
        tree_digests(buck).await?,
        (algorithm.digest(HELLO), algorithm.digest(CONSTANT))
    );

    assert_content_based_path(&content_based_path(buck).await?, algorithm);
    Ok(inputs)
}

#[buck_test(extra_buck_config = [("buck2", "digest_algorithms", "BLAKE3")])]
async fn test_digests_blake3(buck: &Buck) -> anyhow::Result<()> {
    let inputs = check_digests(buck, Algorithm::Blake3).await?;
    assert_eq!(inputs.empty_source, format!("{BLAKE3_OF_NOTHING}:0"));

    // BLAKE3 hashes a file in chunks of 1 KiB, as a tree.
    let chunks: Vec<u8> = (0..50_000u32).flat_map(u32::to_le_bytes).collect();
    write_hello(buck, &chunks)?;
    let inputs = input_digests(buck).await?;
    assert_eq!(inputs.source, Algorithm::Blake3.digest(&chunks));
    assert_eq!(inputs.built, Algorithm::Blake3.digest(&chunks));
    Ok(())
}

#[buck_test(extra_buck_config = [("buck2", "digest_algorithms", "SHA256")])]
async fn test_digests_sha256(buck: &Buck) -> anyhow::Result<()> {
    check_digests(buck, Algorithm::Sha256).await?;
    Ok(())
}

#[buck_test(extra_buck_config = [
    ("buck2", "digest_algorithms", "BLAKE3,SHA1"),
    ("buck2", "source_digest_algorithm", "SHA1"),
])]
async fn test_blake3_with_sha1_sources(buck: &Buck) -> anyhow::Result<()> {
    assert_eq!(
        digest_config(buck, &[]).await?,
        json!({
            "allows_blake3": true,
            "allows_blake3_keyed": false,
            "allows_sha1": true,
            "allows_sha256": false,
            "display": "CasDigestConfig(preferred = BLAKE3, source preferred = SHA1)",
        })
    );

    let inputs = input_digests(buck).await?;
    assert_eq!(inputs.source, Algorithm::Sha1.digest(HELLO));
    assert_eq!(inputs.empty_source, Algorithm::Sha1.digest(b""));
    assert_eq!(inputs.built, Algorithm::Blake3.digest(HELLO));
    Ok(())
}

#[buck_test]
async fn test_algorithms_from_settings(buck: &Buck) -> anyhow::Result<()> {
    assert_eq!(
        digest_config(buck, &["--setting", "digest.algorithms=BLAKE3"]).await?,
        Algorithm::Blake3.digest_config()
    );

    std::fs::write(
        buck.cwd().join(".bucksettings.toml"),
        "[digest]\nalgorithms = \"SHA256\"\n",
    )?;
    assert_eq!(
        digest_config(buck, &[]).await?,
        Algorithm::Sha256.digest_config()
    );
    Ok(())
}

#[buck_test]
async fn test_default_algorithm(buck: &mut Buck) -> anyhow::Result<()> {
    // The harness makes SHA1 the default of every test; this one gets the build's own.
    buck.remove_env("BUCK_DEFAULT_DIGEST_ALGORITHM");
    let algorithm = if is_open_source() {
        Algorithm::Sha256
    } else {
        Algorithm::Sha1
    };

    assert_eq!(digest_config(buck, &[]).await?, algorithm.digest_config());
    let inputs = input_digests(buck).await?;
    assert_eq!(inputs.source, algorithm.digest(HELLO));
    assert_eq!(inputs.built, algorithm.digest(HELLO));
    Ok(())
}

/// SHA-256 and BLAKE3 digests have one length, and a daemon starts with the outputs and the
/// stored state of the one before it, which used the other algorithm.
#[buck_test]
async fn test_switching_between_sha256_and_blake3(buck: &Buck) -> anyhow::Result<()> {
    let rounds = [
        (Algorithm::Sha256, "hello\n"),
        (Algorithm::Blake3, "hello\n"),
        (Algorithm::Sha256, "changed\n"),
    ];
    let mut previous_pid = None;
    for (round, (algorithm, hello)) in rounds.into_iter().enumerate() {
        configure(buck, &format!("digest_algorithms = {}", algorithm.name()))?;
        write_hello(buck, hello)?;

        assert_eq!(std::fs::read(build_copies(buck).await?)?, hello.as_bytes());
        let pid = daemon_pid(buck).await?;
        assert_ne!(Some(pid), previous_pid, "the daemon of round {round}");
        previous_pid = Some(pid);

        let inputs = input_digests(buck).await?;
        assert_eq!(inputs.source, algorithm.digest(hello.as_bytes()));
        assert_eq!(inputs.empty_source, algorithm.digest(b""));
        assert_eq!(inputs.built, algorithm.digest(hello.as_bytes()));

        assert_content_based_path(&content_based_path(buck).await?, algorithm);

        // No dep file state stored under the other algorithm stands in for a run.
        assert_eq!(dep_file_execution(buck).await?, [EXECUTED_LOCALLY]);

        // An incremental action keeps the output it made under the other algorithm.
        assert_eq!(incremental_lines(buck).await?, round + 1);
        assert_eq!(daemon_pid(buck).await?, pid);
    }
    Ok(())
}

#[buck_test(
    extra_buck_config = [("buck2", "digest_algorithms", "BLAKE3")],
    env = [("BUCK2_ALLOW_INTERNAL_TEST_RUNNER_DO_NOT_USE", "1")],
)]
async fn test_buck2_test_blake3(buck: &mut Buck) -> anyhow::Result<()> {
    // No test executor: buck2 runs the test with its own runner, as open source buck2 does.
    buck.set_env("BUCK2_TPX", "");
    buck.test(&["//:check"]).await?;

    write_hello(buck, "changed\n")?;
    buck.test(&["//:check"]).await.expect_failure();
    Ok(())
}

/// No daemon starts with `config`: the build fails with `message`.
async fn assert_rejected(buck: &Buck, config: &str, message: &str) -> anyhow::Result<()> {
    configure(buck, config)?;
    let failure = buck.build(&["//:copy"]).await.expect_failure();
    assert!(failure.stderr.contains(message), "{}", failure.stderr);
    Ok(())
}

/// A daemon starts once the algorithms are valid.
async fn assert_accepts_blake3(buck: &Buck) -> anyhow::Result<()> {
    configure(buck, "digest_algorithms = BLAKE3")?;
    assert_eq!(
        digest_config(buck, &[]).await?,
        Algorithm::Blake3.digest_config()
    );
    Ok(())
}

#[buck_test]
async fn test_invalid_algorithms_are_rejected(buck: &Buck) -> anyhow::Result<()> {
    let rejected = [
        (
            "digest_algorithms = BLAKE3\nsource_digest_algorithm = SHA1",
            "The preferred source algorithm must be in the algorithms list",
        ),
        (
            "digest_algorithms = BLAKE3,SHA256",
            "Two algorithms were enabled for the same size: `BLAKE3` and `SHA256`",
        ),
        (
            "digest_algorithms = blake3",
            "Invalid Digest algorithm: `blake3`",
        ),
        (
            "digest_algorithms = BLAKE3, SHA1",
            "Invalid Digest algorithm: ` SHA1`",
        ),
    ];
    for (config, message) in rejected {
        assert_rejected(buck, config, message).await?;
    }
    assert_accepts_blake3(buck).await
}

#[buck_test]
async fn test_blake3_keyed_is_only_in_metas_build(buck: &Buck) -> anyhow::Result<()> {
    let config = "digest_algorithms = BLAKE3-KEYED";
    if is_open_source() {
        let message = "BLAKE3-KEYED is not supported in the open source build";
        assert_rejected(buck, config, message).await?;
        return assert_accepts_blake3(buck).await;
    }
    configure(buck, config)?;
    let config = digest_config(buck, &[]).await?;
    assert_eq!(config["allows_blake3_keyed"], true);
    assert_eq!(config["allows_blake3"], false);
    Ok(())
}
