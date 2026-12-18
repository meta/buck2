/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! The `buck2 debug hydration` command: manually page DICE node values out to
//! disk, page them back in, or report paging status.
//!
//! The paging mechanism these subcommands drive — page-out itself, the
//! single-flight/cancel state shared with automatic idle page-out, and the idle
//! page-out scheduling — lives in [`crate::paging`].

use std::sync::Arc;
use std::time::Instant;

use buck2_cli_proto::HydrationSubcommand;
use buck2_core::logging::log_file::TracingLogFile;
use buck2_error::ErrorTag;
use buck2_error::conversion::from_any_with_tag;
use buck2_events::dispatch::span_async;
use buck2_execute::blob_store::BlobStore;
use buck2_file_watcher::dep_files::DepFileCache;
use buck2_server_ctx::commands::command_end;
use buck2_server_ctx::ctx::ServerCommandContextTrait;
use buck2_server_ctx::partial_result_dispatcher::NoPartialResult;
use buck2_server_ctx::partial_result_dispatcher::PartialResultDispatcher;
use dice::Dice;
use dice::PagableStatus;
use dupe::Dupe;
use pagable::page_in_by_type::Built;
use starlark::pagable::starlark_deserialization_state_retained_bytes;
use starlark::pagable::starlark_serialization_state_retained_bytes;

use crate::ctx::ServerCommandContext;
use crate::paging::EvictionGate;
use crate::paging::evict_backed_measured;
use crate::paging::evict_lru_measured;
use crate::paging::page_out_in_progress;
use crate::paging::page_out_measured;
use crate::paging::stop_idle_page_out;
use crate::paging::wait_for_idle_page_out;

pub(crate) async fn hydration_command(
    ctx: &ServerCommandContext<'_>,
    _partial_result_dispatcher: PartialResultDispatcher<NoPartialResult>,
    req: buck2_cli_proto::HydrationRequest,
) -> buck2_error::Result<buck2_cli_proto::HydrationResponse> {
    let dice = ctx.base_context.tenant.dice_manager.unsafe_dice().dupe();
    let dep_files = ctx.base_context.tenant.repo.dep_file_cache.dupe();
    let eviction_gate = ctx.base_context.tenant.eviction_gate.dupe();
    let subcommand = HydrationSubcommand::try_from(req.subcommand)?;
    // These wait for the idle page-out before the command takes the command lock, so that the
    // wait holds up no other command.
    match subcommand {
        HydrationSubcommand::Status if req.wait => wait_for_idle_page_out().await,
        // A manual page-out or page-in supersedes the idle page-out, and must not use the storage
        // while a cancelled one drains: the drain discards rows not yet written.
        HydrationSubcommand::PageOut | HydrationSubcommand::PageIn => stop_idle_page_out().await,
        _ => {}
    }
    let command = HydrationServerCommand {
        dice,
        dep_files,
        eviction_gate,
        subcommand,
    };
    let server_ctx: &dyn ServerCommandContextTrait = ctx;
    let start_event = server_ctx
        .command_start_event(buck2_data::HydrationCommandStart {}.into())
        .await?;
    TracingLogFile::refresh()?;
    span_async(start_event, async {
        // None of these runs configuration setup: the client sends no configuration with them,
        // and the setup's payload reads would age the working set being inspected or reclaimed.
        let exclusive_cmd = match subcommand {
            HydrationSubcommand::PageOut | HydrationSubcommand::PageIn => {
                Some("hydration".to_owned())
            }
            HydrationSubcommand::Status
            | HydrationSubcommand::Evict
            | HydrationSubcommand::EvictLru => None,
        };
        let result = ctx
            .with_command_lock(exclusive_cmd, command.execute(server_ctx))
            .await;
        let end_event = command_end(&result, buck2_data::HydrationCommandEnd {});
        (result, end_event)
    })
    .await
}

struct HydrationServerCommand {
    dice: Arc<Dice>,
    /// The tenant's, for what `status` reports.
    dep_files: Arc<dyn DepFileCache>,
    /// The engine's, which a page-out and an eviction go through: they cover every tenant on
    /// the engine.
    eviction_gate: Arc<EvictionGate>,
    subcommand: HydrationSubcommand,
}

