/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::time::Duration;

use anyhow::Context;
use buck2_e2e::BuckOutput;
use buck2_e2e::prelude::*;

// `buck2_data.PageOutStarted::*`, as the invocation record has it.
const PAGE_OUT_STARTED_STARTED: i64 = 1;
const PAGE_OUT_STARTED_OTHER_COMMANDS_ACTIVE: i64 = 8;

/// The count before `what` in the first line of `buck2 debug hydration status`.
async fn status_count(buck: &Buck, what: &str) -> anyhow::Result<u64> {
    let out = buck.debug(&["hydration", "status", "--wait"]).await?.stdout;
    let summary = out.lines().next().context("empty hydration status")?;
    let before = summary
        .split(what)
        .next()
        .filter(|before| before.len() < summary.len())
        .with_context(|| format!("no `{what}` in `{summary}`"))?;
    let count = before
        .rsplit(|c: char| !c.is_ascii_digit())
        .find(|digits| !digits.is_empty())
        .with_context(|| format!("no count before `{what}` in `{summary}`"))?;
    Ok(count.parse()?)
}

fn output(result: &BuckOutput, target: &str) -> anyhow::Result<String> {
    let output = result
        .build_report()?
        .output_for_target(&format!("root//:{target}"))?;
    Ok(std::fs::read_to_string(output)?)
}

// A `held_copy` target runs one action, which writes `buck-out/started-<name>` and then waits
// for `buck-out/release-<name>`. The fixture's settings are idle page-out under
// `on_memory_pressure`, which a daemon does only with a memory tracker.
#[buck_test(
    skip_for_os = ["windows", "darwin"],
    disable_daemon_cgroup = false,
    write_invocation_record = true
)]
async fn test_eviction_during_a_command_is_finished_by_idle_work(
    buck: &Buck,
) -> anyhow::Result<()> {
    let targets = ["//:held_a", "//:held_b"];
    let marker = |kind: &str, name: &str| buck.cwd().join(format!("buck-out/{kind}-{name}"));
    let release = |name: &str| std::fs::write(marker("release", name), "");
    let started = async |name: &str| {
        let marker = marker("started", name);
        tokio::time::timeout(Duration::from_secs(120), async {
            while !marker.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
    };
    let write_src = |content: &str| std::fs::write(buck.cwd().join("src.txt"), content);
    let page_out_started =
        |result: &BuckOutput| anyhow::Ok(result.invocation_record()?["page_out_started"].clone());
    std::fs::create_dir_all(buck.cwd().join("buck-out"))?;

    release("held_a")?;
    release("held_b")?;
    let built = buck.build(&targets).await?;
    assert_eq!(page_out_started(&built)?, PAGE_OUT_STARTED_STARTED);
    assert_eq!(status_count(buck, " paged out").await?, 0);
    assert!(status_count(buck, " backed").await? > 0);

    // The eviction runs while one command is running its action. Another command starts
    // after it and ends last, so that the idle work is not the evicting command's.
    for name in ["held_a", "held_b"] {
        std::fs::remove_file(marker("release", name))?;
        std::fs::remove_file(marker("started", name))?;
    }
    write_src("content-1\n")?;
    let evicted = tokio::sync::Notify::new();
    let evicting_ended = tokio::sync::Notify::new();
    let (evicting, later, eviction) = tokio::join!(
        async {
            let result = buck.build(&["//:held_a"]).await;
            evicting_ended.notify_one();
            result
        },
        async {
            evicted.notified().await;
            buck.build(&["//:held_b"]).await
        },
        async {
            let eviction = async {
                started("held_a").await?;
                let eviction = buck.debug(&["hydration", "evict"]).await;
                evicted.notify_one();
                started("held_b").await?;
                release("held_a")?;
                evicting_ended.notified().await;
                anyhow::Ok(eviction?.stdout)
            }
            .await;
            // Whatever happened, neither command is left waiting.
            evicted.notify_one();
            release("held_a")?;
            release("held_b")?;
            eviction
        }
    );
    let eviction = eviction?;
    assert!(!eviction.contains("evicted 0 backed"), "{eviction}");
    let evicting = evicting?;
    assert_eq!(output(&evicting, "held_a")?, "content-1\n");
    assert_eq!(
        page_out_started(&evicting)?,
        PAGE_OUT_STARTED_OTHER_COMMANDS_ACTIVE
    );
    let later = later?;
    assert_eq!(output(&later, "held_b")?, "content-1\n");
    assert_eq!(page_out_started(&later)?, PAGE_OUT_STARTED_STARTED);

    // What the commands computed is written, and evicted along with what they read back.
    assert_eq!(status_count(buck, " page-out candidates").await?, 0);
    assert_eq!(status_count(buck, " backed").await?, 0);

    // That was the end of it: the next command's values stay in memory.
    write_src("content-2\n")?;
    let rebuilt = buck.build(&targets).await?;
    assert_eq!(output(&rebuilt, "held_a")?, "content-2\n");
    assert!(status_count(buck, " backed").await? > 0);
    Ok(())
}

#[buck_test]
async fn test_nop(_buck: &Buck) {
    // Pytest gets upset if we have no windows or mac tests in this file
}
