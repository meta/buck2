/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! DICE paging telemetry and the page-out mechanism.
//!
//! [`PagingManager`] collects per-command paging telemetry. The rest of this
//! module implements page-out itself (also driven manually by `buck2 debug
//! hydration`, see [`crate::hydration`]) and automatic page-out when the daemon
//! goes idle.
//!
//! Automatic page-out is enabled with `hydration.page_out_on_idle = true`. When
//! enabled, a finishing command schedules a background task (see
//! [`spawn_page_out_on_idle`]) that waits for DICE to go idle and then pages out
//! when there are write candidates and disk headroom (see [`should_page_out_decision`],
//! configurable via `hydration.page_out_min_free_disk_gb` / [`PageOutThresholds`]).
//! With `on_idle_lru`, the same task then reclaims cold backed values. Reclaim can
//! also run alone, without write candidates or disk headroom.
//!
//! Under a memory-pressure policy the task evicts as well once backed values have been
//! evicted during a command. That eviction freed only what the command did not use: the
//! values it had looked up stayed in memory until it ended, and the ones it computed had
//! no row to be read back from. The task keeps evicting after each command until one of
//! its page-outs and evictions has run to its end: a command that arrives first cancels it.
//!
//! Concurrency: automatic page-out deliberately does *not* take the DICE
//! exclusivity lock the explicit command uses, so it never blocks an incoming
//! command. Instead it only starts when no command is active and the daemon is
//! idle, and it is cancelled (see [`Dice::page_out_cancellable`]) the moment a
//! command that contends for the graph appears, so it yields CPU, I/O, and the
//! DICE state thread back to real work. The read-only `status` command does not
//! cancel it — with `--wait` it instead blocks until the page-out finishes. A
//! partially paged-out graph is valid — paged-out values hydrate back on demand.
//! Evicting the tenant generation that a page-out runs for cancels it too, without
//! waiting for it: the page-out holds the generation's engine and not its disk lease.

use std::future::Future;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Weak;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU8;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use buck2_common::cas_digest::file_digest_interner;
use buck2_common::liveliness_observer::LivelinessObserverSync;
use buck2_common::memory;
use buck2_common::tenant::tenant_instance_id;
use buck2_core::buck2_env;
use buck2_core::soft_error_or_panic;
use buck2_error::ErrorTag;
use buck2_error::conversion::from_any_with_tag;
use buck2_events::daemon_id::DaemonId;
use buck2_events::dispatch::EventDispatcher;
use buck2_events::dispatch::with_dispatcher_async;
use buck2_events::metadata;
use buck2_execute::blob_store::BlobStore;
use buck2_execute::blob_store::PackReadStats;
use buck2_file_watcher::dep_files::DepFileCache;
use buck2_hash::IntentionallyStdHashMap;
use buck2_util::process_stats::process_stats;
use dice::Dice;
use dice::EvictionPolicy;
use dice::EvictionSnapshot;
use dice::EvictionStrategy;
use dice::PagableNodeCounts;
use dice::PageOutCancel;
use dice::PageOutTimes;
use dice::ReclaimOptions;
use dice::StorageIoSnapshot;
use dupe::Dupe;
use pagable::storage::handle::PagableStorageHandle;
use pagable::storage::traits::PageOutRoot;
use parking_lot::Mutex;
use starlark::pagable::starlark_partial_deser_stats;
use starlark::pagable::starlark_serialization_state_retained_bytes;
use tokio::sync::Notify;
use tokio::sync::watch;

use crate::active_commands::active_commands;
use crate::active_commands::is_only_active_command;
use crate::daemon::state::DropOnOwnThread;
use crate::daemon::state::TenantState;
use crate::jemalloc_stats::get_allocator_stats;

/// Command-scoped collector for DICE paging telemetry. Captures a baseline of the
/// cumulative page-in and DataKey I/O counters at construction (command start) and
/// produces the per-command delta on demand (command end).
///
/// Page-out settings are copied into each instance so the manager does not need to retain the
/// command context.
pub(crate) struct PagingManager {
    tenant: Arc<TenantState>,
    /// Resource-pressure thresholds for automatic idle page-out, `Some` iff enabled.
    page_out_on_idle: Option<PageOutThresholds>,
    total_disk_space_bytes: Option<u64>,
    page_in_baseline: IntentionallyStdHashMap<String, buck2_data::DicePageInKeyTypeStats>,
    /// `None` when pagable storage is not configured.
    data_key_io_baseline: Option<StorageIoSnapshot>,
    pack_read_baseline: PackReadStats,
    /// `None` when pagable storage is not configured.
    eviction_baseline: Option<EvictionSnapshot>,
    _eviction_gate: EvictionGateCommand,
}

impl PagingManager {
    pub(crate) fn new(
        tenant: Arc<TenantState>,
        page_out_on_idle: Option<PageOutThresholds>,
        total_disk_space_bytes: Option<u64>,
    ) -> PagingManager {
        let page_in_baseline = page_in_proto_map(&tenant);
        let dice = tenant.dice_manager.unsafe_dice();
        let data_key_io_baseline = dice.storage_io_metrics();
        let pack_read_baseline = BlobStore::global().pack_read_stats();
        let eviction_baseline = dice.eviction_metrics();
        let _eviction_gate = tenant.eviction_gate.command_started();
        PagingManager {
            tenant,
            page_out_on_idle,
            total_disk_space_bytes,
            page_in_baseline,
            data_key_io_baseline,
            pack_read_baseline,
            eviction_baseline,
            _eviction_gate,
        }
    }

    fn summary(
        &self,
        counts: &PagableNodeCounts,
        page_out_started: Option<buck2_data::PageOutStarted>,
        dice_page_in_by_key_type: IntentionallyStdHashMap<
            String,
            buck2_data::DicePageInKeyTypeStats,
        >,
    ) -> buck2_data::PagingSummary {
        let dice = self.tenant.dice_manager.unsafe_dice();
        // The delta is this command's work, matching the `page_in_*` fields beside
        // it; the cumulative totals are daemon-wide I/O counters.
        let cumulative = dice.storage_io_metrics();
        let memory = dice.paging_memory_metrics();
        let delta = cumulative.map(|c| c.since(self.data_key_io_baseline.unwrap_or(c)));
        let evictions = self.command_evictions();
        let pack_reads = BlobStore::global()
            .pack_read_stats()
            .since(self.pack_read_baseline);
        buck2_data::PagingSummary {
            dice_page_in_by_key_type,
            paging_db_size_bytes: measured_db_size_bytes(dice.paging_db_size_bytes()),
            resident_node_count: Some(counts.resident as u64),
            paged_out_node_count: Some(counts.paged_out as u64),
            candidate_node_count: Some(counts.candidates as u64),
            page_out_started: page_out_started.map(|started| started as i32),
            paging_data_keys_out: delta.map(|d| d.data_keys_out),
            paging_data_key_bytes_out: delta.map(|d| d.bytes_out),
            paging_data_keys_in: delta.map(|d| d.data_keys_in),
            paging_data_key_bytes_in: delta.map(|d| d.bytes_in),
            paging_daemon_data_keys_out: cumulative.map(|c| c.data_keys_out),
            paging_daemon_data_key_bytes_out: cumulative.map(|c| c.bytes_out),
            paging_daemon_data_keys_in: cumulative.map(|c| c.data_keys_in),
            paging_daemon_data_key_bytes_in: cumulative.map(|c| c.bytes_in),
            paging_memory_offloaded_bytes: memory.map(|m| m.bytes_offloaded),
            paging_memory_restored_bytes: memory.map(|m| m.bytes_restored),
            paging_arc_cache_entries: dice
                .pagable_storage_handle()
                .map(|h| h.arc_cache_entries() as u64),
            starlark_partial_deser: starlark_partial_deser_proto(),
            paging_evictions: evictions.map(|e| e.evictions),
            paging_evicted_count: evictions.map(|e| e.values_evicted),
            paging_evicted_bytes: evictions.and_then(|e| e.bytes_evicted),
            paging_evictable_bytes: Some(counts.backed_bytes),
            blob_store_packed_served_files: Some(pack_reads.served_files),
            blob_store_packed_read_bytes: Some(pack_reads.compressed_bytes),
            blob_store_packed_materialize_us: Some(pack_reads.materialize_us),
        }
    }

    /// Memory-pressure evictions since this command started, or `None` if pagable storage is not
    /// configured.
    fn command_evictions(&self) -> Option<EvictionSnapshot> {
        self.tenant
            .dice_manager
            .unsafe_dice()
            .eviction_metrics()
            .map(|e| e.since(self.eviction_baseline.unwrap_or(e)))
    }