impl HydrationServerCommand {
    async fn execute(
        &self,
        server_ctx: &dyn ServerCommandContextTrait,
    ) -> buck2_error::Result<buck2_cli_proto::HydrationResponse> {
        match self.subcommand {
            HydrationSubcommand::PageOut => {
                // Never cancelled: holds the exclusive command lock.
                let (result, summary) = page_out_measured(
                    &self.dice,
                    &self.eviction_gate,
                    || false,
                    server_ctx.events(),
                )
                .await;
                result?;
                Ok(buck2_cli_proto::HydrationResponse {
                    page_out_summary: Some(summary),
                    ..Default::default()
                })
            }
            HydrationSubcommand::PageIn => {
                self.dice
                    .page_in()
                    .await
                    .map_err(|e| from_any_with_tag(e, ErrorTag::Environment))?;
                Ok(buck2_cli_proto::HydrationResponse::default())
            }
            HydrationSubcommand::Evict | HydrationSubcommand::EvictLru => {
                let (evicted, dep_file_entries) = if self.subcommand == HydrationSubcommand::Evict {
                    let start = Instant::now();
                    let spill = BlobStore::global().evict_deferred_writes().await;
                    let spill_ms = (Instant::now() - start).as_millis();
                    // Purge what both stores freed, even when a pack write failed.
                    let evicted = evict_backed_measured(&self.dice, &self.eviction_gate).await;
                    let (blobs, bytes) = spill?;
                    server_ctx.events().console_message(format!(
                        "spilled {blobs} deferred writes ({bytes} compressed bytes) in {spill_ms} ms"
                    ));
                    evicted
                } else {
                    evict_lru_measured(&self.dice, &self.eviction_gate).await?
                };
                Ok(buck2_cli_proto::HydrationResponse {
                    summary: Some(format!(
                        "evicted {evicted} backed DICE values and {dep_file_entries} dep-file entries\n"
                    )),
                    ..Default::default()
                })
            }
            HydrationSubcommand::Status => {
                let status = self.dice.pagable_status().await;
                let starlark_serialization_state_bytes = self
                    .dice
                    .pagable_storage_context()
                    .map(starlark_serialization_state_retained_bytes);
                let starlark_deserialization_state_bytes = self
                    .dice
                    .pagable_storage_handle()
                    .as_ref()
                    .map(starlark_deserialization_state_retained_bytes);
                Ok(buck2_cli_proto::HydrationResponse {
                    summary: Some(format_status_summary(
                        &status,
                        page_out_in_progress(),
                        self.dep_files.entry_count(),
                        self.dep_files.input_directories_in_memory(),
                        starlark_serialization_state_bytes,
                        starlark_deserialization_state_bytes,
                        &pagable::page_in_by_type::totals(),
                    )),
                    ..Default::default()
                })
            }
        }
    }
}

/// How many of the types that page-in built `status` lists: those with the most time of their
/// own.
const BUILT_TYPES_SHOWN: usize = 40;

fn format_status_summary(
    status: &PagableStatus,
    page_out_in_progress: bool,
    dep_file_entries: u64,
    dep_file_input_directories: u64,
    starlark_serialization_state_bytes: Option<usize>,
    starlark_deserialization_state_bytes: Option<usize>,
    built_by_page_in: &[(&'static str, Built)],
) -> String {
    // `total_nodes` counts vacant/in-progress nodes too; the rest is "other".
    // saturating_sub guards an underflow the struct invariant already rules out.
    let other = status
        .total_nodes
        .saturating_sub(status.resident_count)
        .saturating_sub(status.paged_out_count);
    let mut summary = format!(
        "DICE hydration: {} nodes ({} resident, {} paged out, {} other; {} page-out candidates, {} backed)\n",
        status.total_nodes,
        status.resident_count,
        status.paged_out_count,
        other,
        status.candidate_count,
        status.backed_count,
    );
    summary.push_str(&format!(
        "idle page-out in progress: {}\n",
        if page_out_in_progress { "yes" } else { "no" }
    ));
    summary.push_str(&format!("dep-file entries in memory: {dep_file_entries}\n"));
    summary.push_str(&format!(
        "dep-file entries holding input directories: {dep_file_input_directories}\n"
    ));
    if let Some(bytes) = starlark_serialization_state_bytes {
        summary.push_str(&format!(
            "starlark serialization state retained bytes: {bytes}\n"
        ));
    }
    if let Some(bytes) = starlark_deserialization_state_bytes {
        summary.push_str(&format!(
            "starlark deserialization state retained bytes: {bytes}\n"
        ));
    }
    if !status.by_type.is_empty() {
        summary.push('\n');
        summary.push_str(&format!(
            "{:>12}  {:>12}  {:>12}  {}\n",
            "resident", "paged-out", "backed", "key type"
        ));
        for t in &status.by_type {
            summary.push_str(&format!(
                "{:>12}  {:>12}  {:>12}  {}\n",
                t.resident, t.paged_out, t.backed, t.key_type
            ));
        }
    }
    // Empty without `hydration.time_page_in_by_type`.
    if !built_by_page_in.is_empty() {
        summary.push('\n');
        summary.push_str(&format!(
            "{:>12}  {:>12}  {:>12}  {}\n",
            "built", "total ms", "own ms", "type built by page-in"
        ));
        for (type_name, built) in built_by_page_in.iter().take(BUILT_TYPES_SHOWN) {
            summary.push_str(&format!(
                "{:>12}  {:>12.1}  {:>12.1}  {}\n",
                built.count,
                built.total.as_secs_f64() * 1e3,
                built.own.as_secs_f64() * 1e3,
                type_name
            ));
        }
    }
    summary
}
