/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! With `buck2.defer_write_actions` on, a write action's content stays off its output path until
//! something needs the file: the deferred core keeps the write as a declaration, the disk-state core
//! keeps the content in the BlobStore's memory, compressed. Under either, the write counts as
//! executed, a build that materializes nothing leaves nothing on disk, and the file is written when
//! a build asks for it or an action needs it, on disk here or in the CAS for a remote run.

use anyhow::Context;
use buck2_e2e::BuckOutput;
use buck2_e2e::prelude::*;
use buck2_e2e::utils::filter_events;
use buck2_e2e::utils::get_last_execution_kind;
use buck2_e2e::utils::random_string;
use serde_json::Value;

const ACTION_EXECUTION_KIND_SIMPLE: i64 = 4;

/// A daemon counter at the end of the command, from its last snapshot.
fn counter(res: &BuckOutput, name: &str) -> anyhow::Result<u64> {
    let record = res.invocation_record()?;
    let snapshot = record
        .get("last_snapshot")
        .and_then(Value::as_object)
        .context("No `last_snapshot` in the invocation record")?;
    match snapshot.get(name) {
        None => Ok(0),
        Some(value) => value
            .as_u64()
            .with_context(|| format!("`{name}` is not a count: {value}")),
    }
}

async fn paging_summary(buck: &Buck) -> anyhow::Result<Value> {
    let mut summaries =
        filter_events(buck, &["Event", "data", "Instant", "data", "PagingSummary"]).await?;
    assert_eq!(summaries.len(), 1, "expected one PagingSummary per build");
    Ok(summaries.remove(0))
}