    /// Called at command end: schedule a background idle page-out (if
    /// `triggers_idle_page_out`) and emit this command's paging telemetry. A command that evicted
    /// or paged values in gets a `buck2_page_outs` row: the idle page-out's if one started, else
    /// its own. The exception is a started page-out whose tenant is evicted before DICE goes
    /// idle: it logs no row.
    pub(crate) async fn maybe_trigger_page_out_on_idle(
        &self,
        dispatcher: &EventDispatcher,
        command_end_snapshot: &buck2_data::Snapshot,
        triggers_idle_page_out: bool,
    ) {
        // Read the node tally once and share it: the paging telemetry and the page-out
        // candidates gate both need it.
        let counts = self
            .tenant
            .dice_manager
            .unsafe_dice()
            .pagable_node_counts()
            .await;
        let free_disk_bytes = free_disk_space_bytes(
            command_end_snapshot.used_disk_space_bytes,
            self.total_disk_space_bytes,
        );
        let command_evictions = self.command_evictions();
        if triggers_idle_page_out && command_evictions.is_some_and(|e| e.values_evicted > 0) {
            self.tenant.eviction_gate.evicted_in_command();
        }
        let page_in_by_key_type =
            compute_page_in_delta(&self.page_in_baseline, &page_in_proto_map(&self.tenant));
        let command_page_in = page_in_total(&page_in_by_key_type);
        let page_out_started = if triggers_idle_page_out {
            spawn_page_out_on_idle(
                self.page_out_on_idle,
                &self.tenant,
                dispatcher.dupe(),
                free_disk_bytes,
                &counts,
                command_evictions,
                command_page_in,
            )
            .await
        } else {
            buck2_data::PageOutStarted::CommandOptedOut
        };
        if page_out_started != buck2_data::PageOutStarted::Started
            && (command_evictions.is_some_and(|e| e.evictions > 0) || command_page_in.count > 0)
        {
            dispatcher.instant_event(command_only_page_out_summary(
                &self.tenant,
                dispatcher,
                page_out_started,
                command_evictions,
                command_page_in,
                counts.backed_bytes,
            ));
        }
        dispatcher.instant_event(self.summary(
            &counts,
            Some(page_out_started),
            page_in_by_key_type,
        ));
    }

    /// Emits this command's paging telemetry so far, with no idle page-out considered, for a
    /// command that may not reach its end.
    pub(crate) async fn emit_summary(&self, dispatcher: &EventDispatcher) {
        let counts = self
            .tenant
            .dice_manager
            .unsafe_dice()
            .pagable_node_counts()
            .await;
        let page_in_by_key_type =
            compute_page_in_delta(&self.page_in_baseline, &page_in_proto_map(&self.tenant));
        dispatcher.instant_event(self.summary(&counts, None, page_in_by_key_type));
    }
}

/// Turn the cached DB-size measurement into a reportable value, emitting a
/// `soft_error` (and reporting nothing) when the last measurement walk failed,
/// rather than silently dropping the failure.
fn measured_db_size_bytes(size: Option<Result<u64, Arc<std::io::Error>>>) -> Option<u64> {
    match size {
        None => None,
        Some(Ok(bytes)) => Some(bytes),
        Some(Err(e)) => {
            soft_error_or_panic!(
                "paging_db_size_measurement_failed",
                buck2_error::buck2_error!(
                    buck2_error::ErrorTag::Tier0,
                    "Failed to measure pagable DB size: {e}"
                )
            );
            None
        }
    }
}

/// Daemon-lifetime Starlark partial-deserialization counters, as proto stats.
fn starlark_partial_deser_proto() -> Option<buck2_data::StarlarkPartialDeserStats> {
    let s = starlark_partial_deser_stats()?;
    Some(buck2_data::StarlarkPartialDeserStats {
        heaps_loaded: s.heaps_loaded,
        heap_retained_blob_bytes: s.heap_retained_blob_bytes,
        heaps_with_metadata: s.heaps_with_metadata,
        used_heap_retained_blob_bytes: s.used_heap_retained_blob_bytes,
        heap_value_serialized_bytes: s.heap_value_serialized_bytes,
        heap_values: s.heap_values,
        heap_value_alloc_bytes: s.heap_value_alloc_bytes,
        claimed_values: s.claimed_values,
        claimed_alloc_bytes: s.claimed_alloc_bytes,
    })
}

/// Cumulative per-key-type page-in counters, as proto stats.
fn page_in_proto_map(
    tenant: &TenantState,
) -> IntentionallyStdHashMap<String, buck2_data::DicePageInKeyTypeStats> {
    tenant
        .dice_manager
        .unsafe_dice()
        .page_in_metrics()
        .iter()
        .map(|(&key_type, stats)| {
            (
                String::from(key_type),
                buck2_data::DicePageInKeyTypeStats {
                    count: stats.count,
                    fetch_us: stats.fetch_us,
                    deser_us: stats.deser_us,
                    bytes: stats.bytes,
                    restored_bytes: stats.restored_bytes,
                },
            )
        })
        .collect()
}

/// The sum over the key types.
fn page_in_total(
    by_key_type: &IntentionallyStdHashMap<String, buck2_data::DicePageInKeyTypeStats>,
) -> buck2_data::DicePageInKeyTypeStats {
    let mut total = buck2_data::DicePageInKeyTypeStats::default();
    for stats in by_key_type.values() {
        total.count += stats.count;
        total.fetch_us += stats.fetch_us;
        total.deser_us += stats.deser_us;
        total.bytes += stats.bytes;
        total.restored_bytes += stats.restored_bytes;
    }
    total
}

/// Per-key-type delta of the cumulative page-in counters between the command's
/// start (`baseline`) and now (`current`).
fn compute_page_in_delta(
    baseline: &IntentionallyStdHashMap<String, buck2_data::DicePageInKeyTypeStats>,
    current: &IntentionallyStdHashMap<String, buck2_data::DicePageInKeyTypeStats>,
) -> IntentionallyStdHashMap<String, buck2_data::DicePageInKeyTypeStats> {
    current
        .iter()
        .filter_map(|(key_type, c)| {
            let base = baseline.get(key_type);
            // saturating_sub guards against an (unexpected) counter regression,
            // e.g. a daemon restart mid-command resetting the cumulatives.
            let delta = buck2_data::DicePageInKeyTypeStats {
                count: c.count.saturating_sub(base.map_or(0, |b| b.count)),
                fetch_us: c.fetch_us.saturating_sub(base.map_or(0, |b| b.fetch_us)),
                deser_us: c.deser_us.saturating_sub(base.map_or(0, |b| b.deser_us)),
                bytes: c.bytes.saturating_sub(base.map_or(0, |b| b.bytes)),
                restored_bytes: c
                    .restored_bytes
                    .saturating_sub(base.map_or(0, |b| b.restored_bytes)),
            };
            (delta.count > 0).then(|| (key_type.clone(), delta))
        })
        .collect()
}

/// Work performed under one idle guard and one measurement/purge window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PagingWork {
    PageOut,
    Reclaim,
    PageOutAndReclaim,
}

impl PagingWork {
    /// `idle_eviction_pending` is [`EvictionGate::idle_eviction_pending`].
    fn on_idle(
        policy: Option<EvictionPolicy>,
        counts: &PagableNodeCounts,
        write_blocked: Option<buck2_data::PageOutStarted>,
        idle_eviction_pending: bool,
    ) -> Result<Option<Self>, buck2_data::PageOutStarted> {
        let reclaims = match policy {
            Some(EvictionPolicy::OnIdle(EvictionStrategy::Lru)) => true,
            Some(EvictionPolicy::OnMemoryPressure(_)) => idle_eviction_pending,
            Some(EvictionPolicy::OnIdle(EvictionStrategy::Default)) | None => false,
        };
        if write_blocked.is_none() && counts.candidates > 0 {
            return Ok(Some(if reclaims {
                Self::PageOutAndReclaim
            } else {
                Self::PageOut
            }));
        }
        // Committed backing needs no new writes, so reclaim can run without disk
        // headroom or fresh serialization candidates.
        if reclaims && counts.backed > 0 {
            return Ok(Some(Self::Reclaim));
        }
        match write_blocked {
            Some(reason) => Err(reason),
            None => Ok(None),
        }
    }

    /// Whether this work evicts backed values of the graph under `policy`. What a dep-file
    /// cache can get back from disk is evicted with them, as are the deferred writes in packs:
    /// all of it, also where the graph keeps its recently used values, since neither records
    /// when it was last used.
    fn evicts(self, policy: Option<EvictionPolicy>) -> bool {
        match policy {
            // Values leave memory as the rows a page-out writes commit.
            Some(EvictionPolicy::OnIdle(EvictionStrategy::Default)) => true,
            // A page-out leaves its values resident, and the reclaim evicts the cold ones.
            Some(EvictionPolicy::OnIdle(EvictionStrategy::Lru)) => self != Self::PageOut,
            // A page-out leaves its values resident, and the reclaim evicts what memory
            // pressure does.
            Some(EvictionPolicy::OnMemoryPressure(_)) => self != Self::PageOut,
            None => false,
        }
    }

    /// Whether this work, ended as given, has written and evicted all it is there to: it
    /// evicts, no command cut it short, and it left no value still to write.
    fn finishes_idle_eviction(
        self,
        policy: Option<EvictionPolicy>,
        failed: bool,
        cancelled: bool,
        candidates_left: usize,
    ) -> bool {
        self.evicts(policy) && !failed && !cancelled && candidates_left == 0
    }
}

/// Returns when the steps of the page-out ended, if `work` has one.
async fn run_paging(
    dice: &Arc<Dice>,
    gate: &EvictionGate,
    cancelled: PageOutCancel,
    work: PagingWork,
) -> buck2_error::Result<PageOutTimes> {
    let mut page_out_times = PageOutTimes::default();
    if matches!(work, PagingWork::PageOut | PagingWork::PageOutAndReclaim) {
        if buck2_env!("BUCK2_TEST_FAIL_PAGE_OUT", bool, applicability = testing).unwrap() {
            return Err(buck2_error::buck2_error!(
                ErrorTag::TestOnly,
                "Injected page-out failure (BUCK2_TEST_FAIL_PAGE_OUT)"
            ));
        }
        // With the graph's values go the dep-file entries: those of every tenant on the engine,
        // as the values are. Most of what an entry holds is shared with the graph's values, and
        // is written once.
        let dep_file_entries = match dice.pagable_storage_handle() {
            Some(storage) => gate.dep_file_entries_to_page_out(&storage),
            None => Vec::new(),
        };
        page_out_times = dice
            .page_out_cancellable(cancelled, dep_file_entries)
            .await
            .map_err(|e| from_any_with_tag(e, ErrorTag::Environment))?;
        // Deferred writes need their own disk backing before eviction. Packing them here
        // shares the page-out's disk-space check with DICE values.
        if !cancelled() {
            // A failed pack retains its resident blobs. Other stores can still reclaim their
            // backed entries, and a later page-out can retry the pack.
            match BlobStore::global().page_out_deferred_writes().await {
                Ok((blobs, bytes)) => {
                    tracing::info!(
                        "Put {blobs} deferred writes ({bytes} compressed bytes) in packs"
                    );
                }
                Err(e) => tracing::warn!("Failed to page out deferred writes: {e:#}"),
            }
        }
    }
    let reclaimed = if matches!(work, PagingWork::Reclaim | PagingWork::PageOutAndReclaim) {
        match dice.eviction_policy() {
            // Not once a command is running: it holds what this would evict.
            Some(policy) if policy.evicts_on_memory_pressure() => {
                if cancelled() {
                    0
                } else {
                    dice.evict_backed_on_memory_pressure().await
                }
            }
            _ => dice.reclaim(ReclaimOptions::default(), cancelled).await,
        }
    } else {
        0
    };
    // Not after a cancelled page-out: a command is running by then.
    let off_graph = if work.evicts(dice.eviction_policy()) && !cancelled() {
        let evicted = gate.evict_off_graph();
        tracing::info!("Evicted {} dep-file entries", evicted.dep_file_entries);
        evicted
    } else {
        OffGraphEvictions::default()
    };
    if work == PagingWork::Reclaim && reclaimed == 0 && off_graph == OffGraphEvictions::default() {
        return Ok(page_out_times);
    }

    // Drain queued state changes before returning freed memory to the OS.
    let _ = dice.metrics();
    if work.evicts(dice.eviction_policy()) && !cancelled() {
        compact_after_eviction(dice, cancelled).await;
    }
    memory::purge_jemalloc()?;
    Ok(page_out_times)
}

/// Lock-free state of the background idle page-out, doubling as the single-flight
/// guard and the cancel flag. `IDLE -> RUNNING` when a page-out starts (only `IDLE`
/// may start one, so at most one runs), `RUNNING -> CANCELLED` when a command asks
/// it to stop, back to `IDLE` when it finishes. The detached page-out task polls
/// [`page_out_cancelled`] lock-free while [`cancel_active_page_out`] transitions it,
/// so one atomic replaces a mutex-guarded slot plus a separate `Arc<AtomicBool>`.
static PAGE_OUT: AtomicU8 = AtomicU8::new(IDLE);
const IDLE: u8 = 0;
const RUNNING: u8 = 1;
const CANCELLED: u8 = 2;

/// Notified when an idle page-out finishes, so `status --wait` can await it
/// instead of polling.
static PAGE_OUT_DONE: LazyLock<Notify> = LazyLock::new(Notify::new);

/// When a command last asked an idle page-out to stop. The page-out that finds itself
/// cancelled is the one that was asked: only one runs at a time.
static PAGE_OUT_CANCEL_REQUESTED: Mutex<Option<Instant>> = Mutex::new(None);

/// Set when an idle page-out returns an error. Once set, no further idle
/// page-outs are scheduled for the rest of this daemon's lifetime.
/// Paging may be in a bad state, this avoids wasting work if we hit the same error
/// and/or avoids page out values that will later cause page in failures.
/// Cleared only on daemon restart.
static PAGE_OUT_FAILED: AtomicBool = AtomicBool::new(false);

/// Whether a background idle page-out is running, for `buck2 debug hydration
/// status`. A manual `page-out` isn't tracked: it holds the exclusive command
/// lock, so a concurrent `status` blocks behind it and never observes it mid-run.
pub(crate) fn page_out_in_progress() -> bool {
    PAGE_OUT.load(Ordering::Relaxed) != IDLE
}

/// Whether the running idle page-out has been asked to cancel. Passed to
/// [`Dice::page_out_cancellable`] as its cancel check (polled per row written).
fn page_out_cancelled() -> bool {
    PAGE_OUT.load(Ordering::Relaxed) == CANCELLED
}

/// Which check of the page-out given [`page_out_cancelled_after_hold`] waits, counting from 0.
static HOLD_AT_CHECK: AtomicU64 = AtomicU64::new(u64::MAX);

/// The cancel check for an idle page-out: [`page_out_cancelled`], except in a test of a
/// cancelled page-out.
///
/// A page-out of a test's graph is over before a command can arrive to cancel it. With
/// `BUCK2_TEST_HOLD_IDLE_PAGE_OUT_AT_CHECK` set to a number, the daemon's first idle page-out
/// waits at that one of its checks until it is cancelled, and the others are as usual.
fn idle_page_out_cancel_check() -> buck2_error::Result<PageOutCancel> {
    static IS_FIRST: AtomicBool = AtomicBool::new(true);
    let hold_at = buck2_env!(
        "BUCK2_TEST_HOLD_IDLE_PAGE_OUT_AT_CHECK",
        type = u64,
        applicability = testing
    )?;
    match hold_at {
        Some(hold_at) if IS_FIRST.swap(false, Ordering::Relaxed) => {
            HOLD_AT_CHECK.store(hold_at, Ordering::Relaxed);
            Ok(page_out_cancelled_after_hold)
        }
        _ => Ok(page_out_cancelled),
    }
}