/// `args` followed by `configs`.
fn args<'a>(args: &[&'a str], configs: &[&'a str]) -> Vec<&'a str> {
    [args, configs].concat()
}

#[buck_test(write_invocation_record = true)]
async fn test_a_deferred_write_is_written_when_something_needs_it(
    buck: &Buck,
) -> anyhow::Result<()> {
    let content = random_string();
    let content_config = format!("test.content={content}");
    let configs = ["-c", content_config.as_str()];

    // The write ran, and nothing is on disk...
    let res = buck
        .build(&args(&["//:write", "--materializations=none"], &configs))
        .await?;
    let output = res.build_report()?.output_for_target("//:write")?;
    assert_eq!(
        get_last_execution_kind(buck, Some("write"), &[], None).await?,
        Some(ACTION_EXECUTION_KIND_SIMPLE)
    );
    assert!(!output.exists());

    // ...until something needs the file.
    buck.build(&args(&["//:write"], &configs)).await?;
    assert_eq!(std::fs::read_to_string(output)?, content);
    Ok(())
}

#[buck_test(write_invocation_record = true, skip_for_materializer = ["deferred"])]
async fn test_the_disk_state_core_keeps_the_content_in_memory(buck: &Buck) -> anyhow::Result<()> {
    // Repetitive, so that compressing it shows.
    let content = random_string()[..16].repeat(64);
    let content_config = format!("test.content={content}");
    let configs = ["-c", content_config.as_str()];

    let res = buck
        .build(&args(&["//:write", "--materializations=none"], &configs))
        .await?;
    let output = res.build_report()?.output_for_target("//:write")?;
    assert_eq!(counter(&res, "blob_store_memory_entries")?, 1);
    let memory_bytes = counter(&res, "blob_store_memory_bytes")?;
    assert!(
        0 < memory_bytes && memory_bytes < content.len() as u64,
        "{memory_bytes}"
    );
    assert_eq!(
        counter(&res, "blob_store_entries")?,
        0,
        "nothing entered the stash"
    );
    assert!(!output.exists());

    let res = buck.build(&args(&["//:write"], &configs)).await?;
    assert_eq!(counter(&res, "blob_store_memory_served_files")?, 1);
    assert_eq!(
        paging_summary(buck).await?["blob_store_packed_served_files"],
        0
    );
    assert_eq!(std::fs::read_to_string(output)?, content);
    Ok(())
}

fn enable_idle_eviction(buck: &Buck) -> std::io::Result<()> {
    std::fs::write(
        buck.cwd().join(".bucksettings.local.toml"),
        r#"[hydration]
page_out_on_idle = true
eviction_policy = "on_idle"
page_out_min_free_disk_gb = 0
page_on_remote_volume = true
"#,
    )
}

#[buck_test(write_invocation_record = true, skip_for_materializer = ["deferred"])]
async fn test_manual_eviction_serves_a_deferred_write_from_its_pack(
    buck: &Buck,
) -> anyhow::Result<()> {
    assert_deferred_write_served_from_pack(buck, &["hydration", "evict"]).await
}

#[buck_test(write_invocation_record = true, skip_for_materializer = ["deferred"])]
async fn test_idle_eviction_serves_a_deferred_write_from_its_pack(
    buck: &Buck,
) -> anyhow::Result<()> {
    enable_idle_eviction(buck)?;
    assert_deferred_write_served_from_pack(buck, &["hydration", "status", "--wait"]).await
}

async fn assert_deferred_write_served_from_pack(
    buck: &Buck,
    eviction_command: &[&str],
) -> anyhow::Result<()> {
    let content = random_string();
    let content_config = format!("test.content={content}");
    let configs = ["-c", content_config.as_str()];
    let res = buck
        .build(&args(&["//:write", "--materializations=none"], &configs))
        .await?;
    let output = res.build_report()?.output_for_target("//:write")?;
    let compressed_bytes = counter(&res, "blob_store_memory_bytes")?;
    assert!(compressed_bytes > 0);
    buck.debug(eviction_command).await?;
    assert!(!output.exists());

    let res = buck.build(&args(&["//:write"], &configs)).await?;
    assert_eq!(std::fs::read_to_string(output)?, content);
    assert_eq!(counter(&res, "blob_store_memory_entries")?, 0);
    let summary = paging_summary(buck).await?;
    assert_eq!(summary["blob_store_packed_served_files"], 1);
    assert_eq!(summary["blob_store_packed_read_bytes"], compressed_bytes);
    assert!(
        summary["blob_store_packed_materialize_us"]
            .as_u64()
            .context("missing pack materialization time")?
            > 0
    );
    let record = res.invocation_record()?;
    for field in [
        "blob_store_packed_served_files",
        "blob_store_packed_read_bytes",
        "blob_store_packed_materialize_us",
    ] {
        assert!(record.get(field).is_none(), "{field} in InvocationRecord");
        assert!(
            record["last_snapshot"].get(field).is_none(),
            "{field} in Snapshot"
        );
    }

    // The next command reuses the materialized output and reports no pack I/O of its own.
    buck.build(&args(&["//:write"], &configs)).await?;
    let repeat = paging_summary(buck).await?;
    assert_eq!(repeat["blob_store_packed_served_files"], 0);
    assert_eq!(repeat["blob_store_packed_read_bytes"], 0);
    assert_eq!(repeat["blob_store_packed_materialize_us"], 0);
    Ok(())
}

#[buck_test(write_invocation_record = true, skip_for_materializer = ["deferred"])]
async fn test_failed_pack_does_not_disable_idle_paging(buck: &Buck) -> anyhow::Result<()> {
    enable_idle_eviction(buck)?;
    let first_content = random_string();
    let first = format!("test.content={first_content}");
    // Let the daemon attach its empty stash before blocking creation of the first pack.
    buck.targets(&["//:write", "-c", &first]).await?;
    buck.debug(&["hydration", "status", "--wait"]).await?;
    let stash = buck
        .cwd()
        .join("buck-out")
        .join(buck.isolation_prefix().unwrap_or("v2"))
        .join("stash");
    std::fs::write(&stash, b"block pack creation")?;
    buck.build(&["//:write", "--materializations=none", "-c", &first])
        .await?;
    buck.debug(&["hydration", "status", "--wait"]).await?;
    let res = buck.build(&["//:write", "-c", &first]).await?;
    assert_eq!(counter(&res, "blob_store_memory_served_files")?, 1);
    assert_eq!(
        std::fs::read_to_string(res.build_report()?.output_for_target("//:write")?)?,
        first_content
    );
    buck.debug(&["hydration", "status", "--wait"]).await?;

    std::fs::remove_file(stash)?;
    let second_content = random_string();
    let second = format!("test.content={second_content}");
    buck.build(&["//:write", "--materializations=none", "-c", &second])
        .await?;
    buck.debug(&["hydration", "status", "--wait"]).await?;
    let res = buck.build(&["//:write", "-c", &second]).await?;
    assert_eq!(
        paging_summary(buck).await?["blob_store_packed_served_files"],
        1
    );
    assert_eq!(
        std::fs::read_to_string(res.build_report()?.output_for_target("//:write")?)?,
        second_content
    );
    Ok(())
}

#[buck_test(write_invocation_record = true, meta_only = "remote execution")]
async fn test_a_deferred_write_is_uploaded_for_a_remote_action(buck: &Buck) -> anyhow::Result<()> {
    let content = random_string();
    let content_config = format!("test.content={content}");
    let configs = ["-c", content_config.as_str()];

    let res = buck
        .build(&args(
            &["//:consume", "--remote-only", "--no-remote-cache"],
            &configs,
        ))
        .await?;
    let output = res.build_report()?.output_for_target("//:consume")?;
    assert_eq!(std::fs::read_to_string(output)?, content);
    Ok(())
}

#[buck_test(write_invocation_record = true)]
async fn test_a_deferred_write_is_on_disk_for_a_local_action(buck: &Buck) -> anyhow::Result<()> {
    let content = random_string();
    let content_config = format!("test.content={content}");
    let configs = ["-c", content_config.as_str()];

    let res = buck
        .build(&args(&["//:consume", "--local-only"], &configs))
        .await?;
    let output = res.build_report()?.output_for_target("//:consume")?;
    assert_eq!(std::fs::read_to_string(output)?, content);
    Ok(())
}