/// [`page_out_cancelled`], after waiting at check [`HOLD_AT_CHECK`] for the page-out to be
/// cancelled. The wait blocks the thread it is asked on, which only a test can afford.
fn page_out_cancelled_after_hold() -> bool {
    static CHECKS: AtomicU64 = AtomicU64::new(0);
    if CHECKS.fetch_add(1, Ordering::Relaxed) == HOLD_AT_CHECK.load(Ordering::Relaxed) {
        while !page_out_cancelled() {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    page_out_cancelled()
}

/// Block until no idle page-out is in progress, for `status --wait`.
pub(crate) async fn wait_for_idle_page_out() {
    loop {
        let notified = PAGE_OUT_DONE.notified();
        tokio::pin!(notified);
        // Register as a waiter before the check so a page-out that finishes in the
        // gap still wakes us.
        notified.as_mut().enable();
        if !page_out_in_progress() {
            return;
        }
        notified.await;
    }
}

/// Cancel the in-progress idle page-out, if any. Called when a command that
/// contends for the graph starts (from `run_streaming`, gated by
/// `triggers_idle_page_out`), by the manual page-out / page-in subcommands, and by
/// the page-out itself when its tenant generation is evicted.
pub(crate) fn cancel_active_page_out() {
    if PAGE_OUT
        .compare_exchange(RUNNING, CANCELLED, Ordering::Relaxed, Ordering::Relaxed)
        .is_ok()
    {
        *PAGE_OUT_CANCEL_REQUESTED.lock() = Some(Instant::now());
    }
}

/// Cancel the in-progress idle page-out, if any, and wait for it to finish.
pub(crate) async fn stop_idle_page_out() {
    cancel_active_page_out();
    wait_for_idle_page_out().await;
}

/// RAII single-flight guard; while held, [`PAGE_OUT`] is `RUNNING`/`CANCELLED`, so
/// no second page-out can start.
struct PageOutGuard;

impl PageOutGuard {
    /// Returns `None` if a page-out is already running (state isn't `IDLE`). This is
    /// expected, not an error: a cancelled page-out keeps running until it observes
    /// the flag, so a new one must not start and race it on the same graph.
    fn acquire() -> Option<Self> {
        // Dropping a guard releases PAGE_OUT, so only construct one on success.
        PAGE_OUT
            .compare_exchange(IDLE, RUNNING, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
            .then(|| PageOutGuard)
    }
}

impl Drop for PageOutGuard {
    fn drop(&mut self) {
        PAGE_OUT.store(IDLE, Ordering::Release);
        PAGE_OUT_DONE.notify_waiters();
    }
}

/// Resource thresholds gating idle page-out. GiB (not bytes) so
/// `DaemonStartupOptions` stays `Eq` (no floats).
#[derive(Clone, Copy, allocative::Allocative)]
pub(crate) struct PageOutThresholds {
    /// Page out only when at least this many GiB of disk are free to write to.
    pub(crate) min_free_disk_gb: u64,
}

/// Spawn a background idle page-out if it should run, returning the outcome:
/// [`PageOutStarted::Started`] if one was scheduled (not whether it succeeds), else the
/// reason it wasn't — disabled, not enough disk headroom, another command active, one
/// already running, or nothing to page out. When commands overlap, only the last to
/// finish still sees itself as the sole active command, so only it starts one.
pub(crate) async fn spawn_page_out_on_idle(
    thresholds: Option<PageOutThresholds>,
    tenant: &TenantState,
    dispatcher: EventDispatcher,
    free_disk_bytes: Option<u64>,
    counts: &PagableNodeCounts,
    command_evictions: Option<EvictionSnapshot>,
    command_page_in: buck2_data::DicePageInKeyTypeStats,
) -> buck2_data::PageOutStarted {
    use buck2_data::PageOutStarted;

    let Some(thresholds) = thresholds else {
        return PageOutStarted::Disabled;
    };

    if PAGE_OUT_FAILED.load(Ordering::Relaxed) {
        return PageOutStarted::DisabledAfterError;
    }

    if !is_only_active_command(dispatcher.trace_id()) {
        return PageOutStarted::OtherCommandsActive;
    }

    let work = match PagingWork::on_idle(
        tenant.dice_manager.unsafe_dice().eviction_policy(),
        counts,
        should_page_out_decision(free_disk_bytes, thresholds),
        tenant.eviction_gate.idle_eviction_pending(),
    ) {
        Ok(work) => work,
        Err(reason) => return reason,
    };

    let Some(guard) = PageOutGuard::acquire() else {
        return PageOutStarted::AlreadyRunning;
    };

    // Re-check under the guard: a command that started in the window above (which
    // wouldn't have cancelled us) mustn't slip through. Also bail if there is nothing
    // to page out.
    if !is_only_active_command(dispatcher.trace_id()) {
        return PageOutStarted::OtherCommandsActive;
    }
    let Some(work) = work else {
        // Nothing to write or evict is left of an eviction during a command either.
        tenant.eviction_gate.idle_eviction_completed();
        return PageOutStarted::NothingToPageOut;
    };

    let context_dispatcher = dispatcher.clone();
    // The page-out takes the engine and not the tenant: evicting the tenant waits for
    // everything that holds it, and a page-out is too slow to stop to be waited for. An
    // evicted tenant's engine may then go with the page-out's reference, which is too much
    // to free on one of the runtime's threads.
    let dice_manager = DropOnOwnThread::new(tenant.dice_manager.dupe());
    let eviction_gate = tenant.eviction_gate.dupe();
    let generation = tenant.cancellation.observer();
    let tenant_metadata = tenant_metadata(tenant, dispatcher.daemon_id());
    tokio::spawn(with_dispatcher_async(context_dispatcher, async move {
        let _guard = guard;
        if let Err(e) = page_out_on_idle(
            dice_manager.unsafe_dice(),
            &eviction_gate,
            dispatcher,
            tenant_metadata,
            command_evictions,
            command_page_in,
            work,
            generation,
        )
        .await
        {
            soft_error_or_panic!(
                "page_out_on_idle_failed",
                e.context("Automatic page-out on idle failed")
            );
        }
    }));
    PageOutStarted::Started
}

/// Free disk space (bytes) on `buck-out` (where paged-out values are written),
/// derived from telemetry the command already collected rather than a fresh stat:
/// `total` disk (captured from `SystemInfo` at command start) minus `used` disk (from
/// the command-end `Snapshot`). `None` when either input is unavailable.
fn free_disk_space_bytes(used: Option<u64>, total: Option<u64>) -> Option<u64> {
    Some(total?.saturating_sub(used?))
}

/// The idle page-out disk gate: `None` when there is headroom (`free_disk_bytes` at or
/// above `min_free_disk_gb`), else the reason there isn't —
/// [`PageOutStarted::InsufficientDiskHeadroom`], or [`PageOutStarted::FreeDiskUnknown`]
/// when `free_disk_bytes` is `None` (total or used disk unavailable).
fn should_page_out_decision(
    free_disk_bytes: Option<u64>,
    thresholds: PageOutThresholds,
) -> Option<buck2_data::PageOutStarted> {
    let min_free_disk_bytes = thresholds
        .min_free_disk_gb
        .saturating_mul(1024 * 1024 * 1024);
    match free_disk_bytes {
        Some(free) if free >= min_free_disk_bytes => None,
        Some(free) => {
            tracing::debug!("Skipping page-out on idle: only {free} bytes of disk free");
            Some(buck2_data::PageOutStarted::InsufficientDiskHeadroom)
        }
        None => Some(buck2_data::PageOutStarted::FreeDiskUnknown),
    }
}

/// `generation` is the liveness of the tenant generation that `dice` serves. Once the
/// generation is evicted the paging is cancelled, and this returns when it has stopped.
async fn page_out_on_idle(
    dice: &Arc<Dice>,
    gate: &EvictionGate,
    dispatcher: EventDispatcher,
    tenant_metadata: [(String, String); 2],
    command_evictions: Option<EvictionSnapshot>,
    command_page_in: buck2_data::DicePageInKeyTypeStats,
    work: PagingWork,
    generation: Arc<dyn LivelinessObserverSync>,
) -> buck2_error::Result<()> {
    let evicted = generation.while_alive();
    tokio::pin!(evicted);

    // Let the residual DICE tasks from the command that triggered this page-out
    // drain first.
    tokio::select! {
        () = dice.wait_for_idle() => {}
        () = &mut evicted => return Ok(()),
    }

    // Both writing and reclaim observe cancellation if a command arrived while
    // residual work was draining. Neither step takes the command exclusivity lock.
    tracing::info!(?work, "Daemon is idle; paging DICE to reclaim memory");
    let paging = paging_measured(dice, gate, idle_page_out_cancel_check()?, &dispatcher, work);
    tokio::pin!(paging);
    let (result, mut summary) = tokio::select! {
        finished = &mut paging => finished,
        () = &mut evicted => {
            // Stopped as a starting command stops it, not dropped: the paging has to
            // drain what it queued before the storage it writes to can go away.
            cancel_active_page_out();
            paging.await
        }
    };
    if work.finishes_idle_eviction(
        dice.eviction_policy(),
        result.is_err(),
        summary.cancelled,
        dice.pagable_node_counts().await.candidates,
    ) {
        gate.idle_eviction_completed();
    }
    summary.page_out_started = Some(buck2_data::PageOutStarted::Started as i32);
    summary.metadata.extend(tenant_metadata);
    set_command_evictions(&mut summary, command_evictions);
    set_command_page_in(&mut summary, command_page_in);
    if result.is_err() {
        // Set before this function returns (dropping the single-flight guard) so a
        // `status --wait` that unblocks on guard release already sees the flag.
        PAGE_OUT_FAILED.store(true, Ordering::Relaxed);
    }
    // A "late" event on the finalized triggering command's trace: its
    // per-command channel is gone, but the dispatcher tees to the daemon
    // Scribe sink, so this still reaches `buck2_page_outs` with the command's
    // trace id. The manual command deliberately leaves that table alone.
    dispatcher.instant_event(summary);
    result.map(|_| ())
}

/// Page out, measuring memory and DataKey I/O around it.
///
/// Shared with `buck2 debug hydration page-out` so both paths report the same
/// measurements. `cancelled` both drives the page-out and fills the summary
/// field. The `Result` is for control flow; the failure is also in the
/// summary's `error`.
pub(crate) async fn page_out_measured(
    dice: &Arc<Dice>,
    gate: &EvictionGate,
    cancelled: PageOutCancel,
    dispatcher: &EventDispatcher,
) -> (buck2_error::Result<()>, buck2_data::PageOutSummary) {
    paging_measured(dice, gate, cancelled, dispatcher, PagingWork::PageOut).await
}

async fn paging_measured(
    dice: &Arc<Dice>,
    gate: &EvictionGate,
    cancelled: PageOutCancel,
    dispatcher: &EventDispatcher,
    work: PagingWork,
) -> (buck2_error::Result<()>, buck2_data::PageOutSummary) {
    let (resident_bytes_before, allocated_bytes_before, db_size_bytes_before) =
        page_out_memory_snapshot(dice);
    let io_before = dice.storage_io_metrics();
    let memory_before = dice.paging_memory_metrics();
    let nodes_before = dice.paged_out_node_total();
    let evictions_before = dice.eviction_metrics();
    let start = Instant::now();
    let result = run_paging(dice, gate, cancelled, work).await;
    let duration_ms = (Instant::now() - start).as_millis() as u64;
    let times = result.as_ref().copied().unwrap_or_default();
    let (resident_bytes_after, allocated_bytes_after, db_size_bytes_after) =
        page_out_memory_snapshot(dice);
    let starlark_serialization_state_bytes_after =
        dice.pagable_storage_context().and_then(|storage| {
            u64::try_from(starlark_serialization_state_retained_bytes(storage)).ok()
        });
    let daemon_io = dice.storage_io_metrics();
    let memory = dice.paging_memory_metrics();
    let io_delta = daemon_io
        .zip(io_before)
        .map(|(after, before)| after.since(before));
    let memory_delta = memory
        .zip(memory_before)
        .map(|(after, before)| after.since(before));
    let evictable_bytes = dice
        .pagable_storage_handle()
        .is_some()
        .then_some(dice.pagable_node_counts().await.backed_bytes);
    let evictions = dice.eviction_metrics();
    let evictions_delta = evictions
        .zip(evictions_before)
        .map(|(after, before)| after.since(before));
    let error = match &result {
        Ok(_) => None,
        Err(e) => Some(e.into()),
    };
    // Read after `run_paging` has drained the state queue, so every eviction it
    // queued has been applied. A daemon-lifetime total, so differenced like the
    // memory counters beside it.
    let paged_out_count = dice
        .paged_out_node_total()
        .zip(nodes_before)
        .map_or(0, |(after, before)| after.saturating_sub(before));
    let was_cancelled = cancelled();
    // A manual page-out is never cancelled, and so does not read the time of an idle one.
    let cancel_requested = was_cancelled
        .then(|| *PAGE_OUT_CANCEL_REQUESTED.lock())
        .flatten();
    let at_ms =
        |at: Option<Instant>| at.map(|at| at.saturating_duration_since(start).as_millis() as u64);
    let mut summary = buck2_data::PageOutSummary {
        metadata: metadata::collect(dispatcher.daemon_id()),
        command_uuid: Some(dispatcher.trace_id().to_string()),
        paged_out_count,
        duration_ms,
        cancelled: was_cancelled,
        error,
        resident_bytes_before,
        resident_bytes_after,
        allocated_bytes_before,
        allocated_bytes_after,
        db_size_bytes_before,
        db_size_bytes_after,
        starlark_serialization_state_bytes_after,
        daemon_data_keys_out: daemon_io.map(|c| c.data_keys_out),
        daemon_data_key_bytes_out: daemon_io.map(|c| c.bytes_out),
        daemon_data_keys_in: daemon_io.map(|c| c.data_keys_in),
        daemon_data_key_bytes_in: daemon_io.map(|c| c.bytes_in),
        data_keys_out: io_delta.map(|d| d.data_keys_out),
        data_key_bytes_out: io_delta.map(|d| d.bytes_out),
        data_keys_in: io_delta.map(|d| d.data_keys_in),
        data_key_bytes_in: io_delta.map(|d| d.bytes_in),
        data_keys_discarded: io_delta.map(|d| d.data_keys_discarded),
        daemon_memory_offloaded_bytes: memory.map(|m| m.bytes_offloaded),
        daemon_memory_restored_bytes: memory.map(|m| m.bytes_restored),
        memory_offloaded_bytes: memory_delta.map(|d| d.bytes_offloaded),
        memory_restored_bytes: memory_delta.map(|d| d.bytes_restored),
        daemon_arc_cache_entries: dice
            .pagable_storage_handle()
            .map(|h| h.arc_cache_entries() as u64),
        evicted_count: evictions_delta.map(|d| d.values_evicted),
        evicted_bytes: evictions_delta.and_then(|d| d.bytes_evicted),
        daemon_evictions: evictions.map(|e| e.evictions),
        daemon_evicted_count: evictions.map(|e| e.values_evicted),
        daemon_evicted_bytes: evictions.and_then(|e| e.bytes_evicted),
        evictable_bytes,
        page_out_started: None,
        command_evictions: None,
        command_evicted_count: None,
        command_evicted_bytes: None,
        command_page_in_count: None,
        command_page_in_fetch_us: None,
        command_page_in_deser_us: None,
        command_page_in_restored_bytes: None,
        daemon_first_evicted_count: evictions.map(|e| e.values_first_evicted),
        daemon_first_evicted_bytes: evictions.and_then(|e| e.bytes_first_evicted),
        daemon_idle_evicted_count: None,
        daemon_idle_evicted_bytes: None,
        daemon_idle_eviction_resident_bytes_freed: None,
        daemon_idle_eviction_allocated_bytes_freed: None,
        cancel_requested_at_ms: at_ms(cancel_requested),
        writing_started_at_ms: at_ms(times.writing_started),
        workers_stopped_at_ms: at_ms(times.workers_stopped),
        evictor_stopped_at_ms: at_ms(times.evictor_stopped),
        rows_dropped_at_ms: at_ms(times.rows_dropped),
        cancel_committed_at_ms: at_ms(times.cancel_committed),
        rows_flushed_at_ms: at_ms(times.rows_flushed),
        values_committed_at_ms: at_ms(times.values_committed),
        arcs_dropped_at_ms: at_ms(times.arcs_dropped),
        storage_finished_at_ms: at_ms(times.finished),
    };
    set_idle_evictions(&mut summary, gate.idle_evictions());
    (result.map(|_| ()), summary)
}

/// The `buck2_page_outs` row for a command that evicted backed values or paged values in but
/// started no idle page-out, so that its evictions and page-ins reach the table.
/// `page_out_started` says why no page-out ran. Of the page-out fields, only the process's
/// memory at the end of the command is set, as on a page-out's row, where it is the memory
/// before the page-out.
fn command_only_page_out_summary(
    tenant: &TenantState,
    dispatcher: &EventDispatcher,
    page_out_started: buck2_data::PageOutStarted,
    command_evictions: Option<EvictionSnapshot>,
    command_page_in: buck2_data::DicePageInKeyTypeStats,
    evictable_bytes: u64,
) -> buck2_data::PageOutSummary {
    let daemon = tenant.dice_manager.unsafe_dice().eviction_metrics();
    let (resident_bytes_before, allocated_bytes_before) = process_memory_snapshot();
    let mut metadata = metadata::collect(dispatcher.daemon_id());
    metadata.extend(tenant_metadata(tenant, dispatcher.daemon_id()));
    let mut summary = buck2_data::PageOutSummary {
        metadata,
        command_uuid: Some(dispatcher.trace_id().to_string()),
        resident_bytes_before,
        allocated_bytes_before,
        daemon_evictions: daemon.map(|e| e.evictions),
        daemon_evicted_count: daemon.map(|e| e.values_evicted),
        daemon_evicted_bytes: daemon.and_then(|e| e.bytes_evicted),
        daemon_first_evicted_count: daemon.map(|e| e.values_first_evicted),
        daemon_first_evicted_bytes: daemon.and_then(|e| e.bytes_first_evicted),
        evictable_bytes: Some(evictable_bytes),
        page_out_started: Some(page_out_started as i32),
        ..Default::default()
    };
    set_command_evictions(&mut summary, command_evictions);
    set_command_page_in(&mut summary, command_page_in);
    set_idle_evictions(&mut summary, tenant.eviction_gate.idle_evictions());
    summary
}

/// The metadata that says which tenant generation of the daemon a `PageOutSummary` is about,
/// under the names it has in a command's metadata. A daemon whose tenants do not share an
/// engine keeps the paging and eviction totals of each generation apart.
fn tenant_metadata(tenant: &TenantState, daemon_id: &DaemonId) -> [(String, String); 2] {
    let tenant_id = tenant.generation.key().telemetry_id();
    [
        (
            "tenant_instance_id".to_owned(),
            tenant_instance_id(
                &daemon_id.to_string(),
                &tenant_id,
                tenant.generation.number(),
            ),
        ),
        ("tenant_id".to_owned(), tenant_id),
    ]
}

fn set_command_evictions(
    summary: &mut buck2_data::PageOutSummary,
    command_evictions: Option<EvictionSnapshot>,
) {
    summary.command_evictions = command_evictions.map(|e| e.evictions);
    summary.command_evicted_count = command_evictions.map(|e| e.values_evicted);
    summary.command_evicted_bytes = command_evictions.and_then(|e| e.bytes_evicted);
}

fn set_idle_evictions(summary: &mut buck2_data::PageOutSummary, idle: Option<IdleEvictions>) {
    summary.daemon_idle_evicted_count = idle.map(|e| e.values_evicted);
    summary.daemon_idle_evicted_bytes = idle.and_then(|e| e.bytes_evicted);
    summary.daemon_idle_eviction_resident_bytes_freed = idle.and_then(|e| e.resident_bytes_freed);
    summary.daemon_idle_eviction_allocated_bytes_freed = idle.and_then(|e| e.allocated_bytes_freed);
}

fn set_command_page_in(
    summary: &mut buck2_data::PageOutSummary,
    command_page_in: buck2_data::DicePageInKeyTypeStats,
) {
    summary.command_page_in_count = Some(command_page_in.count);
    summary.command_page_in_fetch_us = Some(command_page_in.fetch_us);
    summary.command_page_in_deser_us = Some(command_page_in.deser_us);
    summary.command_page_in_restored_bytes = Some(command_page_in.restored_bytes);
}

/// Limits an engine's memory-pressure evictions to one per command. While a command runs, an onset
/// evicts only if no eviction has run since the most recent command started. With no command
/// running, every onset evicts.
#[derive(Default)]
pub(crate) struct EvictionGate {
    state: Mutex<EvictionGateState>,
}

#[derive(Default)]
struct EvictionGateState {
    active_commands: usize,
    evicted_since_command_start: bool,
    /// The dep-file caches of the tenants on the engine. Whatever evicts the engine's values
    /// goes over all of them, since it evicts the values of every tenant. With
    /// `buck2.share_dice` that is several tenants, each with a cache of its own.
    dep_files: Vec<Weak<dyn DepFileCache>>,
    /// What the engine's evictions freed while the daemon was idle; `None` until one ran.
    idle_evictions: Option<IdleEvictions>,
    /// See [`EvictionGate::idle_eviction_pending`].
    idle_eviction_pending: bool,
}

/// What evictions freed while the daemon was idle (see [`daemon_is_idle`]), when the change in
/// the process's memory across an eviction is the eviction's doing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct IdleEvictions {
    /// Backed values of the graph they dropped.
    values_evicted: u64,
    /// The memory dropping those freed as DICE measures it (see
    /// [`EvictionSnapshot::bytes_evicted`]). `None` if it was never measured.
    bytes_evicted: Option<i64>,
    /// How far the process's resident memory fell across them, dep-file entries included;
    /// negative if it grew. `None` if it was never measured.
    resident_bytes_freed: Option<i64>,
    /// The same for its allocated memory.
    allocated_bytes_freed: Option<i64>,
}

impl IdleEvictions {
    fn add(&mut self, eviction: IdleEvictions) {
        fn add_measured(total: &mut Option<i64>, measured: Option<i64>) {
            if let Some(measured) = measured {
                *total = Some(total.unwrap_or(0) + measured);
            }
        }

        self.values_evicted += eviction.values_evicted;
        add_measured(&mut self.bytes_evicted, eviction.bytes_evicted);
        add_measured(
            &mut self.resident_bytes_freed,
            eviction.resident_bytes_freed,
        );
        add_measured(
            &mut self.allocated_bytes_freed,
            eviction.allocated_bytes_freed,
        );
    }
}

/// How far a reading of the process's memory fell between `before` and `after`.
fn bytes_freed(before: Option<u64>, after: Option<u64>) -> Option<i64> {
    Some(before? as i64 - after? as i64)
}

/// Whether nothing but an eviction is moving the daemon's memory: no command is active and
/// no page-out is running.
fn daemon_is_idle() -> bool {
    active_commands().is_empty() && !page_out_in_progress()
}

impl EvictionGate {
    /// Registers a running command until the returned guard is dropped, and allows one more
    /// eviction.
    pub(crate) fn command_started(self: &Arc<Self>) -> EvictionGateCommand {
        let mut state = self.state.lock();
        state.active_commands += 1;
        state.evicted_since_command_start = false;
        EvictionGateCommand(self.dupe())
    }

    /// Whether an onset of memory pressure should evict now. Claims the running commands'
    /// eviction when it says yes.
    fn try_evict(&self) -> bool {
        let mut state = self.state.lock();
        if state.active_commands > 0 && state.evicted_since_command_start {
            return false;
        }
        state.evicted_since_command_start = true;
        true
    }

    /// Has the engine's evictions go over `dep_files` as well, for as long as the cache lives.
    pub(crate) fn add_dep_files(&self, dep_files: &Arc<dyn DepFileCache>) {
        let mut state = self.state.lock();
        state.dep_files.retain(|cache| cache.strong_count() != 0);
        state.dep_files.push(Arc::downgrade(dep_files));
    }

    /// Backed values were evicted while a command ran.
    fn evicted_in_command(&self) {
        self.state.lock().idle_eviction_pending = true;
    }

    /// Whether backed values have been evicted while a command ran, and no idle page-out and
    /// eviction has run to its end since. Such an eviction leaves in memory what its command
    /// used and computed, for the idle work to evict.
    fn idle_eviction_pending(&self) -> bool {
        self.state.lock().idle_eviction_pending
    }

    fn idle_eviction_completed(&self) {
        self.state.lock().idle_eviction_pending = false;
    }

    fn record_idle_eviction(&self, eviction: IdleEvictions) {
        let mut state = self.state.lock();
        state.idle_evictions.get_or_insert_default().add(eviction);
    }

    fn idle_evictions(&self) -> Option<IdleEvictions> {
        self.state.lock().idle_evictions
    }

    /// The dep-file caches of the tenants on the engine that are still alive.
    fn dep_files(&self) -> Vec<Arc<dyn DepFileCache>> {
        let state = self.state.lock();
        state.dep_files.iter().filter_map(Weak::upgrade).collect()
    }

    /// Evicts what can be got back from disk besides the graph's values: what every tenant's
    /// dep-file cache can (see [`DepFileCache::evict`]), and the bytes of the deferred writes a
    /// page-out has put in packs (see [`BlobStore::evict_backed_deferred_writes`]). Those are the
    /// process's, so any engine's eviction drops all of them.
    fn evict_off_graph(&self) -> OffGraphEvictions {
        // Not under the lock, which a starting command takes: an eviction goes over a whole cache.
        let dep_file_entries = self.dep_files().iter().map(|cache| cache.evict()).sum();
        let (deferred_writes, bytes) = BlobStore::global().evict_backed_deferred_writes();
        if deferred_writes > 0 {
            tracing::info!("Evicted {deferred_writes} deferred writes ({bytes} compressed bytes)");
        }
        OffGraphEvictions {
            dep_file_entries,
            deferred_writes,
        }
    }

    /// What every tenant's dep-file cache has for a page-out to `storage` to write (see
    /// [`DepFileCache::entries_to_page_out`]).
    fn dep_file_entries_to_page_out(
        &self,
        storage: &PagableStorageHandle,
    ) -> Vec<Box<dyn PageOutRoot>> {
        let caches = self.dep_files();
        let roots = caches
            .iter()
            .flat_map(|cache| cache.entries_to_page_out(storage));
        roots.collect()
    }
}

/// What [`EvictionGate::evict_off_graph`] took out of memory.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct OffGraphEvictions {
    dep_file_entries: u64,
    deferred_writes: u64,
}

/// A running command, registered with an [`EvictionGate`].
pub(crate) struct EvictionGateCommand(Arc<EvictionGate>);

impl Drop for EvictionGateCommand {
    fn drop(&mut self) {
        self.0.state.lock().active_commands -= 1;
    }
}

/// Applies the engine's configured eviction policy at each memory-pressure onset, subject to
/// [`EvictionGate`]. An idle engine can evict again on a later onset; active commands allow only
/// one sweep since the most recent command started. Ends with the engine or the tracker.
pub(crate) fn spawn_evict_on_memory_pressure(
    dice: Weak<Dice>,
    gate: Arc<EvictionGate>,
    mut pressure: watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        while pressure.changed().await.is_ok() {
            if !*pressure.borrow_and_update() {
                continue;
            }
            let Some(dice) = dice.upgrade() else {
                return;
            };
            evict_at_memory_pressure_onset(&dice, &gate).await;
        }
    });
}

/// What an onset of memory pressure does to an engine, unless `gate` says the running commands
/// have had their eviction.
///
/// Where the policy has the onset evict backed values of the graph, it also evicts what the
/// dep-file caches of the engine's tenants can get back from disk, and the deferred writes in
/// packs: all of it, also under the `lru` strategy, which keeps the graph's recently used values.
/// Not under a policy that evicts at idle.
pub(crate) async fn evict_at_memory_pressure_onset(dice: &Arc<Dice>, gate: &EvictionGate) {
    if !gate.try_evict() {
        tracing::debug!("Skipping eviction: this command has already evicted once");
        return;
    }
    let evicts_off_graph = dice
        .eviction_policy()
        .is_some_and(EvictionPolicy::evicts_on_memory_pressure);
    measure_eviction(dice, gate, async {
        let dep_file_entries = if evicts_off_graph {
            gate.evict_off_graph().dep_file_entries
        } else {
            0
        };
        (
            dice.evict_backed_on_memory_pressure().await,
            dep_file_entries,
        )
    })
    .await;
}

/// Evicts an engine's backed values, what the dep-file caches of its tenants can get back from
/// disk and the deferred writes in packs, and returns the freed memory to the OS, logging what it
/// moved. `gate` is the engine's. Returns how many values were evicted, and how many dep-file
/// entries.
pub(crate) async fn evict_backed_measured(dice: &Arc<Dice>, gate: &EvictionGate) -> (u64, u64) {
    measure_eviction(dice, gate, async {
        let dep_file_entries = gate.evict_off_graph().dep_file_entries;
        (dice.evict_backed().await, dep_file_entries)
    })
    .await
}

/// As [`evict_backed_measured`], evicting of the graph's backed values the cold ones.
pub(crate) async fn evict_lru_measured(
    dice: &Arc<Dice>,
    gate: &EvictionGate,
) -> buck2_error::Result<(u64, u64)> {
    if !dice
        .eviction_policy()
        .is_some_and(|policy| policy.strategy() == EvictionStrategy::Lru)
    {
        return Err(buck2_error::buck2_error!(
            ErrorTag::Input,
            "LRU eviction requires access tracking. Enable \
             hydration.eviction_policy=on_idle_lru or on_memory_pressure_lru \
             before building the graph."
        ));
    }
    Ok(measure_eviction(dice, gate, async {
        let dep_file_entries = gate.evict_off_graph().dep_file_entries;
        (
            dice.reclaim(ReclaimOptions::default(), || false).await,
            dep_file_entries,
        )
    })
    .await)
}

/// Where the engine is set to compact what it retains (`hydration.compact_retained_memory`),
/// releases what is held outside the graph for the values an eviction dropped. For after the
/// eviction, and before the purge that follows it.
async fn compact_after_eviction(dice: &Dice, cancelled: PageOutCancel) {
    if !dice.compacts_retained_memory() {
        return;
    }
    // The interner of action directories keeps the allocation of every directory that its
    // containment cache names, and its map keeps the capacity it grew to.
    buck2_execute::directory::INTERNER.shrink_to_fit();
    // The interner of file digests keeps an entry for every digest a row on disk holds, where
    // the computation first to construct the digest allocated it.
    let start = Instant::now();
    let moved = tokio::task::spawn_blocking(move || {
        let _no_thread_cache = memory::ThreadCacheDisabled::enter();
        file_digest_interner().reallocate_paged(cancelled)
    })
    .await;
    match moved {
        Ok(moved) => tracing::info!(
            reallocate_us = (Instant::now() - start).as_micros() as u64,
            "Reallocated {moved} file digest entries",
        ),
        Err(e) => tracing::warn!("Reallocating file digest entries did not complete: {e}"),
    }
}

/// Runs `eviction`, which evicts dep-file entries and then backed values of the graph and
/// returns how many values and how many entries, and then returns the memory both freed to
/// the OS. Logs the process's memory before all of it and after, and adds the change to
/// `gate`'s [`IdleEvictions`] if the daemon was idle throughout.
async fn measure_eviction(
    dice: &Arc<Dice>,
    gate: &EvictionGate,
    eviction: impl Future<Output = (u64, u64)>,
) -> (u64, u64) {
    let idle_before = daemon_is_idle();
    let evictions_before = dice.eviction_metrics();
    let (resident_before, allocated_before, _) = page_out_memory_snapshot(dice);
    let start = Instant::now();
    let (evicted, dep_file_entries) = eviction.await;
    // Not where nothing was dropped, as at an onset of memory pressure before any page-out:
    // there is nothing to release, and compacting would only cost the build what the
    // interners remember.
    if evicted > 0 || dep_file_entries > 0 {
        compact_after_eviction(dice, || false).await;
    }
    let eviction_us = (Instant::now() - start).as_micros() as u64;
    let purge_start = Instant::now();
    if let Err(e) = memory::purge_jemalloc() {
        soft_error_or_panic!("jemalloc_purge_failed", e);
    }
    let purge_us = (Instant::now() - purge_start).as_micros() as u64;
    let (resident_after, allocated_after, _) = page_out_memory_snapshot(dice);
    // A command that came and went meanwhile is missed; an eviction is short.
    if idle_before && daemon_is_idle() {
        let evictions = dice
            .eviction_metrics()
            .zip(evictions_before)
            .map(|(after, before)| after.since(before));
        gate.record_idle_eviction(IdleEvictions {
            values_evicted: evicted,
            bytes_evicted: evictions.and_then(|e| e.bytes_evicted),
            resident_bytes_freed: bytes_freed(resident_before, resident_after),
            allocated_bytes_freed: bytes_freed(allocated_before, allocated_after),
        });
    }
    tracing::info!(
        eviction_us,
        purge_us,
        "Evicted {evicted} backed DICE values and {dep_file_entries} dep-file entries in {:?}; \
         RSS {resident_before:?} -> {resident_after:?} bytes, \
         allocated {allocated_before:?} -> {allocated_after:?} bytes",
        start.elapsed(),
    );
    (evicted, dep_file_entries)
}

/// `(resident RSS, jemalloc allocated)` in bytes, each `None` when unavailable: no RSS on this
/// platform, or not built with jemalloc. Reads `/proc`, so it is never called on the hot path.
fn process_memory_snapshot() -> (Option<u64>, Option<u64>) {
    let resident = process_stats().rss_bytes;
    let allocated = get_allocator_stats().ok().and_then(|s| s.bytes_allocated);
    (resident, allocated)
}

/// [`process_memory_snapshot`] and the pagable DB's on-disk size in bytes, `None` when no
/// pagable storage is configured. Reads the store directory as well, so it is only called
/// around a page-out.
fn page_out_memory_snapshot(dice: &Arc<Dice>) -> (Option<u64>, Option<u64>, Option<u64>) {
    let (resident, allocated) = process_memory_snapshot();
    // A measurement error here is surfaced via the command-end `PagingSummary`; for
    // these before/after metrics just use the size when available.
    let db_size = dice.paging_db_size_bytes().and_then(|r| r.ok());
    (resident, allocated, db_size)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Instant;

    use buck2_data::PageOutStarted;
    use buck2_hash::IntentionallyStdHashMap;
    use dice::EvictionPolicy;
    use dice::EvictionStrategy;
    use dice::PagableNodeCounts;

    use super::EvictionGate;
    use super::IdleEvictions;
    use super::PAGE_OUT_CANCEL_REQUESTED;
    use super::PageOutGuard;
    use super::PageOutThresholds;
    use super::PagingWork;
    use super::bytes_freed;
    use super::cancel_active_page_out;
    use super::compute_page_in_delta;
    use super::page_in_total;
    use super::page_out_cancelled;
    use super::page_out_in_progress;
    use super::set_idle_evictions;
    use super::should_page_out_decision;

    const GIB: u64 = 1024 * 1024 * 1024;

    #[test]
    fn idle_paging_evicts_dep_files_where_it_evicts_backed_values() {
        let on_idle = EvictionPolicy::OnIdle;
        let on_memory_pressure = EvictionPolicy::OnMemoryPressure;
        let works = [
            PagingWork::PageOut,
            PagingWork::Reclaim,
            PagingWork::PageOutAndReclaim,
        ];
        for (policy, evicting) in [
            (Some(on_idle(EvictionStrategy::Default)), &works[..]),
            // A page-out alone leaves what it wrote resident.
            (Some(on_idle(EvictionStrategy::Lru)), &works[1..]),
            (
                Some(on_memory_pressure(EvictionStrategy::Default)),
                &works[1..],
            ),
            (Some(on_memory_pressure(EvictionStrategy::Lru)), &works[1..]),
            // No pagable storage, and so no policy.
            (None, &[][..]),
        ] {
            for work in works {
                assert_eq!(
                    work.evicts(policy),
                    evicting.contains(&work),
                    "{work:?} under {policy:?}"
                );
            }
        }
    }

    #[test]
    fn failed_page_out_acquire_preserves_active_guard() {
        let guard = PageOutGuard::acquire().expect("initial page-out should acquire the guard");
        for cancelled in [false, true] {
            if cancelled {
                let before = Instant::now();
                cancel_active_page_out();
                let requested = *PAGE_OUT_CANCEL_REQUESTED.lock();
                assert!(requested.is_some_and(|requested| requested >= before));
            }
            for _ in 0..2 {
                assert!(PageOutGuard::acquire().is_none());
                assert!(page_out_in_progress());
                assert_eq!(page_out_cancelled(), cancelled);
            }
        }

        drop(guard);
        assert!(!page_out_in_progress());
        let requested = *PAGE_OUT_CANCEL_REQUESTED.lock();
        cancel_active_page_out();
        assert_eq!(
            *PAGE_OUT_CANCEL_REQUESTED.lock(),
            requested,
            "no page-out is running, so none was asked to stop"
        );

        let next = PageOutGuard::acquire().expect("guard should be released after page-out");
        assert!(!page_out_cancelled());
        drop(next);
        assert!(!page_out_in_progress());
    }

    #[test]
    fn idle_evictions_add_up_what_was_measured() {
        let gate = EvictionGate::default();
        assert_eq!(gate.idle_evictions(), None, "none has run");

        gate.record_idle_eviction(IdleEvictions {
            values_evicted: 10,
            bytes_evicted: Some(4000),
            resident_bytes_freed: bytes_freed(Some(9000), Some(6000)),
            allocated_bytes_freed: None,
        });
        gate.record_idle_eviction(IdleEvictions {
            values_evicted: 5,
            bytes_evicted: None,
            resident_bytes_freed: bytes_freed(Some(6000), Some(6500)),
            allocated_bytes_freed: bytes_freed(Some(5000), Some(4200)),
        });

        let idle = gate.idle_evictions();
        assert_eq!(
            idle,
            Some(IdleEvictions {
                values_evicted: 15,
                // An eviction without a reading leaves the total of the others.
                bytes_evicted: Some(4000),
                // 3000 freed, then the process grew by 500.
                resident_bytes_freed: Some(2500),
                allocated_bytes_freed: Some(800),
            })
        );
        assert_eq!(bytes_freed(None, Some(1)), None);
        assert_eq!(bytes_freed(Some(1), None), None);

        let mut summary = buck2_data::PageOutSummary::default();
        set_idle_evictions(&mut summary, idle);
        assert_eq!(summary.daemon_idle_evicted_count, Some(15));
        assert_eq!(summary.daemon_idle_evicted_bytes, Some(4000));
        assert_eq!(
            summary.daemon_idle_eviction_resident_bytes_freed,
            Some(2500)
        );
        assert_eq!(
            summary.daemon_idle_eviction_allocated_bytes_freed,
            Some(800)
        );

        let mut summary = buck2_data::PageOutSummary::default();
        set_idle_evictions(&mut summary, None);
        assert_eq!(summary.daemon_idle_evicted_count, None);
        assert_eq!(summary.daemon_idle_eviction_resident_bytes_freed, None);
    }

    #[test]
    fn eviction_gate_allows_one_eviction_per_command() {
        let gate = Arc::new(EvictionGate::default());
        assert!(
            gate.try_evict(),
            "with no command running, every onset evicts"
        );
        assert!(
            gate.try_evict(),
            "with no command running, every onset evicts"
        );

        let first = gate.command_started();
        assert!(gate.try_evict(), "a running command gets one eviction");
        assert!(!gate.try_evict(), "and only one");

        let second = gate.command_started();
        assert!(gate.try_evict(), "a command starting allows one more");
        assert!(!gate.try_evict());

        drop(second);
        assert!(
            !gate.try_evict(),
            "a command finishing does not reset the running one's allowance"
        );
        drop(first);
        assert!(
            gate.try_evict(),
            "with no command running, every onset evicts"
        );
    }

    #[test]
    fn delta_subtracts_baseline_and_drops_unchanged() {
        let stat =
            |count, fetch_us, deser_us, bytes, restored_bytes| buck2_data::DicePageInKeyTypeStats {
                count,
                fetch_us,
                deser_us,
                bytes,
                restored_bytes,
            };

        // Baseline cumulatives include page-ins from earlier commands on this
        // daemon, so they must be subtracted out.
        let mut baseline = IntentionallyStdHashMap::default();
        baseline.insert("A".to_owned(), stat(10, 100, 200, 1000, 10000));
        baseline.insert("C".to_owned(), stat(5, 50, 50, 500, 5000));

        let mut current = IntentionallyStdHashMap::default();
        current.insert("A".to_owned(), stat(12, 130, 260, 1300, 13000)); // +2 this command
        current.insert("B".to_owned(), stat(3, 30, 60, 300, 3000)); // new key type, baseline 0
        current.insert("C".to_owned(), stat(5, 50, 50, 500, 5000)); // unchanged -> omitted

        let delta = compute_page_in_delta(&baseline, &current);

        assert_eq!(
            delta.len(),
            2,
            "only key types with page-ins during the command are kept"
        );
        assert_eq!(page_in_total(&delta), stat(5, 60, 120, 600, 6000));
        let a = delta.get("A").expect("A had new page-ins");
        assert_eq!(
            (a.count, a.fetch_us, a.deser_us, a.bytes, a.restored_bytes),
            (2, 30, 60, 300, 3000)
        );
        let b = delta.get("B").expect("B is new this command (baseline 0)");
        assert_eq!(
            (b.count, b.fetch_us, b.deser_us, b.bytes, b.restored_bytes),
            (3, 30, 60, 300, 3000)
        );
        assert!(
            !delta.contains_key("C"),
            "a key type with no new page-ins is omitted"
        );
    }

    #[test]
    fn idle_lru_can_reclaim_existing_backing_without_writes() {
        let counts = PagableNodeCounts {
            backed: 3,
            candidates: 0,
            resident: 3,
            paged_out: 0,
            backed_bytes: 0,
        };
        let idle_lru = Some(EvictionPolicy::OnIdle(EvictionStrategy::Lru));
        for blocked in [
            None,
            Some(PageOutStarted::InsufficientDiskHeadroom),
            Some(PageOutStarted::FreeDiskUnknown),
        ] {
            assert_eq!(
                PagingWork::on_idle(idle_lru, &counts, blocked, false),
                Ok(Some(PagingWork::Reclaim))
            );
            for policy in [
                EvictionPolicy::OnIdle(EvictionStrategy::Default),
                EvictionPolicy::OnMemoryPressure(EvictionStrategy::Default),
                EvictionPolicy::OnMemoryPressure(EvictionStrategy::Lru),
            ] {
                assert_eq!(
                    PagingWork::on_idle(Some(policy), &counts, blocked, false),
                    blocked.map_or(Ok(None), Err)
                );
            }
        }
        let counts = PagableNodeCounts {
            candidates: 1,
            ..counts
        };
        assert_eq!(
            PagingWork::on_idle(idle_lru, &counts, None, false),
            Ok(Some(PagingWork::PageOutAndReclaim))
        );
        assert_eq!(
            PagingWork::on_idle(Some(EvictionPolicy::default()), &counts, None, false),
            Ok(Some(PagingWork::PageOut))
        );
        let counts = PagableNodeCounts {
            backed: 0,
            ..counts
        };
        assert_eq!(
            PagingWork::on_idle(
                idle_lru,
                &counts,
                Some(PageOutStarted::InsufficientDiskHeadroom),
                false,
            ),
            Err(PageOutStarted::InsufficientDiskHeadroom)
        );
    }

    #[test]
    fn memory_pressure_policy_evicts_at_idle_while_an_idle_eviction_is_pending() {
        let blocked = Some(PageOutStarted::InsufficientDiskHeadroom);
        let counts = PagableNodeCounts {
            backed: 3,
            candidates: 1,
            resident: 4,
            paged_out: 0,
            backed_bytes: 0,
        };
        for strategy in [EvictionStrategy::Default, EvictionStrategy::Lru] {
            let policy = Some(EvictionPolicy::OnMemoryPressure(strategy));
            assert_eq!(
                PagingWork::on_idle(policy, &counts, None, true),
                Ok(Some(PagingWork::PageOutAndReclaim))
            );
            // What is backed can be evicted without the write.
            assert_eq!(
                PagingWork::on_idle(policy, &counts, blocked, true),
                Ok(Some(PagingWork::Reclaim))
            );
            assert_eq!(
                PagingWork::on_idle(policy, &counts, None, false),
                Ok(Some(PagingWork::PageOut))
            );
            let nothing_backed = PagableNodeCounts {
                backed: 0,
                candidates: 0,
                ..counts
            };
            assert_eq!(
                PagingWork::on_idle(policy, &nothing_backed, None, true),
                Ok(None)
            );
        }
        // A policy that evicts at idle does so whatever commands saw.
        assert_eq!(
            PagingWork::on_idle(
                Some(EvictionPolicy::OnIdle(EvictionStrategy::Default)),
                &counts,
                None,
                true,
            ),
            Ok(Some(PagingWork::PageOut))
        );
    }

    #[test]
    fn idle_eviction_stays_pending_until_idle_work_writes_and_evicts_everything() {
        let gate = Arc::new(EvictionGate::default());
        assert!(!gate.idle_eviction_pending());
        gate.evicted_in_command();
        // Not for one command only: the command that cancels the idle work is another.
        let _later_command = gate.command_started();
        assert!(gate.idle_eviction_pending());

        let policy = Some(EvictionPolicy::OnMemoryPressure(EvictionStrategy::Default));
        let finishes = |work: PagingWork, failed, cancelled, candidates_left| {
            work.finishes_idle_eviction(policy, failed, cancelled, candidates_left)
        };
        for work in [PagingWork::Reclaim, PagingWork::PageOutAndReclaim] {
            assert!(!finishes(work, true, false, 0), "{work:?} failed");
            assert!(!finishes(work, false, true, 0), "{work:?} was cancelled");
            // Without disk headroom to write them.
            assert!(!finishes(work, false, false, 1), "{work:?} left candidates");
            assert!(finishes(work, false, false, 0), "{work:?}");
        }
        // A page-out alone evicts nothing under this policy.
        assert!(!finishes(PagingWork::PageOut, false, false, 0));

        gate.idle_eviction_completed();
        assert!(!gate.idle_eviction_pending());
    }

    #[test]
    fn pages_out_only_with_disk_headroom() {
        let thresholds = PageOutThresholds {
            min_free_disk_gb: 20,
        };
        assert_eq!(should_page_out_decision(Some(50 * GIB), thresholds), None);
        // threshold is inclusive
        assert_eq!(should_page_out_decision(Some(20 * GIB), thresholds), None);
        assert_eq!(
            should_page_out_decision(Some(19 * GIB), thresholds),
            Some(buck2_data::PageOutStarted::InsufficientDiskHeadroom)
        );
        // Free disk couldn't be determined.
        assert_eq!(
            should_page_out_decision(None, thresholds),
            Some(buck2_data::PageOutStarted::FreeDiskUnknown)
        );
    }

    #[test]
    fn min_free_disk_gb_saturates() {
        // A huge GiB threshold saturates rather than overflowing; nothing meets it.
        let thresholds = PageOutThresholds {
            min_free_disk_gb: u64::MAX,
        };
        assert_eq!(
            should_page_out_decision(Some(u64::MAX - 1), thresholds),
            Some(buck2_data::PageOutStarted::InsufficientDiskHeadroom)
        );
    }
}
