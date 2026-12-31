/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! Trace + graph emission from a [`Scan`] — the output half of the
//! converter port.  Every record shape, gating rule and refusal here
//! mirrors `trace-buck.py` (spec archived at
//! `trace-runs/ingest-2026-09-05/recon/spec-converter.md`) so the
//! emitted rows read through `parse.rs`/`graph.rs` exactly the way
//! converter output always has.  Where the two differ: the trace
//! array is closed (valid JSON; the readers accept both), graph rows
//! as text use compact separators, and per-record key order is
//! alphabetical — all shapes the readers are order- and
//! whitespace-insensitive to.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::io::Write as _;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use buck2_data::local_command::EnvironmentRule;
use fxhash::FxHashMap;
use fxhash::FxHashSet;
use serde_json::Value;
use serde_json::json;

use crate::activity::MAX_ACTIVITY_SPANS;
use crate::graph::UnwrittenRows;
use crate::ingest::guard;
use crate::ingest::guard::RowGuard;
use crate::ingest::scan::ActionRec;
use crate::ingest::scan::AliasDef;
use crate::ingest::scan::Scan;
use crate::ingest::scan::StageDetails;
use crate::ingest::scan::StageRec;
use crate::ingest::scan::StructureDef;
use crate::ingest::scan::TsetDef;
use crate::ingest::testrun::Case;
use crate::ingest::testrun::TestRec;
use crate::ingest::testrun::Tests;
use crate::ingest::testrun::What;
use crate::ingest::testrun::status_name;
use crate::ingest::unwritten::InMemory;
use crate::ingest::unwritten::Want;
use crate::types::CaptureState;
use crate::types::Finality;
use crate::types::Outcome;

/// What one emission produced, for the CLI to print: the same status
/// lines the converter printed, plus any warnings (stderr material).
pub struct EmitSummary {
    pub status_lines: Vec<String>,
    pub warnings: Vec<String>,
    pub n_events: usize,
    pub n_cache_hits: usize,
    pub lanes: usize,
    pub outcome: Outcome,
    pub dep_capture: CaptureState,
    /// Whether the graph's rows were worked out by a thread of their own, beside the rows
    /// of the trace.
    #[cfg(test)]
    pub(crate) graph_beside: bool,
}

const PID: i64 = 1;

fn exec_kind_name(kind: i32) -> String {
    match kind {
        1 => "local",
        2 => "remote",
        3 => "action_cache",
        4 => "simple",
        5 => "deferred_dep",
        6 => "deferred",
        7 => "local_dep_file",
        8 => "local_worker",
        9 => "remote_dep_file_cache",
        10 => "local_action_cache",
        11 => "remote_worker",
        12 => "remote_served_from_cache",
        13 => "remote_deduplicated",
        n => return format!("kind_{n}"),
    }
    .to_owned()
}

const CACHE_KINDS: [i32; 5] = [3, 7, 9, 10, 12];

fn action_kind_name(kind: i32) -> std::borrow::Cow<'static, str> {
    use std::borrow::Cow;
    Cow::Borrowed(match kind {
        0 => "",
        1 => "Copy",
        2 => "DownloadFile",
        3 => "Run",
        4 => "SymlinkedDir",
        5 => "Write",
        6 => "WriteMacrosToFile",
        7 => "CasArtifact",
        n => return Cow::Owned(format!("kind_{n}")),
    })
}

/// Sum of normally completed stages with a given name; `None` when no
/// stage matched (a matched sum of 0 is meaningful and distinct). Cancelled
/// intervals are retained separately, not passed off as completion totals.
fn stage_us(stages: &[StageRec], names: &[&str]) -> Option<i64> {
    let mut sum: i64 = 0;
    let mut seen = false;
    for s in stages {
        if names.contains(&s.name) && !s.cancelled && s.dur >= 0 {
            sum = sum.saturating_add(s.dur);
            seen = true;
        }
    }
    seen.then_some(sum)
}

/// Recorded client-clock spans, not worker timing or an additive stage
/// budget. Keep overlaps, zero durations and offsets outside the enclosing
/// action intact; consumers can clip for display without changing evidence.
/// The compact tuple is (name, offset_us, duration_us, cancelled). An empty
/// versioned array distinguishes a new capture with no closed observations
/// from an older conversion that did not export activity at all.
/// `rejected`, when present, counts invalid/unrepresentable StageRec entries,
/// and those after the first [`MAX_ACTIVITY_SPANS`], which the list does not have. It
/// does not count open spans: only recorded normal or cancellation ends reach this list.
fn action_activity(stages: &[StageRec], start: i64) -> Value {
    let mut spans = Vec::with_capacity(stages.len());
    let mut rejected = 0usize;
    for s in stages {
        let interval = (|| {
            if s.dur < 0 {
                return None;
            }
            let offset = s.ts.checked_sub(start)?;
            // Both the recorded and relative end must remain representable.
            // Do not saturate an invalid record into plausible activity.
            s.ts.checked_add(s.dur)?;
            offset.checked_add(s.dur)?;
            Some((s.name, offset, s.dur, s.cancelled))
        })();
        if let Some(span) = interval {
            spans.push(span);
        } else {
            rejected += 1;
        }
    }
    spans.sort_unstable_by_key(|&(name, offset, dur, cancelled)| (offset, name, dur, cancelled));
    // A reader takes this many spans of a row and counts the rest as rejected. A row keeps
    // no more, so that no command makes a row too large to be read back.
    if spans.len() > MAX_ACTIVITY_SPANS {
        rejected += spans.len() - MAX_ACTIVITY_SPANS;
        spans.truncate(MAX_ACTIVITY_SPANS);
    }
    let mut activity = serde_json::Map::new();
    activity.insert("version".to_owned(), json!(1));
    activity.insert("spans".to_owned(), json!(spans));
    if rejected != 0 {
        activity.insert("rejected".to_owned(), json!(rejected));
    }
    Value::Object(activity)
}

fn insert_nonzero(map: &mut serde_json::Map<String, Value>, key: &str, v: i64) {
    if v != 0 {
        map.insert(key.to_owned(), json!(v));
    }
}

/// A malformed or overflowing contribution invalidates that field's total,
/// not unrelated measurements. `None` is sticky: later valid values cannot
/// turn a partial total back into an apparently complete measurement.
fn add_counter(sums: &mut FxHashMap<&'static str, Option<i64>>, key: &'static str, value: u64) {
    let total = sums.entry(key).or_insert(Some(0));
    *total = total.and_then(|sum| sum.checked_add(i64::try_from(value).ok()?));
}

fn emit_counters(
    out: &mut serde_json::Map<String, Value>,
    sums: FxHashMap<&'static str, Option<i64>>,
    keep_zero: bool,
    invalid: &mut Vec<&'static str>,
) {
    for (key, total) in sums {
        match total {
            Some(total) if keep_zero || total != 0 => {
                out.insert(key.to_owned(), json!(total));
            }
            None => invalid.push(key),
            _ => {}
        }
    }
}

/// What the row of a slot is of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SlotKind {
    Action,
    Phase,
    /// A test listing or a test process.
    Test,
    /// A step of the command itself.
    Step,
}

/// One trace event to be emitted: an action, a phase, a test or a step row, with its
/// lane assigned by the packer.  The event OBJECT is not built until
/// the moment it is written — 767k live `serde_json::Map`s cost 6 GiB
/// on a real capture, and reordering a parallel vector of them is how
/// the graph once mislabeled every row.  Lanes live in this side table
/// indexed by emission entry, so nothing ever reorders per-action state.
struct EvSlot {
    ts: i64,
    dur: i64,
    kind: SlotKind,
    /// index into `scan.actions`, into `scan.phases`, into the tests' rows or into the
    /// steps
    idx: usize,
    lane: usize,
}

/// Greedy min-lane packing over ts-sorted entries (stable order for
/// ties); fills `lane` in place and returns the lane count plus that same
/// order for emission. The slots themselves never move.
fn pack_lanes(slots: &mut [EvSlot]) -> (usize, Vec<usize>) {
    use std::cmp::Reverse;
    use std::collections::BinaryHeap;
    let mut order: Vec<usize> = (0..slots.len()).collect();
    order.sort_by_key(|&i| slots[i].ts);
    let mut running: BinaryHeap<Reverse<(i64, usize)>> = BinaryHeap::new();
    let mut free: BinaryHeap<Reverse<usize>> = BinaryHeap::new();
    let mut used = 0;
    for &i in &order {
        while let Some(&Reverse((release, lane))) = running.peek() {
            if release <= slots[i].ts {
                running.pop();
                free.push(Reverse(lane));
            } else {
                break;
            }
        }
        let lane = match free.pop() {
            Some(Reverse(l)) => l,
            None => {
                used += 1;
                used - 1
            }
        };
        running.push(Reverse((
            slots[i].ts.saturating_add(slots[i].dur.max(1)),
            lane,
        )));
        slots[i].lane = lane;
    }
    (used, order)
}

fn merge_intervals(sorted: &[(i64, i64)]) -> Vec<(i64, i64)> {
    let mut out: Vec<(i64, i64)> = Vec::new();
    for &(s, e) in sorted {
        match out.last_mut() {
            Some(last) if s <= last.1 => last.1 = last.1.max(e),
            _ => out.push((s, e)),
        }
    }
    out
}

fn clipped_stage(s: &StageRec, start: i64, dur: i64) -> Option<(i64, i64)> {
    if s.dur < 0 || dur < 0 {
        return None;
    }
    // Match action_activity's representability checks before clipping. An
    // invalid stage or action end must not become plausible covered time.
    let stage_end = s.ts.checked_add(s.dur)?;
    let offset = s.ts.checked_sub(start)?;
    offset.checked_add(s.dur)?;
    let action_end = start.checked_add(dur)?;
    let from = s.ts.max(start);
    let to = stage_end.min(action_end);
    (to >= from).then_some((from, to))
}

/// An observed client-state interval union, including recorded cancellation
/// ends. This is not worker CPU, physical transfer time, or a success claim.
fn stage_union_us(
    stages: &[StageRec],
    start: i64,
    dur: i64,
    include: impl Fn(&StageRec) -> bool,
) -> Option<i64> {
    let mut matching = stages
        .iter()
        .filter(|s| include(s))
        .filter_map(|s| clipped_stage(s, start, dur));
    let first = matching.next()?;
    let Some(second) = matching.next() else {
        // Prepare and cache handling usually have just one interval. Neither
        // that common case nor absence should allocate a temporary collection.
        return Some(first.1.saturating_sub(first.0));
    };
    let mut intervals = vec![first, second];
    intervals.extend(matching);
    intervals.sort_unstable();
    let mut end = intervals[0].0;
    let mut total = 0i64;
    for (start, stop) in intervals {
        total = total.saturating_add(stop.saturating_sub(start.max(end)).max(0));
        end = end.max(stop);
    }
    Some(total)
}

/// Per-action subtotals from recorded cache-phase payloads, not a disjoint
/// decomposition of the parent span. Missing payloads/phases stay visible through
/// coverage; overflow poisons only its field. Capacities must agree, never sum.
fn cache_diagnostics<const N: usize>(
    stages: &[StageRec],
    name: &str,
    keys: [&str; N],
    fields: impl Fn(&StageDetails) -> Option<[Option<u64>; N]>,
) -> Option<Value> {
    cache_diagnostics_for(stages.iter().filter(|s| s.name == name), keys, fields)
}

fn cache_diagnostics_for<'a, const N: usize>(
    stages: impl Iterator<Item = &'a StageRec>,
    keys: [&str; N],
    fields: impl Fn(&StageDetails) -> Option<[Option<u64>; N]>,
) -> Option<Value> {
    let mut records = 0usize;
    let mut measured = 0usize;
    let mut sums = [Some(0i64); N];
    let mut counts = [0usize; N];
    for stage in stages {
        records += 1;
        if stage.cancelled || stage.cache_timings_invalid || stage.dur < 0 {
            continue;
        }
        let Some(values) = stage.details.as_ref().and_then(&fields) else {
            continue;
        };
        measured += 1;
        for (i, value) in values.into_iter().enumerate() {
            let Some(value) = value else { continue };
            counts[i] += 1;
            sums[i] = sums[i].and_then(|sum| sum.checked_add(i64::try_from(value).ok()?));
        }
    }
    if measured == 0 {
        return None;
    }
    let mut result = serde_json::Map::new();
    result.insert("records".to_owned(), json!(records));
    result.insert("measured".to_owned(), json!(measured));
    let mut partial = serde_json::Map::new();
    let mut invalid = Vec::new();
    for (i, key) in keys.into_iter().enumerate() {
        if counts[i] == 0 {
            continue;
        }
        match sums[i] {
            Some(sum) => {
                result.insert(key.to_owned(), json!(sum));
                if counts[i] < measured {
                    partial.insert(key.to_owned(), json!(counts[i]));
                }
            }
            None => invalid.push(key),
        }
    }
    if !partial.is_empty() {
        result.insert("field_records".to_owned(), Value::Object(partial));
    }
    if !invalid.is_empty() {
        result.insert("invalid_fields".to_owned(), json!(invalid));
    }
    Some(Value::Object(result))
}

/// These are local validation observations, not RE lookups. A LIVE result
/// identifies the entry's source; it does not imply the whole check was free.
fn local_cache_diagnostics(stages: &[StageRec]) -> Option<Value> {
    let local = || {
        stages
            .iter()
            .filter(|s| super::scan::is_local_cache_stage(s.name))
    };
    let mut result = cache_diagnostics_for(
        local(),
        [
            "persisted_probe_us",
            "persisted_fetch_us",
            "persisted_fetches",
        ],
        |details| match details {
            StageDetails::LocalCacheOutcome(_) => Some([None; 3]),
            StageDetails::LocalCacheTimings(end) => Some([
                end.persisted_probe_us,
                end.persisted_fetch_us,
                end.persisted_fetches,
            ]),
            _ => None,
        },
    )?;
    let mut outcomes = std::collections::BTreeMap::<i32, usize>::new();
    for stage in local().filter(|s| !s.cancelled && s.dur >= 0 && !s.cache_timings_invalid) {
        let outcome = match stage.details.as_ref() {
            Some(StageDetails::LocalCacheOutcome(outcome)) => *outcome,
            Some(StageDetails::LocalCacheTimings(end)) => end.outcome,
            _ => continue,
        };
        *outcomes.entry(outcome).or_default() += 1;
    }
    result["outcomes"] = json!(outcomes.into_iter().collect::<Vec<_>>());
    Some(result)
}

/// Current local execution activity is independent of the final result's
/// provenance: a cache winner can follow a cancelled local attempt. Count
/// only the union of captured local execution spans inside this action,
/// not the cached worker timing or RE progress/wait spans. This is an
/// observed client interval, not CPU service time or an attempt census.
fn local_execution_us(stages: &[StageRec], start: i64, dur: i64) -> Option<i64> {
    stage_union_us(stages, start, dur, |s| {
        matches!(s.name, "Local.Execute" | "Local.WorkerExecute")
    })
}

#[cfg(test)]
mod execution_tests {
    use super::*;
    use crate::ingest::testlog::WaitStateCase;

    fn stage(name: &'static str, ts: i64, dur: i64) -> StageRec {
        StageRec {
            name,
            ts,
            dur,
            cancelled: false,
            details: None,
            cache_timings_invalid: false,
        }
    }

    /// The actions of the demo log with the span `span` of one of its two actions (10, which
    /// has no stages, or 20, which has) recorded a second time, as a scan gives them.
    fn scan_with_a_repeated_span(span: u64) -> Scan {
        use buck2_cli_proto::command_progress::Progress;
        use buck2_data::buck_event::Data;
        let (dir, _scratch) = crate::scratch_dir();
        let log = crate::ingest::testlog::demo_log(&dir, Some(1), true, true);
        crate::ingest::testlog::rewrite(&log, |records| {
            let of_the_span = |record: &buck2_cli_proto::CommandProgress, start: bool| {
                matches!(&record.progress, Some(Progress::Event(event))
                    if event.span_id == span
                        && matches!(event.data, Some(Data::SpanStart(_))) == start
                        && matches!(event.data, Some(Data::SpanStart(_) | Data::SpanEnd(_))))
            };
            let start_at = records.iter().position(|r| of_the_span(r, true)).unwrap();
            let end_at = records.iter().position(|r| of_the_span(r, false)).unwrap();
            let again = [records[start_at].clone(), records[end_at].clone()];
            records.splice(end_at + 1..end_at + 1, again);
        });
        crate::ingest::testlog::runtime()
            .block_on(crate::ingest::scan::scan(
                &crate::ingest::infer(&log).unwrap(),
            ))
            .unwrap()
    }

    #[test]
    fn an_action_is_freed_once_its_row_is_made_and_keeps_what_the_graph_needs() {
        struct Expected {
            sid: u64,
            stages: Vec<&'static str>,
            name: String,
            deps: (Vec<u64>, Vec<u128>, Vec<u64>),
        }
        for repeated in [10, 20] {
            let mut scan = scan_with_a_repeated_span(repeated);
            // what the rows and the graph are to be given, read off the scan as it is
            let mut met: FxHashMap<String, u32> = FxHashMap::default();
            let ordinals: Vec<u32> = scan
                .actions
                .iter()
                .map(|action| {
                    let ordinal = met.entry(action.short().to_owned()).or_insert(0);
                    *ordinal += 1;
                    *ordinal
                })
                .collect();
            let expected: Vec<Expected> = scan
                .actions
                .iter()
                .zip(&ordinals)
                .map(|(action, ordinal)| Expected {
                    sid: action.sid,
                    stages: scan
                        .stages
                        .get(&action.sid)
                        .map(|stages| stages.iter().map(|stage| stage.name).collect())
                        .unwrap_or_default(),
                    name: display_name(action.short(), *ordinal),
                    deps: (
                        action.dep_span_ids.clone(),
                        action.dep_action_keys.clone(),
                        action.dep_tset_ids.clone(),
                    ),
                })
                .collect();
            let mut sids: Vec<u64> = expected.iter().map(|action| action.sid).collect();
            sids.sort_unstable();
            sids.dedup();
            assert_eq!((sids, expected.len()), (vec![10, 20], 3), "two of one span");
            for action in &expected {
                assert_eq!(
                    action.stages.is_empty(),
                    action.sid == 10,
                    "only 20 has stages"
                );
            }
            assert!(ordinals.contains(&2), "the two of one span have one name");
            assert!(expected.iter().any(|action| !action.deps.0.is_empty()));

            let records = Records::take_from(&mut scan);
            assert!(scan.actions.is_empty());
            // The stages of a span that one action has went with the action; those of a
            // span that two have stay where both find them.
            let left: Vec<u64> = scan.stages.keys().copied().collect();
            assert_eq!(left, if repeated == 20 { vec![20] } else { vec![] });

            // The rows of two are made, the later one first. That of the second of the two
            // that share a name never is.
            for idx in (0..3).rev().filter(|idx| ordinals[*idx] == 1) {
                let seen = records
                    .row(idx, &scan, ordinals[idx], |action, stages| {
                        let stages: Vec<_> = stages.iter().map(|stage| stage.name).collect();
                        (action.sid, stages)
                    })
                    .unwrap();
                assert_eq!(seen, (expected[idx].sid, expected[idx].stages.clone()));
                // a row is made once: the action is gone
                let again = records.row(idx, &scan, ordinals[idx], |_, _| ());
                let error = again.unwrap_err().to_string();
                assert_eq!(error, format!("the row of action {idx} was already made"));
            }
            let nodes: Vec<GraphNode> = records.into_graph_nodes(&ordinals).collect();
            assert_eq!(nodes.len(), expected.len());
            for (node, expected) in nodes.into_iter().zip(&expected) {
                assert_eq!(node.name, expected.name);
                let deps = (node.deps.span_ids, node.deps.keys, node.deps.tsets);
                assert_eq!(deps, expected.deps, "{}", expected.name);
            }
        }
    }

    #[test]
    fn the_first_action_of_a_span_or_a_key_stands_for_it_in_the_graph() {
        let (dir, _scratch) = crate::scratch_dir();
        // whether the caller makes the tables before the rows itself, or threads make them
        for (workers, by_key) in [(0, false), (3, false), (0, true), (3, true)] {
            // two actions of the span 10, and a third that depends on the span
            let mut scan = scan_with_a_repeated_span(10);
            let spans: Vec<u64> = scan.actions.iter().map(|action| action.sid).collect();
            assert_eq!(spans, [10, 10, 20]);
            assert_eq!(scan.actions[2].dep_span_ids, [10]);
            if by_key {
                // the third names what it depends on by the key of the two as well
                let key = scan.actions[0].key_hash.expect("should have a key");
                assert_eq!(scan.actions[1].key_hash, Some(key));
                scan.actions[2].dep_action_keys.push(key);
            }
            let first = scan.actions[0].short().to_owned();
            let second = display_name(scan.actions[1].short(), 2);
            let third = scan.actions[2].short().to_owned();
            let options = parallel_emit_options(workers).unwrap_or(ON_THE_CALLER);
            let emitted = emitted_by(scan, &dir, false, options).unwrap();
            let graph = emitted.graph.expect("the log has a graph");
            let rows: Vec<serde_json::Value> = graph
                .split(|byte| *byte == b'\n')
                .skip(1)
                .filter(|row| !row.is_empty())
                .map(|row| serde_json::from_slice(row).expect("a row should be JSON"))
                .collect();
            let targets: Vec<&str> = rows.iter().filter_map(|row| row["t"].as_str()).collect();
            // which rows depend on the row of that name
            let depend_on = |name: &str| -> Vec<&str> {
                let named = |row: &&serde_json::Value| {
                    let dependencies = row["d"].as_array().expect("a row has dependencies");
                    dependencies.iter().any(|dependency| dependency == name)
                };
                let dependents = rows.iter().filter(named);
                dependents.filter_map(|row| row["t"].as_str()).collect()
            };
            let which = format!("{workers} workers, by key: {by_key}: {targets:?}");
            // each of the two has a row, and so has the third
            for name in [&first, &second, &third] {
                assert!(targets.contains(&name.as_str()), "{name}; {which}");
            }
            // The third, and the set that the span is in, depend on the first of the two.
            // Nothing depends on the second.
            let on_first = depend_on(&first);
            assert!(on_first.contains(&third.as_str()), "{on_first:?}; {which}");
            assert_eq!(on_first.len(), 2, "{on_first:?}; {which}");
            assert_eq!(depend_on(&second), [""; 0], "{which}");
        }
    }

    #[test]
    fn an_action_gives_up_its_dependencies_once_before_its_row_is_made_or_after() {
        let channels = |deps: DepRec| (deps.span_ids, deps.keys, deps.tsets);
        for row_first in [0, 1] {
            let mut scan = scan_with_a_repeated_span(10);
            let expected: Vec<_> = scan
                .actions
                .iter()
                .map(|action| {
                    (
                        action.dep_span_ids.clone(),
                        action.dep_action_keys.clone(),
                        action.dep_tset_ids.clone(),
                    )
                })
                .collect();
            assert!(expected.iter().any(|deps| !deps.0.is_empty()));
            let records = Records::take_from(&mut scan);
            for (idx, expected) in expected.iter().enumerate() {
                // the row of every other action is made before its dependencies are taken
                if idx % 2 == row_first {
                    records.row(idx, &scan, 1, |_, _| ()).unwrap();
                }
                assert_eq!(&channels(records.take_deps(idx)), expected, "action {idx}");
                let again = channels(records.take_deps(idx));
                assert_eq!(again, Default::default(), "action {idx}, taken twice");
                if idx % 2 != row_first {
                    let left = records.row(idx, &scan, 1, |action, _| action.dep_span_ids.len());
                    assert_eq!(
                        left.unwrap(),
                        0,
                        "action {idx}: its row is made of the rest"
                    );
                }
            }
            // and the graph is not handed them a second time
            for node in records.into_graph_nodes(&vec![1; expected.len()]) {
                assert_eq!(channels(node.deps), Default::default(), "{}", node.name);
            }
        }
    }

    #[test]
    fn two_actions_of_one_span_both_get_its_stages_in_their_rows() {
        let (dir, _scratch) = crate::scratch_dir();
        for parallel in [
            ON_THE_CALLER,
            ParallelEmit {
                workers: 2,
                records_per_job: 1,
                chunk_bytes: 64,
            },
        ] {
            let scan = scan_with_a_repeated_span(20);
            let text = emitted_by(scan, &dir, false, parallel).unwrap().trace;
            let rows: Vec<Value> = String::from_utf8(text)
                .unwrap()
                .lines()
                .filter_map(|line| serde_json::from_str(line.trim_end_matches(',')).ok())
                .filter(|row: &Value| row["ph"] == "X")
                .collect();
            assert_eq!(rows.len(), 3);
            let of_span_20: Vec<&Value> = rows
                .iter()
                .filter(|row| row["args"]["span_id"] == 20)
                .collect();
            assert_eq!(of_span_20.len(), 2, "{rows:?}");
            assert!(
                of_span_20[0]["args"]["stages"].is_object(),
                "{}",
                of_span_20[0]
            );
            assert_eq!(
                of_span_20[0]["args"]["stages"],
                of_span_20[1]["args"]["stages"]
            );
        }
    }

    /// The viewer says where an action ran from the name its kind is given here, so every
    /// kind that has a name has to be one the viewer knows.
    #[test]
    fn the_viewer_knows_where_an_action_of_every_named_kind_ran() {
        // far more numbers than Buck2 has kinds
        let named: Vec<String> = (1..1000)
            .map(exec_kind_name)
            .take_while(|name| !name.starts_with("kind_"))
            .collect();
        assert!(named.len() >= 13, "{named:?}");
        for name in named {
            assert_ne!(
                crate::detail::Ran::of(&json!({"kind": name})),
                crate::detail::Ran::Unknown,
                "{name}"
            );
        }
        assert_eq!(
            crate::detail::Ran::of(&json!({"kind": exec_kind_name(0)})),
            crate::detail::Ran::Unknown,
            "a kind that was not set says nothing"
        );
    }

    #[test]
    fn cache_stage_totals_recover_old_logs_and_round_trip_new_diagnostics() {
        for timings in [false, true] {
            let (dir, _scratch) = crate::scratch_dir();
            let path = crate::ingest::testlog::cache_stage_log(&dir, timings);
            let compressed = crate::ingest::testlog::zstd_copy(&path, true);
            let log = crate::ingest::infer(&compressed).unwrap();
            let scan = crate::ingest::testlog::runtime()
                .block_on(crate::ingest::scan::scan(&log))
                .unwrap();
            let args = fixture_args(&scan);
            assert_eq!(args["stages"]["prepare_us"], 5);
            assert_eq!(args["stages"]["cache_query_us"], 300);
            assert_eq!(args["stages"]["cache_hit_us"], 190);
            assert_eq!(args["activity"]["spans"].as_array().unwrap().len(), 3);
            if timings {
                assert_eq!(
                    args["re"]["cache_query"],
                    json!({
                        "records": 1, "measured": 1, "permit_wait_us": 0, "sdk_us": 250
                    })
                );
                assert_eq!(
                    args["re"]["cache_hit"],
                    json!({
                        "records": 1, "measured": 1, "tree_fetch_us": 5, "local_bookkeeping_us": 10,
                        "declare_us": 150, "tree_count": 2
                    })
                );
            } else {
                assert!(args.get("re").and_then(|r| r.get("cache_query")).is_none());
                assert!(args.get("re").and_then(|r| r.get("cache_hit")).is_none());
            }
        }
    }

    #[test]
    fn local_cache_union_outcomes_and_persisted_details_remain_distinct_from_remote() {
        let (dir, _scratch) = crate::scratch_dir();
        let path = crate::ingest::testlog::local_cache_stage_log(&dir);
        let log = crate::ingest::infer(&path).unwrap();
        let scan = crate::ingest::testlog::runtime()
            .block_on(crate::ingest::scan::scan(&log))
            .unwrap();
        let args = fixture_args(&scan);
        assert_eq!(args["stages"]["local_cache_check_us"], 70);
        assert!(args["stages"].get("cache_query_us").is_none());
        assert_eq!(
            args["re"]["local_cache"],
            json!({
                "records": 5, "measured": 4,
                "persisted_probe_us": 0, "persisted_fetch_us": 5, "persisted_fetches": 2,
                "field_records": {"persisted_probe_us": 1, "persisted_fetch_us": 1, "persisted_fetches": 1},
                "outcomes": [[1,1], [2,1], [3,1], [42,1]],
            })
        );
        let activity = crate::activity::Activity::from_record(&json!({
            "ts": scan.actions[0].ts, "dur": 100, "args": args,
        }));
        assert_eq!(activity.covered_us, Some(100));
        assert_eq!(activity.spans.len(), 6);
        assert_eq!(local_cache_diagnostics(&[]), None);
        let mut invalid = stage("LocalCache.CheckIdenticalAction", 0, 100);
        invalid.details = Some(StageDetails::LocalCacheTimings(Box::new(
            buck2_data::MatchDepFilesEnd {
                outcome: 0,
                persisted_probe_us: Some(u64::MAX),
                persisted_fetch_us: Some(0),
                ..Default::default()
            },
        )));
        let detail = local_cache_diagnostics(&[invalid]).unwrap();
        assert_eq!(detail["invalid_fields"], json!(["persisted_probe_us"]));
        assert_eq!(detail["persisted_fetch_us"], 0);
        assert_eq!(detail["outcomes"], json!([[0, 1]]));
    }

    #[test]
    fn a_fully_covered_local_cache_check_keeps_its_only_diagnostics() {
        let mut scan = wait_fixture(WaitStateCase::RemoteRetry);
        scan.actions[0].ts = 100;
        scan.actions[0].execution_kind = 10;
        scan.actions[0].last = Default::default();
        scan.actions[0].cmds.clear();
        for duration in [0, 100] {
            scan.actions[0].dur = duration;
            for persisted in [false, true] {
                let mut check = stage("LocalCache.CheckIdenticalAction", 100, duration);
                check.details = Some(if persisted {
                    StageDetails::LocalCacheTimings(Box::new(buck2_data::MatchDepFilesEnd {
                        outcome: 3,
                        persisted_probe_us: Some(0),
                        persisted_fetch_us: Some(0),
                        persisted_fetches: Some(0),
                    }))
                } else {
                    StageDetails::LocalCacheOutcome(2)
                });
                scan.stages.insert(scan.actions[0].sid, vec![check]);
                let args = fixture_args(&scan);
                let expected = if persisted {
                    json!({
                        "records": 1, "measured": 1, "outcomes": [[3, 1]],
                        "persisted_probe_us": 0, "persisted_fetch_us": 0,
                        "persisted_fetches": 0,
                    })
                } else {
                    json!({"records": 1, "measured": 1, "outcomes": [[2, 1]]})
                };
                assert_eq!(args["re"], json!({"local_cache": expected}));
                assert_eq!(args["stages"]["local_cache_check_us"], duration);
            }
        }
        scan.stages.get_mut(&scan.actions[0].sid).unwrap().clear();
        let args = fixture_args(&scan);
        assert!(args.get("re").is_none());
        assert!(args["stages"].get("local_cache_check_us").is_none());
    }

    #[test]
    fn cas_artifact_phases_and_finalization_preserve_union_and_missingness() {
        let mut scan = wait_fixture(WaitStateCase::RemoteRetry);
        scan.actions[0].ts = 100;
        scan.actions[0].dur = 100;
        let mut cancelled = stage("CasArtifact.ExtendExpiration", 120, 30);
        cancelled.cancelled = true;
        scan.stages.insert(
            10,
            vec![
                stage("CasArtifact.CheckExpiration", 80, 50),
                cancelled,
                stage("CasArtifact.RecheckExpiration", 150, 10),
                stage("CasArtifact.TreeMetadata", 160, 20),
                stage("CasArtifact.DeclareOutputs", 180, 40),
                stage("Local.FinalizeOutputs", 100, 0),
            ],
        );
        let args = fixture_args(&scan);
        assert_eq!(args["stages"]["cas_artifact_us"], 100);
        assert_eq!(args["stages"]["local_finalize_outputs_us"], 0);
        assert!(
            args["activity"]["spans"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s[0] == "CasArtifact.ExtendExpiration" && s[3] == true)
        );
        scan.stages.insert(
            10,
            vec![
                stage("CasArtifact.Unknown", 100, 100),
                stage("Local.FinalizeOutputs", 100, -1),
            ],
        );
        let args = fixture_args(&scan);
        assert!(args["stages"].get("cas_artifact_us").is_none());
        assert!(args["stages"].get("local_finalize_outputs_us").is_none());
        assert_eq!(args["activity"]["spans"][0][0], "CasArtifact.Unknown");
    }

    #[test]
    fn local_hash_source_preserves_raw_sum_without_double_counting_parent() {
        let mut scan = wait_fixture(WaitStateCase::RemoteRetry);
        let a = &mut scan.actions[0];
        a.ts = 100;
        a.dur = 100;
        a.execution_kind = 1;
        a.last.remote = false;
        a.last.reused = false;
        a.last.hashing_us = Some(180);
        a.last.hashing_local_outputs = true;
        scan.stages
            .insert(10, vec![stage("Local.FinalizeOutputs", 100, 100)]);
        let args = fixture_args(&scan);
        assert_eq!(args["stages"]["hashing_us"], 180);
        assert_eq!(args["stages"]["hashing_source"], "local_outputs");
        assert_eq!(args["stages"]["local_finalize_outputs_us"], 100);
        assert_eq!(
            crate::detail::stages_of(&args).unwrap()[crate::detail::STAGE_HASH_IDX],
            0
        );
        scan.actions[0].last.hashing_local_outputs = false;
        let args = fixture_args(&scan);
        assert!(args["stages"].get("hashing_source").is_none());
        assert_eq!(
            crate::detail::stages_of(&args).unwrap()[crate::detail::STAGE_HASH_IDX],
            180
        );
        scan.actions[0].last.hashing_local_outputs = true;
        scan.actions[0].last.reused = true;
        let args = fixture_args(&scan);
        assert!(args["stages"].get("hashing_source").is_none());
        assert!(args["stages"].get("hashing_us").is_none());
        assert_eq!(args["historical_execution"]["hashing_us"], 180);
    }

    #[test]
    fn cache_and_prepare_totals_clip_union_and_keep_zero_and_cancellation() {
        let mut scan = wait_fixture(WaitStateCase::RemoteRetry);
        scan.actions[0].ts = 100;
        scan.actions[0].dur = 100;
        let mut cancelled = stage("CacheHit", 140, 100);
        cancelled.cancelled = true;
        scan.stages.insert(
            10,
            vec![
                stage("CacheHit", 50, 100),
                stage("CacheHit", 110, 20),
                cancelled,
                stage("Prepare", 100, 0),
            ],
        );
        let args = fixture_args(&scan);
        assert_eq!(args["stages"]["cache_hit_us"], 100);
        assert_eq!(args["stages"]["prepare_us"], 0);
        scan.stages.insert(
            10,
            vec![stage("CacheHit", 201, 10), stage("Prepare", 100, -1)],
        );
        let args = fixture_args(&scan);
        assert!(args["stages"].get("cache_hit_us").is_none());
        assert!(args["stages"].get("prepare_us").is_none());
        assert_eq!(stage_union_us(&[], 100, 100, |_| true), None);
    }

    #[test]
    fn clipped_stage_rejects_overflow_and_preserves_boundary_zero() {
        for name in ["CacheHit", "Prepare"] {
            let absolute_overflow = stage(name, i64::MAX - 20, 100);
            assert_eq!(clipped_stage(&absolute_overflow, i64::MAX - 10, 10), None);
            assert_eq!(
                stage_union_us(&[absolute_overflow], i64::MAX - 10, 10, |_| true),
                None
            );
            let valid = stage(name, i64::MAX - 4, 1);
            assert_eq!(
                clipped_stage(&valid, i64::MAX - 10, 20),
                None,
                "an overflowing action end is not a valid clipping window"
            );
            let relative_overflow = stage(name, 0, i64::MAX);
            assert_eq!(clipped_stage(&relative_overflow, -10, 100), None);
            assert_eq!(action_activity(&[relative_overflow], -10)["rejected"], 1);
            let zero = stage(name, i64::MAX, 0);
            assert_eq!(
                clipped_stage(&zero, i64::MAX - 10, 10),
                Some((i64::MAX, i64::MAX))
            );
            assert_eq!(
                stage_union_us(&[zero], i64::MAX - 10, 10, |_| true),
                Some(0),
                "a valid measured zero at the boundary is not missing"
            );
            assert_eq!(
                stage_union_us(&[stage(name, i64::MAX - 20, 20)], i64::MAX - 10, 10, |_| {
                    true
                }),
                Some(10),
                "valid intervals still clip normally near the timestamp limit"
            );
        }
    }

    #[test]
    fn cache_diagnostics_preserve_partial_fields_and_reject_overflow() {
        let query = |wait: u64, lookup: u64| {
            let mut s = stage("CacheQuery", 0, 100);
            s.details = Some(StageDetails::CacheQuery(Box::new(
                buck2_data::CacheQueryTimings {
                    slot_wait_us: wait,
                    remote_lookup_us: lookup,
                },
            )));
            s
        };
        let summarize = |stages: &[StageRec]| {
            cache_diagnostics(
                stages,
                "CacheQuery",
                ["permit_wait_us", "sdk_us"],
                |d| match d {
                    StageDetails::CacheQuery(q) => {
                        Some([Some(q.slot_wait_us), Some(q.remote_lookup_us)])
                    }
                    _ => None,
                },
            )
            .unwrap()
        };
        let mut cancelled = stage("CacheQuery", 0, 10);
        cancelled.cancelled = true;
        let stages = [query(0, 15), query(5, 0), cancelled];
        assert_eq!(
            summarize(&stages),
            json!({"records": 3, "measured": 2, "permit_wait_us": 5, "sdk_us": 15})
        );
        let invalid = summarize(&[query(i64::MAX as u64, 0), query(1, 2)]);
        assert_eq!(invalid["sdk_us"], 2);
        assert!(invalid.get("permit_wait_us").is_none());
        assert_eq!(invalid["invalid_fields"], json!(["permit_wait_us"]));
        let huge = summarize(&[query(u64::MAX, 0)]);
        assert_eq!(huge["invalid_fields"], json!(["permit_wait_us"]));

        let hits: Vec<_> = [Some(0), Some(2), None]
            .into_iter()
            .map(|fetch| {
                let mut s = stage("CacheHit", 0, 10);
                s.details = Some(StageDetails::CacheHit(Box::new(
                    buck2_data::CacheHitTimings {
                        tree_fetch_us: fetch,
                        ..Default::default()
                    },
                )));
                s
            })
            .collect();
        let hit = cache_diagnostics(&hits, "CacheHit", ["tree_fetch_us"], |d| match d {
            StageDetails::CacheHit(h) => Some([h.tree_fetch_us]),
            _ => None,
        })
        .unwrap();
        assert_eq!(
            hit,
            json!({
                "records": 3, "measured": 3, "tree_fetch_us": 2,
                "field_records": {"tree_fetch_us": 2}
            })
        );
    }

    #[test]
    fn omitted_local_argv_requires_unambiguous_same_digest_stage_evidence() {
        use crate::ingest::scan::LastCmd;
        use crate::ingest::scan::LocalCommandRec;
        let local = |digest: &str, argv: &[&str]| {
            let mut s = stage("Local.Execute", 5, 50);
            s.details = Some(StageDetails::LocalCommand(Box::new(LocalCommandRec {
                digest: Some(digest.to_owned()),
                argv: argv.iter().map(|s| (*s).to_owned()).collect(),
            })));
            s
        };
        let last = LastCmd {
            local_digest: Some("selected:148".to_owned()),
            ..Default::default()
        };
        let mut starts = vec![
            local("other:148", &["wrong"]),
            local("selected:148", &["python3.12", "@args"]),
            local("selected:148", &["python3.12", "@args"]),
        ];
        assert_eq!(selected_argv(&last, &starts), ["python3.12", "@args"]);
        assert!(
            selected_argv(&LastCmd::default(), &starts).is_empty(),
            "unknown report cannot borrow an arbitrary earlier local command"
        );
        let remote = LastCmd {
            argv: Some(vec!["<remote>".to_owned(), "remote:148".to_owned()]),
            remote: true,
            ..Default::default()
        };
        assert_eq!(selected_argv(&remote, &starts), ["<remote>", "remote:148"]);
        starts.push(local("selected:148", &["different"]));
        assert!(selected_argv(&last, &starts).is_empty());
        assert!(selected_argv(&last, &[local("other:148", &["wrong"])]).is_empty());
    }

    #[test]
    fn upload_outcomes_are_sparse_raw_enums_and_independent_of_cache_hits() {
        let mut scan = wait_fixture(WaitStateCase::LocalWinner {
            download_end: false,
        });
        // A client upload disposition must not create a cache-hit claim.
        assert!(fixture_args(&scan).get("cache").is_none());
        for (cache, dep_file) in [(0, 0), (6, 1), (1, 16), (i32::MAX, -1)] {
            scan.actions[0].cache_upload_result = cache;
            scan.actions[0].dep_file_cache_upload_result = dep_file;
            let args = fixture_args(&scan);
            for (key, expected) in [
                ("cache_upload_result", cache),
                ("dep_file_cache_upload_result", dep_file),
            ] {
                if expected == 0 {
                    assert!(args.get(key).is_none(), "{key}");
                } else {
                    assert_eq!(args[key], json!(expected), "{key}");
                }
            }
            assert!(args.get("cache").is_none());
        }
    }

    #[test]
    fn action_execution_evidence_emits_only_a_small_store_reference() {
        let mut scan = wait_fixture(WaitStateCase::LocalWinner {
            download_end: false,
        });
        let reference = crate::execution::DetailRef {
            offset: 512,
            len: 123,
        };
        scan.actions[0].execution = Some(reference);
        let args = fixture_args(&scan);
        assert_eq!(
            args["execution"],
            json!({"schema": 1, "reference": reference})
        );
        assert!(
            args.get("stdout").is_none()
                && args.get("stderr").is_none()
                && args.get("env").is_none()
        );
        scan.actions[0].execution = None;
        assert!(fixture_args(&scan).get("execution").is_none());
    }

    #[test]
    fn activity_preserves_zero_duplicate_overlapping_and_outside_spans_in_stable_order() {
        let mut cancelled = stage("Re.WorkerDownload", 100, 100);
        cancelled.cancelled = true;
        let mut cancelled_tie = stage("Local.Execute", 110, 5);
        cancelled_tie.cancelled = true;
        let mut stages = vec![
            stage("Local.Execute", 110, 20),
            cancelled,
            stage("Prepare", 100, 0),
            stage("Future.Stage", 90, 0),
            cancelled_tie,
            stage("Local.Execute", 110, 5),
            stage("Prepare", 100, 0),
        ];
        let expected = json!({"version": 1, "spans": [
            ["Future.Stage", -10, 0, false],
            ["Prepare", 0, 0, false],
            ["Prepare", 0, 0, false],
            ["Re.WorkerDownload", 0, 100, true],
            ["Local.Execute", 10, 5, false],
            ["Local.Execute", 10, 5, true],
            ["Local.Execute", 10, 20, false],
        ]});
        assert_eq!(action_activity(&stages, 100), expected);
        stages.reverse();
        assert_eq!(action_activity(&stages, 100), expected);
        assert_eq!(
            action_activity(&[], 100),
            json!({"version": 1, "spans": []})
        );
        let many: Vec<_> = (0..1_025).map(|i| stage("Re.Queue", i, 0)).collect();
        assert_eq!(
            action_activity(&many, 0)["spans"].as_array().unwrap().len(),
            many.len(),
            "recorded spans must not be silently capped"
        );
    }

    #[test]
    fn activity_counts_invalid_intervals_instead_of_saturating_them() {
        let stages = [
            stage("Prepare", 0, -1),
            stage("Re.Queue", i64::MAX, 0), // relative start overflow
            stage("Re.Queue", i64::MAX - 20, 15), // relative end overflow
            stage("Re.Queue", i64::MAX - 20, 21), // absolute end overflow
            stage("Prepare", 0, 0),
        ];
        assert_eq!(
            action_activity(&stages, -10),
            json!({"version": 1, "spans": [["Prepare", 10, 0, false]], "rejected": 4})
        );
        assert_eq!(
            action_activity(&[stage("Prepare", i64::MIN, 0)], 1),
            json!({"version": 1, "spans": [], "rejected": 1})
        );
        assert_eq!(
            action_activity(&[stage("Prepare", i64::MAX - 1, 1)], i64::MAX - 2),
            json!({"version": 1, "spans": [["Prepare", 1, 1, false]]})
        );
    }

    #[test]
    fn current_local_execution_is_clipped_and_unioned() {
        let stages = [
            stage("Local.Execute", 80, 50),
            stage("Local.WorkerExecute", 120, 40),
            stage("Local.Execute", 150, 100),
            stage("Local.Execute", 300, 50),
            stage("Local.Execute", 100, -1),
        ];
        assert_eq!(local_execution_us(&stages, 100, 100), Some(100));
        assert_eq!(
            local_execution_us(
                &[stage("Local.Execute", i64::MAX - 20, 100)],
                i64::MAX - 10,
                10
            ),
            None
        );
    }

    #[test]
    fn remote_progress_and_absent_local_execution_are_not_current_local_service() {
        assert_eq!(local_execution_us(&[], 0, 100), None);
        assert_eq!(
            local_execution_us(&[stage("Re.Execute", 0, 100)], 0, 100),
            None
        );
        assert_eq!(
            local_execution_us(&[stage("Local.Execute", 10, 0)], 0, 100),
            Some(0),
            "a captured zero-length span is different from no span"
        );
    }

    fn wait_fixture(case: WaitStateCase) -> Scan {
        let (dir, _scratch) = crate::scratch_dir();
        let path = crate::ingest::testlog::wait_state_log(&dir, case);
        let log = crate::ingest::infer(&path).unwrap();
        crate::ingest::testlog::runtime()
            .block_on(crate::ingest::scan::scan(&log))
            .unwrap()
    }

    fn fixture_args(scan: &Scan) -> Value {
        let a = &scan.actions[0];
        let ctx = EventCtx {
            root: "/repo",
            run: &scan.trace_id,
            cfgs: &scan.cfg_names,
            categories: &scan.category_names,
        };
        action_event(a, scan.stages.get(&a.sid).unwrap(), &ctx, "fixture", 1, 0)
            .remove("args")
            .unwrap()
    }

    #[test]
    fn recorded_preparation_attempts_and_local_environment_are_emitted() {
        let mut scan = wait_fixture(WaitStateCase::LocalWinner { download_end: true });
        let a = &mut scan.actions[0];
        a.prepare_us = Some(400);
        a.finish_us = Some(600);
        a.last.attempts = Some(3);
        a.last.final_queue_us = Some(2_000);
        a.last.cwd = Some("fbcode".to_owned());
        a.last.env_rule = buck2_data::local_command::EnvironmentRule::TestAllowlist as i32;
        let args = fixture_args(&scan);
        assert_eq!(
            (
                &args["re"]["prepare_command_us"],
                &args["re"]["finish_action_us"]
            ),
            (&json!(400), &json!(600))
        );
        assert_eq!(
            (
                &args["re"]["execution_attempts"],
                &args["re"]["final_queue_us"]
            ),
            (&json!(3), &json!(2_000))
        );
        assert_eq!(
            (&args["cwd"], &args["env_rule"]),
            (&json!("fbcode"), &json!("test_allowlist"))
        );
    }

    #[test]
    fn cancelled_worker_download_is_observed_coverage_not_transfer_or_daemon_cpu() {
        let scan = wait_fixture(WaitStateCase::LocalWinner { download_end: true });
        assert!(scan.incomplete.is_none());
        assert_eq!(
            scan.actions[0].cmds.len(),
            1,
            "the remote loser is not a recorded command attempt"
        );
        let download = scan.stages[&10]
            .iter()
            .find(|s| s.name == "Re.WorkerDownload")
            .unwrap();
        assert!(download.cancelled);
        assert_eq!(download.dur, 579_439_598);
        assert!(!matches!(
            download.details,
            Some(StageDetails::Upload(_) | StageDetails::Submit(_))
        ));
        let args = fixture_args(&scan);
        assert_eq!(args["span_id"], 10);
        assert_eq!(
            args["activity"],
            json!({"version": 1, "spans": [
                ["Prepare", 1_109, 15, false],
                ["CacheQuery", 1_131, 96_313, false],
                ["ReUpload", 97_473, 518_509, false],
                ["ReSubmit", 616_017, 2_414_923, false],
                ["Re.Queue", 3_030_953, 118_342, false],
                ["Re.WorkerDownload", 3_149_358, 579_439_598, true],
                ["Local.MaterializeInputs", 551_891_486, 11_200_744, false],
                    ["Local.PrepareOutputDirs", 563_092_354, 9_495_270, false],
                ["Local.Execute", 572_587_641, 2_809_091, false],
            ]})
        );
        assert_eq!(args["re"]["worker_download_wait_us"], 579_439_598i64);
        assert_eq!(
            args["re"]["worker_download_cancelled_wait_us"],
            579_439_598i64
        );
        assert_eq!(
            args["re"]["cancelled_stages"],
            json!([{
                "name": "Re.WorkerDownload", "ts": download.ts, "dur": 579_439_598i64,
            }])
        );
        assert_eq!(args["re"]["input_fetch_us"], 11_200_743);
        assert_eq!(args["stages"]["materialize_us"], 11_200_743);
        assert_eq!(args["stages"]["execute_us"], 2_809_086);
        // The canceled remote state overlaps all local work. Count its
        // interval once for coverage, not as another transfer budget.
        assert_eq!(args["stages"]["daemon_us"], 2_070);
        assert_eq!(args["re"]["gap_pre_us"], 1_109);
        assert_eq!(args["re"]["gap_inter_us"], 147);
        assert_eq!(args["re"]["gap_post_us"], 814);
    }

    #[test]
    fn an_open_worker_state_is_not_synthetically_closed_at_action_end_or_eof() {
        let scan = wait_fixture(WaitStateCase::LocalWinner {
            download_end: false,
        });
        assert!(scan.incomplete.is_some());
        assert!(
            scan.stages[&10]
                .iter()
                .all(|s| s.name != "Re.WorkerDownload")
        );
        let args = fixture_args(&scan);
        assert_eq!(args["activity"]["version"], 1);
        assert!(
            args["activity"]["spans"]
                .as_array()
                .unwrap()
                .iter()
                .all(|s| s[0] != "Re.WorkerDownload"),
            "open spans do not gain an invented cancellation or completion"
        );
        assert!(args["re"].get("worker_download_wait_us").is_none());
        assert!(
            args["re"]
                .get("worker_download_cancelled_wait_us")
                .is_none()
        );
        assert!(args["re"].get("cancelled_stages").is_none());
        assert!(args["stages"]["daemon_us"].as_i64().unwrap() > 500_000_000);
        assert_eq!(args["stages"]["materialize_us"], 11_200_743);
    }

    #[test]
    fn client_queue_excludes_prior_failed_worker_and_preserves_zero_or_absence() {
        let mut scan = wait_fixture(WaitStateCase::RemoteRetry);
        let args = fixture_args(&scan);
        assert_eq!(args["span_id"], 10);
        assert_eq!(
            args["activity"],
            json!({"version": 1, "spans": [
                ["Re.Queue", 36_140_238, 94_947, false],
                ["Re.WorkerDownload", 36_236_107, 1_577_896_801i64, false],
                ["Re.Queue", 1_614_132_913i64, 11_788, false],
                ["Re.WorkerDownload", 1_614_144_765i64, 850_932, false],
                ["Re.WorkerUpload", 1_621_027_080i64, 1_208_061, false],
            ]})
        );
        assert_eq!(args["re"]["queue_us"], 106_730);
        assert_eq!(args["stages"]["queue_us"], 106_730);
        assert_eq!(
            args["re"]["reported_first_enqueue_to_worker_us"],
            1_577_954_967i64
        );
        assert_eq!(args["re"]["worker_download_wait_us"], 1_578_747_733i64);
        assert!(
            args["re"]
                .get("worker_download_cancelled_wait_us")
                .is_none()
        );
        assert_eq!(args["stages"]["materialize_us"], 850_809);
        assert_eq!(args["stages"]["execute_us"], 6_029_947);

        scan.actions[0].last.remote_queue_us = Some(0);
        let args = fixture_args(&scan);
        assert_eq!(args["re"]["queue_us"], 0);
        assert_eq!(args["stages"]["queue_us"], 0, "measured zero is not absent");

        scan.actions[0].last.remote_queue_us = None;
        assert_eq!(
            fixture_args(&scan)["re"]["queue_us"],
            106_735,
            "the observed queue union is a fallback, not the historical scheduling interval"
        );
        scan.stages
            .get_mut(&10)
            .unwrap()
            .retain(|s| s.name != "Re.Queue");
        let args = fixture_args(&scan);
        assert!(args["re"].get("queue_us").is_none());
        assert!(args["stages"].get("queue_us").is_none());
        assert_eq!(
            args["re"]["reported_first_enqueue_to_worker_us"],
            1_577_954_967i64
        );
    }

    #[test]
    fn reused_worker_timings_stay_historical_while_current_state_observations_survive() {
        let mut scan = wait_fixture(WaitStateCase::RemoteRetry);
        let last = &mut scan.actions[0].last;
        last.reused = true;
        last.upload_us = Some(1_144_839);
        last.worker_wall_us = Some(8_089_110);
        last.hashing_us = Some(123);
        last.worker_bytes_in = Some(4096);
        last.worker_bytes_out = Some(512);
        let args = fixture_args(&scan);
        assert_eq!(args["execution_metadata"], "reused");
        for (key, expected) in [
            ("exec_us", 6_029_947),
            ("input_fetch_us", 850_809),
            ("server_upload_us", 1_144_839),
            ("worker_wall_us", 8_089_110),
            ("hashing_us", 123),
            ("worker_bytes_in", 4096),
            ("worker_bytes_out", 512),
        ] {
            assert_eq!(args["historical_execution"][key], expected);
            assert!(args["re"].get(key).is_none());
        }
        assert!(args["stages"].get("materialize_us").is_none());
        assert!(args["stages"].get("hashing_us").is_none());
        assert_eq!(
            args["re"]["queue_us"], 106_730,
            "client state is current even for a reused result"
        );
        assert_eq!(args["re"]["worker_download_wait_us"], 1_578_747_733i64);
        assert_eq!(
            args["activity"],
            action_activity(&scan.stages[&10], scan.actions[0].ts),
            "reused worker metadata does not hide current client activity"
        );
        scan.stages.get_mut(&10).unwrap().push(stage(
            "Local.MaterializeInputs",
            scan.actions[0].ts,
            100,
        ));
        assert_eq!(fixture_args(&scan)["stages"]["materialize_us"], 100);
        assert_eq!(
            fixture_args(&scan)["stages"]["materialize_source"],
            "client_span"
        );
    }

    #[test]
    fn worker_upload_is_not_reported_as_client_result_processing() {
        let mut scan = wait_fixture(WaitStateCase::RemoteRetry);
        let observed = stage_union_us(
            &scan.stages[&10],
            scan.actions[0].ts,
            scan.actions[0].dur,
            |stage| stage.name == "Re.WorkerUpload",
        )
        .unwrap();
        assert!(observed > 0);
        for measured in [Some(0), Some(700_000), None] {
            scan.actions[0].last.upload_us = measured;
            let args = fixture_args(&scan);
            assert_eq!(args["re"]["worker_upload_wait_us"], observed);
            assert_eq!(args["stages"]["upload_us"], measured.unwrap_or(observed));
            assert_eq!(
                args["stages"]["upload_source"],
                if measured.is_some() {
                    "worker"
                } else {
                    "client_state"
                }
            );
            assert!(args["stages"].get("result_wait_us").is_none());
            assert!(args["re"].get("result_wait_us").is_none());
            assert_eq!(
                args["activity"],
                action_activity(&scan.stages[&10], scan.actions[0].ts)
            );
        }
        scan.actions[0].last.reused = true;
        scan.actions[0].last.upload_us = Some(123);
        let args = fixture_args(&scan);
        assert_eq!(args["historical_execution"]["server_upload_us"], 123);
        assert_eq!(args["stages"]["upload_us"], observed);
        assert_eq!(args["stages"]["upload_source"], "client_state");

        scan.stages
            .get_mut(&10)
            .unwrap()
            .retain(|stage| stage.name != "Re.WorkerUpload");
        let args = fixture_args(&scan);
        assert!(args["stages"].get("upload_us").is_none());
        assert!(args["stages"].get("result_wait_us").is_none());
    }

    #[test]
    fn malformed_upload_and_submit_totals_are_omitted_without_erasing_valid_fields() {
        let mut scan = wait_fixture(WaitStateCase::RemoteRetry);
        let mut stages = Vec::new();
        for value in [i64::MAX as u64, 1, 7] {
            let mut upload = stage("ReUpload", scan.actions[0].ts, 1);
            upload.details = Some(StageDetails::Upload(Box::new(buck2_data::ReUploadEnd {
                stats: Some(buck2_data::ReUploadStats {
                    slot_wait_us: value,
                    materializer_query_us: 2,
                    materialize_us: 3,
                    cas_write_us: 4,
                    digests_queried: 0,
                    ..Default::default()
                }),
                bytes_uploaded: Some(u64::MAX),
                ..Default::default()
            })));
            stages.push(upload);
            let mut submit = stage("ReSubmit", scan.actions[0].ts, 1);
            submit.details = Some(StageDetails::Submit(Box::new(buck2_data::ReSubmitEnd {
                slot_wait_us: value,
                request_prep_us: 3,
                ..Default::default()
            })));
            stages.push(submit);
        }
        scan.stages.insert(10, stages);
        let args = fixture_args(&scan);
        let re = &args["re"];
        assert_eq!(re["iu_cas_call_us"], 12);
        assert_eq!(
            (&re["iu_materialize_us"], &re["iu_materializer_query_us"]),
            (&json!(15), &json!(6))
        );
        assert_eq!(re["iu_digests_queried"], 0);
        assert_eq!(re["rs_request_prep_us"], 9);
        assert!(re.get("iu_sem_wait_us").is_none());
        assert!(re.get("iu_bytes_uploaded").is_none());
        assert!(re.get("rs_exec_sem_wait_us").is_none());
        assert_eq!(
            re["invalid_counter_fields"],
            json!(["iu_bytes_uploaded", "iu_sem_wait_us", "rs_exec_sem_wait_us"])
        );
    }

    #[test]
    fn cancelled_upload_and_submit_do_not_fabricate_normal_completion_totals() {
        for name in ["ReUpload", "ReSubmit"] {
            let mut cancelled = stage(name, 50, 200);
            cancelled.cancelled = true;
            let stages = [cancelled];
            assert_eq!(stage_us(&stages, &[name]), None);
            assert_eq!(stage_union_us(&stages, 100, 100, |_| true), Some(100));
        }
        assert_eq!(
            stage_union_us(
                &[stage("Re.Queue", i64::MAX - 20, 100)],
                i64::MAX - 10,
                10,
                |_| true
            ),
            None,
            "an overflowing stage end is rejected, not clipped into plausible coverage"
        );
        assert_eq!(
            stage_union_us(&[stage("Re.Queue", 100, -1)], 0, 100, |_| true),
            None
        );
    }

    #[test]
    fn a_trace_with_no_graph_carries_the_stamp_it_was_given() {
        let scan = wait_fixture(WaitStateCase::RemoteRetry);
        let (dir, _scratch) = crate::scratch_dir();
        let emitted = emitted(scan, &dir, false).unwrap();
        let rows: Value = serde_json::from_slice(&emitted.trace).unwrap();
        assert_eq!(rows[0]["args"]["capture"], TEST_CAPTURE);
        assert!(emitted.graph.is_none());
    }

    #[test]
    fn activity_and_action_identity_are_present_without_stages_or_commands() {
        let mut scan = wait_fixture(WaitStateCase::RemoteRetry);
        scan.stages.get_mut(&10).unwrap().clear();
        scan.actions[0].cmds.clear();
        scan.actions[0].sid = u64::MAX;
        let ctx = EventCtx {
            root: "/repo",
            run: &scan.trace_id,
            cfgs: &scan.cfg_names,
            categories: &scan.category_names,
        };
        let event = action_event(&scan.actions[0], &[], &ctx, "fixture", 7, 0);
        let args = &event["args"];
        assert_eq!(args["activity"], json!({"version": 1, "spans": []}));
        assert_eq!(args["span_id"].as_u64(), Some(u64::MAX));
        assert_eq!(
            args["serial"], "7",
            "display serial is not the span identity"
        );
    }

    #[test]
    fn final_command_timing_keeps_its_recorded_status_even_when_not_a_success() {
        let mut scan = wait_fixture(WaitStateCase::RemoteRetry);
        scan.actions[0].cmds.insert(
            0,
            crate::ingest::scan::CmdRec {
                status: "WorkerFailure",
                wall_time_us: Some(90),
                start_us: Some(10),
                client_start_us: Some(20),
                elastic: false,
            },
        );
        for status in [
            "Success",
            "Failure",
            "Timeout",
            "Error",
            "Cancelled",
            "Unknown",
        ] {
            let final_command = scan.actions[0].cmds.last_mut().unwrap();
            final_command.status = status;
            final_command.client_start_us = Some(120);
            final_command.wall_time_us = Some(30);
            let args = fixture_args(&scan);
            assert_eq!(
                args["winner"],
                json!({"status": status, "client_start": 120, "dur_us": 30})
            );
            assert_eq!(args["attempts"][0]["status"], "WorkerFailure");
        }
        let final_command = scan.actions[0].cmds.last_mut().unwrap();
        final_command.client_start_us = None;
        final_command.wall_time_us = None;
        assert_eq!(
            fixture_args(&scan)["winner"],
            json!({"status": "Unknown"}),
            "a recorded outcome must not require fabricated command boundaries"
        );
    }
}

/// `LocalCommand.environment_rule` as `args.env_rule`, or `None` when no rule applied.
fn env_rule_name(rule: i32) -> Option<&'static str> {
    match EnvironmentRule::try_from(rule).ok()? {
        EnvironmentRule::Unspecified => None,
        EnvironmentRule::InheritExceptExclusions => Some("inherit_except_exclusions"),
        EnvironmentRule::TestAllowlist => Some("test_allowlist"),
        EnvironmentRule::Cleared => Some("cleared"),
    }
}

/// The final command's measured exit/signal, independent of action failure
/// (for example, a successful command can fail to produce required outputs).
fn exit_sig(a: &crate::ingest::scan::ActionRec) -> (Option<i64>, Option<i64>) {
    match a.last.signed_exit_code {
        None => (None, None),
        // negate AFTER widening: i32::MIN has no i32 negation
        Some(sec) if sec < 0 => (Some(0), Some(-i64::from(sec))),
        Some(sec) => (Some(i64::from(sec)), Some(0)),
    }
}

/// The run-level values every action record repeats, resolved once.
struct EventCtx<'a> {
    root: &'a str,
    run: &'a str,
    cfgs: &'a [String],
    categories: &'a [String],
}

/// Recover an omitted local command only from same-kind, same-digest starts
/// that agree on argv. Resource-control restarts can produce several starts
/// for one report; temporal adjacency and start/report indices do not pair
/// them. Unknown/remote reports must not borrow an earlier local command.
fn selected_argv<'a>(
    last: &'a crate::ingest::scan::LastCmd,
    stages: &'a [StageRec],
) -> &'a [String] {
    if let Some(argv) = &last.argv {
        return argv;
    }
    let Some(digest) = last.local_digest.as_deref().filter(|d| !d.is_empty()) else {
        return &[];
    };
    let mut selected: Option<&[String]> = None;
    for stage in stages {
        let Some(command) = stage.local_command() else {
            continue;
        };
        if stage.name != "Local.Execute" || command.digest.as_deref() != Some(digest) {
            continue;
        }
        let argv = command.argv.as_slice();
        if argv.is_empty() {
            continue;
        }
        if selected.is_some_and(|previous| previous != argv) {
            return &[];
        }
        selected = Some(argv);
    }
    selected.unwrap_or(&[])
}

/// One finished action -> one `cat:"recipe"` X record, fully stamped
/// (name, serial, lane).
fn action_event(
    a: &crate::ingest::scan::ActionRec,
    stages: &[StageRec],
    ctx: &EventCtx<'_>,
    name: &str,
    serial: usize,
    lane: usize,
) -> serde_json::Map<String, Value> {
    let last = &a.last;
    let (exit, sig) = exit_sig(a);

    let argv = selected_argv(last, stages);

    let ek = a.execution_kind;
    let reused_execution = CACHE_KINDS.contains(&ek) || last.reused;
    let cfg = &ctx.cfgs[a.cfg as usize];
    let mut args = serde_json::Map::new();
    args.insert("target".to_owned(), json!(a.full_target));
    args.insert("src".to_owned(), json!(ctx.categories[a.category as usize]));
    args.insert("argv".to_owned(), json!(argv));
    if let Some(cwd) = &last.cwd {
        args.insert("cwd".to_owned(), json!(cwd));
    }
    if let Some(rule) = env_rule_name(last.env_rule) {
        args.insert("env_rule".to_owned(), json!(rule));
    }
    args.insert("dir".to_owned(), json!(ctx.root));
    args.insert("exit".to_owned(), json!(exit));
    args.insert("sig".to_owned(), json!(sig));
    args.insert("makelevel".to_owned(), json!(0));
    args.insert("recurse".to_owned(), json!(false));
    args.insert("host".to_owned(), json!("buck2"));
    args.insert("v".to_owned(), json!(1));
    args.insert("run".to_owned(), json!(ctx.run));
    args.insert("serial".to_owned(), json!(serial.to_string()));
    // The source ActionExecution identity, independent of display ordering.
    args.insert("span_id".to_owned(), json!(a.sid));
    if a.failed {
        args.insert("failed".to_owned(), json!(true));
        // a test process is failed, with no kind of error, where only a test case of it failed
        if !a.error_kind.is_empty() {
            args.insert("error_kind".to_owned(), json!(a.error_kind));
        }
    }
    if let Some(reference) = a.execution {
        args.insert(
            "execution".to_owned(),
            json!({"schema": 1, "reference": reference}),
        );
    }
    args.insert("activity".to_owned(), action_activity(stages, a.ts));
    args.insert("slot".to_owned(), json!(lane));
    args.insert("kind".to_owned(), json!(exec_kind_name(ek)));
    args.insert("rule".to_owned(), json!(action_kind_name(a.kind)));
    // Keep the producer enum, not a guess from allows_cache_upload. Zero has
    // no reason/presence information in older logs. Nonzero unknown values
    // survive so newer producers do not silently become "not uploaded".
    for (key, outcome) in [
        ("cache_upload_result", a.cache_upload_result),
        (
            "dep_file_cache_upload_result",
            a.dep_file_cache_upload_result,
        ),
    ] {
        if outcome != 0 {
            args.insert(key.to_owned(), json!(outcome));
        }
    }
    if !cfg.is_empty() {
        args.insert("cfg".to_owned(), json!(cfg));
    }
    if a.invalidated {
        args.insert(
            "why".to_owned(),
            json!("inputs changed (buck2 invalidation tracking)"),
        );
    }
    if let Some(w) = a.wall_time_us {
        args.insert("wall_time_us".to_owned(), json!(w));
    }
    if reused_execution {
        args.insert("execution_metadata".to_owned(), json!("reused"));
        let historical: serde_json::Map<String, Value> = [
            ("exec_us", last.exec_us),
            ("input_fetch_us", last.input_fetch_us),
            ("server_upload_us", last.upload_us),
            ("worker_wall_us", last.worker_wall_us),
            ("hashing_us", last.hashing_us),
            ("worker_bytes_in", last.worker_bytes_in.map(|b| b as i64)),
            ("worker_bytes_out", last.worker_bytes_out.map(|b| b as i64)),
        ]
        .into_iter()
        .filter_map(|(key, value)| value.map(|v| (key.to_owned(), json!(v))))
        .collect();
        if !historical.is_empty() {
            args.insert("historical_execution".to_owned(), Value::Object(historical));
        }
    } else if let Some(x) = last.exec_us {
        args.insert("exec_us".to_owned(), json!(x));
    }
    if let Some(peak) = last.mem_peak {
        if peak != 0 {
            args.insert("maxrss".to_owned(), json!(peak));
        }
    }
    for (key, v) in [
        ("cpu_us", last.cpu_us),
        ("cpu_user_us", last.cpu_user_us),
        ("cpu_sys_us", last.cpu_sys_us),
    ] {
        if let Some(v) = v.filter(|_| !reused_execution) {
            if v != 0 {
                args.insert(key.to_owned(), json!(v));
            }
        }
    }
    if last.elastic && !reused_execution {
        args.insert("elastic".to_owned(), json!(true));
    }
    if let Some(d) = &a.digest {
        args.insert("digest".to_owned(), json!(d));
    }

    if a.cmds.len() > 1 {
        args.insert("tries".to_owned(), json!(a.cmds.len()));
        let mut attempts = Vec::new();
        let mut statuses = Vec::new();
        for c in &a.cmds[..a.cmds.len() - 1] {
            statuses.push(c.status.to_owned());
            let mut at = serde_json::Map::new();
            at.insert("status".to_owned(), json!(c.status));
            if let Some(w) = c.wall_time_us {
                at.insert("dur_us".to_owned(), json!(w));
            }
            if let Some(st) = c.start_us {
                at.insert("start".to_owned(), json!(st));
            }
            if let Some(cs) = c.client_start_us {
                at.insert("client_start".to_owned(), json!(cs));
            }
            if c.elastic {
                at.insert("elastic".to_owned(), json!(true));
            }
            attempts.push(Value::Object(at));
        }
        args.insert("attempts".to_owned(), Value::Array(attempts));
        args.insert("attempt_status".to_owned(), json!(statuses));
    }
    // Keep the final command's boundaries and recorded outcome together.
    // The legacy `winner` key does not guarantee success. Action-level
    // `wall_time_us` is not this command's interval.
    if let Some(winner) = a.cmds.last() {
        let mut timing = serde_json::Map::new();
        timing.insert("status".to_owned(), json!(winner.status));
        if let Some(cs) = winner.client_start_us {
            timing.insert("client_start".to_owned(), json!(cs));
        }
        if let Some(dur) = winner.wall_time_us {
            timing.insert("dur_us".to_owned(), json!(dur));
        }
        args.insert("winner".to_owned(), Value::Object(timing));
    }

    let cache_query = stage_us(stages, &["CacheQuery"]);
    if CACHE_KINDS.contains(&ek) {
        let mut cache = serde_json::Map::new();
        cache.insert("hit".to_owned(), json!(true));
        cache.insert("kind".to_owned(), json!(exec_kind_name(ek)));
        cache.insert("bytes".to_owned(), json!(a.output_size));
        if let Some(q) = cache_query {
            cache.insert("lookup_us".to_owned(), json!(q));
        }
        args.insert("cache".to_owned(), Value::Object(cache));
    }

    // --- args.re ------------------------------------------------
    let mut re = serde_json::Map::new();
    if let Some(local_cache) = local_cache_diagnostics(stages) {
        re.insert("local_cache".to_owned(), local_cache);
    }
    if let Some(query) = cache_diagnostics(
        stages,
        "CacheQuery",
        ["permit_wait_us", "sdk_us"],
        |details| match details {
            StageDetails::CacheQuery(q) => Some([Some(q.slot_wait_us), Some(q.remote_lookup_us)]),
            _ => None,
        },
    ) {
        re.insert("cache_query".to_owned(), query);
    }
    if let Some(hit) = cache_diagnostics(
        stages,
        "CacheHit",
        [
            "tree_admission_us",
            "tree_fetch_us",
            "local_bookkeeping_us",
            "declare_us",
            "tree_count",
        ],
        |details| match details {
            StageDetails::CacheHit(h) => Some([
                h.tree_admission_us,
                h.tree_fetch_us,
                h.local_bookkeeping_us,
                h.declare_us,
                Some(h.tree_count),
            ]),
            _ => None,
        },
    ) {
        re.insert("cache_hit".to_owned(), hit);
    }
    let invalid_cache_timings = stages.iter().filter(|s| s.cache_timings_invalid).count();
    if invalid_cache_timings != 0 {
        re.insert(
            "invalid_cache_timing_records".to_owned(),
            json!(invalid_cache_timings),
        );
    }
    // RemoteCommand.queue_time measures this client's QUEUED state.
    // Metadata.queue_duration spans FIRST enqueue -> final worker start:
    // earlier worker failures/retries/backoff can dominate that interval.
    // Preserve it as a receipt, never as a measured queue budget.
    let queue = last
        .remote_queue_us
        .filter(|q| *q >= 0)
        .or_else(|| stage_union_us(stages, a.ts, a.dur, |s| s.name == "Re.Queue"));
    if let Some(q) = queue {
        re.insert("queue_us".to_owned(), json!(q));
    }
    if let Some(q) = last.queue_us.filter(|_| last.remote) {
        re.insert("reported_first_enqueue_to_worker_us".to_owned(), json!(q));
    }
    if let Some(n) = last.attempts {
        re.insert("execution_attempts".to_owned(), json!(n));
    }
    if let Some(us) = last.final_queue_us {
        re.insert("final_queue_us".to_owned(), json!(us));
    }
    for (key, cancelled_only) in [
        ("worker_download_wait_us", false),
        ("worker_download_cancelled_wait_us", true),
    ] {
        if let Some(us) = stage_union_us(stages, a.ts, a.dur, |s| {
            s.name == "Re.WorkerDownload" && (!cancelled_only || s.cancelled)
        }) {
            re.insert(key.to_owned(), json!(us));
        }
    }
    let cancelled: Vec<_> = stages
        .iter()
        .filter(|s| s.cancelled)
        .filter_map(|s| {
            clipped_stage(s, a.ts, a.dur)
                .map(|(ts, end)| json!({"name": s.name, "ts": ts, "dur": end.saturating_sub(ts)}))
        })
        .collect();
    if !cancelled.is_empty() {
        re.insert("cancelled_stages".to_owned(), json!(cancelled));
    }
    // WorkerDownload is a client-observed remote progress state, which
    // may outlive a failed fetch and overlap local fallback. It is not a
    // missing worker transfer measurement and must not be added to the
    // successful worker's input-fetch timing or promoted from a cache hit.
    let worker_fetch = last.input_fetch_us.filter(|f| !reused_execution && *f >= 0);
    let fetch = worker_fetch.or_else(|| {
        stage_union_us(stages, a.ts, a.dur, |s| {
            s.name == "Local.MaterializeInputs" && !s.cancelled
        })
    });
    if let Some(f) = fetch {
        re.insert("input_fetch_us".to_owned(), json!(f));
    }
    if let Some(x) = last.exec_us.filter(|_| !reused_execution) {
        re.insert("exec_us".to_owned(), json!(x));
    }
    if let Some(u) = last.upload_us.filter(|_| !reused_execution) {
        re.insert("server_upload_us".to_owned(), json!(u));
    }
    if let Some(w) = last.worker_wall_us.filter(|_| !reused_execution) {
        re.insert("worker_wall_us".to_owned(), json!(w));
    }
    for (key, bytes) in [
        ("worker_bytes_in", last.worker_bytes_in),
        ("worker_bytes_out", last.worker_bytes_out),
    ] {
        if let Some(b) = bytes.filter(|_| !reused_execution) {
            re.insert(key.to_owned(), json!(b));
        }
    }
    let input_upload = stage_us(stages, &["ReUpload"]);
    if let Some(u) = input_upload {
        re.insert("input_upload_us".to_owned(), json!(u));
    }
    // ReUpload sub-stages: timing fields and classification counts sum
    // across firings zero-suppressed; `iu_digests_queried` and the
    // recorded batch size keep zeros (a suppressed zero batch would fall
    // back to the declared-size proxy and price a transfer that never
    // happened).
    let mut invalid_counter_fields = Vec::new();
    {
        let mut sums = FxHashMap::default();
        let mut keeps = FxHashMap::default();
        for s in stages {
            let Some(StageDetails::Upload(ru)) = &s.details else {
                continue;
            };
            if let Some(p) = &ru.stats {
                // `iu_materialize_us` is gathering the files to send: asking the materializer
                // where each one is, then materializing those not on disk yet. The first part is
                // also shown on its own.
                for (k, v) in [
                    ("iu_sem_wait_us", p.slot_wait_us),
                    ("iu_find_missing_us", p.find_missing_us),
                    (
                        "iu_materialize_us",
                        p.materializer_query_us.saturating_add(p.materialize_us),
                    ),
                    ("iu_materializer_query_us", p.materializer_query_us),
                    ("iu_cas_call_us", p.cas_write_us),
                    ("iu_digests_absent", p.digests_missing),
                ] {
                    add_counter(&mut sums, k, v);
                }
                add_counter(&mut keeps, "iu_digests_queried", p.digests_queried);
            }
            if let Some(v) = ru.bytes_uploaded {
                add_counter(&mut keeps, "iu_bytes_uploaded", v);
            }
        }
        emit_counters(&mut re, sums, false, &mut invalid_counter_fields);
        emit_counters(&mut re, keeps, true, &mut invalid_counter_fields);
    }
    if let Some(s) = stage_us(stages, &["ReSubmit"]) {
        re.insert("submit_us".to_owned(), json!(s));
        let mut sums = FxHashMap::default();
        let mut permits_min: Option<u64> = None;
        for st in stages {
            let Some(StageDetails::Submit(rs)) = &st.details else {
                continue;
            };
            for (k, v) in [
                ("rs_exec_sem_wait_us", rs.slot_wait_us),
                ("rs_request_prep_us", rs.request_prep_us),
                ("rs_rpc_open_us", rs.rpc_open_us),
            ] {
                add_counter(&mut sums, k, v);
            }
            let p = rs.free_slots_hint;
            permits_min = Some(permits_min.map_or(p, |m| m.min(p)));
        }
        emit_counters(&mut re, sums, false, &mut invalid_counter_fields);
        if let Some(p) = permits_min {
            re.insert("rs_exec_sem_permits_available".to_owned(), json!(p));
        }
    }
    if !invalid_counter_fields.is_empty() {
        invalid_counter_fields.sort_unstable();
        re.insert(
            "invalid_counter_fields".to_owned(),
            json!(invalid_counter_fields),
        );
    }
    // UPLOADING_OUTPUT is a client-observed worker state, not a daemon
    // receipt-processing queue. Prefer the current worker's measured output
    // duration in stage totals; retain state observation separately, including
    // its original positioned interval in activity.
    let worker_upload_wait = stage_union_us(stages, a.ts, a.dur, |s| s.name == "Re.WorkerUpload");
    if let Some(w) = worker_upload_wait {
        re.insert("worker_upload_wait_us".to_owned(), json!(w));
    }
    let worker_upload = last.upload_us.filter(|u| !reused_execution && *u >= 0);
    let output_upload = worker_upload.or(worker_upload_wait);

    // Positioned gap map over the stage intervals, clipped to the
    // action span; interval union, not wall subtraction.
    let mut intervals: Vec<(i64, i64)> = stages
        .iter()
        .filter_map(|s| clipped_stage(s, a.ts, a.dur))
        .filter(|(s, e)| e > s)
        .collect();
    intervals.sort_unstable();
    let merged = merge_intervals(&intervals);
    if !merged.is_empty() {
        let gap_pre = merged[0].0.saturating_sub(a.ts).max(0);
        let mut gap_inter: i64 = 0;
        for w in merged.windows(2) {
            gap_inter = gap_inter.saturating_add(w[1].0.saturating_sub(w[0].1).max(0));
        }
        let gap_post =
            a.ts.saturating_add(a.dur)
                .saturating_sub(merged.last().unwrap().1)
                .max(0);
        if gap_pre != 0 || gap_inter != 0 || gap_post != 0 {
            re.insert("gap_pre_us".to_owned(), json!(gap_pre));
            re.insert("gap_inter_us".to_owned(), json!(gap_inter));
            re.insert("gap_post_us".to_owned(), json!(gap_post));
            for (key, us) in [
                ("prepare_command_us", a.prepare_us),
                ("finish_action_us", a.finish_us),
            ] {
                if let Some(us) = us {
                    re.insert(key.to_owned(), json!(us));
                }
            }
        }
    }

    if matches!(ek, 2 | 11 | 12 | 13) || last.remote {
        re.insert("kind".to_owned(), json!(exec_kind_name(ek)));
        args.insert("re".to_owned(), Value::Object(re));
    } else if !re.is_empty()
        && (queue.unwrap_or(0) != 0
            || input_upload.unwrap_or(0) != 0
            || output_upload.is_some()
            || re.contains_key("worker_download_wait_us")
            || re.contains_key("cancelled_stages")
            || re.contains_key("gap_pre_us")
            || re.contains_key("cache_query")
            || re.contains_key("cache_hit")
            || re.contains_key("local_cache")
            || re.contains_key("invalid_cache_timing_records"))
    {
        args.insert("re".to_owned(), Value::Object(re));
    }

    // --- args.stages ---------------------------------------------
    let mut st = serde_json::Map::new();
    // These are positioned client observations, including recorded cancellation,
    // not completed-work counters. Zero is evidence; absence is not zero.
    for (name, key) in [
        ("CacheHit", "cache_hit_us"),
        ("Prepare", "prepare_us"),
        ("Local.FinalizeOutputs", "local_finalize_outputs_us"),
    ] {
        if let Some(elapsed) = stage_union_us(stages, a.ts, a.dur, |s| s.name == name) {
            st.insert(key.to_owned(), json!(elapsed));
        }
    }
    if let Some(elapsed) = stage_union_us(stages, a.ts, a.dur, |s| {
        matches!(
            s.name,
            "CasArtifact.CheckExpiration"
                | "CasArtifact.ExtendExpiration"
                | "CasArtifact.RecheckExpiration"
                | "CasArtifact.TreeMetadata"
                | "CasArtifact.DeclareOutputs"
        )
    }) {
        st.insert("cas_artifact_us".to_owned(), json!(elapsed));
    }
    if let Some(elapsed) = stage_union_us(stages, a.ts, a.dur, |s| {
        super::scan::is_local_cache_stage(s.name)
    }) {
        st.insert("local_cache_check_us".to_owned(), json!(elapsed));
    }
    if let Some(q) = cache_query {
        insert_nonzero(&mut st, "cache_query_us", q);
    }
    if let Some(q) = queue {
        st.insert("queue_us".to_owned(), json!(q));
    }
    if let Some(f) = fetch {
        st.insert("materialize_us".to_owned(), json!(f));
        if worker_fetch.is_none() {
            st.insert("materialize_source".to_owned(), json!("client_span"));
        }
    }
    if let Some(h) = last.hashing_us.filter(|_| !reused_execution) {
        insert_nonzero(&mut st, "hashing_us", h);
        if h >= 0 && last.hashing_local_outputs {
            st.insert("hashing_source".to_owned(), json!("local_outputs"));
        }
    }
    if reused_execution {
        if let Some(x) = local_execution_us(stages, a.ts, a.dur) {
            st.insert("execute_us".to_owned(), json!(x));
            st.insert("execute_source".to_owned(), json!("client_span"));
        }
    } else if let Some(x) = last.exec_us {
        insert_nonzero(&mut st, "execute_us", x);
    }
    insert_nonzero(&mut st, "input_upload_us", input_upload.unwrap_or(0));
    if let Some(upload) = output_upload {
        st.insert("upload_us".to_owned(), json!(upload));
        st.insert(
            "upload_source".to_owned(),
            json!(if worker_upload.is_some() {
                "worker"
            } else {
                "client_state"
            }),
        );
    }
    insert_nonzero(
        &mut st,
        "download_us",
        stage_us(stages, &["Re.Download"]).unwrap_or(0),
    );
    insert_nonzero(
        &mut st,
        "local_queue_us",
        local_queue_us(stages, a.ts, a.dur, None).unwrap_or(0),
    );
    if a.dur > 0 {
        let covered = merged
            .iter()
            .fold(0i64, |sum, (s, e)| sum.saturating_add(e.saturating_sub(*s)));
        let daemon = a.dur.saturating_sub(covered);
        if daemon > 1000 {
            st.insert("daemon_us".to_owned(), json!(daemon));
        }
    }
    if !st.is_empty() {
        args.insert("stages".to_owned(), Value::Object(st));
    }
    if let Some(b) = a.input_files_bytes {
        if b != 0 {
            args.insert("bytes_in".to_owned(), json!(b));
        }
    }
    if a.output_size != 0 {
        args.insert("bytes_out".to_owned(), json!(a.output_size));
    }

    let mut obj = serde_json::Map::new();
    obj.insert("ph".to_owned(), json!("X"));
    obj.insert("cat".to_owned(), json!("recipe"));
    obj.insert("name".to_owned(), json!(name));
    obj.insert("ts".to_owned(), json!(a.ts));
    obj.insert("dur".to_owned(), json!(a.dur));
    obj.insert("pid".to_owned(), json!(PID));
    obj.insert("tid".to_owned(), json!(lane));
    obj.insert("args".to_owned(), Value::Object(args));
    obj
}

/// The most test cases of one test process that its row names. Of a process with more, the
/// row names those that did not pass before those that did: a failure is not the one left
/// out.
const MAX_TEST_RESULTS: usize = 5_000;

/// How many of `cases` ended in each way, by the name of the status, and what their own
/// durations add up to: nothing where no result has a duration.
fn case_figures<'a>(
    cases: impl Iterator<Item = &'a Case>,
) -> (BTreeMap<Cow<'static, str>, usize>, Option<i64>) {
    let mut statuses = BTreeMap::new();
    let mut case_us = None;
    for result in cases.filter_map(|case| case.result) {
        *statuses.entry(status_name(result.status)).or_default() += 1;
        if let Some(dur) = result.dur_us {
            case_us = Some(case_us.unwrap_or(0i64).saturating_add(dur));
        }
    }
    (statuses, case_us)
}

/// One test listing or test process -> one `cat:"test"` X record. It is the record of an
/// action in all that an action has, because [`action_event`] makes it, so that `args` means
/// what an action's means. `args.test` holds what only a test has.
fn test_event(
    t: &TestRec,
    ctx: &EventCtx<'_>,
    name: &str,
    serial: usize,
    lane: usize,
) -> serde_json::Map<String, Value> {
    let category = [match t.what {
        What::Listing => crate::types::TEST_LISTING_CATEGORY,
        What::Run => "test_run",
    }
    .to_owned()];
    let own = EventCtx {
        cfgs: std::slice::from_ref(&t.cfg),
        categories: &category,
        ..*ctx
    };
    let mut obj = action_event(&t.rec, &t.stages, &own, name, serial, lane);
    obj.insert("cat".to_owned(), json!("test"));

    let mut test = serde_json::Map::new();
    test.insert("suite".to_owned(), json!(t.suite));
    match t.what {
        What::Listing => {
            test.insert("what".to_owned(), json!("listing"));
        }
        What::Run => {
            test.insert("what".to_owned(), json!("run"));
            test.insert("cases".to_owned(), json!(t.cases.len()));
            let mut cases: Vec<&Case> = t.cases.iter().collect();
            if cases.len() > MAX_TEST_RESULTS {
                // Where cases are left out, those that failed come first, then the others
                // that did not pass, then those that passed, in the log's order within each:
                // a case is left out only where none of a later group is kept.
                cases.sort_by_key(|case| match (case.failed(), case.passed()) {
                    (true, _) => 0,
                    (false, false) => 1,
                    (false, true) => 2,
                });
            }
            let results: Vec<Value> = cases
                .into_iter()
                .take(MAX_TEST_RESULTS)
                .map(|case| {
                    json!([
                        case.name,
                        case.result.map(|result| status_name(result.status)),
                        case.result.and_then(|result| result.dur_us),
                    ])
                })
                .collect();
            test.insert("results".to_owned(), Value::Array(results));
            if t.cases.len() > MAX_TEST_RESULTS {
                test.insert(
                    "results_omitted".to_owned(),
                    json!(t.cases.len() - MAX_TEST_RESULTS),
                );
            }
            let (statuses, case_us) = case_figures(t.cases.iter());
            test.insert("statuses".to_owned(), json!(statuses));
            if let Some(case_us) = case_us {
                test.insert("case_us".to_owned(), json!(case_us));
            }
        }
    }
    for (key, instructions) in [
        ("instructions_user", t.instructions_user),
        ("instructions_kernel", t.instructions_kernel),
    ] {
        if let Some(instructions) = instructions {
            test.insert(key.to_owned(), json!(instructions));
        }
    }
    if let Some(Value::Object(args)) = obj.get_mut("args") {
        args.insert("test".to_owned(), Value::Object(test));
    }
    obj
}

/// Whether a stage is a wait for a slot on the build machine that the command then got: in
/// the local executor's queue, or for a local resource. A wait that was cancelled led to
/// nothing.
fn is_local_wait(stage: &StageRec) -> bool {
    !stage.cancelled && matches!(stage.name, "Local.Queued" | "Local.AcquireLocalResource")
}

/// How long the command of a row that starts at `start` and lasts `dur` did nothing but
/// wait for a slot on the build machine. `None` for a row with no such wait.
///
/// It is what the waits add to the time that the row's other stages cover, and its holds:
/// `held` is what buck2's memory-pressure scheduler did to the command. So no stretch is
/// counted twice. What a hold covers of a wait is the hold's time. And where an attempt of
/// the command on another machine was in a recorded state while this one waited, the
/// command was doing that.
fn local_queue_us(
    stages: &[StageRec],
    start: i64,
    dur: i64,
    held: Option<&RowGuard>,
) -> Option<i64> {
    if !stages.iter().any(is_local_wait) {
        return None;
    }
    let holds = held.map_or(&[][..], |held| &held.holds);
    let covered = |with_the_waits: bool| {
        let mut spans: Vec<(i64, i64)> = stages
            .iter()
            .filter(|stage| with_the_waits || !is_local_wait(stage))
            .filter_map(|stage| clipped_stage(stage, start, dur))
            .chain(holds.iter().map(|hold| (hold.start, hold.end)))
            .collect();
        spans.sort_unstable();
        let covered = merge_intervals(&spans).into_iter();
        covered.fold(0i64, |sum, (from, to)| sum.saturating_add(to - from))
    };
    Some(covered(true) - covered(false))
}

/// Whether a stage is the test's own command running, here or on a remote worker.
fn test_ran(stage: &StageRec) -> bool {
    matches!(
        stage.name,
        "Local.Execute" | "Local.WorkerExecute" | "Re.Execute"
    )
}

/// The most of `intervals` that hold at one time. One that ends as another starts does not
/// hold with it.
fn most_at_once(intervals: &[(i64, i64)]) -> usize {
    let mut edges: Vec<(i64, i32)> = intervals
        .iter()
        .flat_map(|&(start, end)| [(start, 1), (end, -1)])
        .collect();
    // an end sorts before a start at the same time
    edges.sort_unstable();
    let mut most = 0;
    let mut now = 0;
    for (_, step) in edges {
        now += step;
        most = most.max(now);
    }
    most as usize
}

/// What `run_end` says of the tests of a command: nothing for a command with none.
///
/// A test process ran for as long as its own command executed, as the executor's stages
/// under its span record it: `ran_start_us`, `ran_end_us`, `at_once` and `process_us` are
/// of those times. A process's span is longer: it starts with the wait for a slot and for
/// the inputs. A command that was killed and run again executed twice, and counts
/// both times.
///
/// `local_queue_us` is how long the processes waited for a slot on the build machine,
/// together, as the stage of that name in each of their rows has it: `held` is what
/// buck2's memory-pressure scheduler did to each test, by its place among the tests.
fn tests_summary(tests: &Tests, held: &FxHashMap<usize, RowGuard>) -> Option<Value> {
    if tests.rows.is_empty() && tests.unattributed == 0 && tests.whole == 0 && tests.torn == 0 {
        return None;
    }
    let runs = || tests.rows.iter().filter(|t| t.what == What::Run);
    let bounds = |rows: &mut dyn Iterator<Item = &TestRec>| {
        rows.map(|t| (t.rec.ts, t.rec.ts.saturating_add(t.rec.dur)))
            .reduce(|(start, end), (ts, to)| (start.min(ts), end.max(to)))
    };
    let mut out = serde_json::Map::new();
    let mut put = |key: &str, value: Value| {
        out.insert(key.to_owned(), value);
    };
    put("processes", json!(runs().count()));
    put("listings", json!(tests.rows.len() - runs().count()));
    put("cases", json!(runs().map(|t| t.cases.len()).sum::<usize>()));
    let (statuses, case_us) = case_figures(runs().flat_map(|t| &t.cases));
    put("statuses", json!(statuses));
    if let Some(case_us) = case_us {
        put("case_us", json!(case_us));
    }
    put("unattributed", json!(tests.unattributed));
    if !tests.unattributed_statuses.is_empty() {
        put("unattributed_statuses", json!(tests.unattributed_statuses));
    }
    put("whole", json!(tests.whole));
    if !tests.whole_statuses.is_empty() {
        put("whole_statuses", json!(tests.whole_statuses));
    }
    if tests.torn != 0 {
        put("torn", json!(tests.torn));
    }
    // a process whose result a cache served did not run
    let served = |t: &&TestRec| CACHE_KINDS.contains(&t.rec.execution_kind) || t.rec.last.reused;
    let cached = runs().filter(served).count();
    if cached != 0 {
        put("cached", json!(cached));
    }
    if let Some((start, end)) = bounds(&mut tests.rows.iter()) {
        put("start_us", json!(start));
        put("end_us", json!(end));
    }
    if let Some((start, end)) = bounds(&mut runs()) {
        put("process_start_us", json!(start));
        put("process_end_us", json!(end));
    }
    let ran: Vec<(i64, i64)> = runs()
        .flat_map(|t| {
            t.stages
                .iter()
                .filter(|stage| test_ran(stage))
                .filter_map(|stage| clipped_stage(stage, t.rec.ts, t.rec.dur))
        })
        .filter(|(start, end)| end > start)
        .collect();
    let ran_bounds = ran
        .iter()
        .copied()
        .reduce(|(start, end), (from, to)| (start.min(from), end.max(to)));
    if let Some((start, end)) = ran_bounds {
        put("ran_start_us", json!(start));
        put("ran_end_us", json!(end));
        put("at_once", json!(most_at_once(&ran)));
        let process_us = runs()
            .filter_map(|t| stage_union_us(&t.stages, t.rec.ts, t.rec.dur, test_ran))
            .fold(0i64, i64::saturating_add);
        put("process_us", json!(process_us));
    }
    let waited = tests
        .rows
        .iter()
        .enumerate()
        .filter(|(_, t)| t.what == What::Run)
        .filter_map(|(place, t)| local_queue_us(&t.stages, t.rec.ts, t.rec.dur, held.get(&place)))
        .fold(0i64, i64::saturating_add);
    if waited != 0 {
        put("local_queue_us", json!(waited));
    }
    if let Some(session) = &tests.session {
        put("session", json!(session));
    }
    if let Some(id) = &tests.session_id {
        put("session_id", json!(id));
    }
    if let Some(code) = tests.exit_code {
        put("exit", json!(code));
    }
    Some(Value::Object(out))
}

/// The most decisions about one command that its row keeps one by one, and the most holds,
/// and the most discarded runs: the first of each. The row counts the rest, so that a
/// command that is killed and run again without end makes no row too large to be read
/// back.
const GUARD_KEPT: usize = 1_000;

/// Says in the row of a command what buck2's memory-pressure scheduler did to it: `held`.
/// The row starts at `ts`, lasts `dur` and has `stages`.
///
/// `args.guard` has the holds, the runs that were discarded and the decisions, each by its
/// offset from the row's start: the first [`GUARD_KEPT`] of each, and in `more` how many
/// more there are and how long they lasted. Every total is of them all.
/// `args.stages` gains `memory_hold_us` and `discarded_run_us`,
/// and its residual `daemon_us` is then what neither a stage nor a hold covers. No stretch
/// is counted by two of the stages: what a discarded run or a remote stage covers of a hold
/// is the run's or the remote stage's, and the time for which a command was frozen inside
/// the run that counted is taken out of `execute_us`.
fn say_held(
    row: &mut serde_json::Map<String, Value>,
    held: &RowGuard,
    all: &guard::Guard,
    ts: i64,
    dur: i64,
    stages: &[StageRec],
) {
    let Some(Value::Object(args)) = row.get_mut("args") else {
        return;
    };
    let offset = |at: i64| at.saturating_sub(ts);
    let decisions: Vec<Value> = held
        .decisions
        .iter()
        .take(GUARD_KEPT)
        .map(|decided| {
            let event = &all.decisions[decided.event as usize];
            let mut said = serde_json::Map::new();
            said.insert("kind".to_owned(), json!(event.decision.name()));
            said.insert("offset_us".to_owned(), json!(offset(event.ts)));
            if !decided.in_a_hold {
                said.insert("unpaired".to_owned(), json!(true));
            }
            if let Some((start, end)) = decided.run {
                said.insert("run_offset_us".to_owned(), json!(offset(start)));
                said.insert("ran_us".to_owned(), json!(end - start));
            }
            for (key, value) in [
                ("memory", event.memory),
                ("memory_peak", event.memory_peak),
                ("all_memory", Some(event.all_memory)),
                ("pressure", Some(event.pressure)),
                ("running", Some(event.running)),
                ("suspended", Some(event.suspended)),
            ] {
                if let Some(value) = value {
                    said.insert(key.to_owned(), json!(value));
                }
            }
            Value::Object(said)
        })
        .collect();
    let holds: Vec<Value> = held
        .holds
        .iter()
        .take(GUARD_KEPT)
        .map(|hold| json!([hold.held.name(), offset(hold.start), hold.end - hold.start]))
        .collect();
    let discarded: Vec<Value> = held
        .discarded
        .iter()
        .take(GUARD_KEPT)
        .map(|(start, end)| json!([offset(*start), end - start]))
        .collect();
    let mut guard = serde_json::Map::new();
    guard.insert("version".to_owned(), json!(1));
    guard.insert("holds".to_owned(), Value::Array(holds));
    if !discarded.is_empty() {
        guard.insert("discarded".to_owned(), Value::Array(discarded));
    }
    guard.insert("events".to_owned(), Value::Array(decisions));
    // what the row does not keep one by one: how many, how long, and from when
    let more_holds = held.holds.iter().skip(GUARD_KEPT);
    let more_holds: Vec<(i64, i64)> = more_holds.map(|hold| (hold.start, hold.end)).collect();
    let more_discarded = held.discarded.get(GUARD_KEPT..).unwrap_or_default();
    let more_events = held.decisions.len().saturating_sub(GUARD_KEPT);
    let lasted = |of: &[(i64, i64)]| {
        of.iter()
            .fold(0i64, |sum, (start, end)| sum.saturating_add(end - start))
    };
    let mut more = serde_json::Map::new();
    if more_events != 0 {
        more.insert("events".to_owned(), json!(more_events));
    }
    for (key, of) in [("holds", &*more_holds), ("discarded", more_discarded)] {
        if !of.is_empty() {
            more.insert(key.to_owned(), json!(of.len()));
            more.insert(format!("{key}_us"), json!(lasted(of)));
        }
    }
    let starts = more_holds.iter().chain(more_discarded);
    if let Some(from) = starts.map(|(start, _)| offset(*start)).min() {
        more.insert("from_us".to_owned(), json!(from));
    }
    if !more.is_empty() {
        guard.insert("more".to_owned(), Value::Object(more));
    }
    guard.insert("held_us".to_owned(), json!(held.held_us));
    guard.insert("discarded_us".to_owned(), json!(held.discarded_us));
    if held.unpaired() != 0 {
        guard.insert("unpaired".to_owned(), json!(held.unpaired()));
    }
    args.insert("guard".to_owned(), Value::Object(guard));

    if held.holds.is_empty() {
        return;
    }
    // what a stage or a hold covers: the residual, and the gaps it is made of, are the rest
    let mut covered: Vec<(i64, i64)> = stages
        .iter()
        .filter_map(|s| clipped_stage(s, ts, dur))
        .chain(held.holds.iter().filter_map(|hold| {
            let end = ts.checked_add(dur)?;
            Some((hold.start.clamp(ts, end), hold.end.clamp(ts, end)))
        }))
        .filter(|(start, end)| end > start)
        .collect();
    covered.sort_unstable();
    let covered = merge_intervals(&covered);
    let gaps = [
        covered.first().map_or(0, |first| first.0 - ts),
        covered
            .windows(2)
            .fold(0i64, |sum, pair| sum.saturating_add(pair[1].0 - pair[0].1)),
        covered
            .last()
            .map_or(0, |last| ts.saturating_add(dur) - last.1),
    ];
    if let Some(Value::Object(re)) = args.get_mut("re")
        && re.contains_key("gap_pre_us")
    {
        let keys = ["gap_pre_us", "gap_inter_us", "gap_post_us"];
        if gaps == [0; 3] {
            // as for a row that never had a gap: the keys, and what is said of a gap alone
            for key in keys
                .into_iter()
                .chain(["prepare_command_us", "finish_action_us"])
            {
                re.remove(key);
            }
        } else {
            for (key, gap) in keys.into_iter().zip(gaps) {
                re.insert(key.to_owned(), json!(gap));
            }
        }
        if re.is_empty() {
            args.remove("re");
        }
    }
    let st = args
        .entry("stages")
        .or_insert_with(|| Value::Object(Default::default()));
    let Value::Object(st) = st else {
        return;
    };
    // what a discarded run or a remote stage covers of a hold is that stage's
    let hold_us = held.held_us - held.held_elsewhere_us;
    if hold_us > 0 {
        st.insert("memory_hold_us".to_owned(), json!(hold_us));
    }
    // and what a hold covers of the wait for a local slot is the hold's
    match local_queue_us(stages, ts, dur, Some(held)) {
        Some(waited) if waited > 0 => st.insert("local_queue_us".to_owned(), json!(waited)),
        _ => st.remove("local_queue_us"),
    };
    if !held.discarded.is_empty() {
        st.insert("discarded_run_us".to_owned(), json!(held.discarded_us));
    }
    if held.held_in_run_us > 0
        && let Some(ran) = st.get("execute_us").and_then(Value::as_i64)
    {
        st.insert(
            "execute_us".to_owned(),
            json!((ran - held.held_in_run_us).max(0)),
        );
    }
    let covered = covered
        .iter()
        .fold(0i64, |sum, (s, e)| sum.saturating_add(e.saturating_sub(*s)));
    let residual = dur.saturating_sub(covered);
    if residual > 1000 {
        st.insert("daemon_us".to_owned(), json!(residual));
    } else {
        st.remove("daemon_us");
    }
}

/// What `run_end` says of buck2's memory-pressure scheduler: nothing for a log that has no
/// event of it, which says nothing of whether a command was held.
fn guard_summary(all: &guard::Guard, held: &guard::Resolved) -> Option<Value> {
    if !all.recorded() {
        return None;
    }
    let rows = |of: guard::Held| held.rows().filter(|row| row.was(of)).count();
    let with_a_hold = |rows: &FxHashMap<usize, RowGuard>| {
        rows.values().filter(|row| !row.holds.is_empty()).count()
    };
    let sum = |of: fn(&RowGuard) -> i64| held.rows().map(of).fold(0i64, i64::saturating_add);
    let mut out = serde_json::Map::new();
    let mut put = |key: &str, value: Value| {
        out.insert(key.to_owned(), value);
    };
    put("version", json!(1));
    put("readings", json!(all.readings));
    put("decisions", json!(all.decisions.len()));
    put("unmatched", json!(held.unmatched));
    put(
        "unpaired",
        json!(held.rows().map(RowGuard::unpaired).sum::<u64>()),
    );
    for (key, count) in [
        ("ambiguous", held.ambiguous),
        ("other_command", all.other_command),
        ("unknown", all.unknown),
    ] {
        if count != 0 {
            put(key, json!(count));
        }
    }
    put("delayed_start", json!(rows(guard::Held::DelayedStart)));
    put("killed", json!(rows(guard::Held::Killed)));
    put("frozen", json!(rows(guard::Held::Frozen)));
    put("actions", json!(with_a_hold(&held.actions)));
    put("tests", json!(with_a_hold(&held.tests)));
    put("held_us", json!(sum(|row| row.held_us)));
    put("frozen_us", json!(sum(RowGuard::frozen_us)));
    put("discarded_us", json!(sum(|row| row.discarded_us)));
    if let Some(peak) = all.peak_memory {
        put("peak_memory", json!(peak));
        put("peak_memory_cache", json!(all.peak_cache));
        put("peak_memory_of", json!(all.events));
    }
    if all.switched_off {
        put("suspension", json!("disabled"));
    }
    Some(Value::Object(out))
}

/// The most steps of a command that its trace has rows for.
const MAX_STEP_ROWS: usize = 2_000;

/// A step of the command itself that has a row: a span that the command profile kept.
struct Step {
    ts: i64,
    dur: i64,
    /// What its row is called.
    name: String,
    /// What only a step has: the kind of its span, and what the log says of it.
    facts: serde_json::Map<String, Value>,
}

/// The steps of the command that have a row, in the order of their starts, and how many
/// more have none. A step is a span of one of the kinds of
/// [`crate::command_profile::OWN_WORK`] that lasted a millisecond or more. A trace has rows for [`MAX_STEP_ROWS`] at most: of more, the longest have them, so
/// that the timeline is right about where the command's time went.
///
/// Every command takes the daemon's gate, which is an `ExclusiveCommandWait` span. It is a
/// wait for another command, and a step, only where the log names that command.
fn command_steps(profile: &crate::command_profile::CommandProfile) -> (Vec<Step>, usize) {
    use std::cmp::Reverse;

    use crate::command_profile::is_own_work;
    let mut drawn: Vec<_> = profile
        .lifecycle
        .iter()
        .filter(|span| span.duration_us >= 1_000 && is_own_work(&span.kind, span.label.as_deref()))
        .filter_map(|span| {
            let called = crate::command_profile::own_work_name(&span.kind)?;
            Some((span, called, profile.absolute_us(span.start_offset_us)?))
        })
        .collect();
    let left_out = drawn.len().saturating_sub(MAX_STEP_ROWS);
    if left_out != 0 {
        drawn.sort_by_key(|(span, _, ts)| (Reverse(span.duration_us), *ts));
        drawn.truncate(MAX_STEP_ROWS);
    }
    drawn.sort_by_key(|(span, _, ts)| (*ts, span.duration_us));

    let mut steps = Vec::with_capacity(drawn.len());
    // steps of one name are told apart as actions of one name are
    let mut named: FxHashMap<String, u32> = FxHashMap::default();
    for (span, called, ts) in drawn {
        let mut name = called.to_owned();
        let mut facts = serde_json::Map::new();
        let mut put = |key: &str, value: &str| {
            facts.insert(key.to_owned(), json!(value));
        };
        put("what", &span.kind);
        let said = span.label.as_deref().filter(|said| !said.is_empty());
        match (span.kind.as_str(), said) {
            ("DiceBlockConcurrentCommand", Some(id)) => put("other_command", id),
            ("ExclusiveCommandWait", Some(command)) => put("command_name", command),
            ("ConnectToInstaller", Some(at)) => put("installer", at),
            ("SetupLocalResources", Some(target)) => put("target", target),
            // of the script, the log has the name of its function
            ("BxlExecution", Some(function)) => put("function", function),
            ("InstallEventInfo", Some(artifact)) => {
                name = format!("{called} {artifact}");
                put("artifact", artifact);
            }
            _ => {}
        }
        // where the file is that an install sent, whether or not the log names the file
        if let Some(path) = span.path.as_deref().filter(|path| !path.is_empty()) {
            put("path", path);
        }
        if span.cancelled {
            facts.insert("cancelled".to_owned(), json!(true));
        }
        let n = named.entry(name.clone()).or_insert(0);
        *n += 1;
        steps.push(Step {
            ts,
            dur: span.duration_us,
            name: display_name(&name, *n),
            facts,
        });
    }
    (steps, left_out)
}

/// The row of a step of the command itself, on the lane `lane` of the file.
fn step_event(step: &Step, ctx: &EventCtx<'_>, lane: usize) -> Value {
    json!({
        "ph": "X", "cat": "command", "name": step.name,
        "ts": step.ts, "dur": step.dur, "pid": PID, "tid": lane,
        "args": {
            "src": "command_step", "host": "buck2", "v": 1, "run": ctx.run, "slot": lane,
            "step": step.facts,
        },
    })
}

/// The action's row name: the converter suffixes ` ~N` to the Nth
/// action sharing a short name, leaving the first unsuffixed.
fn display_name(short: &str, ordinal: u32) -> String {
    if ordinal > 1 {
        format!("{short} ~{ordinal}")
    } else {
        short.to_owned()
    }
}

/// The same immutable projection is used by serial and parallel workers.
/// Lane assignment, duplicate ordinals and display serials are never recomputed
/// from completion order.
/// Points each entry of Buck's reported critical path at the trace's records of the actions
/// and the tests of its spans, by their position among the records the trace writes in
/// `order`. Lets a viewer open them when there is no dependency graph. An entry is linked by
/// the spans it names and by nothing else: one that names none points at nothing.
fn link_reported_path(
    profile: &mut crate::command_profile::CommandProfile,
    actions: &[Box<ActionRec>],
    tests: &[TestRec],
    slots: &[EvSlot],
    order: &[usize],
) {
    let Some(path) = profile.critical_path.as_mut() else {
        return;
    };
    let position: FxHashMap<u64, u32> = order
        .iter()
        .enumerate()
        .filter_map(|(pos, k)| {
            let slot = &slots[*k];
            let sid = match slot.kind {
                SlotKind::Action => actions[slot.idx].sid,
                SlotKind::Test => tests[slot.idx].rec.sid,
                SlotKind::Phase | SlotKind::Step => return None,
            };
            Some((sid, pos as u32))
        })
        .collect();
    for entry in &mut path.entries {
        entry.acts = entry
            .span_ids
            .iter()
            .filter_map(|sid| position.get(sid).copied())
            .collect();
    }
}

/// The row of the slot `e`. The row of an action is made once: making it gives up all of
/// the action that the graph is not worked out from. `test_names` are the names of the
/// tests' rows, `held` is what buck2's memory-pressure scheduler did to each row, and
/// `steps` are the steps of the command itself.
fn slot_event(
    e: &EvSlot,
    records: &Records,
    scan: &Scan,
    ctx: &EventCtx<'_>,
    ordinals: &[u32],
    test_names: &[String],
    held: &guard::Resolved,
    steps: &[Step],
) -> anyhow::Result<Value> {
    if e.kind == SlotKind::Step {
        Ok(step_event(&steps[e.idx], ctx, e.lane))
    } else if e.kind == SlotKind::Action {
        let ordinal = ordinals[e.idx];
        records.row(e.idx, scan, ordinal, |a, stages| {
            let mut row = action_event(
                a,
                stages,
                ctx,
                &display_name(a.short(), ordinal),
                e.idx + 1,
                e.lane,
            );
            if let Some(held) = held.actions.get(&e.idx) {
                say_held(&mut row, held, &scan.guard, a.ts, a.dur, stages);
            }
            Value::Object(row)
        })
    } else if e.kind == SlotKind::Test {
        // the tests are numbered after the actions
        let serial = records.cells.len() + e.idx + 1;
        let test = &scan.tests.rows[e.idx];
        let mut row = test_event(test, ctx, &test_names[e.idx], serial, e.lane);
        if let Some(held) = held.tests.get(&e.idx) {
            say_held(
                &mut row,
                held,
                &scan.guard,
                test.rec.ts,
                test.rec.dur,
                &test.stages,
            );
        }
        Ok(Value::Object(row))
    } else {
        let p = &scan.phases[e.idx];
        let mut obj = json!({
            "ph": "X", "cat": "phase", "name": p.kind,
            "ts": p.ts, "dur": p.dur, "pid": PID, "tid": e.lane,
            "args": {
                "detail": p.detail, "src": p.kind, "argv": [], "dir": ctx.root,
                "exit": 0, "sig": 0, "makelevel": 0, "recurse": false,
                "host": "buck2", "v": 1, "run": ctx.run, "slot": e.lane,
            },
        });
        if !p.rule.is_empty() {
            obj["args"]["rule"] = json!(p.rule);
        }
        Ok(obj)
    }
}

/// The actions of a scan while the rows of the trace are made of them.
///
/// The records of a large build are most of what a conversion holds, and a row is made of
/// each of them once. So the thread that makes an action's row frees its record and its
/// stages there and then, and keeps the little that the graph is worked out from
/// ([`GraphNode`]). What the rows are read into can then grow into the room they leave.
struct Records {
    /// One for each action, by its place in the scan. Each is written once, by whichever
    /// worker is given the action's row, while the other workers write theirs: a lock of
    /// its own for each is what lets them do so through a shared reference, with no
    /// `unsafe`. No worker waits for another's: one is held besides only for as long as
    /// it takes to move an action's dependencies out ([`Records::take_deps`]).
    cells: Vec<Mutex<Record>>,
}

enum Record {
    /// An action whose row is yet to be made, and the stages of its span unless more than
    /// one action has that span: those are left where the scan put them, for all of them.
    Whole(Box<ActionRec>, Vec<StageRec>),
    RowMade(Box<GraphNode>),
}

/// What the graph pass needs from one action: its name in the graph, and its dependencies.
struct GraphNode {
    name: String,
    deps: DepRec,
}

impl GraphNode {
    /// Takes the node out of `action`, which is `ordinal`th among the actions of its name.
    fn of(action: &mut ActionRec, ordinal: u32) -> Self {
        // An undeduplicated name is moved straight out of `full_target` rather than copied.
        let name = if ordinal > 1 {
            display_name(action.short(), ordinal)
        } else {
            let mut name = std::mem::take(&mut action.full_target);
            name.drain(..action.short_at as usize);
            name
        };
        GraphNode {
            name,
            deps: DepRec::take_from(action),
        }
    }
}

impl Records {
    /// Takes the actions out of `scan`, each with the stages of its span.
    fn take_from(scan: &mut Scan) -> Self {
        let mut seen = FxHashSet::default();
        seen.reserve(scan.actions.len());
        let shared: FxHashSet<u64> = scan
            .actions
            .iter()
            .filter(|action| !seen.insert(action.sid))
            .map(|action| action.sid)
            .collect();
        drop(seen);
        let cells = std::mem::take(&mut scan.actions)
            .into_iter()
            .map(|action| {
                let stages = if shared.contains(&action.sid) {
                    Vec::new()
                } else {
                    scan.stages.remove(&action.sid).unwrap_or_default()
                };
                Mutex::new(Record::Whole(action, stages))
            })
            .collect();
        // what is left is the stages of the spans that are shared, or that no action has
        scan.stages.shrink_to_fit();
        Self { cells }
    }

    /// Makes the row of the action `idx` with `make`, which is given the action and the
    /// stages of its span, and frees what only the row needed. `ordinal` is the action's
    /// place among the actions of its name.
    fn row<R>(
        &self,
        idx: usize,
        scan: &Scan,
        ordinal: u32,
        make: impl FnOnce(&ActionRec, &[StageRec]) -> R,
    ) -> anyhow::Result<R> {
        // no two threads make the same row, so this is not waited for
        let mut cell = self.cells[idx]
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let Record::Whole(action, own) = &mut *cell else {
            anyhow::bail!("the row of action {idx} was already made");
        };
        let stages = if own.is_empty() {
            scan.stages.get(&action.sid).map_or(&[][..], Vec::as_slice)
        } else {
            own
        };
        let made = make(action, stages);
        let node = Box::new(GraphNode::of(action, ordinal));
        *cell = Record::RowMade(node);
        Ok(made)
    }

    /// Takes the dependencies of the action `idx` out of its record, whether its row is
    /// made yet or not: no row holds them. This is how the graph is worked out by a thread
    /// of its own while the rows are made.
    fn take_deps(&self, idx: usize) -> DepRec {
        let mut cell = self.cells[idx]
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match &mut *cell {
            Record::Whole(action, _) => DepRec::take_from(action),
            Record::RowMade(node) => std::mem::take(&mut node.deps),
        }
    }

    /// What the graph is worked out from, action by action. `ordinals` are the actions'
    /// places among the actions of their names, for one whose row was never made.
    fn into_graph_nodes(self, ordinals: &[u32]) -> impl Iterator<Item = GraphNode> {
        self.cells.into_iter().zip(ordinals).map(|(cell, ordinal)| {
            match cell.into_inner().unwrap_or_else(PoisonError::into_inner) {
                Record::RowMade(node) => *node,
                Record::Whole(mut action, _) => GraphNode::of(&mut action, *ordinal),
            }
        })
    }
}

#[derive(Clone, Copy)]
struct ParallelEmit {
    workers: usize,
    records_per_job: usize,
    chunk_bytes: usize,
}

/// Zero workers selects the serial path. Production counts come from the
/// shared hardware policy; tests supply counts explicitly without environment
/// mutation. One worker remains useful on a two-core machine with a writer.
fn parallel_emit_options(workers: usize) -> Option<ParallelEmit> {
    (workers != 0).then_some(ParallelEmit {
        workers,
        records_per_job: 256,
        chunk_bytes: 256 * 1024,
    })
}

#[derive(Debug, Default)]
struct ParallelEmitStats {
    #[cfg(test)]
    workers: usize,
    records: usize,
    chunks: usize,
    bytes: u64,
    max_chunk_bytes: usize,
    max_chunk_records: usize,
    oversized_records: usize,
}

/// How a job of rows hands on what it made of a chunk of them: what it made, how many bytes
/// of text the chunk is, and how many rows it holds.
type HandOn<'a, M> = &'a mut dyn FnMut(M, usize, usize) -> anyhow::Result<()>;

/// What a worker hands on: `made` is what it made of a chunk of rows that was `bytes` long
/// and held `records` rows.
enum EmitChunk<M> {
    Data {
        made: M,
        bytes: usize,
        records: usize,
    },
    Done,
    Failed(anyhow::Error),
}

/// Renders the rows of `range` and gives them to `send`, a chunk at a time with its length
/// and the number of rows in it.
#[cfg(test)]
fn serialize_job(
    range: std::ops::Range<usize>,
    options: ParallelEmit,
    separator: &[u8],
    render: &impl Fn(usize, &mut Vec<u8>) -> anyhow::Result<()>,
    send: HandOn<'_, Vec<u8>>,
) -> anyhow::Result<()> {
    let mut send = |chunk: Vec<u8>, records: usize| {
        let bytes = chunk.len();
        send(chunk, bytes, records)
    };
    let mut chunk = Vec::with_capacity(options.chunk_bytes);
    let mut records = 0;
    let mut row = Vec::new();
    for index in range {
        row.clear();
        render(index, &mut row)?;
        row.extend_from_slice(separator);
        if records != 0 && row.len() > options.chunk_bytes - chunk.len() {
            send(std::mem::take(&mut chunk), records)?;
            chunk = Vec::with_capacity(options.chunk_bytes);
            records = 0;
        }
        if row.len() > options.chunk_bytes {
            // An individual record is indivisible. Emit it alone; do not keep
            // its unusually large scratch allocation for subsequent records.
            send(std::mem::take(&mut row), 1)?;
        } else {
            chunk.extend_from_slice(&row);
            records += 1;
            if row.capacity() > options.chunk_bytes {
                row = Vec::new();
            }
        }
    }
    if records != 0 {
        send(chunk, records)?;
    }
    Ok(())
}

#[cfg(test)]
fn write_parallel_records(
    w: &mut impl std::io::Write,
    count: usize,
    options: ParallelEmit,
    render: &(impl Fn(usize, &mut Vec<u8>) -> anyhow::Result<()> + Sync),
) -> anyhow::Result<ParallelEmitStats> {
    write_parallel_records_delimited(w, count, options, ROW_SEPARATOR, render)
}

/// What follows each row of an action or a phase in a trace. Every one of them is followed
/// by run_end, even without snapshots.
pub(super) const ROW_SEPARATOR: &[u8] = b",\n";

/// The rows of a trace where there are no workers to make them: the caller makes them, a job
/// at a time.
const ON_THE_CALLER: ParallelEmit = ParallelEmit {
    workers: 0,
    records_per_job: 256,
    chunk_bytes: 256 * 1024,
};

#[cfg(test)]
fn write_parallel_records_delimited(
    w: &mut impl std::io::Write,
    count: usize,
    options: ParallelEmit,
    separator: &[u8],
    render: &(impl Fn(usize, &mut Vec<u8>) -> anyhow::Result<()> + Sync),
) -> anyhow::Result<ParallelEmitStats> {
    let written = &mut |bytes: Vec<u8>| Ok(w.write_all(&bytes)?);
    let job =
        |range, send: HandOn<'_, Vec<u8>>| serialize_job(range, options, separator, render, send);
    make_parallel_records(count, options, &job, written, None)
}

impl ParallelEmitStats {
    /// Counts a chunk of `records` rows that was `bytes` long.
    fn count(&mut self, bytes: usize, records: usize, options: ParallelEmit) {
        self.records += records;
        self.chunks += 1;
        self.bytes = self.bytes.saturating_add(bytes as u64);
        self.max_chunk_bytes = self.max_chunk_bytes.max(bytes);
        self.max_chunk_records = self.max_chunk_records.max(records);
        self.oversized_records += usize::from(bytes > options.chunk_bytes);
    }
}

/// Rows made a job at a time and taken in their order by the caller.
///
/// `job` is given the rows to make, on the thread that is to make them, and hands on what
/// it makes of them a chunk at a time: what it made, how many bytes of text the chunk is
/// (0 for rows that are never text) and how many rows it holds. `take` is given what was
/// made, in the order of the rows, on the thread of the caller. The rows of a trace are
/// handed on a job at a time. `cancel` is looked at once for every job of rows.
///
/// With no workers in `options`, the caller does the jobs itself.
fn make_records<M: Send>(
    count: usize,
    options: ParallelEmit,
    job: &(impl Fn(std::ops::Range<usize>, HandOn<'_, M>) -> anyhow::Result<()> + Sync),
    take: &mut dyn FnMut(M) -> anyhow::Result<()>,
    cancel: Option<&AtomicBool>,
) -> anyhow::Result<ParallelEmitStats> {
    if options.workers != 0 {
        return make_parallel_records(count, options, job, take, cancel);
    }
    anyhow::ensure!(
        options.records_per_job != 0 && options.chunk_bytes != 0,
        "invalid trace emission limits"
    );
    let mut stats = ParallelEmitStats::default();
    for start in (0..count).step_by(options.records_per_job) {
        super::check_cancel(cancel)?;
        let range = start..start.saturating_add(options.records_per_job).min(count);
        let taken = &mut |made: M, bytes: usize, records: usize| {
            stats.count(bytes, records, options);
            take(made)
        };
        job(range, taken)?;
    }
    Ok(stats)
}

/// [`make_records`] by one worker or more.
///
/// Fixed slots, not an unbounded completion-order map. Each worker has one
/// queued output and one active chunk/record; the caller holds one more.
/// Jobs are record-capped. The chunks of [`serialize_job`] are byte-capped
/// too: one exceeds the byte cap only when it consists of one oversized
/// record. The current record's JSON object/scratch is additional per-worker
/// memory; these bounds are not a claim about allocator overhead or process RSS.
fn make_parallel_records<M: Send>(
    count: usize,
    options: ParallelEmit,
    job: &(impl Fn(std::ops::Range<usize>, HandOn<'_, M>) -> anyhow::Result<()> + Sync),
    take: &mut dyn FnMut(M) -> anyhow::Result<()>,
    cancel: Option<&AtomicBool>,
) -> anyhow::Result<ParallelEmitStats> {
    anyhow::ensure!(
        (1..=64).contains(&options.workers)
            && options.records_per_job != 0
            && options.chunk_bytes != 0,
        "invalid parallel trace emission limits"
    );
    let jobs = count.div_ceil(options.records_per_job);
    let n_workers = options.workers.min(jobs);
    std::thread::scope(|scope| {
        let mut workers = Vec::with_capacity(n_workers);
        for worker in 0..n_workers {
            let (job_tx, job_rx) = std::sync::mpsc::sync_channel::<std::ops::Range<usize>>(1);
            let (result_tx, result_rx) = std::sync::mpsc::sync_channel(1);
            let handle = std::thread::Builder::new()
                .name(format!("retrace-emit-{worker}"))
                .spawn_scoped(scope, move || {
                    let mut send = |made: M, bytes: usize, records: usize| {
                        result_tx
                            .send(EmitChunk::Data {
                                made,
                                bytes,
                                records,
                            })
                            .map_err(|_| anyhow::anyhow!("parallel trace writer stopped"))
                    };
                    while let Ok(range) = job_rx.recv() {
                        if let Err(error) = job(range, &mut send) {
                            drop(result_tx.send(EmitChunk::Failed(error)));
                            break;
                        }
                        if result_tx.send(EmitChunk::Done).is_err() {
                            break;
                        }
                    }
                })?;
            workers.push((job_tx, result_rx, handle));
        }
        let mut result = (|| {
            let mut stats = ParallelEmitStats {
                #[cfg(test)]
                workers: n_workers,
                ..Default::default()
            };
            let job_range = |job: usize| {
                let start = job * options.records_per_job;
                start..start.saturating_add(options.records_per_job).min(count)
            };
            for (job, (tx, _, _)) in workers.iter().enumerate() {
                tx.send(job_range(job))?;
            }
            for job in 0..jobs {
                super::check_cancel(cancel)?;
                let (tx, rx, _) = &workers[job % n_workers];
                loop {
                    let message = rx.recv();
                    match message.map_err(|_| {
                        anyhow::anyhow!("parallel trace worker stopped before completing its job")
                    })? {
                        EmitChunk::Data {
                            made,
                            bytes,
                            records,
                        } => {
                            anyhow::ensure!(
                                records != 0 && records <= options.records_per_job,
                                "parallel trace chunk exceeds its bounds"
                            );
                            take(made)?;
                            stats.count(bytes, records, options);
                        }
                        EmitChunk::Done => break,
                        EmitChunk::Failed(error) => return Err(error),
                    }
                }
                let next = job.saturating_add(n_workers);
                if next < jobs {
                    tx.send(job_range(next))?;
                }
            }
            anyhow::ensure!(
                stats.records == count,
                "parallel trace record count mismatch"
            );
            Ok(stats)
        })();
        // A writer failure must disconnect blocked senders BEFORE joining.
        // With unwinding, worker panics become a normal conversion refusal;
        // an aborting panic profile terminates the whole process instead.
        for (tx, rx, handle) in workers {
            drop(tx);
            drop(rx);
            if handle.join().is_err() && result.is_ok() {
                result = Err(anyhow::anyhow!("parallel trace worker panicked"));
            }
        }
        result
    })
}

/// What the graph pass needs from one action once the trace is on
/// disk: the three dependency channels and nothing else.
#[derive(Default)]
struct DepRec {
    span_ids: Vec<u64>,
    keys: Vec<u128>,
    tsets: Vec<u64>,
}

impl DepRec {
    /// Takes the three channels out of `action`, which is left with none.
    fn take_from(action: &mut ActionRec) -> Self {
        DepRec {
            span_ids: std::mem::take(&mut action.dep_span_ids),
            keys: std::mem::take(&mut action.dep_action_keys),
            tsets: std::mem::take(&mut action.dep_tset_ids),
        }
    }
}

/// Run-level facts stamped into a graph header, plus the join tables
/// node ids resolve through — everything the graph writers need from a
/// scan whose action records have already been released.
struct GraphCtx<'a> {
    root: &'a str,
    trace_id: &'a str,
    capture: &'a str,
    goals: &'a [String],
    /// why an undefined definition is expected rather than corruption:
    /// the log is known to be short of the whole capture
    gap_reason: Option<&'a str>,
    dep_capture: &'a Value,
    by_sid: &'a FxHashMap<u64, usize>,
    key_to_idx: &'a FxHashMap<u128, u32>,
}

/// What the recorder defined beside the actions: the sets of dependencies, the reused
/// actions that the command did not run, and the keys that stand for another key.
struct GraphDefs {
    tsets: FxHashMap<u64, TsetDef>,
    structures: FxHashMap<u128, StructureDef>,
    aliases: FxHashMap<u128, AliasDef>,
}

/// The rows of a graph once they are worked out, by number: all that is left to do is to
/// hand them on under their names ([`hand_over_graph`]).
struct ResolvedGraph {
    /// The header line of a graph file of these rows.
    header: Vec<u8>,
    /// How many actions there are. A node's number is its action's place where it is below
    /// this, and otherwise this more than its key in `joins`.
    actions: u32,
    /// The names of the rows that stand for a set, or for a reused action that did not run.
    joins: FxHashMap<u32, String>,
    /// Each row as its node, its dependencies and whether it is a join: the actions' and
    /// the sets' rows first, and then those of the reused actions.
    rows: Vec<(u32, Vec<u32>, bool)>,
    structure_rows: Vec<(u32, Vec<u32>, bool)>,
    /// How many rows there are, and how many dependencies they hold between them.
    counted: (usize, usize),
    /// One more than the largest number a node can have, unless that is too many.
    node_id_space: Option<usize>,
    /// What there is to say of the graph, in the order it is to be said in.
    warnings: Vec<String>,
    /// How many sets the recorder defined: the reused actions are numbered after them.
    #[cfg(test)]
    defined_count: usize,
    /// For each reused action, whether the recorder named it without its inputs.
    #[cfg(test)]
    structure_inputs_omitted: Vec<bool>,
}

/// The rows of a graph once the rows of its trace are made.
enum GraphRows {
    /// Worked out beside the trace's rows.
    Resolved(ResolvedGraph),
    /// Still to be worked out, from these.
    Yet(GraphDefs),
}

/// What `first`, `second` and `third` make. Where `apart` says so, a thread of its own makes
/// each of the first two while the caller makes the third; otherwise the caller makes all
/// three, one after the other. A thread that panicked is a refusal of the conversion.
fn three_at_once<A: Send, B: Send, C>(
    apart: bool,
    first: impl FnOnce() -> A + Send,
    second: impl FnOnce() -> B + Send,
    third: impl FnOnce() -> C,
) -> anyhow::Result<(A, B, C)> {
    if !apart {
        return Ok((first(), second(), third()));
    }
    std::thread::scope(|scope| {
        let named = || std::thread::Builder::new().name("retrace-emit-tables".to_owned());
        let first = named().spawn_scoped(scope, first)?;
        let second = named().spawn_scoped(scope, second)?;
        let third = third();
        let panicked = |_| anyhow::anyhow!("a thread that made the tables of the trace panicked");
        Ok((
            first.join().map_err(panicked)?,
            second.join().map_err(panicked)?,
            third,
        ))
    })
}

/// Whether to go on, asked now and then by what runs beside the rows of a trace.
type GoOn<'a> = &'a (dyn Fn() -> anyhow::Result<()> + Sync);

/// Makes the rows of a trace with `rows`, on the thread of the caller, while `beside` runs
/// on a thread of its own, and waits for both. With nothing to run beside them, the rows
/// are all that is made.
///
/// `beside` is given what to ask whether to go on: not once `cancel` says stop, and not
/// once the rows have failed. Rows that fail are what is said to have failed, whatever the
/// thread came to, and nothing of it is used. A thread that panicked is a refusal of the
/// conversion, as a worker of the rows that panicked is.
fn beside_the_rows<R, G: Send>(
    beside: Option<impl FnOnce(GoOn<'_>) -> anyhow::Result<G> + Send>,
    cancel: Option<&AtomicBool>,
    rows: impl FnOnce() -> anyhow::Result<R>,
) -> anyhow::Result<(R, Option<G>)> {
    let Some(beside) = beside else {
        return Ok((rows()?, None));
    };
    let rows_failed = AtomicBool::new(false);
    let go_on = || {
        super::check_cancel(cancel)?;
        anyhow::ensure!(
            !rows_failed.load(Ordering::Relaxed),
            "the rows of the trace were not made"
        );
        Ok(())
    };
    std::thread::scope(|scope| {
        let thread = std::thread::Builder::new()
            .name("retrace-graph".to_owned())
            .spawn_scoped(scope, || beside(&go_on))?;
        let made = rows();
        if made.is_err() {
            rows_failed.store(true, Ordering::Relaxed);
        }
        let beside = thread.join();
        let made = made?;
        let beside = beside
            .map_err(|_| anyhow::anyhow!("the thread that worked out the graph panicked"))??;
        Ok((made, Some(beside)))
    })
}

/// Where the rows of a graph go once they are worked out. With nothing to take them, the
/// graph is only worked out, for what that refuses and warns of.
pub(super) struct GraphRowsTo<'a> {
    /// Handed to the loader as they are, under the name that the graph is called by.
    pub(super) memory: Option<(&'a str, &'a mut Option<UnwrittenRows>)>,
    /// Written as the text of a graph file, for a test to read: the header line, and then
    /// a row a line.
    #[cfg(test)]
    pub(super) text: Option<&'a mut Vec<u8>>,
}

/// How the rows of a trace are made where they are read as they are made: by how many
/// workers, and how many rows to a job.
fn unwritten_jobs(want: Want<'_>) -> ParallelEmit {
    let workers = match want.threads {
        0 => crate::parallelism::trace_emit_workers(),
        // one thread is the caller's own
        1 => 0,
        most => crate::parallelism::trace_emit_workers().min(most),
    };
    // with no workers, the caller makes the rows in jobs of the same size
    let options = parallel_emit_options(workers).unwrap_or(ON_THE_CALLER);
    match want.chunk_rows {
        0 => options,
        // The number asked for is a caller's: it only ever makes the jobs smaller.
        rows => ParallelEmit {
            records_per_job: rows.min(options.records_per_job),
            ..options
        },
    }
}

/// The stamp that the tests which emit a scan of their own give the conversion.
#[cfg(test)]
pub(crate) const TEST_CAPTURE: &str = "the-stamp-of-a-test";

/// What a scan is emitted as, for a test to read.
#[cfg(test)]
pub(crate) struct Emitted {
    /// The rows of the trace, as the text of a trace file.
    pub(crate) trace: Vec<u8>,
    /// The rows of the graph, as the text of a graph file, where the scan gives a graph.
    pub(crate) graph: Option<Vec<u8>>,
    pub(crate) summary: EmitSummary,
}

/// Emits `scan` as a conversion does, into a conversion file in `dir` that is gone again on
/// return, and reads the rows of its trace back from that file.
#[cfg(test)]
pub(crate) fn emitted(
    scan: Scan,
    dir: &std::path::Path,
    want_phases: bool,
) -> anyhow::Result<Emitted> {
    emitted_by(scan, dir, want_phases, unwritten_jobs(Want::TRACE_ALONE))
}

/// [`emitted`], with the rows made as `options` says.
#[cfg(test)]
fn emitted_by(
    scan: Scan,
    dir: &std::path::Path,
    want_phases: bool,
    options: ParallelEmit,
) -> anyhow::Result<Emitted> {
    use std::sync::atomic::AtomicU64;

    use crate::conversion::Conversion;
    use crate::conversion::Note;
    use crate::conversion::Of;
    use crate::conversion::Writer;

    static MADE: AtomicU64 = AtomicU64::new(0);
    let name = format!("emitted-{}.retrace", MADE.fetch_add(1, Ordering::Relaxed));
    let file = Writer::create(&dir.join(name))?;
    let label = file.publish_at().display().to_string();
    let mut memory = InMemory::beside(file, &label, Want::TRACE_ALONE);
    let summary = emit_with_options(
        scan,
        &mut memory,
        want_phases,
        options,
        TEST_CAPTURE,
        None,
        None,
    )?;
    let (built, file) = memory.into_built()?;
    let of = Of {
        conversion_version: 0,
        run: String::new(),
        capture: TEST_CAPTURE.to_owned(),
        phases: want_phases,
    };
    let path = file
        .expect("should have the file back")
        .publish(&of, &Note::default())?;
    let trace = Conversion::open(&path, 0)?.rows_text()?;
    std::fs::remove_file(path)?;
    Ok(Emitted {
        trace,
        graph: built.graph.is_some().then_some(built.graph_text),
        summary,
    })
}

/// Emits a scanned log into `memory`: its rows are read where they are made, into what the
/// readers of a trace file and of a graph file make of them, and go to the conversion file
/// that `memory` writes, where it writes one. `capture` is the stamp of this conversion,
/// which the trace and the graph carry in their headers, and `cancel` stops it.
pub(super) fn emit_with_execution(
    scan: Scan,
    memory: &mut InMemory<'_>,
    want_phases: bool,
    capture: &str,
    execution: Option<&crate::execution::StoreInfo>,
    cancel: Option<&AtomicBool>,
) -> anyhow::Result<EmitSummary> {
    let parallel = unwritten_jobs(memory.want());
    emit_with_options(
        scan,
        memory,
        want_phases,
        parallel,
        capture,
        execution,
        cancel,
    )
}

fn emit_with_options(
    mut scan: Scan,
    memory: &mut InMemory<'_>,
    want_phases: bool,
    options: ParallelEmit,
    capture: &str,
    execution: Option<&crate::execution::StoreInfo>,
    cancel: Option<&AtomicBool>,
) -> anyhow::Result<EmitSummary> {
    // What the trace is called where it is spoken of: its file, or what stands for one.
    let trace_label = memory.label().to_owned();
    let mut warnings = Vec::new();
    let root = scan
        .project_root
        .clone()
        .unwrap_or_else(|| scan.working_dir.clone());
    let run = scan.trace_id.clone();
    let dep_capture = scan.capture_state();
    let dep_capture_json = dep_capture.to_json();
    let outcome = Outcome::from_recorded_result(scan.command_profile.result_outcome.as_deref())
        .unwrap_or(match scan.build_errors {
            Some(n) => {
                if n > 0 {
                    Outcome::Failed
                } else {
                    Outcome::Success
                }
            }
            None => match scan.command_end_outcome {
                Some(true) => Outcome::Success,
                Some(false) => Outcome::Failed,
                _ => Outcome::Unknown,
            },
        });
    let empty: Vec<StageRec> = Vec::new();

    // Pass 1, scan order: the dedup ordinal behind each display name,
    // the graph join tables, and the emission slots.  No event object
    // and no finished name exists yet — the trace builds each name as
    // it writes it, and the 3.9M-entry table the graph needs is not
    // materialised until the records themselves have been freed.
    //
    // Three passes over the actions read nothing of each other: the join tables, the
    // lanes, and what is counted (the ordinals of the names, the sums of the run's
    // footer). Where workers make the rows, a thread of its own takes the lanes and
    // another what is counted, while the caller makes the join tables.
    let joins = || {
        let mut by_sid: FxHashMap<u64, usize> = FxHashMap::default();
        let mut key_to_idx: FxHashMap<u128, u32> = FxHashMap::default();
        for (i, a) in scan.actions.iter().enumerate() {
            if !scan.ambiguous_spans.contains(&a.sid) {
                by_sid.entry(a.sid).or_insert(i);
                if let Some(key) = a.key_hash {
                    key_to_idx.entry(key).or_insert(i as u32);
                }
            }
        }
        (by_sid, key_to_idx)
    };
    let in_lanes = || {
        let kept_phases: Vec<usize> = if want_phases {
            (0..scan.phases.len())
                .filter(|&i| scan.phases[i].dur >= 1_000)
                .collect()
        } else {
            Vec::new()
        };

        let mut slots: Vec<EvSlot> = Vec::with_capacity(scan.actions.len() + kept_phases.len());
        for (i, a) in scan.actions.iter().enumerate() {
            slots.push(EvSlot {
                ts: a.ts,
                dur: a.dur,
                kind: SlotKind::Action,
                idx: i,
                lane: 0,
            });
        }
        for &i in &kept_phases {
            slots.push(EvSlot {
                ts: scan.phases[i].ts,
                dur: scan.phases[i].dur,
                kind: SlotKind::Phase,
                idx: i,
                lane: 0,
            });
        }
        // Packing and file emission use the same stable timestamp order.
        let (lanes, order) = pack_lanes(&mut slots);
        (slots, lanes, order)
    };
    let counts = || {
        let mut name_count: FxHashMap<&str, u32> = FxHashMap::default();
        let mut dup_ordinal: Vec<u32> = Vec::with_capacity(scan.actions.len());
        for a in &scan.actions {
            let n = name_count.entry(a.short()).or_insert(0);
            *n += 1;
            dup_ordinal.push(*n);
        }
        drop(name_count);

        // Aggregates for run_end, computed from the projection so the
        // record body and the tallies cannot disagree.
        let n_hits = scan
            .actions
            .iter()
            .filter(|a| CACHE_KINDS.contains(&a.execution_kind))
            .count();
        let n_failed = scan
            .actions
            .iter()
            .filter(|a| a.failed || !matches!(exit_sig(a), (None | Some(0), None | Some(0))))
            .count();
        let misses = scan
            .actions
            .iter()
            .filter(|a| matches!(a.execution_kind, 1 | 2 | 8 | 11 | 13))
            .count();
        let restored_bytes: i64 = scan
            .actions
            .iter()
            .filter(|a| CACHE_KINDS.contains(&a.execution_kind))
            .fold(0i64, |sum, a| {
                sum.saturating_add(i64::try_from(a.output_size).unwrap_or(i64::MAX))
            });
        let key_us: i64 = scan
            .actions
            .iter()
            .filter(|a| CACHE_KINDS.contains(&a.execution_kind))
            .filter_map(|a| stage_us(scan.stages.get(&a.sid).unwrap_or(&empty), &["CacheQuery"]))
            .fold(0i64, i64::saturating_add);
        (
            dup_ordinal,
            n_hits,
            n_failed,
            misses,
            restored_bytes,
            key_us,
        )
    };
    let (in_lanes, counts, joins) = three_at_once(options.workers != 0, in_lanes, counts, joins)?;
    let (by_sid, key_to_idx) = joins;
    let (mut slots, lanes, mut order) = in_lanes;
    let (dup_ordinal, n_hits, n_failed, misses, restored_bytes, key_us) = counts;
    if slots.is_empty() && scan.tests.rows.is_empty() && !scan.command_profile.has_evidence() {
        anyhow::bail!(
            "{trace_label}: no completed actions or command-profile evidence were recorded"
        );
    }
    let n_events = slots.len();
    // The tests have lanes of their own after the others', and their rows follow the
    // others': no lane and no place of an action's row depends on the tests of its command.
    let mut test_slots: Vec<EvSlot> = scan
        .tests
        .rows
        .iter()
        .enumerate()
        .map(|(idx, test)| EvSlot {
            ts: test.rec.ts,
            dur: test.rec.dur,
            kind: SlotKind::Test,
            idx,
            lane: 0,
        })
        .collect();
    let (test_lanes, test_order) = pack_lanes(&mut test_slots);
    order.extend(test_order.into_iter().map(|k| slots.len() + k));
    for slot in &mut test_slots {
        slot.lane += lanes;
    }
    slots.append(&mut test_slots);
    // So have the steps of the command itself, after the tests', and their rows follow the
    // tests'.
    let (steps, steps_left_out) = command_steps(&scan.command_profile);
    let mut step_slots: Vec<EvSlot> = steps
        .iter()
        .enumerate()
        .map(|(idx, step)| EvSlot {
            ts: step.ts,
            dur: step.dur,
            kind: SlotKind::Step,
            idx,
            lane: 0,
        })
        .collect();
    let (_, step_order) = pack_lanes(&mut step_slots);
    order.extend(step_order.into_iter().map(|k| slots.len() + k));
    for slot in &mut step_slots {
        slot.lane += lanes + test_lanes;
    }
    slots.append(&mut step_slots);
    // Tests of one name are told apart as actions of one name are.
    let mut named: FxHashMap<&str, u32> = FxHashMap::default();
    let test_names: Vec<String> = scan
        .tests
        .rows
        .iter()
        .map(|test| {
            let n = named.entry(test.rec.short()).or_insert(0);
            *n += 1;
            display_name(test.rec.short(), *n)
        })
        .collect();
    // what the scheduler did to each row, worked out while the scan still has every row
    let held = guard::resolve(&scan.guard, &scan.actions, &scan.stages, &scan.tests.rows);
    let tests = tests_summary(&scan.tests, &held.tests);
    let guard_summary = guard_summary(&scan.guard, &held);
    link_reported_path(
        &mut scan.command_profile,
        &scan.actions,
        &scan.tests.rows,
        &slots,
        &order,
    );

    let n_recipes = scan.actions.len();

    // run_start / run_end metadata and the snapshot counters.
    let mut sargs = serde_json::Map::new();
    sargs.insert("v".to_owned(), json!(1));
    sargs.insert("run".to_owned(), json!(run));
    sargs.insert("capture".to_owned(), json!(capture));
    if let Some(execution) = execution {
        sargs.insert(
            "execution_store".to_owned(),
            serde_json::to_value(execution)?,
        );
    }
    sargs.insert("tool".to_owned(), json!("buck2"));
    sargs.insert("cwd".to_owned(), json!(scan.working_dir));
    if let Some(user) = &scan.user {
        sargs.insert("user".to_owned(), json!(user));
    }
    sargs.insert("argv".to_owned(), json!(scan.argv));
    // What it takes to run the command again: what was typed, where the checkout's root was,
    // and the commit. Each only where the log says it.
    if !scan.typed_argv.is_empty() && scan.typed_argv != scan.argv {
        sargs.insert("typed".to_owned(), json!(scan.typed_argv));
    }
    if let Some(root) = &scan.project_root {
        sargs.insert("project_root".to_owned(), json!(root));
    }
    if let Some((vcs, commit)) = scan.checkout.commit() {
        sargs.insert("vcs".to_owned(), json!(vcs));
        sargs.insert("commit".to_owned(), json!(commit));
    }
    if let Some(changes) = scan.checkout.local_changes {
        sargs.insert("local_changes".to_owned(), json!(changes));
    }
    if !scan.target_patterns.is_empty() {
        sargs.insert("targets".to_owned(), json!(scan.target_patterns));
    }
    sargs.insert("version".to_owned(), json!("buck2"));
    // `host` is the trace format's build-tool tag, not a machine; the
    // machine goes in `hostname`, and only when the log actually named it.
    sargs.insert("host".to_owned(), json!("buck2"));
    if let Some(h) = &scan.run_host {
        sargs.insert("hostname".to_owned(), json!(h));
    }
    if let Some(ncpu) = scan.ncpu {
        sargs.insert("ncpu".to_owned(), json!(ncpu));
    }
    if let Some(mem) = scan.mem_bytes {
        sargs.insert("mem".to_owned(), json!(mem));
    }
    if let Some(s) = &scan.re_session {
        sargs.insert("re_session".to_owned(), json!(s));
    }
    if scan.file_watcher.updates != 0 {
        sargs.insert("file_watcher".to_owned(), json!(scan.file_watcher));
    }
    if !scan.file_changes.is_empty() {
        let mut seen = FxHashSet::default();
        let uniq: Vec<&String> = scan
            .file_changes
            .iter()
            .filter(|p| seen.insert(p.as_str()))
            .collect();
        sargs.insert(
            "file_changes".to_owned(),
            json!(uniq.iter().take(50).collect::<Vec<_>>()),
        );
        // This is a count of retained distinct paths, not the watcher's
        // producer-reported event count. The latter lives in file_watcher.
        sargs.insert("file_changes_total".to_owned(), json!(uniq.len()));
    }
    let run_start = json!({
        "ph": "M", "cat": "run", "name": "run_start",
        "ts": scan.start_time_us, "pid": PID, "args": Value::Object(sargs),
    });
    // Separate from run_start so the bounded generation-header probe remains
    // small. These observations never become action-graph nodes or weights.
    scan.command_profile.schema_version = 1;
    scan.command_profile.run = Some(run.clone());
    let command_profile = json!({
        "ph": "M", "cat": "command-profile", "name": "command_profile",
        "ts": scan.command_profile.origin_us, "pid": PID,
        "args": {"run": &run, "profile": &scan.command_profile},
    });

    // `exit` is null when the outcome is unknown: a reader that
    // defaulted it to 0 would call a killed build a success
    let exit: Option<i64> = match outcome {
        _ if !scan.command_result_seen => None,
        Outcome::Success => Some(0),
        Outcome::Failed => Some(1),
        Outcome::Unknown => None,
    };
    // the span of the actions and the phases, as the first status line says it
    let of_actions = |e: &&EvSlot| matches!(e.kind, SlotKind::Action | SlotKind::Phase);
    let not_tests = || slots.iter().filter(of_actions);
    let span_min = not_tests().map(|e| e.ts).min().unwrap_or(0);
    let span_max = not_tests()
        .map(|e| e.ts.saturating_add(e.dur))
        .max()
        .unwrap_or(0);
    let last_end = slots
        .iter()
        .map(|e| e.ts.saturating_add(e.dur))
        .max()
        .unwrap_or(0);
    let t_end = scan.cmd_end.map(|(ts, _)| ts).unwrap_or(if last_end != 0 {
        last_end
    } else {
        scan.start_time_us
    });
    let mut run_end = json!({
        "ph": "M", "cat": "run", "name": "run_end", "ts": t_end, "pid": PID,
        "args": {
            "v": 1, "run": run, "exit": exit, "outcome": outcome.as_str(),
            "dep_capture": dep_capture_json, "makelevel": 0,
            "failed": n_failed,
            "cache": {
                "hits": n_hits, "misses": misses,
                "uncacheable": n_recipes.saturating_sub(n_hits).saturating_sub(misses),
                "restored_bytes": restored_bytes, "key_us": key_us,
            },
        },
    });
    if let Some(tests) = &tests {
        run_end["args"]["tests"] = tests.clone();
    }
    if let Some(guard) = guard_summary {
        run_end["args"]["guard"] = guard;
    }
    if !steps.is_empty() {
        run_end["args"]["steps"] = json!({"rows": steps.len(), "left_out": steps_left_out});
    }

    let counters: Vec<Value> = scan
        .snapshots
        .iter()
        .map(|s| {
            json!({
                "ph": "C", "cat": "snapshot", "name": "buck2", "ts": s.ts,
                "pid": PID, "tid": 0,
                "args": {"heap": s.heap, "rss_max": s.rss_max, "dl_bytes": s.dl_bytes,
                         "ul_bytes": s.ul_bytes, "cpu_us": s.cpu_us},
            })
        })
        .collect();

    // Whether the log gives a graph, and what the graph is worked out from beside the
    // actions' dependencies. No row of the trace reads any of it.
    let activity_scope = scan.capture_scope == crate::types::CaptureScope::CurrentActionAncestors;
    let has_structural_graph = activity_scope
        || (scan
            .capture_schema
            .is_some_and(|schema| super::scan::SUPPORTED_CAPTURE_SCHEMAS.contains(&schema))
            && (!scan.structures.is_empty()
                || !scan.tset_defs.is_empty()
                || !scan.aliases.is_empty()));
    let with_graph = (n_recipes != 0 || has_structural_graph) && scan.capture_started;
    let mut graph_defs = with_graph.then(|| GraphDefs {
        tsets: std::mem::take(&mut scan.tset_defs),
        structures: std::mem::take(&mut scan.structures),
        aliases: std::mem::take(&mut scan.aliases),
    });

    // From here on each action is freed as its row is made.
    let records = Records::take_from(&mut scan);

    let graph_ctx = GraphCtx {
        root: &root,
        trace_id: &scan.trace_id,
        capture,
        goals: &scan.build_targets,
        gap_reason: if scan.incomplete.is_some() {
            Some("attributable to the truncated stream")
        } else {
            match &dep_capture {
                CaptureState::Started(s) if !s.footer_present => {
                    Some("attributable to the missing capture footer")
                }
                CaptureState::Started(s)
                    if s.structure
                        .as_ref()
                        .is_some_and(|st| st.complete == Some(false)) =>
                {
                    Some("attributable to the capture's unfinished definition walk")
                }
                CaptureState::Started(s) if s.finality == Finality::Nonfinal => {
                    Some("attributable to the nonfinal capture footer")
                }
                CaptureState::Started(s) if s.finality == Finality::Unknown => {
                    Some("the capture footer does not establish finality")
                }
                _ => None,
            }
        },
        dep_capture: &dep_capture_json,
        by_sid: &by_sid,
        key_to_idx: &key_to_idx,
    };
    let graph;

    // Pass 2: the rows of the trace, each built at the moment it is taken and dropped
    // after. In a file they are line-framed like the converter's, but a closed JSON
    // array (the readers accept both).
    {
        fn put<S: serde::Serialize>(
            w: &mut impl std::io::Write,
            v: &S,
            i: &mut usize,
            total: usize,
        ) -> anyhow::Result<()> {
            serde_json::to_writer(&mut *w, v)?;
            *i += 1;
            writeln!(w, "{}", if *i == total { "" } else { "," })?;
            Ok(())
        }
        let ectx = EventCtx {
            root: &root,
            run: &run,
            cfgs: &scan.cfg_names,
            categories: &scan.category_names,
        };
        let total = 2 + slots.len() + counters.len() + 1;
        let mut i = 0usize;
        // What comes before the actions' rows and what comes after is the text a file
        // holds, and the loaded build reads it as that text. The actions' rows are read as
        // they are made, a job at a time: they are text only for a file.
        let want = memory.want();
        memory.expect(order.len());
        let mut head = Vec::new();
        writeln!(head, "[")?;
        put(&mut head, &run_start, &mut i, total)?;
        put(&mut head, &command_profile, &mut i, total)?;
        memory.take_text(&head)?;
        let to_a_file = memory.to_a_file();
        let job = |range: std::ops::Range<usize>, send: HandOn<'_, _>| {
            let rows = range.len();
            let mut text = Vec::with_capacity(if to_a_file { options.chunk_bytes } else { 0 });
            // each row with the place in `text` of its line, where it goes to a file
            let made = range.map(|position| {
                let slot = &slots[order[position]];
                let row = slot_event(
                    slot,
                    &records,
                    &scan,
                    &ectx,
                    &dup_ordinal,
                    &test_names,
                    &held,
                    &steps,
                )?;
                let at = text.len();
                if to_a_file {
                    serde_json::to_writer(&mut text, &row)?;
                    text.extend_from_slice(ROW_SEPARATOR);
                }
                anyhow::Ok((row, at..text.len()))
            });
            let read = want.read(made, to_a_file)?;
            let bytes = text.len();
            send((read, text), bytes, rows)
        };
        // The graph's rows are worked out by a thread of its own while workers make the
        // rows of the trace: the two read nothing of each other. Where the caller makes
        // the rows itself, the graph waits for them.
        let beside = graph_defs.take_if(|_| options.workers != 0).map(|defs| {
            let (ctx, records) = (&graph_ctx, &records);
            let deps_of = (0..records.cells.len()).map(move |idx| records.take_deps(idx));
            move |go_on: GoOn<'_>| resolve_graph(ctx, deps_of, defs, &go_on)
        });
        // The rows to their end: the trace is being put together by the time the graph's
        // thread is waited for.
        let rows = || {
            let taken = &mut |(read, text): (_, Vec<u8>)| memory.take(read, &text);
            let stats = make_records(order.len(), options, &job, taken, cancel)?;
            i += stats.records;
            let mut tail = Vec::new();
            for c in &counters {
                put(&mut tail, c, &mut i, total)?;
            }
            put(&mut tail, &run_end, &mut i, total)?;
            writeln!(tail, "]")?;
            memory.take_text(&tail)?;
            super::check_cancel(cancel)?;
            memory.rows_end(&|| super::check_cancel(cancel))
        };
        let ((), resolved) = beside_the_rows(beside, cancel, rows)?;
        graph = match resolved {
            Some(resolved) => Some(GraphRows::Resolved(resolved)),
            None => graph_defs.map(GraphRows::Yet),
        };
    }
    #[cfg(test)]
    let graph_beside = matches!(graph, Some(GraphRows::Resolved(_)));

    let mut status_lines = vec![format!(
        "{}: {} actions ({} cache hits), span {:.2}s, {} lanes, {} snapshots, run {}",
        trace_label,
        n_recipes,
        n_hits,
        (span_max.saturating_sub(span_min)) as f64 / 1e6,
        lanes,
        scan.snapshots.len(),
        run,
    )];
    if let Some(tests) = &tests {
        let counted = |key: &str, one: &str, many: &str| {
            let n = tests[key].as_u64().unwrap_or(0);
            format!("{n} {}", if n == 1 { one } else { many })
        };
        status_lines.push(format!(
            "{}: {} ({}), {}",
            trace_label,
            counted("processes", "test process", "test processes"),
            counted("cases", "test case", "test cases"),
            counted("listings", "test listing", "test listings"),
        ));
    }

    if n_recipes == 0 {
        status_lines.push(if activity_scope {
            "No completed actions were recorded; the current-action-ancestors graph can be empty. This is not a full build graph; action timing analyses are unavailable."
        } else if has_structural_graph {
            "No completed actions were recorded; artifact structure is retained without execution durations. Action timing analyses are unavailable."
        } else {
            "Command profile retained; action graph and action analyses are unavailable because no completed actions were recorded."
        }.to_owned());
    }
    if let Some(graph) = graph {
        super::check_cancel(cancel)?;
        // Nothing below reads an action's names, timings or stages, only its three
        // dependency channels. The actions gave the rest up as their rows were made; what
        // else only the trace needed is released here rather than at the end of `emit`.
        drop(slots);
        drop(order);
        drop(counters);
        scan.stages = FxHashMap::default();
        scan.phases = Vec::new();
        scan.snapshots = Vec::new();
        let check = || super::check_cancel(cancel);
        let nodes = records.into_graph_nodes(&dup_ordinal);
        let (scan_names, resolved) = match graph {
            GraphRows::Resolved(resolved) => (nodes.map(|node| node.name).collect(), resolved),
            GraphRows::Yet(defs) => {
                let (scan_names, deps_of): (Vec<String>, Vec<DepRec>) =
                    nodes.map(|node| (node.name, node.deps)).unzip();
                let resolved = resolve_graph(&graph_ctx, deps_of.into_iter(), defs, &check)?;
                (scan_names, resolved)
            }
        };
        drop(dup_ordinal);

        let names: Vec<&str> = scan_names.iter().map(String::as_str).collect();
        let (nodes, edges) =
            hand_over_graph(resolved, &names, memory.graph(), &mut warnings, &check)?;
        // the graph is called what the trace is: one file holds both, or stands for both
        status_lines.push(format!(
            "{}: {} dependency graph, {nodes} nodes, {edges} edges",
            trace_label,
            if activity_scope {
                // Complete for the actions that ran: only reused or source-only parts with
                // nothing run below them are left out.
                "actions-that-ran"
            } else {
                "full"
            }
        ));
    }

    Ok(EmitSummary {
        status_lines,
        warnings,
        n_events,
        n_cache_hits: n_hits,
        lanes,
        outcome,
        dep_capture,
        #[cfg(test)]
        graph_beside,
    })
}

/// A row of a graph as a line of a graph file: its dependencies, the mark of a join where
/// it is one, and its target, in that order.
#[cfg(test)]
fn write_graph_row(
    w: &mut impl std::io::Write,
    target: &str,
    deps: &[&str],
    join: bool,
) -> anyhow::Result<()> {
    #[derive(serde::Serialize)]
    struct GraphRow<'a> {
        d: &'a [&'a str],
        #[serde(skip_serializing_if = "Option::is_none")]
        j: Option<u8>,
        t: &'a str,
    }
    let row = GraphRow {
        d: deps,
        j: join.then_some(1),
        t: target,
    };
    serde_json::to_writer(&mut *w, &row)?;
    w.write_all(b"\n")?;
    Ok(())
}

/// The recorded graph, including an explicitly scoped `enc:3` variant and
/// independent actions with no edges. This
/// refuses per the corrupt-log contract: a dangling projection on a
/// COMPLETE log is corruption; on a truncated one it is counted.
///
/// `deps_of` gives the dependencies of each action, in the order of the scan. Nothing here
/// reads a name of an action, so the rows can be worked out while the trace's rows are
/// made: by a thread of its own, which `check` can stop.
fn resolve_graph(
    ctx: &GraphCtx<'_>,
    deps_of: impl ExactSizeIterator<Item = DepRec>,
    defs: GraphDefs,
    check: &impl Fn() -> anyhow::Result<()>,
) -> anyhow::Result<ResolvedGraph> {
    let GraphDefs {
        tsets: mut tset_defs,
        mut structures,
        aliases,
    } = defs;
    let mut warnings = Vec::new();
    // A projection's identity is its command-local integer id: that is
    // what `dep_tset_ids` and `child_ids` join on.  Rows are named
    // `tset:<id>`; the graph reader keys on the `tset:` prefix alone.
    // Split chunks of one definition were already unioned by id in the
    // scan, so nothing merges here.
    //
    // Ids are then mapped to dense `kid`s, because child references
    // repeat them millions of times on a real capture and an edge must
    // cost 4 B.  A referenced-but-undefined id gets a kid too, so it can
    // be counted as dangling below.
    fn kid_of(id: u64, kid_id: &mut Vec<u64>, id_key: &mut FxHashMap<u64, u32>) -> u32 {
        *id_key.entry(id).or_insert_with(|| {
            let kid = u32::try_from(kid_id.len()).expect("fewer than 4G distinct tset ids");
            kid_id.push(id);
            kid
        })
    }
    // kid -> wire id; `id_key` is the inverse.
    let mut kid_id: Vec<u64> = Vec::new();
    let mut id_key: FxHashMap<u64, u32> = FxHashMap::default();

    // Both walks go through a sorted id list, never the map itself:
    // FxHashMap iteration order would leak into the kid assignment, the
    // join-row worklist and ultimately the order of the graph's rows, and
    // the rows must be the same run to run (the same log converted again
    // gets the same stamp, and it is how a rewrite of this function is
    // proven to have moved nothing).
    let mut def_ids: Vec<u64> = tset_defs.keys().copied().collect();
    def_ids.sort_unstable();
    for id in &def_ids {
        kid_of(*id, &mut kid_id, &mut id_key);
    }
    let defined_count = def_ids.len();
    struct JoinDef {
        own_keys: Vec<u128>,
        own_sids: Vec<u64>,
        children: Vec<u32>,
    }
    // A separate pass, not a continuation of the one above: a child
    // may carry a higher id than its parent, and a defined child must
    // keep the kid its own definition was given.
    let mut defs: FxHashMap<u32, JoinDef> = FxHashMap::default();
    for id in &def_ids {
        let def = tset_defs
            .remove(id)
            .expect("id came from this map's key set");
        let kid = id_key[id];
        let own_keys = def.own_keys;
        let children: Vec<u32> = def
            .child_ids
            .iter()
            .map(|c| kid_of(*c, &mut kid_id, &mut id_key))
            .collect();
        defs.insert(
            kid,
            JoinDef {
                own_keys,
                own_sids: def.own_span_ids,
                children,
            },
        );
    }
    drop(tset_defs);
    drop(def_ids);

    // Structure kids and undefined-tset kids overlap in [defined_count, ..).
    // Only kids below defined_count name real tset nodes: both child-resolution
    // loops below guard that boundary before creating edges. Undefined tset
    // kids are diagnostic-only, never nodes. Thus node_id_space takes the max
    // of those two ranges, not their sum. Keep legacy node/edge ordering.
    let mut structure_keys: Vec<_> = structures
        .keys()
        .copied()
        .filter(|key| !ctx.key_to_idx.contains_key(key))
        .collect();
    structure_keys.sort_unstable();
    #[cfg(test)]
    let mut structure_inputs_omitted = Vec::with_capacity(structure_keys.len());
    let mut structure_kids =
        FxHashMap::with_capacity_and_hasher(structure_keys.len(), Default::default());
    for (index, key) in structure_keys.iter().enumerate() {
        let kid = u32::try_from(
            defined_count
                .checked_add(index)
                .ok_or_else(|| anyhow::anyhow!("structural join index overflow"))?,
        )?;
        structure_kids.insert(*key, kid);
        let def = structures.remove(key).expect("key came from this map");
        #[cfg(test)]
        structure_inputs_omitted.push(def.inputs_omitted);
        let children = def
            .deps
            .child_ids
            .into_iter()
            .map(|id| kid_of(id, &mut kid_id, &mut id_key))
            .collect();
        defs.insert(
            kid,
            JoinDef {
                own_keys: def.deps.own_keys,
                own_sids: def.deps.own_span_ids,
                children,
            },
        );
    }
    drop(structures);

    let mut tset_name: FxHashMap<u32, String> = FxHashMap::default();
    let mut named_order: Vec<u32> = Vec::new();
    fn tname(
        kid: u32,
        kid_id: &[u64],
        defined_count: usize,
        structure_keys: &[u128],
        tset_name: &mut FxHashMap<u32, String>,
        named_order: &mut Vec<u32>,
    ) -> bool {
        if tset_name.contains_key(&kid) {
            return false;
        }
        let name = if (kid as usize) < defined_count {
            format!("tset:{}", kid_id[kid as usize])
        } else {
            format!(
                "structure:{:032x}",
                structure_keys[kid as usize - defined_count]
            )
        };
        tset_name.insert(kid, name);
        named_order.push(kid);
        true
    }

    // A node id is an index into `names` when it is below `n_act`, and
    // `n_act + kid` for a tset projection.  Storing ids instead of the
    // display strings is what keeps this pass off the heap: a cloned
    // name costs ~94 B and one allocation per edge, an id costs 4 B and
    // none (measured 2026-09-06: 7.06 GiB -> 0.32 GiB on a 79.5M-edge
    // capture).
    let n_act = u32::try_from(deps_of.len()).expect("fewer than 4G actions");
    anyhow::ensure!(
        u32::try_from(defined_count + structure_keys.len())
            .ok()
            .is_some_and(|joins| n_act.checked_add(joins).is_some()),
        "graph node index overflow"
    );
    let key_node = |key: &u128| {
        let canonical = aliases.get(key).map_or(key, |alias| &alias.canonical);
        ctx.key_to_idx
            .get(canonical)
            .copied()
            .or_else(|| structure_kids.get(canonical).map(|kid| n_act + kid))
    };
    let mut rows: Vec<(u32, Vec<u32>, bool)> = Vec::new();
    let mut structure_rows: Vec<(u32, Vec<u32>, bool)> = Vec::new();
    let mut edges = 0usize;
    // An alias is identity evidence, not a definition of its destination.
    // Preserve a missing canonical destination even without a current action
    // referring to that alias (for example, a no-touch structural capture).
    let mut unmapped = aliases
        .values()
        .filter(|alias| {
            !ctx.key_to_idx.contains_key(&alias.canonical)
                && !structure_kids.contains_key(&alias.canonical)
        })
        .count();
    let mut undefined: FxHashSet<u32> = FxHashSet::default();

    // Keep every explicitly emitted canonical structure, not just bridges
    // reached from this command's executed actions. A no-touch command has
    // no such roots, and its already-recorded closure must not disappear.
    for index in 0..structure_keys.len() {
        tname(
            (defined_count + index) as u32,
            &kid_id,
            defined_count,
            &structure_keys,
            &mut tset_name,
            &mut named_order,
        );
    }
    if n_act == 0 && ctx.dep_capture.get("structure").is_some() {
        for kid in 0..defined_count {
            tname(
                kid as u32,
                &kid_id,
                defined_count,
                &structure_keys,
                &mut tset_name,
                &mut named_order,
            );
        }
    }

    let mut seen_deps = FxHashSet::default();
    // Consumed, not borrowed: each record's three channels are freed
    // as its row is built, so the resolved ids replace the raw ones
    // instead of stacking on top of them.
    for (i, a) in deps_of.enumerate() {
        if i & 0xfff == 0 {
            check()?;
        }
        let mut deps: Vec<u32> = Vec::new();
        for s in &a.span_ids {
            match ctx.by_sid.get(s) {
                Some(&j) => deps.push(j as u32),
                None => unmapped += 1,
            }
        }
        for k in &a.keys {
            match key_node(k) {
                Some(j) => {
                    if j >= n_act {
                        tname(
                            j - n_act,
                            &kid_id,
                            defined_count,
                            &structure_keys,
                            &mut tset_name,
                            &mut named_order,
                        );
                    }
                    deps.push(j);
                }
                None => unmapped += 1,
            }
        }
        for id in &a.tsets {
            let kid = kid_of(*id, &mut kid_id, &mut id_key);
            if (kid as usize) < defined_count {
                tname(
                    kid,
                    &kid_id,
                    defined_count,
                    &structure_keys,
                    &mut tset_name,
                    &mut named_order,
                );
                deps.push(n_act + kid);
            } else {
                undefined.insert(kid);
            }
        }
        keep_first_of_each(&mut deps, &mut seen_deps);
        edges += deps.len();
        deps.shrink_to_fit();
        rows.push((i as u32, deps, false));
    }

    // Join rows: LIFO worklist so transitively referenced projections get
    // rows too. Dedup resolved nodes across channels without changing order;
    // raw-id sets also keep repeated unresolved references from inflating gaps.
    let mut queue: Vec<u32> = named_order.clone();
    let mut joins = 0usize;
    while let Some(kid) = queue.pop() {
        if joins & 0xfff == 0 {
            check()?;
        }
        joins += 1;
        let m = defs
            .remove(&kid)
            .expect("each named definition is visited once");
        let mut deps: Vec<u32> = Vec::new();
        let mut seen_sids: FxHashSet<u64> = FxHashSet::default();
        let mut seen_keys: FxHashSet<u128> = FxHashSet::default();
        let mut seen_children: FxHashSet<u32> = FxHashSet::default();
        for s in &m.own_sids {
            if !seen_sids.insert(*s) {
                continue;
            }
            match ctx.by_sid.get(s) {
                Some(&j) => deps.push(j as u32),
                None => unmapped += 1,
            }
        }
        for kb in &m.own_keys {
            if !seen_keys.insert(*kb) {
                continue;
            }
            match key_node(kb) {
                Some(j) => {
                    if j >= n_act
                        && tname(
                            j - n_act,
                            &kid_id,
                            defined_count,
                            &structure_keys,
                            &mut tset_name,
                            &mut named_order,
                        )
                    {
                        queue.push(j - n_act);
                    }
                    deps.push(j);
                }
                None => unmapped += 1,
            }
        }
        for &c in &m.children {
            if !seen_children.insert(c) {
                continue;
            }
            if (c as usize) < defined_count {
                if !tset_name.contains_key(&c) {
                    queue.push(c);
                }
                tname(
                    c,
                    &kid_id,
                    defined_count,
                    &structure_keys,
                    &mut tset_name,
                    &mut named_order,
                );
                deps.push(n_act + c);
            } else {
                undefined.insert(c);
            }
        }
        if (kid as usize) >= defined_count {
            // Several explicit aliases can name the same canonical producer.
            deps.sort_unstable();
            deps.dedup();
        } else {
            keep_first_of_each(&mut deps, &mut seen_deps);
        }
        edges += deps.len();
        deps.shrink_to_fit();
        if (kid as usize) >= defined_count {
            structure_rows.push((n_act + kid, deps, true));
        } else {
            rows.push((n_act + kid, deps, true));
        }
    }

    if !undefined.is_empty() {
        let msg = format!(
            "{} referenced tset projection(s) have no definition in this log",
            undefined.len()
        );
        if let Some(why) = ctx.gap_reason {
            warnings.push(format!(
                "{msg} -- {why}; affected edges counted as dangling"
            ));
        } else {
            anyhow::bail!(
                "{msg} and the stream is complete: the log is corrupt or was written by a \
                 mismatched buck2 -- refusing to emit a silently-holed graph"
            );
        }
    }
    if unmapped != 0 {
        warnings.push(format!(
            "{unmapped} action dependency references have no recorded producer; the producer \
             may be from an earlier command, cancelled, or absent from this capture"
        ));
    }

    // Resolution is complete. Only the rows, the rendered names and the coverage counts
    // are handed on: the workspaces of the graph's construction go with this function.
    let node_id_space = usize::try_from(n_act)
        .ok()
        .and_then(|n| n.checked_add(kid_id.len().max(defined_count + structure_keys.len())));

    let mut header = json!({"graph": {
        "dir": ctx.root, "pid": PID, "makelevel": 0, "goals": ctx.goals,
        "kind": "full", "enc": 2, "run": ctx.trace_id, "capture": ctx.capture,
        "coverage": {"nodes": rows.len() + structure_rows.len(), "edges": edges,
                     "action_rows": rows.iter().filter(|r| !r.2).count(),
                     "join_rows": rows.iter().filter(|r| r.2).count() + structure_rows.len(),
                     "dangling_deps": unmapped, "dangling_tsets": undefined.len(),
                     "dep_capture": ctx.dep_capture},
    }});
    if ctx.dep_capture.get("scope").and_then(Value::as_str) == Some("current_action_ancestors") {
        // Old readers reject enc:3 instead of silently treating the subset as full.
        header["graph"]["kind"] = json!("current_action_ancestors");
        header["graph"]["enc"] = json!(3);
        header["graph"]["note"] = json!(crate::quality::ACTIVITY_SCOPE_NOTE);
    }
    if ctx.dep_capture.get("structure").is_some() {
        header["graph"]["coverage"]["structural_rows"] = json!(structure_rows.len());
        header["graph"]["coverage"]["canonical_aliases"] = json!(aliases.len());
    }
    Ok(ResolvedGraph {
        header: serde_json::to_vec(&header)?,
        actions: n_act,
        counted: (rows.len() + structure_rows.len(), edges),
        joins: tset_name,
        rows,
        structure_rows,
        node_id_space,
        warnings,
        #[cfg(test)]
        defined_count,
        #[cfg(test)]
        structure_inputs_omitted,
    })
}

/// Hands on the rows of `graph` under their names: `names` are those of the actions, in
/// the order of the scan. What there is to say of the graph goes to `warnings`. Gives the
/// number of the rows, and of the dependencies they hold between them.
fn hand_over_graph(
    graph: ResolvedGraph,
    names: &[&str],
    to: GraphRowsTo<'_>,
    warnings: &mut Vec<String>,
    check: &impl Fn() -> anyhow::Result<()>,
) -> anyhow::Result<(usize, usize)> {
    let ResolvedGraph {
        header,
        actions: n_act,
        joins: tset_name,
        rows,
        structure_rows,
        counted,
        node_id_space,
        warnings: said,
        #[cfg(test)]
        defined_count,
        #[cfg(test)]
        structure_inputs_omitted,
    } = graph;
    warnings.extend(said);
    let nm = |id: u32| -> &str {
        if id < n_act {
            names[id as usize]
        } else {
            tset_name[&(id - n_act)].as_str()
        }
    };
    #[cfg(test)]
    if let Some(text) = to.text {
        text.extend_from_slice(&header);
        text.push(b'\n');
        let mut names: Vec<&str> = Vec::new();
        for (target, dependencies, join) in &rows {
            names.clear();
            names.extend(dependencies.iter().map(|&id| nm(id)));
            write_graph_row(text, nm(*target), &names, *join)?;
        }
        // These rows say besides whether the recorder named the reused action without its
        // inputs, because nothing that ran lies below it.
        #[derive(serde::Serialize)]
        struct StructureRow<'a> {
            d: &'a [&'a str],
            inputs_omitted: bool,
            j: u8,
            t: &'a str,
        }
        for (target, dependencies, _) in &structure_rows {
            names.clear();
            names.extend(dependencies.iter().map(|&id| nm(id)));
            let row = StructureRow {
                d: &names,
                inputs_omitted: structure_inputs_omitted
                    [(*target - n_act) as usize - defined_count],
                j: 1,
                t: nm(*target),
            };
            serde_json::to_writer(&mut *text, &row)?;
            text.push(b'\n');
        }
    }
    // What the loader is handed: the rows in the order that a graph file holds them. Each
    // row is freed once it is given, so that the two tables are never both whole.
    if let Some((label, unwritten)) = to.memory {
        let names = node_id_space.ok_or_else(|| anyhow::anyhow!("graph node index overflow"))?;
        let mut handed = UnwrittenRows::new(label, header, names, counted);
        let rows = rows.into_iter().chain(structure_rows);
        hand_over(&mut handed, rows, &nm, check)?;
        *unwritten = Some(handed);
    }
    Ok(counted)
}

/// Drops from `deps` each dependency that comes a second time, and leaves the first of
/// each where it is. `seen` is a table for the caller to keep from one row to the next.
///
/// Emptying a table writes the whole of it, however little it holds. So one that has
/// grown for a row of a million dependencies is not kept for the rows of two that follow.
fn keep_first_of_each(deps: &mut Vec<u32>, seen: &mut FxHashSet<u32>) {
    if deps.len() < 2 {
        return;
    }
    if seen.capacity() > 4 * deps.len().max(64) {
        *seen = FxHashSet::default();
    } else {
        seen.clear();
    }
    deps.retain(|dep| seen.insert(*dep));
}

/// Gives the loader `rows`, the rows of a graph in the order a file of them holds them.
fn hand_over<'n>(
    handed: &mut UnwrittenRows,
    rows: impl Iterator<Item = (u32, Vec<u32>, bool)>,
    name: &impl Fn(u32) -> &'n str,
    check: &impl Fn() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    for (at, (target, dependencies, join)) in rows.enumerate() {
        if at & 0xffff == 0 {
            check()?;
        }
        handed.row(target, &dependencies, join, name)?;
    }
    Ok(())
}

#[cfg(test)]
mod parallel_emit_tests {
    use super::*;

    /// Works a graph out and then hands its rows on, as a conversion does where the caller
    /// makes the rows of the trace itself.
    fn write_full_graph(
        ctx: &GraphCtx<'_>,
        names: &[&str],
        deps_of: Vec<DepRec>,
        tsets: FxHashMap<u64, TsetDef>,
        structures: FxHashMap<u128, StructureDef>,
        aliases: FxHashMap<u128, AliasDef>,
        to: GraphRowsTo<'_>,
        warnings: &mut Vec<String>,
        cancel: Option<&AtomicBool>,
    ) -> anyhow::Result<(usize, usize)> {
        let check = || crate::ingest::check_cancel(cancel);
        let defs = GraphDefs {
            tsets,
            structures,
            aliases,
        };
        let resolved = resolve_graph(ctx, deps_of.into_iter(), defs, &check)?;
        hand_over_graph(resolved, names, to, warnings, &check)
    }

    #[test]
    fn a_row_keeps_the_first_of_each_dependency_whatever_the_rows_before_it_held() {
        let mut seen = FxHashSet::default();
        // a row of many dependencies, each of them twice, leaves a large table behind
        let mut many: Vec<u32> = (0..10_000).chain(0..10_000).collect();
        keep_first_of_each(&mut many, &mut seen);
        assert_eq!(many, (0..10_000).collect::<Vec<u32>>());
        let grown = seen.capacity();
        assert!(grown >= 10_000);
        // The row after it is held to nothing of that row, and does not keep a table of
        // that size, which every later row would empty again.
        let mut few = vec![7, 3, 7, 7, 9, 3];
        keep_first_of_each(&mut few, &mut seen);
        assert_eq!(few, [7, 3, 9]);
        assert!(
            seen.capacity() < grown / 4,
            "{} of {grown}",
            seen.capacity()
        );
        // a table that a row fills well enough is emptied and used again
        let mut next: Vec<u32> = (0..40).rev().chain(0..40).collect();
        keep_first_of_each(&mut next, &mut seen);
        assert_eq!(next, (0..40).rev().collect::<Vec<u32>>());
        let kept = seen.capacity();
        let mut after = vec![39, 39, 2];
        keep_first_of_each(&mut after, &mut seen);
        assert_eq!((after, seen.capacity()), (vec![39, 2], kept));
        // a row of the same dependency twice has one to drop
        let mut twice = vec![5, 5];
        keep_first_of_each(&mut twice, &mut seen);
        assert_eq!(twice, [5]);
        // a row of one dependency has none to drop
        let mut one = vec![39];
        keep_first_of_each(&mut one, &mut seen);
        assert_eq!(one, [39]);
    }

    #[test]
    fn three_passes_give_what_each_made_in_their_order_wherever_they_ran() {
        let caller = std::thread::current().id();
        let pass = |nth: u32| move || (nth, std::thread::current().id());
        // the caller makes all three itself
        let made = three_at_once(false, pass(1), pass(2), pass(3)).unwrap();
        assert_eq!(made, ((1, caller), (2, caller), (3, caller)));
        // or the third, while a thread of its own makes each of the first two
        let (first, second, third) = three_at_once(true, pass(1), pass(2), pass(3)).unwrap();
        assert_eq!((first.0, second.0, third), (1, 2, (3, caller)));
        assert!(first.1 != caller && second.1 != caller && first.1 != second.1);
        // An aborting panic profile ends the whole test process: this needs unwinding.
        #[cfg(panic = "unwind")]
        {
            let panics = || -> u32 { panic!("test panic in a pass") };
            let error = three_at_once(true, pass(1), panics, pass(3)).unwrap_err();
            let said = "a thread that made the tables of the trace panicked";
            assert_eq!(error.to_string(), said);
        }
    }

    #[test]
    fn what_runs_beside_the_rows_has_a_thread_of_its_own_and_is_given_back_with_them() {
        let caller = std::thread::current().id();
        let beside = |go_on: GoOn<'_>| go_on().map(|()| std::thread::current().id());
        let (rows, graph) = beside_the_rows(Some(beside), None, || anyhow::Ok("rows")).unwrap();
        assert_eq!(rows, "rows");
        assert!(graph.is_some_and(|thread| thread != caller));
        // with nothing to run beside them, the rows are made and that is all
        let nothing = None::<fn(GoOn<'_>) -> anyhow::Result<()>>;
        let made = beside_the_rows(nothing, None, || anyhow::Ok("rows")).unwrap();
        assert_eq!(made, ("rows", None));
    }

    #[test]
    fn rows_that_fail_are_what_failed_and_stop_the_thread_beside_them() {
        let told = AtomicBool::new(false);
        // works until it is told not to go on, as the graph's thread does
        let beside = |go_on: GoOn<'_>| -> anyhow::Result<()> {
            let started = std::time::Instant::now();
            while go_on().is_ok() {
                anyhow::ensure!(started.elapsed().as_secs() < 60, "never told to stop");
                std::thread::yield_now();
            }
            told.store(true, Ordering::Relaxed);
            go_on()
        };
        let rows = || -> anyhow::Result<()> { anyhow::bail!("the rows broke") };
        let error = beside_the_rows(Some(beside), None, rows).unwrap_err();
        assert_eq!(error.to_string(), "the rows broke");
        assert!(told.load(Ordering::Relaxed), "the thread was told to stop");
    }

    #[test]
    fn a_stop_that_comes_while_the_rows_are_made_reaches_the_thread_beside_them() {
        let stop = AtomicBool::new(false);
        let (at_work, is_at_work) = std::sync::mpsc::channel();
        // Works until it is told not to go on, as the graph's thread does, and says so
        // once it has asked and was told to go on.
        let beside = move |go_on: GoOn<'_>| -> anyhow::Result<()> {
            go_on()?;
            at_work.send(())?;
            let started = std::time::Instant::now();
            while go_on().is_ok() {
                anyhow::ensure!(started.elapsed().as_secs() < 60, "never told to stop");
                std::thread::yield_now();
            }
            go_on()
        };
        // the rows are made, all of them: the stop comes as they are, with the thread at work
        let rows = || {
            is_at_work.recv()?;
            stop.store(true, Ordering::Relaxed);
            anyhow::Ok("rows")
        };
        let error = beside_the_rows(Some(beside), Some(&stop), rows).unwrap_err();
        assert_eq!(error.to_string(), "ingestion cancelled");
    }

    #[test]
    fn a_failure_beside_rows_that_were_made_refuses_them_in_its_own_words() {
        let rows = || anyhow::Ok(());
        let beside = |_: GoOn<'_>| -> anyhow::Result<()> { anyhow::bail!("the graph broke") };
        let error = beside_the_rows(Some(beside), None, rows).unwrap_err();
        assert_eq!(error.to_string(), "the graph broke");
        // a stop that the rows did not come to see is heeded by what runs beside them
        let stop = AtomicBool::new(true);
        let beside = |go_on: GoOn<'_>| go_on();
        let error = beside_the_rows(Some(beside), Some(&stop), rows).unwrap_err();
        assert_eq!(error.to_string(), "ingestion cancelled");
        // An aborting panic profile ends the whole test process: this needs unwinding.
        #[cfg(panic = "unwind")]
        {
            let panics = |_: GoOn<'_>| -> anyhow::Result<()> { panic!("test panic beside rows") };
            let error = beside_the_rows(Some(panics), None, rows).unwrap_err();
            assert_eq!(
                error.to_string(),
                "the thread that worked out the graph panicked"
            );
            // rows that failed are still what is said to have failed
            let broke = || -> anyhow::Result<()> { anyhow::bail!("the rows broke") };
            let error = beside_the_rows(Some(panics), None, broke).unwrap_err();
            assert_eq!(error.to_string(), "the rows broke");
        }
    }

    #[test]
    fn the_graph_is_worked_out_beside_the_rows_only_where_workers_make_them() {
        let (dir, _scratch) = crate::scratch_dir();
        let log = crate::ingest::testlog::demo_log(&dir, Some(1), true, true);
        let log = crate::ingest::infer(&log).unwrap();
        let runtime = crate::ingest::testlog::runtime();
        for workers in [0, 1, 3] {
            let scan = runtime.block_on(crate::ingest::scan::scan(&log)).unwrap();
            let options = parallel_emit_options(workers).unwrap_or(ON_THE_CALLER);
            let emitted = emitted_by(scan, &dir, false, options).unwrap();
            assert!(emitted.graph.is_some(), "the log has a graph");
            assert_eq!(
                emitted.summary.graph_beside,
                workers != 0,
                "{workers} workers"
            );
        }
        // a log with no graph has nothing to work out, beside the rows or after them
        let log = crate::ingest::testlog::cache_hit_log(&dir);
        let log = crate::ingest::infer(&log).unwrap();
        let scan = runtime.block_on(crate::ingest::scan::scan(&log)).unwrap();
        let emitted = emitted_by(scan, &dir, false, options(3, 1, 64)).unwrap();
        assert!(emitted.graph.is_none() && !emitted.summary.graph_beside);
    }

    #[test]
    fn a_refusal_or_a_stop_is_said_alike_beside_the_rows_and_after_them() {
        let (dir, _scratch) = crate::scratch_dir();
        // a complete log that does not define a set one of its actions depends on
        let holed = crate::ingest::testlog::demo_log(&dir, Some(1), false, true);
        let holed = crate::ingest::infer(&holed).unwrap();
        let runtime = crate::ingest::testlog::runtime();
        let said = |workers: usize, stop: bool| {
            let scan = runtime.block_on(crate::ingest::scan::scan(&holed)).unwrap();
            let file = crate::conversion::Writer::create(&dir.join("refused.retrace")).unwrap();
            let mut memory = InMemory::beside(file, "refused", Want::TRACE_ALONE);
            let options = parallel_emit_options(workers).unwrap_or(ON_THE_CALLER);
            let stop = AtomicBool::new(stop);
            let cancel = Some(&stop);
            let emitted = emit_with_options(
                scan,
                &mut memory,
                false,
                options,
                TEST_CAPTURE,
                None,
                cancel,
            );
            emitted.map(|_| ()).unwrap_err().to_string()
        };
        for workers in [0, 1, 4] {
            let refused = said(workers, false);
            assert!(
                refused.ends_with("refusing to emit a silently-holed graph"),
                "{workers} workers: {refused}"
            );
            assert_eq!(
                said(workers, true),
                "ingestion cancelled",
                "{workers} workers"
            );
        }
    }

    #[test]
    fn unknown_action_kinds_keep_their_number() {
        assert_eq!(action_kind_name(0), "");
        assert_eq!(action_kind_name(3), "Run");
        assert_eq!(action_kind_name(9999), "kind_9999");
    }

    #[test]
    fn re_served_results_are_cache_hits_and_deduplicated_ones_are_executions() {
        use buck2_data::ActionExecutionKind;
        let served = ActionExecutionKind::RemoteServedFromCache as i32;
        let deduplicated = ActionExecutionKind::RemoteDeduplicated as i32;
        assert_eq!(exec_kind_name(served), "remote_served_from_cache");
        assert_eq!(exec_kind_name(deduplicated), "remote_deduplicated");
        assert!(CACHE_KINDS.contains(&served));
        assert!(
            !CACHE_KINDS.contains(&deduplicated),
            "a deduplicated execution ran, shared with another build"
        );
    }

    #[test]
    fn resolved_graph_edges_are_unique_in_first_seen_order() {
        let by_sid = FxHashMap::from_iter([(10, 0), (11, 1)]);
        let key_to_idx = FxHashMap::from_iter([(100, 0)]);
        let ctx = GraphCtx {
            root: "/repo",
            trace_id: "fixture",
            capture: "test-capture",
            goals: &[],
            gap_reason: None,
            dep_capture: &json!({}),
            by_sid: &by_sid,
            key_to_idx: &key_to_idx,
        };
        let names = ["producer", "other", "consumer"];
        // A caller that has said stop is heeded while the graph is worked out: where the
        // actions' dependencies are resolved, and where the sets' are.
        let no_deps = || DepRec {
            span_ids: vec![],
            keys: vec![],
            tsets: vec![],
        };
        let one_set = || {
            FxHashMap::from_iter([(
                7,
                TsetDef {
                    own_keys: vec![],
                    own_span_ids: vec![],
                    child_ids: vec![],
                    contents_omitted: false,
                },
            )])
        };
        // a capture of structure alone names its sets though no action refers to them
        let structure_alone = json!({"structure": {}});
        let no_actions = GraphCtx {
            dep_capture: &structure_alone,
            ..ctx
        };
        let sets_only = || (&no_actions, &[][..], Vec::new(), one_set());
        let actions_only = || {
            (
                &ctx,
                &names[..],
                vec![no_deps(), no_deps(), no_deps()],
                FxHashMap::default(),
            )
        };
        for stopped in [false, true] {
            let cases = [actions_only(), sets_only()];
            for (nth, (ctx, names, deps, defs)) in cases.into_iter().enumerate() {
                let cancel = AtomicBool::new(stopped);
                let result = write_full_graph(
                    ctx,
                    names,
                    deps,
                    defs,
                    FxHashMap::default(),
                    FxHashMap::default(),
                    GraphRowsTo {
                        memory: None,
                        text: None,
                    },
                    &mut Vec::new(),
                    Some(&cancel),
                );
                let said = result.map_err(|error| error.to_string());
                if stopped {
                    assert_eq!(said, Err("ingestion cancelled".to_owned()), "case {nth}");
                } else {
                    assert_eq!(said, Ok(([3, 1][nth], 0)), "case {nth}");
                }
            }
        }
        // Fixed golden for the pre-dedup ordering, independent of the trace
        // stamp (unknown exits intentionally change trace serialization).
        let expected = concat!(
            "{\"graph\":{\"capture\":\"test-capture\",\"coverage\":{\"action_rows\":3,\"dangling_deps\":0,\"dangling_tsets\":0,\"dep_capture\":{},\"edges\":5,\"join_rows\":2,\"nodes\":5},\"dir\":\"/repo\",\"enc\":2,\"goals\":[],\"kind\":\"full\",\"makelevel\":0,\"pid\":1,\"run\":\"fixture\"}}\n",
            "{\"d\":[],\"t\":\"producer\"}\n",
            "{\"d\":[],\"t\":\"other\"}\n",
            "{\"d\":[\"other\",\"producer\",\"tset:7\"],\"t\":\"consumer\"}\n",
            "{\"d\":[\"producer\",\"tset:8\"],\"j\":1,\"t\":\"tset:7\"}\n",
            "{\"d\":[],\"j\":1,\"t\":\"tset:8\"}\n",
        );
        for duplicates in [false, true] {
            let empty = || DepRec {
                span_ids: vec![],
                keys: vec![],
                tsets: vec![],
            };
            let deps = vec![
                empty(),
                empty(),
                DepRec {
                    span_ids: if duplicates {
                        vec![11, 10, 11]
                    } else {
                        vec![11, 10]
                    },
                    keys: if duplicates { vec![100, 101] } else { vec![] },
                    tsets: if duplicates { vec![7, 7] } else { vec![7] },
                },
            ];
            let defs = FxHashMap::from_iter([
                (
                    7,
                    TsetDef {
                        own_keys: if duplicates { vec![100, 101] } else { vec![] },
                        own_span_ids: if duplicates { vec![10, 10] } else { vec![10] },
                        child_ids: if duplicates { vec![8, 8] } else { vec![8] },
                        contents_omitted: false,
                    },
                ),
                (
                    8,
                    TsetDef {
                        own_keys: vec![],
                        own_span_ids: vec![],
                        child_ids: vec![],
                        contents_omitted: false,
                    },
                ),
            ]);
            let aliases =
                FxHashMap::from_iter([(101, crate::ingest::scan::AliasDef { canonical: 100 })]);
            let mut text = Vec::new();
            let mut warnings = Vec::new();
            let (nodes, edges) = write_full_graph(
                &ctx,
                &names,
                deps,
                defs,
                FxHashMap::default(),
                aliases,
                GraphRowsTo {
                    memory: None,
                    text: Some(&mut text),
                },
                &mut warnings,
                None,
            )
            .expect("resolved graph should emit");
            assert_eq!((nodes, edges), (5, 5));
            assert!(warnings.is_empty(), "{warnings:?}");
            assert_eq!(text, expected.as_bytes());
        }
    }

    #[test]
    fn the_graph_is_the_same_bytes_whatever_order_its_tables_hold_their_entries_in() {
        // The tables that a graph is written from are hash tables, and the order in which
        // a hash table gives its entries depends on its hash and its size. None of that
        // may reach the rows: the same entries, put into tables of another size in another
        // order, give the same rows.
        let actions = 40u64;
        let names: Vec<String> = (0..actions).map(|i| format!("action {i}")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let tsets: Vec<(u64, TsetDef)> = (0..300u64)
            .map(|i| {
                let def = TsetDef {
                    own_keys: vec![1_000 + u128::from(i % actions)],
                    own_span_ids: vec![500 + (i * 7) % actions],
                    child_ids: if i % 3 == 0 {
                        vec![]
                    } else {
                        vec![i - 1, i / 2]
                    },
                    contents_omitted: false,
                };
                // ids spread widely, so that tables of different sizes order them apart
                (i * 0x9e37_79b9 + 17, def)
            })
            .collect();
        let tset_id = |i: u64| i * 0x9e37_79b9 + 17;
        let tsets: Vec<(u64, TsetDef)> = tsets
            .into_iter()
            .map(|(id, mut def)| {
                for child in &mut def.child_ids {
                    *child = tset_id(*child);
                }
                (id, def)
            })
            .collect();
        let aliases: Vec<(u128, crate::ingest::scan::AliasDef)> = (0..actions)
            .map(|i| {
                let canonical = 1_000 + u128::from(i);
                (
                    5_000 + u128::from(i) * 0x1_0000_0001,
                    crate::ingest::scan::AliasDef { canonical },
                )
            })
            .collect();
        // Reused actions that the command did not run. Each has a row of its own, and is
        // numbered by the place of its key among them all: in the order of their table,
        // were the keys not sorted first.
        let structure_key = |i: u64| 9_000 + u128::from(i) * 0x1_0000_0001;
        let structures: Vec<(u128, crate::ingest::scan::StructureDef)> = (0..60u64)
            .map(|i| {
                let def = crate::ingest::scan::StructureDef {
                    deps: TsetDef {
                        own_keys: vec![1_000 + u128::from(i % actions)],
                        own_span_ids: vec![500 + (i * 3) % actions],
                        child_ids: vec![tset_id((i * 13) % 300)],
                        contents_omitted: false,
                    },
                    inputs_omitted: i % 4 == 0,
                };
                (structure_key(i), def)
            })
            .collect();
        // With no action, a capture of structure alone gives every set a row: the
        // rows then come in the order of the sets' own table, were it not sorted first.
        let structure_alone = json!({"structure": {}});
        let no_capture = json!({});
        let write = |reversed: bool, room: usize, with_actions: bool| -> Vec<u8> {
            fn table<K: std::hash::Hash + Eq, V>(
                mut entries: Vec<(K, V)>,
                reversed: bool,
                room: usize,
            ) -> FxHashMap<K, V> {
                if reversed {
                    entries.reverse();
                }
                let mut table = FxHashMap::with_capacity_and_hasher(room, Default::default());
                table.extend(entries);
                table
            }
            let actions = if with_actions { actions } else { 0 };
            let names = &names[..actions as usize];
            let by_sid = table(
                (0..actions).map(|i| (500 + i, i as usize)).collect(),
                reversed,
                room,
            );
            let key_to_idx = table(
                (0..actions)
                    .map(|i| (1_000 + u128::from(i), i as u32))
                    .collect(),
                reversed,
                room,
            );
            let ctx = GraphCtx {
                root: "/repo",
                trace_id: "fixture",
                capture: "test-capture",
                goals: &[],
                gap_reason: None,
                dep_capture: if with_actions {
                    &no_capture
                } else {
                    &structure_alone
                },
                by_sid: &by_sid,
                key_to_idx: &key_to_idx,
            };
            let deps = (0..actions)
                .map(|i| DepRec {
                    span_ids: if i == 0 { vec![] } else { vec![500 + i - 1] },
                    keys: vec![
                        5_000 + u128::from((i * 3) % actions) * 0x1_0000_0001,
                        structure_key((i * 7) % 60),
                    ],
                    tsets: vec![tset_id((i * 11) % 300), tset_id((i * 5) % 300)],
                })
                .collect();
            let tset_defs = table(
                tsets
                    .iter()
                    .map(|(id, def)| {
                        let def = TsetDef {
                            own_keys: def.own_keys.clone(),
                            own_span_ids: def.own_span_ids.clone(),
                            child_ids: def.child_ids.clone(),
                            contents_omitted: def.contents_omitted,
                        };
                        (*id, def)
                    })
                    .collect(),
                reversed,
                room,
            );
            let aliases = table(
                aliases
                    .iter()
                    .map(|(key, alias)| {
                        let canonical = alias.canonical;
                        (*key, crate::ingest::scan::AliasDef { canonical })
                    })
                    .collect(),
                reversed,
                room,
            );
            let structures = table(
                structures
                    .iter()
                    .map(|(key, def)| {
                        let def = crate::ingest::scan::StructureDef {
                            deps: TsetDef {
                                own_keys: def.deps.own_keys.clone(),
                                own_span_ids: def.deps.own_span_ids.clone(),
                                child_ids: def.deps.child_ids.clone(),
                                contents_omitted: def.deps.contents_omitted,
                            },
                            inputs_omitted: def.inputs_omitted,
                        };
                        (*key, def)
                    })
                    .collect(),
                reversed,
                room,
            );
            let mut text = Vec::new();
            let mut warnings = Vec::new();
            write_full_graph(
                &ctx,
                names,
                deps,
                tset_defs,
                structures,
                aliases,
                GraphRowsTo {
                    memory: None,
                    text: Some(&mut text),
                },
                &mut warnings,
                None,
            )
            .expect("graph should emit");
            text
        };
        for with_actions in [true, false] {
            let expected = write(false, 0, with_actions);
            assert!(expected.len() > 10_000);
            for (reversed, room) in [(true, 0), (false, 1 << 14), (true, 1 << 11)] {
                assert!(
                    write(reversed, room, with_actions) == expected,
                    "reversed {reversed}, room {room}, actions {with_actions}"
                );
            }
            // every reused action has its row
            let text = String::from_utf8(expected).expect("should write a graph of text");
            let rows_of_reused_actions = text
                .lines()
                .filter(|row| row.contains("\"t\":\"structure:"))
                .count();
            assert_eq!(rows_of_reused_actions, structures.len());
        }
    }

    #[test]
    fn cache_summary_totals_saturate_large_bytes_and_durations() {
        let (dir, _scratch) = crate::scratch_dir();
        let log =
            crate::ingest::infer(&crate::ingest::testlog::demo_log(&dir, Some(1), true, true))
                .expect("fixture path should be recognized");
        let runtime = crate::ingest::testlog::runtime();
        // Test both an oversized individual u64 and overflow only in the sum.
        for sizes in [[u64::MAX, 1], [i64::MAX as u64 / 2 + 1; 2]] {
            let mut scan = runtime
                .block_on(crate::ingest::scan::scan(&log))
                .expect("fixture should scan");
            for (action, size) in scan.actions.iter_mut().zip(sizes) {
                action.execution_kind = 3;
                action.output_size = size;
                scan.stages.insert(
                    action.sid,
                    vec![StageRec {
                        name: "CacheQuery",
                        ts: action.ts,
                        dur: i64::MAX / 2 + 1,
                        cancelled: false,
                        details: None,
                        cache_timings_invalid: false,
                    }],
                );
            }
            let emitted = emitted(scan, &dir, false).expect("large counters should not overflow");
            let rows: Value = serde_json::from_slice(&emitted.trace).expect("trace should be JSON");
            let end = rows
                .as_array()
                .expect("trace should be an array")
                .iter()
                .find(|r| r["name"] == "run_end")
                .expect("run end should exist");
            assert_eq!(end["args"]["cache"]["restored_bytes"], i64::MAX);
            assert_eq!(end["args"]["cache"]["key_us"], i64::MAX);
        }
    }

    fn options(workers: usize, records_per_job: usize, chunk_bytes: usize) -> ParallelEmit {
        ParallelEmit {
            workers,
            records_per_job,
            chunk_bytes,
        }
    }

    #[test]
    fn rows_stop_at_the_next_job_once_the_caller_says_stop() {
        // 40 rows in jobs of 5, made by the caller alone and by three workers
        for workers in [0, 3] {
            let cancel = AtomicBool::new(false);
            let mut taken = Vec::new();
            let render = |row: usize, bytes: &mut Vec<u8>| {
                bytes.extend_from_slice(row.to_string().as_bytes());
                Ok(())
            };
            // every row a chunk of its own
            let small = options(workers, 5, 1);
            let result = make_records(
                40,
                small,
                &|range, send: HandOn<'_, Vec<u8>>| {
                    serialize_job(range, small, b"\n", &render, send)
                },
                &mut |chunk: Vec<u8>| {
                    taken.extend(String::from_utf8(chunk)?.lines().map(str::to_owned));
                    // the caller says stop in the middle of the third job
                    if taken.len() >= 12 {
                        cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    Ok(())
                },
                Some(&cancel),
            );
            let error = result.expect_err("should stop");
            assert_eq!(
                error.to_string(),
                "ingestion cancelled",
                "{workers} workers"
            );
            // the job that was being taken is finished, in order, and no other is begun
            let expected: Vec<String> = (0..15).map(|row| row.to_string()).collect();
            assert_eq!(taken, expected, "{workers} workers");

            // and a caller that never says stop gets every row
            let mut all = 0;
            let large = options(workers, 5, 1 << 10);
            let stats = make_records(
                40,
                large,
                &|range, send: HandOn<'_, Vec<u8>>| {
                    serialize_job(range, large, b"\n", &render, send)
                },
                &mut |chunk: Vec<u8>| {
                    all += chunk.iter().filter(|byte| **byte == b'\n').count();
                    Ok(())
                },
                Some(&AtomicBool::new(false)),
            )
            .expect("should make every row");
            assert_eq!((all, stats.records), (40, 40), "{workers} workers");
        }
    }

    fn serial_rows(values: &[Value]) -> Vec<u8> {
        let mut bytes = Vec::new();
        for value in values {
            serde_json::to_writer(&mut bytes, value).unwrap();
            bytes.extend_from_slice(b",\n");
        }
        bytes
    }

    #[test]
    fn rows_that_go_to_no_file_are_made_in_jobs_of_no_more_rows_than_asked_for() {
        let jobs = |threads, chunk_rows| {
            unwritten_jobs(Want {
                threads,
                chunk_rows,
                ..Want::TRACE_ALONE
            })
        };
        // the usual number, unless fewer are asked for
        for (asked, rows) in [(0, 256), (1, 1), (100, 100), (usize::MAX, 256)] {
            assert_eq!(jobs(0, asked).records_per_job, rows, "{asked} asked for");
            // one thread is the caller, which makes the rows in jobs of the same size
            let alone = jobs(1, asked);
            assert_eq!((alone.workers, alone.records_per_job), (0, rows), "{asked}");
        }
        assert!(jobs(3, 0).workers <= 3);
    }

    #[test]
    fn zero_workers_select_serial_and_positive_counts_keep_bounded_jobs() {
        assert!(parallel_emit_options(0).is_none());
        for workers in [1, 2, 4, 8] {
            let options = parallel_emit_options(workers).unwrap();
            assert_eq!(options.workers, workers);
            assert_eq!(options.records_per_job, 256);
            assert_eq!(options.chunk_bytes, 256 * 1024);
        }
    }

    #[test]
    fn parallel_rows_match_serial_bytes_with_empty_small_and_oversized_chunks() {
        let values: Vec<_> = (0..73)
            .map(|i| {
                json!({
                    "serial": i, "name": "quote\"\\\n\u{00e9}\u{1f600}",
                    "payload": if i % 11 == 0 { "large".repeat(1000) } else { "small".to_owned() },
                    "zero": 0, "missing": null,
                })
            })
            .collect();
        let expected = serial_rows(&values);
        for workers in [1, 2, 4] {
            for chunk_bytes in [1, 64, 1024, 16 * 1024] {
                let mut actual = Vec::new();
                let stats = write_parallel_records(
                    &mut actual,
                    values.len(),
                    options(workers, 7, chunk_bytes),
                    &|i, bytes| {
                        serde_json::to_writer(bytes, &values[i])?;
                        Ok(())
                    },
                )
                .unwrap();
                assert_eq!(actual, expected);
                assert_eq!(stats.records, values.len());
                assert_eq!(stats.bytes, expected.len() as u64);
                assert!(stats.max_chunk_records <= 7);
                assert_eq!(
                    stats.oversized_records,
                    values
                        .iter()
                        .filter(|v| serde_json::to_vec(v).unwrap().len() + 2 > chunk_bytes)
                        .count()
                );
            }
        }
        let mut empty = Vec::new();
        let stats = write_parallel_records(&mut empty, 0, options(4, 7, 64), &|_, _| {
            panic!("no records")
        })
        .unwrap();
        assert!(empty.is_empty());
        assert_eq!(stats.workers, 0);
        assert_eq!(stats.records, 0);
    }

    #[test]
    fn later_job_can_finish_first_without_changing_order() {
        let gate = (std::sync::Mutex::new(false), std::sync::Condvar::new());
        let values: Vec<_> = (0..12).map(|i| json!({"index": i})).collect();
        let mut actual = Vec::new();
        write_parallel_records(&mut actual, values.len(), options(2, 2, 32), &|i, bytes| {
            if i == 0 {
                let ready = gate.0.lock().unwrap();
                drop(gate.1.wait_while(ready, |ready| !*ready).unwrap());
            }
            serde_json::to_writer(bytes, &values[i])?;
            if i == 3 {
                *gate.0.lock().unwrap() = true;
                gate.1.notify_one();
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(actual, serial_rows(&values));
    }

    #[test]
    fn writer_and_renderer_failures_disconnect_bounded_workers() {
        use crate::ingest::testlog::FailAfter;
        let values: Vec<_> = (0..80).map(|i| json!({"index": i})).collect();
        let expected = serial_rows(&values);
        for limit in [0, 1, 20, expected.len() - 1] {
            let mut writer = FailAfter {
                remaining: limit,
                bytes: Vec::new(),
            };
            let result = write_parallel_records(
                &mut writer,
                values.len(),
                options(4, 5, 32),
                &|i, bytes| {
                    serde_json::to_writer(bytes, &values[i])?;
                    Ok(())
                },
            );
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("test write failure")
            );
            assert_eq!(writer.bytes, expected[..limit]);
        }
        let result = write_parallel_records(&mut Vec::new(), 40, options(4, 5, 32), &|i, bytes| {
            anyhow::ensure!(i != 7, "test render failure");
            serde_json::to_writer(bytes, &json!({"index": i}))?;
            Ok(())
        });
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("test render failure")
        );
        // An aborting panic profile terminates the entire test process rather
        // than returning a JoinHandle error. Ordinary failure coverage above
        // applies to both profiles; this deliberate panic requires unwinding.
        #[cfg(panic = "unwind")]
        {
            let result =
                write_parallel_records(&mut Vec::new(), 40, options(4, 5, 32), &|i, bytes| {
                    assert!(i != 7, "test worker panic");
                    serde_json::to_writer(bytes, &json!({"index": i}))?;
                    Ok(())
                });
            assert!(result.is_err());
        }
    }

    #[test]
    fn serial_and_parallel_full_pairs_keep_identical_capture_identity() {
        let (dir, _scratch) = crate::scratch_dir();
        let log =
            crate::ingest::infer(&crate::ingest::testlog::demo_log(&dir, Some(1), true, true))
                .unwrap();
        let runtime = crate::ingest::testlog::runtime();
        for phases in [false, true] {
            let mut expected = None;
            for workers in [0, 1, 4, 8] {
                let scan = runtime
                    .block_on(crate::ingest::scan::scan_with_phases(&log, phases))
                    .unwrap();
                let options = parallel_emit_options(workers).unwrap_or(ON_THE_CALLER);
                let emitted = emitted_by(scan, &dir, phases, options).unwrap();
                let actual = (emitted.trace, emitted.graph.expect("the log has a graph"));
                let which = format!("workers={workers}, phases={phases}");
                crate::ingest::testlog::assert_same(&mut expected, actual, &which);
            }
        }
    }

    #[test]
    fn parallel_trace_preserves_real_activity_phases_counters_and_capture_stamp() {
        let (dir, _scratch) = crate::scratch_dir();
        let path = crate::ingest::testlog::wait_state_log(
            &dir,
            crate::ingest::testlog::WaitStateCase::LocalWinner { download_end: true },
        );
        let log = crate::ingest::infer(&path).unwrap();
        let runtime = crate::ingest::testlog::runtime();
        let render = |parallel| {
            let mut scan = runtime.block_on(crate::ingest::scan::scan(&log)).unwrap();
            scan.phases.clear();
            scan.snapshots.clear();
            for (kind, ts, dur, rule) in [
                ("Analysis", scan.actions[0].ts, 2000, "cxx_library"),
                ("Materialization", -1, 4000, ""),
                ("Load", 0, 999, ""),
            ] {
                scan.phases.push(crate::ingest::scan::PhaseRec {
                    kind,
                    ts,
                    dur,
                    detail: "quoted\"\\\n detail".to_owned(),
                    rule: rule.to_owned(),
                });
            }
            scan.snapshots.push(crate::ingest::scan::SnapRec {
                ts: 123,
                heap: 0,
                rss_max: 15,
                dl_bytes: 21,
                ul_bytes: 0,
                cpu_us: 33,
            });
            emitted_by(scan, &dir, true, parallel).unwrap().trace
        };
        let expected = render(ON_THE_CALLER);
        let rows: Value = serde_json::from_slice(&expected).unwrap();
        assert_eq!(rows[0]["args"]["capture"], TEST_CAPTURE);
        assert_eq!(
            rows.as_array()
                .unwrap()
                .iter()
                .filter(|r| r["cat"] == "phase")
                .count(),
            2
        );
        assert_eq!(
            rows.as_array()
                .unwrap()
                .iter()
                .filter(|r| r["cat"] == "snapshot")
                .count(),
            1
        );
        for workers in [1, 2, 4] {
            for rows in [1, 2, 256] {
                assert_eq!(render(options(workers, rows, 256 * 1024)), expected);
            }
        }
    }
}

#[cfg(test)]
mod lane_order_tests {
    use super::*;

    fn slots(specs: &[(i64, i64)]) -> Vec<EvSlot> {
        specs
            .iter()
            .enumerate()
            .map(|(i, &(ts, dur))| EvSlot {
                ts,
                dur,
                kind: if i % 3 != 0 {
                    SlotKind::Action
                } else {
                    SlotKind::Phase
                },
                idx: i * 5 + 7,
                lane: usize::MAX,
            })
            .collect()
    }

    fn assert_reference(specs: &[(i64, i64)]) {
        let mut actual = slots(specs);
        let (count, order) = pack_lanes(&mut actual);
        // An explicit original-index tie breaker independently specifies the
        // stable timestamp order formerly sorted again for file emission.
        let mut expected_order: Vec<usize> = (0..specs.len()).collect();
        expected_order.sort_unstable_by_key(|&i| (specs[i].0, i));
        assert_eq!(order, expected_order);

        // A simple lane table specifies the old heap algorithm's contract:
        // use the lowest available lane, with the same release arithmetic.
        let mut release: Vec<i64> = Vec::new();
        for &i in &expected_order {
            let (ts, dur) = specs[i];
            let lane = release
                .iter()
                .position(|&end| end <= ts)
                .unwrap_or_else(|| {
                    release.push(ts);
                    release.len() - 1
                });
            release[lane] = ts.saturating_add(dur.max(1));
            assert_eq!(actual[i].lane, lane);
        }
        assert_eq!(count, release.len());
        for (i, slot) in actual.iter().enumerate() {
            assert_eq!((slot.ts, slot.dur), specs[i]);
            assert_eq!(slot.kind == SlotKind::Action, i % 3 != 0);
            assert_eq!(slot.idx, i * 5 + 7);
        }
    }

    #[test]
    fn shared_order_keeps_equal_timestamp_action_and_phase_identity() {
        let specs = [(10, 10), (-5, 5), (10, -3), (-5, 0), (20, 1)];
        let mut actual = slots(&specs);
        let (count, order) = pack_lanes(&mut actual);
        assert_eq!(order, vec![1, 3, 0, 2, 4]);
        assert_eq!(count, 2);
        assert_eq!(
            actual.iter().map(|slot| slot.lane).collect::<Vec<_>>(),
            vec![0, 0, 1, 1, 0]
        );
        assert_reference(&specs);
    }

    #[test]
    fn shared_order_preserves_empty_zero_negative_and_saturating_durations() {
        assert_reference(&[]);
        assert_reference(&[(0, 0)]);
        assert_reference(&[(0, -1), (0, 0), (1, 0), (1, 2), (3, 1)]);
        assert_reference(&[
            (i64::MAX, 10),
            (i64::MIN, i64::MAX),
            (-1, i64::MAX),
            (i64::MIN, i64::MIN),
            (i64::MAX, 0),
            (i64::MAX - 1, 10),
        ]);
    }

    #[test]
    fn shared_order_matches_reference_across_repeated_timestamps_and_lane_reuse() {
        for seed in 0..128u64 {
            let mut state = seed + 1;
            let specs: Vec<_> = (0..32)
                .map(|_| {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    ((state % 13) as i64 - 6, ((state >> 8) % 9) as i64 - 2)
                })
                .collect();
            assert_reference(&specs);
        }
    }
}

#[cfg(test)]
mod test_row_tests {
    use super::*;
    use crate::analyses;
    use crate::detail;
    use crate::ingest::testlog;
    use crate::ingest::testlog::TEST_ALPHA;
    use crate::ingest::testlog::TEST_BETA;
    use crate::ingest::testlog::TestCommand;
    use crate::types::Trace;

    /// The microsecond that the logs of `testlog` start at.
    const T0: i64 = 1_700_000_000_000_000;
    const S: i64 = 1_000_000;
    const BUILT: TestCommand = TestCommand {
        actions: true,
        torn: false,
    };

    /// What a log is emitted as.
    struct Emitted {
        /// The rows of its trace.
        rows: Vec<Value>,
        /// The trace as it is read from the file of those rows.
        read: Trace,
        /// The first thing the emission says, less the name of the file it wrote.
        said: String,
        /// Keeps the file of the rows, which a later read of the trace opens again.
        _scratch: tempfile::TempDir,
    }

    fn emitted_of(log: &std::path::Path) -> Emitted {
        let (dir, scratch) = crate::scratch_dir();
        let log = crate::ingest::infer(log).unwrap();
        let scan = testlog::runtime()
            .block_on(crate::ingest::scan::scan(&log))
            .unwrap();
        let (trace, _graph, said) = testlog::emitted_files(scan, &dir, "tests", false);
        let (_file, said) = said[0].split_once(": ").unwrap();
        Emitted {
            rows: serde_json::from_slice(&std::fs::read(&trace).unwrap()).unwrap(),
            read: crate::parse::parse(trace.to_str().unwrap()).unwrap(),
            said: said.to_owned(),
            _scratch: scratch,
        }
    }

    /// The header of a log from before buck2 wrote the start time of a command there has
    /// none. The command of such a log starts with the first thing that its log has, and
    /// not at the first of all times: its bars are where they are for a log that says the
    /// start, and the timeline is the command.
    #[test]
    fn the_command_of_a_log_with_no_start_time_in_its_header_starts_with_its_first_event() {
        use crate::types::Origin;
        let (dir, _scratch) = crate::scratch_dir();
        let log = testlog::test_command_log(&dir, BUILT);
        // The first event of this log is something that buck2 printed, 40 us after the time
        // in the header and 60 us before the event that starts the span of the command. It
        // is no part of the profile of a command.
        testlog::rewrite(&log, |records| {
            use buck2_cli_proto::command_progress::Progress;
            use buck2_data::instant_event::Data as Instant;
            let mut printed = records[0].clone();
            let Some(Progress::Event(event)) = &mut printed.progress else {
                panic!("the first record of the log is an event");
            };
            let message = buck2_data::ConsoleMessage {
                message: "printed".to_owned(),
            };
            event.timestamp = Some(testlog::ts(40));
            event.data = Some(buck2_data::buck_event::Data::Instant(
                buck2_data::InstantEvent {
                    data: Some(Instant::ConsoleMessage(message)),
                },
            ));
            (event.span_id, event.parent_id) = (0, 0);
            records.insert(0, printed);
        });
        let says = emitted_of(&log);
        testlog::drop_start_time(&log);
        let silent = emitted_of(&log);
        // when the command starts, what a row is told from, and the axis of the timeline
        let clock = |emitted: &Emitted| {
            let starts = emitted.rows.iter().filter(|row| row["name"] == "run_start");
            let starts: Vec<i64> = starts.filter_map(|row| row["ts"].as_i64()).collect();
            let read = &emitted.read;
            (starts, read.origin(), read.t0_abs, read.span)
        };
        // the header's time, and the time of the first event of the log, 40 us after it
        assert_eq!(clock(&says), (vec![T0], Origin::Command, T0, 100 * S));
        assert_eq!(
            clock(&silent),
            (vec![T0 + 40], Origin::Command, T0 + 40, 100 * S - 40)
        );
        // every bar is at the time that it is at for the log that says its start
        let bars = |emitted: &Emitted| -> Vec<(String, i64, i64)> {
            let read = &emitted.read;
            let bars = read.acts.iter().map(|act| {
                let name = read.names[act.name as usize].clone();
                (name, read.t0_abs + act.ts, act.dur)
            });
            let mut bars: Vec<_> = bars.collect();
            bars.sort();
            bars
        };
        assert!(!bars(&says).is_empty());
        assert_eq!(bars(&silent), bars(&says));
        // and the tests ran when they ran
        let tests = |emitted: &Emitted| {
            let end = emitted.rows.iter().find(|row| row["name"] == "run_end");
            let tests = &end.expect("the run ends")["args"]["tests"];
            (tests["ran_start_us"].clone(), tests["ran_end_us"].clone())
        };
        assert_eq!(tests(&silent), tests(&says));
        assert!(tests(&says).0.is_i64(), "{:?}", tests(&says));
        // the profile of the command counts from the instant that the command starts at
        let profile_from = |emitted: &Emitted| {
            let profile = emitted
                .rows
                .iter()
                .find(|row| row["name"] == "command_profile");
            profile.expect("the profile of the command")["args"]["profile"]["origin_us"].clone()
        };
        assert_eq!(profile_from(&says), T0);
        assert_eq!(profile_from(&silent), T0 + 40);
        let notes = |emitted: &Emitted| {
            let profile = emitted
                .rows
                .iter()
                .find(|row| row["name"] == "command_profile");
            profile.expect("the profile of the command")["args"]["profile"]["notes"].to_string()
        };
        assert!(notes(&silent).contains("Invocation start is absent"));
        assert!(!notes(&says).contains("Invocation start is absent"));

        // A header that says its command started at the first of all times says no more
        // than one that says nothing: the trace and the profile are those of the latter.
        testlog::set_start_time(&log, Some(::prost_types::Timestamp::default()));
        let at_zero = emitted_of(&log);
        assert_eq!(clock(&at_zero), clock(&silent));
        assert_eq!(bars(&at_zero), bars(&says));
        assert_eq!(profile_from(&at_zero), T0 + 40);
        assert_eq!(notes(&at_zero), notes(&silent));

        // The first record of a log can be the start of an action, 20 us after the time
        // that the header had: the command of a log with no start time starts there.
        testlog::set_start_time(&log, None);
        testlog::rewrite(&log, |records| {
            use buck2_cli_proto::command_progress::Progress;
            use buck2_data::buck_event::Data;
            use buck2_data::span_start_event::Data as Start;
            let starts_an_action = |record: &buck2_cli_proto::CommandProgress| {
                let Some(Progress::Event(event)) = &record.progress else {
                    return false;
                };
                matches!(&event.data, Some(Data::SpanStart(start))
                    if matches!(start.data, Some(Start::ActionExecution(_))))
            };
            let action = records.iter().position(starts_an_action);
            let mut first = records[action.expect("the log has an action")].clone();
            let Some(Progress::Event(event)) = &mut first.progress else {
                panic!("the start of an action is an event");
            };
            // an action of its own, which the log does not see end
            (event.timestamp, event.span_id) = (Some(testlog::ts(20)), 9_999);
            records.insert(0, first);
        });
        let action_first = emitted_of(&log);
        assert_eq!(clock(&action_first).0, [T0 + 20]);
        assert_eq!(profile_from(&action_first), T0 + 20);
    }

    /// [`emitted_of`] the log of the test command `case`.
    fn emitted_tests(case: TestCommand) -> Emitted {
        let (dir, _scratch) = crate::scratch_dir();
        emitted_of(&testlog::test_command_log(&dir, case))
    }

    /// [`emitted_tests`] of `case`, with `change` made to each event of its log.
    fn emitted_changed(
        case: TestCommand,
        change: impl FnMut(&mut buck2_data::BuckEvent),
    ) -> Emitted {
        let (dir, _scratch) = crate::scratch_dir();
        let log = testlog::test_command_log(&dir, case);
        testlog::rewrite_events(&log, change);
        emitted_of(&log)
    }

    /// The report of its command that the test of the span `span` ends with, where `event`
    /// is the end of that span.
    fn report_at(
        event: &mut buck2_data::BuckEvent,
        span: u64,
    ) -> Option<&mut Option<buck2_data::CommandExecution>> {
        use buck2_data::buck_event::Data;
        use buck2_data::span_end_event::Data as End;
        let Some(Data::SpanEnd(end)) = &mut event.data else {
            return None;
        };
        match &mut end.data {
            Some(End::TestRun(run)) if event.span_id == span => Some(&mut run.command_report),
            Some(End::TestDiscovery(listing)) if event.span_id == span => {
                Some(&mut listing.command_report)
            }
            _ => None,
        }
    }

    /// What `event` says of the test case `case`, where it is a result of that test case.
    fn result_of<'a>(
        event: &'a mut buck2_data::BuckEvent,
        case: &str,
    ) -> Option<&'a mut buck2_data::TestResult> {
        use buck2_data::buck_event::Data;
        use buck2_data::instant_event::Data as Instant;
        match &mut event.data {
            Some(Data::Instant(buck2_data::InstantEvent {
                data: Some(Instant::TestResult(result)),
            })) if result.name.ends_with(case) => Some(result),
            _ => None,
        }
    }

    /// The rows of the detail of `row`, by their keys.
    fn detail_of(row: &Value) -> Vec<(&'static str, String)> {
        let ctx = detail::PopupCtx {
            t0: T0,
            ..Default::default()
        };
        detail::popup_rows(row, &ctx)
            .into_iter()
            .map(|row| (row.key, row.value))
            .collect()
    }

    fn tests_of(rows: &[Value]) -> Vec<&Value> {
        rows.iter().filter(|row| row["cat"] == "test").collect()
    }

    fn run_end(rows: &[Value]) -> &Value {
        rows.iter()
            .find(|row| row["name"] == "run_end")
            .expect("a trace ends with run_end")
    }

    #[test]
    fn the_row_of_a_test_is_an_actions_row_with_what_only_a_test_has() {
        let rows = emitted_tests(BUILT).rows;
        let tests = tests_of(&rows);
        let names: Vec<&str> = tests
            .iter()
            .map(|row| row["name"].as_str().unwrap())
            .collect();
        // in the order they start; the second process of one test case has the mark of a
        // second action of one name
        assert_eq!(
            names,
            [
                "alpha_test (test listing)",
                "alpha_test (test: Alpha.fails)",
                "alpha_test (test: 3 cases)",
                "beta_test (test: Beta.only)",
                "alpha_test (test: Alpha.fails) ~2",
            ]
        );

        // the process that ran one test case, which failed
        let one = tests[1];
        assert_eq!((&one["ph"], &one["cat"]), (&json!("X"), &json!("test")));
        assert_eq!(
            (&one["ts"], &one["dur"]),
            (&json!(T0 + 30 * S), &json!(16 * S))
        );
        let args = &one["args"];
        for (key, expected) in [
            ("target", json!("cell//demo:alpha_test (test: Alpha.fails)")),
            ("src", json!("test_run")),
            ("argv", json!(["alpha_test", "Alpha.fails"])),
            // the test target's own configuration, which no action of the command has
            ("cfg", json!("cfg:tests")),
            ("kind", json!("local")),
            ("exit", json!(1)),
            ("sig", json!(0)),
            ("failed", json!(true)),
            ("span_id", json!(30)),
            ("maxrss", json!(10 << 20)),
            ("exec_us", json!(10 * S)),
            ("winner", json!({"status": "Failure", "dur_us": 10 * S})),
            // numbered after the two actions, by the order their spans ended
            ("serial", json!("5")),
        ] {
            assert_eq!(args[key], expected, "{key}");
        }
        // the stages under its span, as an action's
        assert_eq!(
            args["activity"]["spans"],
            json!([
                ["Local.Queued", 0, 4 * S, false],
                ["Local.MaterializeInputs", 4 * S, S, false],
                ["Local.Execute", 5 * S, 10 * S, false],
            ])
        );
        // its four seconds in the queue for a local slot are a stage of their own
        assert_eq!(
            args["stages"],
            json!({
                "execute_us": 10 * S, "materialize_us": S, "materialize_source": "client_span",
                "local_queue_us": 4 * S, "daemon_us": S,
            })
        );
        assert_eq!(
            args["test"],
            json!({
                "what": "run", "suite": TEST_ALPHA, "cases": 1,
                "results": [["Alpha.fails", "fail", 9 * S]],
                "statuses": {"fail": 1}, "case_us": 9 * S,
                "instructions_user": 7_000, "instructions_kernel": 500,
            })
        );

        // the bundle: each of its test cases by name, with or without a result
        let bundle = &tests[2]["args"]["test"];
        assert_eq!(bundle["cases"], 3);
        assert_eq!(
            bundle["results"],
            json!([
                ["Alpha.passes", "pass", 3 * S],
                ["Alpha.skipped", "skip", null],
                ["Alpha.silent", null, null],
            ])
        );
        assert_eq!(bundle["statuses"], json!({"pass": 1, "skip": 1}));
        assert_eq!(bundle["case_us"], 3 * S);
        assert!(tests[2]["args"].get("failed").is_none());

        // the process that a remote worker ran
        let remote = &tests[3]["args"];
        assert_eq!(remote["kind"], "remote");
        assert_eq!(remote["re"]["kind"], "remote");
        assert_eq!(remote["digest"], "beta:1");
        assert_eq!(remote["test"]["suite"], TEST_BETA);
        assert_eq!(
            remote["activity"]["spans"],
            json!([
                ["Re.Queue", 0, 4 * S, false],
                ["Re.Execute", 4 * S, 8 * S, false]
            ])
        );

        // the listing
        let listing = &tests[0]["args"];
        assert_eq!(listing["src"], "test_listing");
        assert_eq!(listing["argv"], json!(["alpha_test", "--list"]));
        assert_eq!(
            listing["test"],
            json!({
                "what": "listing", "suite": TEST_ALPHA,
                "instructions_user": 7_000, "instructions_kernel": 500,
            })
        );

        // the tests have lanes of their own, after the two that the actions have
        let lanes: Vec<_> = tests
            .iter()
            .map(|row| row["tid"].as_u64().unwrap())
            .collect();
        assert_eq!(lanes, [2, 2, 3, 4, 2]);
        // nothing that a test printed is in a row
        let text = serde_json::to_string(&rows).unwrap();
        assert!(!text.contains("printed by the test") && !text.contains("warned by the test"));
        assert!(!text.contains("what the test case printed"));
    }

    /// The rows of the test command whose bundle, its third test, was started to run `cases`.
    fn rows_of_a_bundle_of(cases: Vec<Case>) -> Vec<Value> {
        let (dir, _scratch) = crate::scratch_dir();
        let log = testlog::test_command_log(&dir, TestCommand::default());
        let log = crate::ingest::infer(&log).unwrap();
        let mut scan = testlog::runtime()
            .block_on(crate::ingest::scan::scan(&log))
            .unwrap();
        let bundle = scan
            .tests
            .rows
            .iter_mut()
            .find(|row| row.cases.len() == 3)
            .unwrap();
        bundle.cases = cases;
        let (trace, _) = testlog::emitted(scan, &dir, false);
        serde_json::from_slice(&trace).unwrap()
    }

    /// A test case that failed is named though more test cases than a row holds did not pass
    /// before it: those that failed come before the others that did not pass.
    #[test]
    fn a_failed_case_is_named_though_more_cases_than_a_row_holds_did_not_pass_before_it() {
        use buck2_data::TestStatus;
        // every test case is skipped, or has no result, but the last two: one fails, and
        // then one passes
        let n = MAX_TEST_RESULTS + 3;
        let case = |at: usize| {
            let status = match at {
                at if at == n - 2 => Some(TestStatus::Fail),
                at if at == n - 1 => Some(TestStatus::Pass),
                at if at % 2 == 0 => Some(TestStatus::Skip),
                _ => None,
            };
            Case {
                name: format!("Case.{at}"),
                result: status.map(|status| crate::ingest::testrun::CaseResult {
                    status: status as i32,
                    dur_us: Some(2),
                }),
            }
        };
        let rows = rows_of_a_bundle_of((0..n).map(case).collect());
        let test = &tests_of(&rows)[2]["args"]["test"];
        assert_eq!(test["results_omitted"], 3);
        let results = test["results"].as_array().unwrap();
        assert_eq!(results.len(), MAX_TEST_RESULTS);
        // the one that failed, and then the others that did not pass, in the log's order
        let failed = format!("Case.{}", n - 2);
        assert_eq!(results[0], json!([failed, "fail", 2]));
        assert_eq!(results[1], json!(["Case.0", "skip", 2]));
        assert_eq!(results[2], json!(["Case.1", null, null]));
        assert_eq!(
            results[MAX_TEST_RESULTS - 1][0],
            format!("Case.{}", MAX_TEST_RESULTS - 2)
        );
        // the one that passed is left out, with two that did not pass
        assert!(results.iter().all(|result| result[1] != "pass"));
        // the counts are of all the test cases
        let skipped = (0..n - 2).filter(|at| at % 2 == 0).count();
        assert_eq!(
            test["statuses"],
            json!({"fail": 1, "pass": 1, "skip": skipped})
        );
        // so the detail names the one that failed
        let cases = detail_of(tests_of(&rows)[2]);
        let cases: Vec<&str> = value_of(&cases, "Test cases").unwrap().lines().collect();
        assert!(cases[1].starts_with("failed "), "{}", cases[1]);
        assert!(cases[1].ends_with(&failed), "{}", cases[1]);
    }

    #[test]
    fn a_test_process_that_names_more_cases_than_a_row_holds_says_how_many_are_left_out() {
        use buck2_data::TestStatus;
        // every test case passed but three near the end: one failed, one has no result and
        // one was skipped
        let last = MAX_TEST_RESULTS + 6;
        let case = |n: usize| Case {
            name: format!("Case.{n}"),
            result: (n != last - 1).then_some(crate::ingest::testrun::CaseResult {
                status: match n {
                    n if n == last - 2 => TestStatus::Fail,
                    n if n == last => TestStatus::Skip,
                    _ => TestStatus::Pass,
                } as i32,
                dur_us: Some(2),
            }),
        };
        let rows = rows_of_a_bundle_of((0..MAX_TEST_RESULTS + 7).map(case).collect());
        let test = &tests_of(&rows)[2]["args"]["test"];
        assert_eq!(test["cases"], MAX_TEST_RESULTS + 7);
        assert_eq!(test["results"].as_array().unwrap().len(), MAX_TEST_RESULTS);
        assert_eq!(test["results_omitted"], 7);
        // the counts and the time are of all the test cases
        assert_eq!(
            test["statuses"],
            json!({"pass": MAX_TEST_RESULTS + 4, "fail": 1, "skip": 1})
        );
        assert_eq!(test["case_us"], 2 * (MAX_TEST_RESULTS + 6));
        // The row names the test cases that did not pass first, in the log's order, and
        // then those that passed: the seven it leaves out all passed.
        let named: Vec<&str> = test["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|result| result[0].as_str().unwrap())
            .collect();
        let first = [last - 2, last - 1, last, 0, 1].map(|n| format!("Case.{n}"));
        assert_eq!(named[..5], first);
        assert_eq!(named[MAX_TEST_RESULTS - 1], format!("Case.{}", last - 10));
        assert_eq!(
            json!(test["results"].as_array().unwrap()[..3]),
            json!([
                [first[0], "fail", 2],
                [first[1], null, null],
                [first[2], "skip", 2]
            ])
        );
        // so the detail, which says those that failed first, names the one that failed
        let cases = detail_of(tests_of(&rows)[2]);
        let cases: Vec<&str> = value_of(&cases, "Test cases").unwrap().lines().collect();
        assert!(cases[1].starts_with("failed "), "{}", cases[1]);
        assert!(cases[1].ends_with(&first[0]), "{}", cases[1]);

        // a process whose test cases a row can all name has them in the log's order
        let rows = emitted_tests(TestCommand::default()).rows;
        let named: Vec<&str> = tests_of(&rows)[2]["args"]["test"]["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|result| result[0].as_str().unwrap())
            .collect();
        assert_eq!(named, ["Alpha.passes", "Alpha.skipped", "Alpha.silent"]);
    }

    #[test]
    fn a_process_that_exits_with_0_has_failed_where_a_test_case_of_it_did() {
        use crate::types::F_FAILED;
        // the process that ran `Alpha.fails`, with a command that ended well
        let emitted = emitted_changed(TestCommand::default(), |event| {
            if let Some(Some(report)) = report_at(event, 30) {
                report.status = Some(buck2_data::command_execution::Status::Success(
                    Default::default(),
                ));
                if let Some(details) = &mut report.details {
                    details.signed_exit_code = Some(0);
                }
            }
        });
        let failed = tests_of(&emitted.rows)[1];
        assert_eq!(failed["name"], "alpha_test (test: Alpha.fails)");
        let args = &failed["args"];
        assert_eq!((&args["exit"], &args["failed"]), (&json!(0), &json!(true)));
        assert_eq!(args["test"]["statuses"], json!({"fail": 1}));
        // no command failed, so the row names no kind of error
        assert!(args.get("error_kind").is_none(), "{args}");
        // the detail says what failed, as a failure
        let result = |row: &Value| {
            let ctx = detail::PopupCtx {
                t0: T0,
                ..Default::default()
            };
            let rows = detail::popup_rows(row, &ctx);
            let result = rows.into_iter().find(|row| row.key == "Result");
            result.map(|row| (row.value, row.failed))
        };
        assert_eq!(
            result(failed),
            Some((
                "FAILED: 1 test case failed (the process itself exited with 0)".to_owned(),
                true
            ))
        );
        // its bar is a failed one, and no other test's is
        let read = &emitted.read;
        let flags: Vec<bool> = read
            .acts
            .iter()
            .map(|act| act.flags & F_FAILED != 0)
            .collect();
        assert_eq!(flags, [false, true, false, false, false]);
        // a test is not an action, failed or not
        assert_eq!(read.selected_summary(None).failed, 0);

        // as it is where its command failed too: the row names that, and so does the detail
        let rows = emitted_tests(TestCommand::default()).rows;
        let args = &tests_of(&rows)[1]["args"];
        assert_eq!((&args["exit"], &args["failed"]), (&json!(1), &json!(true)));
        assert_eq!(args["error_kind"], "command_execution_error");
        assert_eq!(
            result(tests_of(&rows)[1]),
            Some(("FAILED exit 1".to_owned(), true))
        );
        // and a process whose test cases passed, or were skipped, has not failed
        assert!(tests_of(&rows)[2]["args"].get("failed").is_none());
        assert_eq!(result(tests_of(&rows)[2]), None);
    }

    #[test]
    fn the_detail_of_a_test_says_what_the_log_does_not_have_of_it() {
        // The listing and the bundle end with no report of their commands, and the test
        // framework says that `Alpha.passes` took no time.
        let emitted = emitted_changed(BUILT, |event| {
            for span in [20, 40] {
                if let Some(report) = report_at(event, span) {
                    *report = None;
                }
            }
            if let Some(result) = result_of(event, "Alpha.passes") {
                result.duration = Some(Default::default());
            }
        });
        let tests = tests_of(&emitted.rows);
        for test in [tests[0], tests[2]] {
            assert_eq!(test["args"]["kind"], "kind_0");
            assert_eq!(test["args"]["argv"], json!([]));
            let said = detail_of(test);
            assert_eq!(value_of(&said, "Executor"), Some("(not recorded)"));
            assert_eq!(value_of(&said, "Action"), Some("(not recorded)"));
        }
        let bundle = detail_of(tests[2]);
        let cases: Vec<&str> = value_of(&bundle, "Test cases").unwrap().lines().collect();
        let passed: Vec<&str> = cases[1].split_whitespace().collect();
        assert_eq!(passed, ["passed", "0ms", "Alpha.passes"]);
        // with no report, how long the command ran is not known
        assert_eq!(
            value_of(&bundle, "Test time"),
            Some(
                "the test cases took 0ms as the test framework reports them; the process took \
                 30.00s from its start to its end"
            )
        );

        // an action of which the log has as little says so in its own words
        let mut action = emitted
            .rows
            .iter()
            .find(|row| row["cat"] == "recipe")
            .unwrap()
            .clone();
        action["args"]["kind"] = json!("kind_0");
        action["args"]["argv"] = json!([]);
        let action = detail_of(&action);
        assert_eq!(value_of(&action, "Executor"), Some("kind_0"));
        assert_eq!(
            value_of(&action, "Action"),
            Some("(recorded command argument list is empty)")
        );
    }

    #[test]
    fn a_test_that_a_cache_served_did_not_run() {
        // the process of `beta_test`, with a result that the action cache served
        let emitted = emitted_changed(TestCommand::default(), |event| {
            use buck2_data::command_execution_kind::Command;
            if let Some(Some(report)) = report_at(event, 50)
                && let Some(details) = &mut report.details
                && let Some(kind) = &mut details.command_kind
                && let Some(Command::RemoteCommand(remote)) = &mut kind.command
            {
                remote.cache_hit = true;
                remote.cache_hit_type = buck2_data::RemoteCommandOrigin::ActionCache as i32;
            }
        });
        let served = tests_of(&emitted.rows)[3];
        assert_eq!(served["name"], "beta_test (test: Beta.only)");
        assert_eq!(served["args"]["kind"], "action_cache");
        assert!(served["args"]["cache"].is_object());
        let tests = &run_end(&emitted.rows)["args"]["tests"];
        assert_eq!(
            (&tests["processes"], &tests["cached"]),
            (&json!(4), &json!(1))
        );

        let rows = overview(&emitted.read);
        let said = value_of(&rows, "Tests").unwrap();
        assert!(
            said.starts_with(
                "3 test processes ran and 1 was served by a cache and did not run: 6 test \
                 cases in all (3 passed, 1 failed, 1 skipped, 1 with no result); 1 test \
                 listing. Processes ran from "
            ),
            "{said}"
        );
        let served = detail_of(served);
        assert_eq!(
            value_of(&served, "Category"),
            Some("test process, served by a cache")
        );
        assert_eq!(
            value_of(&served, "Test time"),
            Some(
                "the test cases took 6.00s as the test framework reports them; a cache served \
                 the result, and no process ran"
            )
        );

        // a command none of whose tests a cache served says nothing of one
        let rows = emitted_tests(TestCommand::default()).rows;
        assert!(run_end(&rows)["args"]["tests"].get("cached").is_none());
    }

    #[test]
    fn run_end_says_of_the_tests_what_the_overview_needs() {
        let Emitted { rows, read, .. } = emitted_tests(BUILT);
        let tests = json!({
            "processes": 4, "listings": 1, "cases": 6,
            "statuses": {"fail": 1, "pass": 3, "skip": 1},
            "case_us": 25 * S,
            // `Beta.gone`, which no process ran
            "unattributed": 1, "unattributed_statuses": {"omitted": 1},
            // what was said of the listing, and of the whole of the bundle's process
            "whole": 2, "whole_statuses": {"listing_success": 1, "pass": 1},
            "start_us": T0 + 10 * S, "end_us": T0 + 80 * S,
            "process_start_us": T0 + 30 * S, "process_end_us": T0 + 80 * S,
            // the processes' commands ran from 35 to 45, 40 to 60, 36 to 44 and 71 to 79
            "ran_start_us": T0 + 35 * S, "ran_end_us": T0 + 79 * S,
            "at_once": 3, "process_us": 46 * S,
            // two of them waited for a local slot, from 30 to 34 and from 31 to 40
            "local_queue_us": 13 * S,
            "session": "https://example.com/tests/7", "session_id": "7",
            "exit": 32,
        });
        assert_eq!(run_end(&rows)["args"]["tests"], tests);
        assert_eq!(read.runs[0].tests.as_ref(), Some(&tests));

        let torn = TestCommand {
            actions: false,
            torn: true,
        };
        let rows = emitted_tests(torn).rows;
        let tests = &run_end(&rows)["args"]["tests"];
        assert_eq!(
            (&tests["torn"], &tests["unattributed"]),
            (&json!(5), &json!(2))
        );
        // `Beta.gone`, and the test case of the process that never ends
        assert_eq!(
            tests["unattributed_statuses"],
            json!({"omitted": 1, "pass": 1})
        );
        assert_eq!(tests_of(&rows).len(), 5, "a torn test has no row");

        // A log with no result of a whole listing or process does not say how such results
        // ended: here the two are of a test case that no process ran.
        let emitted = emitted_changed(BUILT, |event| {
            use buck2_data::buck_event::Data;
            use buck2_data::instant_event::Data as Instant;
            if let Some(Data::Instant(buck2_data::InstantEvent {
                data: Some(Instant::TestResult(result)),
            })) = &mut event.data
                && (!result.name.contains(" - ") || result.name.ends_with(" - main"))
            {
                result.name = format!("{TEST_ALPHA} - No.such");
            }
        });
        let tests = &run_end(&emitted.rows)["args"]["tests"];
        assert_eq!(
            (&tests["whole"], &tests["unattributed"]),
            (&json!(0), &json!(3))
        );
        assert!(tests.get("whole_statuses").is_none(), "{tests}");

        // a command that ran no test says nothing of tests
        let (dir, _scratch) = crate::scratch_dir();
        let Emitted { rows, read, .. } = emitted_of(&testlog::demo_log(&dir, Some(1), true, true));
        assert!(run_end(&rows)["args"].get("tests").is_none());
        assert!(read.runs[0].tests.is_none());
    }

    /// The log of the test command [`BUILT`] less every record of a test: all that is told
    /// of the spans from 20 on, and the three kinds of instant.
    fn built_without_its_tests(dir: &std::path::Path) -> std::path::PathBuf {
        let without = testlog::test_command_log(dir, BUILT);
        testlog::rewrite(&without, |records| {
            use buck2_cli_proto::command_progress::Progress;
            use buck2_data::buck_event::Data;
            use buck2_data::instant_event::Data as Instant;
            records.retain(|record| {
                let Some(Progress::Event(event)) = &record.progress else {
                    return true;
                };
                let of_a_test = match &event.data {
                    Some(Data::Instant(instant)) => matches!(
                        instant.data,
                        Some(
                            Instant::TestResult(_)
                                | Instant::TestDiscovery(_)
                                | Instant::EndOfTestResults(_)
                        )
                    ),
                    _ => event.span_id >= 20,
                };
                !of_a_test
            });
        });
        without
    }

    #[test]
    fn the_rows_and_the_figures_of_the_actions_are_what_they_are_without_the_tests() {
        let (dir, _scratch) = crate::scratch_dir();
        let with = testlog::test_command_log(&dir, BUILT);
        let (dir, _scratch) = crate::scratch_dir();
        let without = built_without_its_tests(&dir);
        let (with, without) = (emitted_of(&with), emitted_of(&without));
        assert_eq!(tests_of(&with.rows).len(), 5);
        assert!(tests_of(&without.rows).is_empty());

        let actions = |rows: &[Value]| -> Vec<Value> {
            rows.iter()
                .filter(|row| row["cat"] == "recipe")
                .cloned()
                .collect()
        };
        assert_eq!(actions(&with.rows).len(), 2);
        assert_eq!(actions(&with.rows), actions(&without.rows));
        let mut end = run_end(&with.rows)["args"].clone();
        assert!(end.as_object_mut().unwrap().remove("tests").is_some());
        assert_eq!(end, run_end(&without.rows)["args"]);
        assert_eq!(end["cache"]["hits"], 1);
        // how many actions and lanes, and the time from the first action to the last
        assert_eq!(with.said, without.said);
        assert!(
            with.said
                .starts_with("2 actions (1 cache hits), span 4.00s, 2 lanes, "),
            "{}",
            with.said
        );
        assert_eq!(
            with.read.selected_summary(None),
            without.read.selected_summary(None)
        );
        assert_eq!((with.read.n_hits, with.read.n_failed), (1, 0));
    }

    #[test]
    fn what_a_test_ran_is_in_its_row_and_not_in_the_record_of_what_the_actions_ran() {
        // how long the record of what each action ran is in the conversion of `log`
        let recorded = |log: &std::path::Path| {
            let (out, _scratch) = crate::scratch_dir();
            let source = crate::ingest::Source::Path(log.to_owned());
            let converted = crate::ingest::run(&source, &out, &out, false).unwrap();
            converted.file().store_bytes().len() as u64
        };
        let (dir, _scratch) = crate::scratch_dir();
        let with = recorded(&testlog::test_command_log(&dir, BUILT));
        let (dir, _scratch) = crate::scratch_dir();
        let without = recorded(&built_without_its_tests(&dir));
        assert_eq!(with, without);
        // a command that ran tests and no action records its header and nothing else
        let (dir, _scratch) = crate::scratch_dir();
        let tests_only = recorded(&testlog::test_command_log(&dir, TestCommand::default()));
        assert_eq!(tests_only, crate::execution::HEADER_BYTES);
    }

    #[test]
    fn a_step_of_bucks_critical_path_opens_the_test_whose_span_it_names_and_no_other() {
        let Emitted { rows, read, .. } = emitted_tests(BUILT);
        let profile = read.runs[0].command_profile.as_ref().unwrap();
        let entries = &profile.critical_path.as_ref().unwrap().entries;
        let linked: Vec<(&str, &[u64], &[u32])> = entries
            .iter()
            .map(|entry| (entry.kind.as_str(), &entry.span_ids[..], &entry.acts[..]))
            .collect();
        // The two actions' rows come first, then the tests' in the order they start. The
        // third step names no span: it opens nothing, though the trace has a test of its
        // target at its time.
        assert_eq!(
            linked,
            [
                ("TestListing", &[20][..], &[2][..]),
                ("TestExecution", &[40][..], &[4][..]),
                ("TestExecution", &[][..], &[][..]),
            ]
        );
        let drawn: Vec<&Value> = rows.iter().filter(|row| row["ph"] == "X").collect();
        assert_eq!(drawn[2]["name"], "alpha_test (test listing)");
        assert_eq!(drawn[2]["args"]["span_id"], 20);
        assert_eq!(drawn[4]["name"], "alpha_test (test: 3 cases)");
        assert_eq!(drawn[4]["args"]["span_id"], 40);
        // the place is the row's in the trace as it is read, too
        let at = |place: u32| {
            let act = read.acts.iter().find(|act| act.seq == place).unwrap();
            read.names[act.name as usize].as_str()
        };
        assert_eq!(at(2), "alpha_test (test listing)");
        assert_eq!(at(4), "alpha_test (test: 3 cases)");
    }

    /// The rows of the overview of the trace `read`, by their keys.
    fn overview(read: &Trace) -> Vec<(&'static str, String)> {
        let x = analyses::load_extras(read);
        let f = analyses::Facts::for_run(read, &x, None).unwrap();
        let o = analyses::overview_facts(&f);
        analyses::overview_rows(&f, &o, None, &analyses::fmt_when_utc)
            .into_iter()
            .map(|row| (row.key, row.value))
            .collect()
    }

    fn value_of<'a>(rows: &'a [(&'static str, String)], key: &str) -> Option<&'a str> {
        rows.iter()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| v.as_str())
    }

    #[test]
    fn the_overview_says_what_the_tests_were_and_counts_their_time() {
        let Emitted { read, _scratch, .. } = emitted_tests(BUILT);
        let rows = overview(&read);
        let figure = crate::analyses::TEST_MEMORY_IS;
        assert_eq!(
            value_of(&rows, "Tests"),
            Some(&*format!(
                "4 test processes ran 6 test cases (3 passed, 1 failed, 1 skipped, 1 with no \
                 result); 1 test listing. Processes ran from 35.0s into the command to 79.0s \
                 into it, up to 3 at once. They ran for 46.0s together; their test cases took \
                 25.0s. They waited 13.0s for a local slot. Of the 3 test processes whose \
                 memory the log has, the largest took 20.0 MiB and half of them 10.0 MiB or \
                 more. {figure} 1 more test result (omitted) matched no test process. 2 \
                 results (1 passed, 1 listing succeeded) are of a whole process or listing, \
                 and are not among the test cases above."
            ))
        );
        assert_eq!(
            value_of(&rows, "Test session"),
            Some("https://example.com/tests/7")
        );
        assert_eq!(
            value_of(&rows, "Total time"),
            Some(
                "100.00s  (first-to-last action: 4.00s; first test listing to last test process: \
                 70.0s; remaining time is outside both)"
            )
        );
        let result = value_of(&rows, "Result").unwrap();
        assert!(result.ends_with("; 1 failed test case(s)"), "{result}");
        assert_eq!(
            value_of(&rows, "Actions run"),
            Some("2 actions (one buck2 daemon)")
        );
        let keys: Vec<&str> = rows.iter().map(|(key, _)| *key).collect();
        let at = keys.iter().position(|key| *key == "Actions run").unwrap();
        assert_eq!(
            keys[at..at + 5],
            [
                "Actions run",
                "Tests",
                "Test session",
                "Total time",
                "Action wall sum"
            ]
        );
        assert!(keys.contains(&"Action model CP"));

        // a command that built nothing, and whose log cuts tests short
        let torn = TestCommand {
            actions: false,
            torn: true,
        };
        let Emitted { read, _scratch, .. } = emitted_tests(torn);
        let rows = overview(&read);
        assert_eq!(
            value_of(&rows, "Total time"),
            Some(
                "100.00s  (no action ran; first test listing to last test process: 70.0s; \
                 remaining time is outside that)"
            )
        );
        let tests = value_of(&rows, "Tests").unwrap();
        assert!(
            tests.ends_with(
                " 2 more test results (1 passed, 1 omitted) matched no test process. 2 results \
                 (1 passed, 1 listing succeeded) are of a whole process or listing, and are not \
                 among the test cases above. 5 tests with no recorded end (cancelled, or cut \
                 short by the log) are left out."
            ),
            "{tests}"
        );
        // nothing is said of how the actions ran, of a command that ran none
        let keys: Vec<&str> = rows.iter().map(|(key, _)| *key).collect();
        let at = keys.iter().position(|key| *key == "Actions run").unwrap();
        assert_eq!(
            value_of(&rows, "Actions run"),
            Some("0 actions (one buck2 daemon)")
        );
        assert_eq!(
            keys[at..at + 4],
            ["Actions run", "Tests", "Test session", "Total time"]
        );
        for of_actions in ["Action wall sum", "Action model CP"] {
            assert!(!keys.contains(&of_actions), "{of_actions}");
        }

        // a command that ran no test has the rows it had
        let (dir, _scratch) = crate::scratch_dir();
        let plain = emitted_of(&testlog::demo_log(&dir, Some(1), true, true));
        let rows = overview(&plain.read);
        assert_eq!(value_of(&rows, "Tests"), None);
        assert_eq!(value_of(&rows, "Test session"), None);
        let total = value_of(&rows, "Total time").unwrap();
        assert!(
            total.ends_with("; remaining time is outside that action window)")
                && total.contains("  (first-to-last action: "),
            "{total}"
        );
        assert!(!value_of(&rows, "Result").unwrap().contains("test case"));
    }

    #[test]
    fn the_detail_of_a_test_says_what_an_actions_says_and_what_only_a_test_has() {
        let rows = emitted_tests(BUILT).rows;
        let tests = tests_of(&rows);

        // the bundle
        let bundle = detail_of(tests[2]);
        assert_eq!(
            value_of(&bundle, "Target"),
            Some("alpha_test (test: 3 cases)")
        );
        assert_eq!(value_of(&bundle, "Action"), Some("alpha_test 'the bundle'"));
        assert_eq!(value_of(&bundle, "Category"), Some("test process"));
        assert_eq!(
            value_of(&bundle, "Started"),
            Some("31.00s into the command")
        );
        assert_eq!(value_of(&bundle, "Wall time"), Some("30.00s"));
        assert_eq!(value_of(&bundle, "Executor"), Some("local"));
        assert_eq!(value_of(&bundle, "Resources"), Some("peak memory 20 MiB"));
        assert!(value_of(&bundle, "Stages").unwrap().contains("20.00s"));
        assert_eq!(value_of(&bundle, "Test target"), Some(TEST_ALPHA));
        let cases: Vec<Vec<&str>> = value_of(&bundle, "Test cases")
            .unwrap()
            .lines()
            .map(|line| line.split_whitespace().collect())
            .collect();
        assert_eq!(
            cases,
            [
                "3 test cases: 1 passed, 1 skipped, 1 with no result"
                    .split(' ')
                    .collect::<Vec<_>>(),
                vec!["passed", "3.00s", "Alpha.passes"],
                vec!["skipped", "\u{2014}", "Alpha.skipped"],
                vec!["no", "result", "\u{2014}", "Alpha.silent"],
            ]
        );
        assert_eq!(
            value_of(&bundle, "Test time"),
            Some(
                "the test cases took 3.00s as the test framework reports them; the process ran \
                 for 20.00s"
            )
        );
        assert_eq!(
            value_of(&bundle, "CPU instructions"),
            Some("7,000 in user space; 500 in the kernel")
        );
        // the rows above say what `args.test` holds, so it is no field that is left over
        assert!(detail::covered_arg_keys().contains(&"test"));
        // what only a test has comes before what every command has
        let keys: Vec<&str> = bundle.iter().map(|(key, _)| *key).collect();
        let at = keys.iter().position(|key| *key == "Action").unwrap();
        assert_eq!(
            keys[at..at + 5],
            [
                "Action",
                "Test target",
                "Test cases",
                "Test time",
                "CPU instructions"
            ]
        );

        // the process whose one test case failed
        let failed = detail_of(tests[1]);
        assert_eq!(value_of(&failed, "Result"), Some("FAILED exit 1"));
        let cases = value_of(&failed, "Test cases").unwrap();
        assert!(
            cases.starts_with("1 test case: 1 failed\nfailed "),
            "{cases}"
        );

        // a listing ran no test case
        let listing = detail_of(tests[0]);
        assert_eq!(value_of(&listing, "Category"), Some("test listing"));
        assert_eq!(value_of(&listing, "Test target"), Some(TEST_ALPHA));
        assert_eq!(value_of(&listing, "Test cases"), None);
        assert_eq!(value_of(&listing, "Test time"), None);

        // the test cases that failed come first, and a long list is cut short
        let mut many = tests[2].clone();
        let results: Vec<Value> = (0..130)
            .map(|n| {
                let status = if n == 120 { "fail" } else { "pass" };
                json!([format!("Case.{n}"), status, S])
            })
            .collect();
        many["args"]["test"]["results"] = json!(results);
        many["args"]["test"]["cases"] = json!(130);
        many["args"]["test"]["statuses"] = json!({"pass": 129, "fail": 1});
        let many = detail_of(&many);
        let lines: Vec<&str> = value_of(&many, "Test cases").unwrap().lines().collect();
        assert_eq!(lines.len(), 102);
        assert_eq!(lines[0], "130 test cases: 129 passed, 1 failed");
        assert!(
            lines[1].starts_with("failed ") && lines[1].ends_with(" Case.120"),
            "{}",
            lines[1]
        );
        assert!(lines[2].ends_with(" Case.0"), "{}", lines[2]);
        assert_eq!(lines[101], "\u{2026} and 30 more");

        // the variables of the environment are the test's, not an action's
        let mut with_rule = tests[2].clone();
        with_rule["args"]["env_rule"] = json!("test_allowlist");
        assert_eq!(
            value_of(&detail_of(&with_rule), "Environment"),
            Some("only the allow-listed variables buck2 had, plus the variables the test sets")
        );
        let mut action = rows
            .iter()
            .find(|row| row["cat"] == "recipe")
            .unwrap()
            .clone();
        action["args"]["env_rule"] = json!("test_allowlist");
        assert_eq!(
            value_of(&detail_of(&action), "Environment"),
            Some("only the allow-listed variables buck2 had, plus the variables the action sets")
        );

        // an action has none of a test's rows
        let action = rows.iter().find(|row| row["cat"] == "recipe").unwrap();
        let action = detail_of(action);
        for key in ["Test target", "Test cases", "Test time", "CPU instructions"] {
            assert_eq!(value_of(&action, key), None, "{key}");
        }
        assert!(
            value_of(&action, "Category")
                .unwrap()
                .contains(" \u{2014} ")
        );
    }

    /// The rows of the steps of the command itself among `rows`, in the order of the file:
    /// the name of each, its start in the log, its length and what only a step has.
    fn steps_of(rows: &[Value]) -> Vec<(&str, i64, i64, &Value)> {
        let steps = rows.iter().filter(|row| row["cat"] == "command");
        steps
            .map(|row| {
                let name = row["name"].as_str().unwrap();
                let (ts, dur) = (row["ts"].as_i64().unwrap(), row["dur"].as_i64().unwrap());
                (name, ts - T0, dur, &row["args"]["step"])
            })
            .collect()
    }

    #[test]
    fn the_steps_of_a_command_have_rows_after_the_rows_of_its_actions() {
        use buck2_cli_proto::command_progress::Progress;
        use testlog::CommandSteps;
        let (dir, _scratch) = crate::scratch_dir();
        let log = testlog::command_steps_log(&dir, CommandSteps::Installed);
        let Emitted {
            rows, read, said, ..
        } = emitted_of(&log);
        let what = |kind: &str| json!({"what": kind});
        let waited = json!({"what": "ExclusiveCommandWait", "command_name": "build"});
        let connected = json!({"what": "ConnectToInstaller", "installer": "localhost:4242"});
        let sent = json!({
            "what": "InstallEventInfo", "artifact": "app.apk",
            "path": "out/cell/demo/app.apk",
        });
        let (watched, linked) = (what("FileWatcher"), what("CreateOutputSymlinks"));
        // In the order of their starts. The file that was sent in half a millisecond has no
        // row.
        let exclusive = "waited for another command (exclusive)";
        assert_eq!(
            steps_of(&rows),
            [
                (exclusive, S / 5, 10 * S, &waited),
                ("file watcher sync", 10 * S + S / 2, 2 * S, &watched),
                ("create output links", 22 * S, S / 2, &linked),
                ("install: connect to the installer", 23 * S, S, &connected),
                ("install: send app.apk", 24 * S, 16 * S, &sent),
            ]
        );
        // a whole row: on the lane after the one lane of the two actions
        let row = row_named(&rows, "install: send app.apk");
        assert_eq!(
            *row,
            json!({
                "ph": "X", "cat": "command", "name": "install: send app.apk",
                "ts": T0 + 24 * S, "dur": 16 * S, "pid": 1, "tid": 1,
                "args": {
                    "src": "command_step", "host": "buck2", "v": 1, "run": testlog::RUN_ID,
                    "slot": 1, "step": sent,
                },
            })
        );
        // every step's row is after the rows of the actions
        let cats: Vec<&str> = rows.iter().filter_map(|row| row["cat"].as_str()).collect();
        let last_action = cats.iter().rposition(|cat| *cat == "recipe").unwrap();
        let first_step = cats.iter().position(|cat| *cat == "command").unwrap();
        assert!(last_action < first_step, "{cats:?}");
        let footer = json!({"rows": 5, "left_out": 0});
        assert_eq!(run_end(&rows)["args"]["steps"], footer);
        assert_eq!(read.runs[0].steps.as_ref(), Some(&footer));
        // the steps are no actions, and the span of the actions is not theirs
        assert!(
            said.starts_with("2 actions (0 cache hits), span 9.00s, 1 lanes"),
            "{said}"
        );

        // Without the steps the rows of the actions are the same, byte for byte, and the
        // trace says nothing of steps.
        testlog::rewrite(&log, |records| {
            records.retain(|record| {
                !matches!(
                    &record.progress,
                    Some(Progress::Event(event)) if (2..=7).contains(&event.span_id)
                )
            });
        });
        let alone = emitted_of(&log);
        let actions = |rows: &[Value]| -> Vec<String> {
            let actions = rows.iter().filter(|row| row["cat"] == "recipe");
            actions.map(|row| row.to_string()).collect()
        };
        assert_eq!(actions(&rows), actions(&alone.rows));
        assert_eq!(actions(&rows).len(), 2);
        assert_eq!(steps_of(&alone.rows), []);
        assert_eq!(run_end(&alone.rows)["args"]["steps"], Value::Null);
        assert_eq!(alone.read.runs[0].steps, None);

        // The steps of a test's local resources and of a BXL script: the script running, and
        // then the building and fetching of what it asked for. A second step of one name is
        // numbered, and one that was cancelled says so.
        let (dir, _scratch) = crate::scratch_dir();
        let rows = emitted_of(&testlog::command_steps_log(&dir, CommandSteps::SetUp)).rows;
        let set_up = json!({"what": "SetupLocalResources", "target": "cell//demo:alpha_test"});
        let cancelled = json!({"what": "FileWatcher", "cancelled": true});
        let (ensured, released) = (what("BxlEnsureArtifacts"), what("ReleaseLocalResources"));
        let script = json!({"what": "BxlExecution", "function": "main"});
        let asked_for = "BXL: build and fetch what the script asked for";
        assert_eq!(
            steps_of(&rows),
            [
                ("file watcher sync", S / 2, S, &watched),
                ("set up local resources for tests", 2 * S, 5 * S, &set_up),
                ("BXL: run the script", 8 * S, S, &script),
                (asked_for, 9 * S, S, &ensured),
                ("release local resources", 12 * S, S, &released),
                ("file watcher sync ~2", 14 * S, S, &cancelled),
            ]
        );
    }

    /// A BXL command that built what its script asked for. The script running, and the
    /// building and fetching of what it asked for, are two bars of the command's own work:
    /// the second is over the actions that it is the building of, and its name says so.
    /// Two more kinds of the command's own work enclose no other and have bars: the wait
    /// for the last command's work to stop, and the taking of the file changes into the
    /// graph.
    #[test]
    fn a_bxl_command_that_built_has_bars_for_its_script_and_for_what_buck2_did_first() {
        use testlog::CommandSteps;

        use crate::types::CLASS_COMMAND;
        use crate::types::F_STEP;
        let (dir, _scratch) = crate::scratch_dir();
        let log = testlog::command_steps_log(&dir, CommandSteps::Scripted);
        let Emitted { rows, read, .. } = emitted_of(&log);
        let what = |kind: &str| json!({"what": kind});
        let (stopped, watched) = (what("DiceCleanup"), what("FileWatcher"));
        let (updated, built) = (what("DiceStateUpdate"), what("BxlEnsureArtifacts"));
        let script = json!({"what": "BxlExecution", "function": "main"});
        let stop = "wait for the last command's work to stop";
        let update = "apply file changes to buck2's build graph";
        let asked_for = "BXL: build and fetch what the script asked for";
        assert_eq!(
            steps_of(&rows),
            [
                (stop, S / 5, S, &stopped),
                ("file watcher sync", S + S / 2, S / 10, &watched),
                (update, S + S * 6 / 10, 3 * S, &updated),
                ("BXL: run the script", 5 * S, 3 * S, &script),
                (asked_for, 8 * S, 20 * S, &built),
            ]
        );
        // What the log has of the script is the name of its function, and the detail of
        // the bar calls it that.
        let ran = detail_of(row_named(&rows, "BXL: run the script"));
        assert_eq!(value_of(&ran, "Script function"), Some("main"));
        assert_eq!(value_of(&ran, "Script"), None);

        // The bars of the command's own work are one after another in the first lane, and
        // of a class of their own. The actions are around the bar that is over them: two
        // at a time, in the two lanes after it.
        let row = |name: &str| {
            let at = read.names.iter().position(|n| n == name).unwrap();
            *read
                .acts
                .iter()
                .find(|act| act.name as usize == at)
                .unwrap()
        };
        for own in [
            stop,
            "file watcher sync",
            update,
            "BXL: run the script",
            asked_for,
        ] {
            let bar = row(own);
            assert_eq!((bar.lane, bar.color), (0, CLASS_COMMAND), "{own}");
            assert_eq!(bar.flags & F_STEP, F_STEP, "{own}");
        }
        let actions = ["t1 (cxx_compile)", "t2 (cxx_compile)", "t3 (cxx_link)"];
        assert_eq!(actions.map(|action| row(action).lane), [1, 2, 1]);
        for action in actions {
            assert_ne!(row(action).color, CLASS_COMMAND, "{action}");
        }
        // the building is there from before the first action to after the last
        let (first, last) = (row("t1 (cxx_compile)"), row("t3 (cxx_link)"));
        let over = row(asked_for);
        assert!(over.ts < first.ts && last.ts + last.dur < over.ts + over.dur);
        // the time axis is the command, of 30 s
        assert_eq!((read.t0_abs, read.span), (T0, 30 * S));

        // The log of a command that was killed has no end of its command: the run then
        // ends with the last of its rows, which here is a bar of the command's own work,
        // a second after the last action ended.
        testlog::rewrite(&log, |records| {
            // the result of the command, and the end of its span
            records.truncate(records.len() - 2);
        });
        let cut = emitted_of(&log);
        assert_eq!(steps_of(&cut.rows).len(), 5);
        assert_eq!(run_end(&cut.rows)["ts"], T0 + 28 * S);
        assert_eq!(
            run_end(&cut.rows)["args"]["steps"],
            json!({"rows": 5, "left_out": 0})
        );
        assert_eq!((cut.read.t0_abs, cut.read.span), (T0, 28 * S));
        let last_action = cut.rows.iter().filter(|row| row["cat"] == "recipe");
        let last_action =
            last_action.map(|row| row["ts"].as_i64().unwrap() + row["dur"].as_i64().unwrap());
        assert_eq!(last_action.max(), Some(T0 + 27 * S));
    }

    #[test]
    fn a_command_that_only_waited_has_rows_for_its_wait() {
        use testlog::CommandSteps;
        let (dir, _scratch) = crate::scratch_dir();
        let log = testlog::command_steps_log(&dir, CommandSteps::Waited);
        // the overview reads the trace's file again: it is kept for as long as the test runs
        let emitted = emitted_of(&log);
        let (rows, read, said) = (&emitted.rows, &emitted.read, &emitted.said);
        let waited = json!({
            "what": "DiceBlockConcurrentCommand", "other_command": testlog::OTHER_COMMAND,
        });
        let built = json!({"what": "CqueryUniverseBuild"});
        // The gate of the daemon, which the command took in 1.2 ms with no other command to
        // wait for, has no row, and neither has the sync of 0.7 ms.
        assert_eq!(
            steps_of(rows),
            [
                ("waited for another command", 87_168, 238_850_964, &waited),
                ("build the query universe", 239 * S, 2 * S / 5, &built),
            ]
        );
        assert_eq!(
            run_end(rows)["args"]["steps"],
            json!({"rows": 2, "left_out": 0})
        );
        assert!(
            said.starts_with("0 actions (0 cache hits), span 0.00s, 0 lanes"),
            "{said}"
        );

        // The trace as it is read: two bars, one after the other in the first lane, on the
        // clock of the command, which took 240 s.
        assert_eq!(read.acts.len(), 2);
        assert_eq!((read.t0_abs, read.span), (T0, 240 * S));
        assert_eq!(read.acts[0].ts, 87_168);
        let bands: Vec<_> = read
            .bands
            .iter()
            .map(|band| (band.gutter.as_str(), band.base, band.nrows))
            .collect();
        assert_eq!(bands, [("buck2", 0, 1)]);
        assert!(read.acts.iter().all(|act| act.lane == 0));
        // the overview counts no action, and says so of the command's time
        let rows = overview(read);
        assert_eq!(
            value_of(&rows, "Actions run"),
            Some("0 actions (one buck2 daemon)")
        );
        assert_eq!(
            value_of(&rows, "Total time"),
            Some("240.00s  (no action ran)")
        );
        // every step has its row, so the overview has no row about them
        assert_eq!(value_of(&rows, analyses::OWN_WORK_ROW), None);
    }

    /// Adds syncs of the file watcher to the log at `log`: each of `syncs` is when one
    /// starts, in microseconds from the start of the log, and how long it takes. The log has
    /// their records before its last `before_the_last` records, in the order of their times.
    fn add_syncs(
        log: &std::path::Path,
        before_the_last: usize,
        syncs: impl Iterator<Item = (i64, i64)>,
    ) {
        use buck2_data::span_end_event::Data as End;
        use buck2_data::span_start_event::Data as Start;
        use prost::Message as _;
        let mut more: Vec<(i64, Vec<u8>)> = Vec::new();
        for (n, (from, took)) in syncs.enumerate() {
            let id = 1_000 + n as u64;
            let start = testlog::span_start(Start::FileWatcher(Default::default()));
            let end = testlog::span_end(took, End::FileWatcher(Default::default()));
            more.push((from, testlog::event(from, id, 1, start)));
            more.push((from + took, testlog::event(from + took, id, 1, end)));
        }
        more.sort_by_key(|(at, _)| *at);
        testlog::rewrite(log, |records| {
            let decoded = more.iter().map(|(_, record)| {
                buck2_cli_proto::CommandProgress::decode_length_delimited(record.as_slice())
                    .expect("should decode a record that was just encoded")
            });
            let at = records.len() - before_the_last;
            records.splice(at..at, decoded);
        });
    }

    /// The rows of the steps are after the rows of the tests, as those are after the rows of
    /// the actions, and on lanes of the file after theirs: no row of an action or of a test
    /// is other than it is with no step.
    #[test]
    fn the_rows_of_steps_are_after_the_rows_of_tests_and_on_lanes_after_theirs() {
        use crate::types::F_STEP;
        let (dir, _scratch) = crate::scratch_dir();
        let log = testlog::test_command_log(&dir, BUILT);
        let before = emitted_of(&log);
        // A sync of the file watcher of half a second, before the first action starts. The
        // log has it after the start of the command, which is its first record.
        let mut records = 0;
        testlog::rewrite(&log, |all| records = all.len());
        add_syncs(&log, records - 1, std::iter::once((300_000, 500_000)));
        let Emitted { rows, read, .. } = emitted_of(&log);

        let rows_of = |rows: &[Value], cat: &str| -> Vec<String> {
            let of_cat = rows.iter().filter(|row| row["cat"] == cat);
            of_cat.map(|row| row.to_string()).collect()
        };
        // the rows of the actions and of the tests are the same, byte for byte
        for cat in ["recipe", "test"] {
            assert_eq!(rows_of(&rows, cat), rows_of(&before.rows, cat), "{cat}");
        }
        let cats: Vec<&str> = rows
            .iter()
            .filter_map(|row| row["cat"].as_str())
            .filter(|cat| matches!(*cat, "recipe" | "test" | "command"))
            .collect();
        assert_eq!(
            cats,
            [
                "recipe", "recipe", "test", "test", "test", "test", "test", "command"
            ]
        );
        // two lanes of actions, three of tests, and the step's after them
        let lanes = |cat: &str| -> Vec<u64> {
            let of_cat = rows.iter().filter(|row| row["cat"] == cat);
            let mut lanes: Vec<u64> = of_cat.map(|row| row["tid"].as_u64().unwrap()).collect();
            lanes.sort_unstable();
            lanes.dedup();
            lanes
        };
        assert_eq!(
            (lanes("recipe"), lanes("test"), lanes("command")),
            (vec![0, 1], vec![2, 3, 4], vec![5])
        );
        let step = row_named(&rows, "file watcher sync");
        assert_eq!(
            (&step["tid"], &step["args"]["slot"]),
            (&json!(5), &json!(5))
        );

        // As the trace is read: the time axis starts with the step, which is in the first
        // lane, before the action that is there. The two actions and the tests are in the
        // lanes that they have with no step.
        let bands: Vec<_> = read
            .bands
            .iter()
            .map(|band| (band.gutter.as_str(), band.base, band.nrows))
            .collect();
        assert_eq!(bands, [("buck2", 0, 3)]);
        let lanes_of = |read: &Trace, steps: bool| -> Vec<(String, u32)> {
            let rows = read
                .acts
                .iter()
                .filter(|act| (act.flags & F_STEP != 0) == steps);
            let mut lanes: Vec<(String, u32)> = rows
                .map(|act| (read.names[act.name as usize].clone(), act.lane))
                .collect();
            lanes.sort();
            lanes
        };
        assert_eq!(lanes_of(&read, false), lanes_of(&before.read, false));
        assert_eq!(lanes_of(&read, true), [("file watcher sync".to_owned(), 0)]);
        // the timeline is the command, of 100 s
        assert_eq!((read.t0_abs, read.span), (T0, 100 * S));
    }

    /// The rows of the steps are made from what the command profile kept of the command.
    /// Where it did not keep all of it, the overview says so, and how many spans are
    /// missing: a step that is not on the timeline may be among them.
    #[test]
    fn steps_that_the_command_profile_did_not_keep_are_said_in_the_overview() {
        use testlog::CommandSteps;
        let (dir, _scratch) = crate::scratch_dir();
        let log = testlog::command_steps_log(&dir, CommandSteps::Waited);
        // 4,200 syncs of the file watcher of two milliseconds each while the command waits,
        // from a second in. The log has them before the end of the wait, which is the fifth
        // of its records from the last.
        add_syncs(&log, 5, (0..4_200).map(|n| (S + n * 200, 2_000)));
        let emitted = emitted_of(&log);
        // The profile keeps the first 4,096 spans to end: the two that were over before the
        // syncs, and 4,094 of the syncs. The wait itself ends after them all.
        let profile = emitted.read.runs[0].command_profile.as_ref().unwrap();
        assert_eq!(
            (profile.lifecycle.len(), profile.dropped_lifecycle),
            (4_096, 109)
        );
        let steps = steps_of(&emitted.rows);
        assert_eq!(steps.len(), 2_000);
        assert!(
            steps
                .iter()
                .all(|step| step.0.starts_with("file watcher sync"))
        );
        assert_eq!(
            run_end(&emitted.rows)["args"]["steps"],
            json!({"rows": 2_000, "left_out": 2_094})
        );
        let said = "The timeline has bars for the 2,000 longest parts of the command's own \
                    work, and 2,094 more are left out: a trace has rows for 2,000 of them at \
                    most. The command profile, which the bars of the command's own work are \
                    made from, did not keep 109 things that the command did: if a part of \
                    the command's own work is among them, it has no bar.";
        let rows = overview(&emitted.read);
        assert_eq!(value_of(&rows, analyses::OWN_WORK_ROW), Some(said));

        let x = analyses::load_extras(&emitted.read);
        let f = analyses::Facts::for_run(&emitted.read, &x, None).unwrap();
        let stats = crate::export::stats_text(&emitted.read, &f, None, None);
        let line = stats
            .lines()
            .find_map(|line| line.strip_prefix(analyses::OWN_WORK_ROW));
        assert_eq!(line.map(str::trim_start), Some(said), "{stats}");
    }

    /// A command with more steps than a trace has rows for says so where its figures are:
    /// in `run_end`, in the overview, and in the report of a command that ran no action.
    #[test]
    fn steps_that_have_no_row_are_said_in_the_overview_and_in_the_report() {
        use testlog::CommandSteps;
        let (dir, _scratch) = crate::scratch_dir();
        let log = testlog::command_steps_log(&dir, CommandSteps::Waited);
        // 2,005 more syncs of the file watcher in the last half second of the command, of two
        // milliseconds each but for the first seven, which are shorter: with the wait and
        // the build of the universe, 2,007 steps. The log has them before the end of the
        // command and its result.
        let syncs = (0..2_005).map(|n| (239_500_000 + n * 200, if n < 7 { 1_500 } else { 2_000 }));
        add_syncs(&log, 2, syncs);
        let emitted = emitted_of(&log);
        let steps = steps_of(&emitted.rows);
        assert_eq!(steps.len(), 2_000);
        // the longest: the wait, the universe, and all of the syncs but the seven short ones
        assert_eq!(steps[1].0, "build the query universe");
        assert_eq!(
            (steps[2].0, steps[2].1, steps[2].2),
            ("file watcher sync", 239_500_000 + 7 * 200, 2_000)
        );
        assert_eq!(steps[1_999].0, "file watcher sync ~1998");
        let footer = json!({"rows": 2_000, "left_out": 7});
        assert_eq!(run_end(&emitted.rows)["args"]["steps"], footer);
        let said = "The timeline has bars for the 2,000 longest parts of the command's own \
                    work, and 7 more are left out: a trace has rows for 2,000 of them at most.";
        let rows = overview(&emitted.read);
        assert_eq!(value_of(&rows, analyses::OWN_WORK_ROW), Some(said));
        let keys: Vec<&str> = rows.iter().map(|(key, _)| *key).collect();
        let at = keys.iter().position(|key| *key == "Actions run").unwrap();
        assert_eq!(keys[at + 1], analyses::OWN_WORK_ROW);

        let x = analyses::load_extras(&emitted.read);
        let f = analyses::Facts::for_run(&emitted.read, &x, None).unwrap();
        let stats = crate::export::stats_text(&emitted.read, &f, None, None);
        let line = stats
            .lines()
            .find_map(|line| line.strip_prefix(analyses::OWN_WORK_ROW));
        assert_eq!(line.map(str::trim_start), Some(said), "{stats}");
    }

    /// The log of a command that hung, or that was killed, ends while the command waits.
    /// The wait has no end and so no bar, which is the very thing that a person opens such
    /// a log to see: the overview and the report say that it is there and has no bar. So
    /// they do of a wait whose end has no length that can be used.
    #[test]
    fn a_wait_with_no_end_or_no_length_is_said_in_the_overview_and_in_the_report() {
        use buck2_data::buck_event::Data;
        use testlog::CommandSteps;
        let (dir, _scratch) = crate::scratch_dir();
        // what the overview and the report say of the bars of the command's own work
        let said = |emitted: &Emitted| {
            let rows = overview(&emitted.read);
            let row = value_of(&rows, analyses::OWN_WORK_ROW).map(str::to_owned);
            let x = analyses::load_extras(&emitted.read);
            let f = analyses::Facts::for_run(&emitted.read, &x, None).unwrap();
            let stats = crate::export::stats_text(&emitted.read, &f, None, None);
            let line = stats
                .lines()
                .find_map(|line| line.strip_prefix("Command's own work"));
            assert_eq!(line.map(str::trim_start), row.as_deref(), "{stats}");
            row
        };
        let counts = |emitted: &Emitted| {
            let profile = emitted.read.runs[0].command_profile.as_ref().unwrap();
            (profile.own_work_open_at_eof, profile.own_work_rejected)
        };

        // the whole log: the wait has its bar, and nothing is said
        let log = testlog::command_steps_log(&dir, CommandSteps::Waited);
        let whole = emitted_of(&log);
        assert_eq!(steps_of(&whole.rows).len(), 2);
        assert_eq!((counts(&whole), said(&whole)), ((0, 0), None));

        // The log up to its wait: the end of the wait, the build of the query's universe,
        // the end of the command and its result are lost.
        testlog::rewrite(&log, |records| records.truncate(records.len() - 5));
        let hung = emitted_of(&log);
        assert_eq!(steps_of(&hung.rows), []);
        assert_eq!(counts(&hung), (1, 0));
        assert_eq!(
            said(&hung).as_deref(),
            Some(
                "1 part of the command's own work had not ended as the log ended: it has no \
                 bar."
            )
        );

        // the whole log again, with an end of the wait that says no length
        let log = testlog::command_steps_log(&dir, CommandSteps::Waited);
        testlog::rewrite_events(&log, |event| {
            if let Some(Data::SpanEnd(end)) = &mut event.data
                && event.span_id == 4
            {
                end.duration = None;
            }
        });
        let unusable = emitted_of(&log);
        let names: Vec<&str> = steps_of(&unusable.rows).iter().map(|step| step.0).collect();
        assert_eq!(names, ["build the query universe"]);
        assert_eq!(counts(&unusable), (0, 1));
        assert_eq!(
            said(&unusable).as_deref(),
            Some(
                "The log gives no usable length for 1 part of the command's own work: it has \
                 no bar."
            )
        );
    }

    #[test]
    fn a_trace_has_rows_for_the_two_thousand_longest_steps_and_counts_the_rest() {
        use crate::command_profile::CommandProfile;
        use crate::command_profile::ObservedInterval;
        let span = |kind: &str, start: i64, took: i64| ObservedInterval {
            kind: kind.to_owned(),
            start_offset_us: start,
            duration_us: took,
            ..Default::default()
        };
        let mut profile = CommandProfile {
            origin_us: T0,
            ..Default::default()
        };
        // 2,005 syncs of the file watcher, each a microsecond longer than the one before,
        // and among them what is no step: a span that only encloses others, a phase, a sync
        // of under a millisecond and a span whose start no clock can hold
        for n in 0..2_005 {
            profile
                .lifecycle
                .push(span("FileWatcher", n * 10_000, 2_000 + n));
            if n % 500 == 0 {
                profile
                    .lifecycle
                    .push(span("DiceCriticalSection", n * 10_000, 5_000));
                profile.lifecycle.push(span("Analysis", n * 10_000, 5_000));
                profile
                    .lifecycle
                    .push(span("FileWatcher", n * 10_000 + 3_000, 999));
                profile
                    .lifecycle
                    .push(span("FileWatcher", i64::MAX - 1, 2_000));
            }
        }
        let (steps, left_out) = command_steps(&profile);
        assert_eq!((steps.len(), left_out), (MAX_STEP_ROWS, 5));
        assert_eq!(MAX_STEP_ROWS, 2_000);
        // The longest of them have rows, in the order of their starts: the five shortest,
        // which are the first five, have none.
        let first = &steps[0];
        assert_eq!(
            (first.name.as_str(), first.ts, first.dur),
            ("file watcher sync", T0 + 50_000, 2_005)
        );
        let last = &steps[1_999];
        assert_eq!(
            (last.name.as_str(), last.ts, last.dur),
            ("file watcher sync ~2000", T0 + 20_040_000, 4_004)
        );
        assert!(steps.windows(2).all(|pair| pair[0].ts < pair[1].ts));
        // of steps that are as long as each other, the first have rows
        profile.lifecycle = (0..2_003)
            .map(|n| span("FileWatcher", n * 10_000, 2_000))
            .collect();
        let (steps, left_out) = command_steps(&profile);
        assert_eq!((steps.len(), left_out), (MAX_STEP_ROWS, 3));
        assert_eq!((steps[0].ts, steps[1_999].ts), (T0, T0 + 19_990_000));
        // a span of exactly a millisecond is a step
        profile.lifecycle = vec![
            span("FileWatcher", 0, 1_000),
            span("FileWatcher", 5_000, 999),
        ];
        let (steps, left_out) = command_steps(&profile);
        assert_eq!((steps.len(), left_out), (1, 0));

        // what the log says of a step is in its row only where the log says it
        let mut sent = |label: Option<&str>, path: Option<&str>| {
            profile.lifecycle = vec![ObservedInterval {
                label: label.map(str::to_owned),
                path: path.map(str::to_owned),
                ..span("InstallEventInfo", 0, 2_000)
            }];
            let (mut steps, _) = command_steps(&profile);
            let step = steps.remove(0);
            (step.name, Value::Object(step.facts))
        };
        // The name of a file that an install sent, and where the file is, are two things
        // that the log says: each can have a space in it.
        assert_eq!(
            sent(Some("My App.app"), Some("out/cell/demo/My App.app")),
            (
                "install: send My App.app".to_owned(),
                json!({
                    "what": "InstallEventInfo", "artifact": "My App.app",
                    "path": "out/cell/demo/My App.app",
                })
            )
        );
        // a file with no name of its own is sent under the step's own name
        for no_name in [None, Some("")] {
            assert_eq!(
                sent(no_name, Some("out/app")),
                (
                    "install: send".to_owned(),
                    json!({"what": "InstallEventInfo", "path": "out/app"})
                )
            );
        }
        // and one whose path the log does not say has its name alone
        for no_path in [None, Some("")] {
            assert_eq!(
                sent(Some("app.apk"), no_path),
                (
                    "install: send app.apk".to_owned(),
                    json!({"what": "InstallEventInfo", "artifact": "app.apk"})
                )
            );
        }
        let mut said = |kind: &str, label: Option<&str>| {
            profile.lifecycle = vec![ObservedInterval {
                label: label.map(str::to_owned),
                ..span(kind, 0, 2_000)
            }];
            let (mut steps, _) = command_steps(&profile);
            let step = steps.remove(0);
            (step.name, Value::Object(step.facts))
        };
        assert_eq!(
            said("InstallEventInfo", Some("app.apk")),
            (
                "install: send app.apk".to_owned(),
                json!({"what": "InstallEventInfo", "artifact": "app.apk"})
            )
        );
        for label in [None, Some("")] {
            assert_eq!(
                said("InstallEventInfo", label),
                (
                    "install: send".to_owned(),
                    json!({"what": "InstallEventInfo"})
                )
            );
            assert_eq!(
                said("DiceBlockConcurrentCommand", label),
                (
                    "waited for another command".to_owned(),
                    json!({"what": "DiceBlockConcurrentCommand"})
                )
            );
        }
        // Every command takes the daemon's gate: it is a wait for another command, and a
        // step, only where the log names that command.
        assert_eq!(
            said("ExclusiveCommandWait", Some("build")),
            (
                "waited for another command (exclusive)".to_owned(),
                json!({"what": "ExclusiveCommandWait", "command_name": "build"})
            )
        );
        // a kind with nothing more to say keeps to its name, whatever its label
        assert_eq!(
            said("CreateOutputSymlinks", Some("a label")),
            (
                "create output links".to_owned(),
                json!({"what": "CreateOutputSymlinks"})
            )
        );
        // with no command named, the gate is no step, and is not counted as one left out
        for label in [None, Some("")] {
            profile.lifecycle = vec![
                ObservedInterval {
                    label: label.map(str::to_owned),
                    ..span("ExclusiveCommandWait", 0, 2_000)
                },
                span("FileWatcher", 5_000, 2_000),
            ];
            let (steps, left_out) = command_steps(&profile);
            let names: Vec<&str> = steps.iter().map(|step| step.name.as_str()).collect();
            assert_eq!(
                (names, left_out),
                (vec!["file watcher sync"], 0),
                "{label:?}"
            );
        }
    }

    #[test]
    fn the_detail_of_a_step_says_what_the_log_says_of_it() {
        use testlog::CommandSteps;
        let (dir, _scratch) = crate::scratch_dir();
        let rows_of = |case: CommandSteps| emitted_of(&testlog::command_steps_log(&dir, case)).rows;
        let detail = |rows: &[Value], name: &str| {
            let row = rows.iter().find(|row| row["name"] == name);
            detail_of(row.unwrap_or_else(|| panic!("no row is called {name}")))
        };
        // What buck2 calls the span is in the record alone, and the name of the row is the
        // title of its detail: no row of the detail says either.
        let header = |started: &str, took: &str| {
            vec![
                ("Category", detail::OWN_WORK_CATEGORY.to_owned()),
                ("Started", format!("{started} into the command")),
                ("Wall time", took.to_owned()),
            ]
        };
        // with what the log says of each, and nothing that only a command that ran has
        let with = |mut rows: Vec<(&'static str, String)>, more: &[(&'static str, &str)]| {
            rows.extend(more.iter().map(|(key, value)| (*key, (*value).to_owned())));
            rows
        };

        let rows = rows_of(CommandSteps::Installed);
        let exclusive = "waited for another command (exclusive)";
        assert_eq!(
            detail(&rows, exclusive),
            with(header("200.0ms", "10.00s"), &[("Other command", "build")])
        );
        let connect = "install: connect to the installer";
        assert_eq!(
            detail(&rows, connect),
            with(
                header("23.00s", "1.00s"),
                &[("Installer", "localhost:4242")]
            )
        );
        assert_eq!(
            detail(&rows, "install: send app.apk"),
            with(
                header("24.00s", "16.00s"),
                &[("Sent", "app.apk"), ("File", "out/cell/demo/app.apk")]
            )
        );
        for (name, started, took) in [
            ("file watcher sync", "10.50s", "2.00s"),
            ("create output links", "22.00s", "500.0ms"),
        ] {
            assert_eq!(detail(&rows, name), header(started, took), "{name}");
        }

        // The target that a step of local resources names is the one that provides the
        // resource, set up once for the tests that need it: it is no test target.
        let rows = rows_of(CommandSteps::SetUp);
        let set_up = "set up local resources for tests";
        assert_eq!(
            detail(&rows, set_up),
            with(
                header("2.00s", "5.00s"),
                &[("Local resource", "cell//demo:alpha_test")]
            )
        );
        assert_eq!(
            detail(&rows, "file watcher sync ~2"),
            with(
                header("14.00s", "1.00s"),
                &[("Ended", "cancelled before it finished")]
            )
        );
        assert_eq!(
            detail(&rows, "BXL: run the script"),
            with(header("8.00s", "1.00s"), &[("Script function", "main")])
        );
        for (name, started, took) in [
            (
                "BXL: build and fetch what the script asked for",
                "9.00s",
                "1.00s",
            ),
            ("release local resources", "12.00s", "1.00s"),
        ] {
            assert_eq!(detail(&rows, name), header(started, took), "{name}");
        }
        // the rows say what `args.step` holds, so it is no field that is left over
        assert!(detail::covered_arg_keys().contains(&"step"));

        // the command that a command waited for is said by its ID
        let rows = rows_of(CommandSteps::Waited);
        let waited = detail_of(row_named(&rows, "waited for another command"));
        assert_eq!(
            value_of(&waited, "Other command ID"),
            Some(testlog::OTHER_COMMAND)
        );
        assert_eq!(
            value_of(&waited, "Category"),
            Some("the command's own work, not an action")
        );
        // the detail calls it no target, and no row has buck2's name for its span
        assert_eq!(value_of(&waited, "Target"), None);
        assert_eq!(waited.len(), 4);
        let said: Vec<&str> = waited.iter().map(|(_, value)| value.as_str()).collect();
        assert!(
            !said.iter().any(|value| value.contains("DiceBlock")),
            "{said:?}"
        );
        let record = row_named(&rows, "waited for another command");
        assert_eq!(record["args"]["step"]["what"], "DiceBlockConcurrentCommand");
        let built = detail_of(row_named(&rows, "build the query universe"));
        assert_eq!(
            value_of(&built, "Category"),
            Some(detail::OWN_WORK_CATEGORY)
        );
        assert_eq!(
            (value_of(&built, "Wall time"), built.len()),
            (Some("400.0ms"), 3)
        );
    }

    /// What the log of [`testlog::memory_pressure_log`] is emitted as, with `change` made
    /// to each event of the log first.
    fn emitted_under_pressure(change: impl FnMut(&mut buck2_data::BuckEvent)) -> Emitted {
        let (dir, _scratch) = crate::scratch_dir();
        let log = testlog::memory_pressure_log(&dir);
        testlog::rewrite_events(&log, change);
        emitted_of(&log)
    }

    /// The row of `rows` that has `part` in its name.
    fn row_named<'a>(rows: &'a [Value], part: &str) -> &'a Value {
        let named = |row: &&Value| row["name"].as_str().is_some_and(|name| name.contains(part));
        rows.iter()
            .find(named)
            .unwrap_or_else(|| panic!("no row has {part} in its name"))
    }

    /// The time that the stages of `row` count, together. Where each stretch of the row is
    /// counted by one stage, it is the row's duration.
    fn staged_us(row: &Value) -> i64 {
        let stages = row["args"]["stages"].as_object().unwrap();
        let counted = stages.iter().filter(|(key, _)| key.ends_with("_us"));
        counted.map(|(_, us)| us.as_i64().unwrap()).sum()
    }

    /// What the scheduler read as it decided, in the events of the synthetic log.
    fn read_by_the_scheduler(all_memory_gib: u64) -> Value {
        const GIB: u64 = 1 << 30;
        json!({
            "memory": 3 * GIB, "memory_peak": 4 * GIB, "all_memory": all_memory_gib * GIB,
            "pressure": 72, "running": 5, "suspended": 2,
        })
    }

    /// `event`, with `more` keys beside those that say what the scheduler read.
    fn decided(all_memory_gib: u64, more: Value) -> Value {
        let mut event = read_by_the_scheduler(all_memory_gib);
        let event_keys = event.as_object_mut().unwrap();
        event_keys.extend(more.as_object().unwrap().clone());
        event
    }

    #[test]
    fn a_row_says_what_the_scheduler_did_to_its_command_and_its_stages_add_up() {
        let rows = emitted_under_pressure(|_| {}).rows;

        // An action that was held back before it started: from the end of its inputs, two
        // seconds into the row, to the start that the scheduler let it make.
        let held = row_named(&rows, "t1 (");
        assert_eq!(
            held["args"]["guard"],
            json!({
                "version": 1,
                "holds": [["delayed_start", 2 * S, 8 * S]],
                "events": [
                    decided(30, json!({"kind": "wake_delayed_start", "offset_us": 10 * S})),
                ],
                "held_us": 8 * S,
                "discarded_us": 0,
            })
        );
        let stages = &held["args"]["stages"];
        assert_eq!(stages["memory_hold_us"], 8 * S);
        assert_eq!(stages["discarded_run_us"], Value::Null);
        assert_eq!(stages["execute_us"], 9 * S);
        // what is left over is the last second, and not the eight that the hold explains
        assert_eq!(stages["daemon_us"], S);
        assert_eq!(
            (staged_us(held), held["dur"].as_i64()),
            (20 * S, Some(20 * S))
        );
        let gaps =
            ["gap_pre_us", "gap_inter_us", "gap_post_us"].map(|gap| &held["args"]["re"][gap]);
        assert_eq!(gaps, [&json!(0), &json!(0), &json!(S)]);

        // An action that was frozen inside its run: the twelve seconds are the hold's, and
        // are taken out of the run's twenty-six.
        let frozen = row_named(&rows, "t2 (");
        assert_eq!(
            frozen["args"]["guard"],
            json!({
                "version": 1,
                "holds": [["frozen", 8 * S, 12 * S]],
                "events": [
                    decided(30, json!({"kind": "suspend_freeze", "offset_us": 8 * S})),
                    decided(30, json!({"kind": "wake_unfreeze", "offset_us": 20 * S})),
                ],
                "held_us": 12 * S,
                "discarded_us": 0,
            })
        );
        let stages = &frozen["args"]["stages"];
        assert_eq!(stages["memory_hold_us"], 12 * S);
        assert_eq!(stages["execute_us"], 14 * S);
        assert_eq!(stages["daemon_us"], 4 * S);
        assert_eq!(staged_us(frozen), 30 * S);

        // A test process that was killed a fifth of a second before its run ended, and
        // run again: the run is discarded, and its last fifth of a second is counted
        // as the run's and not as the hold's.
        let retried = row_named(&rows, "Alpha.retried");
        assert_eq!(
            retried["args"]["guard"],
            json!({
                "version": 1,
                "holds": [["killed", 10 * S - S / 5, 20 * S + S / 5]],
                "discarded": [[2 * S, 8 * S]],
                "events": [
                    decided(48, json!({
                        "kind": "suspend_kill", "offset_us": 10 * S - S / 5,
                        "run_offset_us": 2 * S, "ran_us": 8 * S,
                    })),
                    decided(30, json!({"kind": "wake_retry", "offset_us": 30 * S})),
                ],
                "held_us": 20 * S + S / 5,
                "discarded_us": 8 * S,
            })
        );
        let stages = &retried["args"]["stages"];
        assert_eq!(stages["memory_hold_us"], 20 * S);
        assert_eq!(stages["discarded_run_us"], 8 * S);
        // the run that counted
        assert_eq!(stages["execute_us"], 18 * S);
        assert_eq!(stages["daemon_us"], 4 * S);
        assert_eq!(staged_us(retried), 50 * S);
        let gaps =
            ["gap_pre_us", "gap_inter_us", "gap_post_us"].map(|gap| &retried["args"]["re"][gap]);
        assert_eq!(gaps, [&json!(2 * S), &json!(0), &json!(2 * S)]);

        // A test process that was killed and not run again: the decision is said, no
        // hold is made of it, and the stages are what they are without it.
        let killed = row_named(&rows, "Alpha.killed");
        assert_eq!(
            killed["args"]["guard"],
            json!({
                "version": 1,
                "holds": [],
                "events": [decided(30, json!({
                    "kind": "suspend_kill", "offset_us": 14 * S, "unpaired": true,
                    "run_offset_us": 2 * S, "ran_us": 12 * S,
                }))],
                "held_us": 0,
                "discarded_us": 0,
                "unpaired": 1,
            })
        );
        let stages = &killed["args"]["stages"];
        assert_eq!(stages["memory_hold_us"], Value::Null);
        assert_eq!(stages["discarded_run_us"], Value::Null);
        assert_eq!(stages["execute_us"], 12 * S);
        assert_eq!(stages["daemon_us"], 7 * S);

        // The scheduler decided nothing about one process, and its one decision about the
        // command of two others fits both: none of the three says anything of it.
        for untouched in ["Alpha.alone", "Alpha.twin)", "Alpha.twin) ~2"] {
            let row = row_named(&rows, untouched);
            assert_eq!(row["args"]["guard"], Value::Null, "{untouched}");
            assert_eq!(row["args"]["stages"]["memory_hold_us"], Value::Null);
        }
    }

    #[test]
    fn run_end_says_what_the_scheduler_did_and_says_nothing_for_a_log_with_no_event_of_it() {
        use buck2_data::buck_event::Data;
        use buck2_data::instant_event::Data as Instant;
        const GIB: u64 = 1 << 30;
        let Emitted {
            rows, read, said, ..
        } = emitted_under_pressure(|_| {});
        let summed = json!({
            "version": 1,
            "readings": 3,
            "decisions": 9,
            "unmatched": 3,
            // the decision that names the command of the two processes of `Alpha.twin`
            "ambiguous": 1,
            "unpaired": 1,
            "other_command": 1,
            "unknown": 1,
            "delayed_start": 1,
            "killed": 1,
            "frozen": 1,
            "actions": 2,
            "tests": 1,
            "held_us": 40 * S + S / 5,
            "frozen_us": 12 * S,
            "discarded_us": 8 * S,
            // the highest of the readings of its thirteen events, a quarter of it file cache
            "peak_memory": 48 * GIB,
            "peak_memory_cache": 12 * GIB,
            "peak_memory_of": 13,
        });
        assert_eq!(run_end(&rows)["args"]["guard"], summed);
        assert_eq!(read.runs[0].guard.as_ref(), Some(&summed));
        assert!(said.starts_with("2 actions"), "{said}");

        // The scheduler recorded readings and decided nothing: the footer has what it read,
        // and the overview has no row for a command that nothing was decided about.
        let a_decision = |event: &buck2_data::BuckEvent| {
            matches!(
                &event.data,
                Some(Data::Instant(buck2_data::InstantEvent {
                    data: Some(Instant::ResourceControlEvent(said)),
                })) if said.kind != buck2_data::ResourceControlEventKind::Scheduled as i32
            )
        };
        let no_decision = |event: &mut buck2_data::BuckEvent| {
            if a_decision(event)
                && let Some(Data::Instant(instant)) = &mut event.data
            {
                instant.data = None;
            }
        };
        let Emitted {
            rows,
            read,
            _scratch,
            ..
        } = emitted_under_pressure(no_decision);
        let readings = json!({
            "version": 1,
            "readings": 3,
            "decisions": 0,
            "unmatched": 0,
            "unpaired": 0,
            "delayed_start": 0,
            "killed": 0,
            "frozen": 0,
            "actions": 0,
            "tests": 0,
            "held_us": 0,
            "frozen_us": 0,
            "discarded_us": 0,
            "peak_memory": 40 * GIB,
            "peak_memory_cache": 10 * GIB,
            "peak_memory_of": 3,
        });
        assert_eq!(run_end(&rows)["args"]["guard"], readings);
        assert_eq!(read.runs[0].guard.as_ref(), Some(&readings));
        // the report is read, and has no such row
        let said = overview(&read);
        assert!(value_of(&said, "Tests").is_some());
        assert_eq!(value_of(&said, "Memory holds"), None);
        let of_commands = || rows.iter().filter(|row| row["ph"] == "X");
        assert!(of_commands().count() >= 7);
        assert!(of_commands().all(|row| row["args"]["guard"].is_null()));

        // A log with no event of the scheduler says nothing of whether a command was held:
        // nothing is said of it, and it is not said that nothing was held.
        let no_event = |event: &mut buck2_data::BuckEvent| {
            if let Some(Data::Instant(instant)) = &mut event.data
                && matches!(&instant.data, Some(Instant::ResourceControlEvent(_)))
            {
                instant.data = None;
            }
        };
        let Emitted {
            rows,
            read,
            _scratch,
            ..
        } = emitted_under_pressure(no_event);
        assert_eq!(run_end(&rows)["args"]["guard"], Value::Null);
        assert_eq!(read.runs[0].guard, None);
        assert!(rows.iter().all(|row| row["args"]["guard"].is_null()));
        let retried = row_named(&rows, "Alpha.retried");
        // the stretch between the two runs is then time that nothing explains
        assert_eq!(retried["args"]["stages"]["daemon_us"], 24 * S);
        assert_eq!(retried["args"]["re"]["gap_inter_us"], 20 * S);
        let said = overview(&read);
        assert!(value_of(&said, "Tests").is_some());
        assert_eq!(value_of(&said, "Memory holds"), None);
    }

    #[test]
    fn the_overview_says_what_the_scheduler_did_after_what_it_says_of_the_tests() {
        let Emitted { read, _scratch, .. } = emitted_under_pressure(|_| {});
        let rows = overview(&read);
        assert_eq!(
            value_of(&rows, "Memory holds"),
            Some(
                "buck2 held back 1 command before it started, killed 1 that was running, to \
                 run it again, and froze 1 for 12.0s (memory pressure). They were held for \
                 40.2s in all; 8.0s of running was discarded. 2 more decisions are about \
                 commands that this log has no row for: another command of the same daemon, \
                 or one with no recorded end. 1 more decision names a command that several \
                 rows ran at that time, and was given to none. 1 decision has no counterpart \
                 in the log, and made no hold. 1 event was of another command, and was not \
                 read. 1 event was of a kind that is not known here. The most memory charged \
                 to buck2 and what it ran was 48.0 GiB, of which 12.0 GiB was file cache that \
                 the kernel can drop (the highest in 13 events of the scheduler)."
            )
        );
        let keys: Vec<&str> = rows.iter().map(|(key, _)| *key).collect();
        let at = keys.iter().position(|key| *key == "Actions run").unwrap();
        assert_eq!(keys[at..at + 3], ["Actions run", "Tests", "Memory holds"]);
    }

    /// A command that ran tests and no action has the report of a command, which says what
    /// the scheduler did to its tests.
    #[test]
    fn the_report_of_a_command_with_no_action_says_what_the_scheduler_did_to_its_tests() {
        use buck2_cli_proto::command_progress::Progress;
        let (dir, _scratch) = crate::scratch_dir();
        let log = testlog::memory_pressure_log(&dir);
        // without the two actions, and the stages under them
        testlog::rewrite(&log, |records| {
            records.retain(|record| {
                !matches!(
                    &record.progress,
                    Some(Progress::Event(event)) if (10..=14).contains(&event.span_id)
                )
            });
        });
        let Emitted { read, _scratch, .. } = emitted_of(&log);
        let x = analyses::load_extras(&read);
        let f = analyses::Facts::for_run(&read, &x, None).unwrap();
        let stats = crate::export::stats_text(&read, &f, None, None);
        let keys: Vec<&str> = stats
            .lines()
            .filter_map(|line| line.split_once("  ").map(|(key, _)| key))
            .collect();
        let at = keys.iter().position(|key| *key == "Memory holds");
        let at = at.unwrap_or_else(|| panic!("no row says what was held: {stats}"));
        assert_eq!(keys[at - 1], "Tests", "{stats}");
        assert_eq!(keys[at + 1], "Action analyses", "{stats}");
        let said = stats
            .lines()
            .find_map(|line| line.strip_prefix("Memory holds"));
        // the decisions about the two actions are now about no row
        assert_eq!(
            said.map(str::trim_start),
            Some(
                "buck2 killed 1 test process that was running, to run it again (memory \
                 pressure). It was held for 20.2s in all; 8.0s of running was discarded. 5 \
                 more decisions are about commands that this log has no row for: another \
                 command of the same daemon, or one with no recorded end. 1 more decision \
                 names a command that several rows ran at that time, and was given to none. \
                 1 decision has no counterpart in the log, and made no hold. 1 event was of \
                 another command, and was not read. 1 event was of a kind that is not known \
                 here. The most memory charged to buck2 and what it ran was 48.0 GiB, of \
                 which 12.0 GiB was file cache that the kernel can drop (the highest in 13 \
                 events of the scheduler)."
            )
        );
    }

    /// The log of the command under memory pressure, cut after `cut_at` from its start,
    /// and without its two actions where `actions` is false.
    fn emitted_cut_short(cut_at: i64, actions: bool) -> Emitted {
        use buck2_cli_proto::command_progress::Progress;
        let (dir, _scratch) = crate::scratch_dir();
        let log = testlog::memory_pressure_log(&dir);
        testlog::rewrite(&log, |records| {
            records.retain(|record| match &record.progress {
                Some(Progress::Event(event)) => {
                    let at = event.timestamp.as_ref().map(crate::ingest::scan::ts_us);
                    at.is_some_and(|at| at - T0 <= cut_at)
                        && (actions || !(10..=14).contains(&event.span_id))
                }
                _ => false,
            });
        });
        emitted_of(&log)
    }

    /// A log that is cut short has decisions about commands that it does not see end, which
    /// have no row. It does not say that buck2 held no command back: it had.
    #[test]
    fn a_log_that_is_cut_short_does_not_say_that_no_command_was_held() {
        // Cut at 50 s, with no action: no test has ended. The scheduler had decided five
        // times by then, the last time to stop a test process.
        let cut = emitted_cut_short(50 * S, false);
        let (rows, read) = (&cut.rows, &cut.read);
        let guard = &run_end(rows)["args"]["guard"];
        assert_eq!(
            [&guard["decisions"], &guard["unmatched"], &guard["killed"]],
            [&json!(5), &json!(5), &json!(0)]
        );
        assert_eq!(guard.get("ambiguous"), None);
        assert_eq!(
            value_of(&overview(read), "Memory holds"),
            Some(
                "buck2's scheduler decided 5 times to hold back, kill, freeze or start a command \
                 again; none is about a command that this log sees end. 1 event was of \
                 another command, and was not read. The most memory charged to buck2 and \
                 what it ran was 48.0 GiB, of which 12.0 GiB was file cache that the kernel \
                 can drop (the highest in 6 events of the scheduler)."
            )
        );

        // Cut at 50 s with its actions: two of them were held, and the decisions about what
        // has not ended are said as what they are.
        let cut = emitted_cut_short(50 * S, true);
        assert_eq!(
            value_of(&overview(&cut.read), "Memory holds"),
            Some(
                "buck2 held back 1 action before it started and froze 1 for 12.0s (memory \
                 pressure). They were held for 20.0s in all. 2 more decisions are about \
                 commands that this log has no row for: another command of the same daemon, \
                 or one with no recorded end. 1 event was of another command, and was not \
                 read. The most memory charged to buck2 and what it ran was 48.0 GiB, of \
                 which 12.0 GiB was file cache that the kernel can drop (the highest in 6 \
                 events of the scheduler)."
            )
        );
    }

    /// A daemon whose scheduler is switched off tags each event that it records. The footer
    /// says so, and so does the row of the overview where there is one.
    #[test]
    fn a_scheduler_that_is_switched_off_is_said_to_be() {
        use buck2_data::buck_event::Data;
        use buck2_data::instant_event::Data as Instant;
        let scheduled = buck2_data::ResourceControlEventKind::Scheduled as i32;
        // each event says that the scheduler is switched off; `decisions` keeps its decisions
        let switched_off = |decisions: bool| {
            move |event: &mut buck2_data::BuckEvent| {
                let Some(Data::Instant(instant)) = &mut event.data else {
                    return;
                };
                match &mut instant.data {
                    Some(Instant::ResourceControlEvent(said))
                        if decisions || said.kind == scheduled =>
                    {
                        said.tags = vec!["suspension:disabled".to_owned()];
                    }
                    Some(Instant::ResourceControlEvent(_)) => instant.data = None,
                    _ => {}
                }
            }
        };
        // readings alone, as such a daemon records: no row, and the footer says why
        let off = emitted_under_pressure(switched_off(false));
        let guard = &run_end(&off.rows)["args"]["guard"];
        assert_eq!(guard["suspension"], "disabled");
        assert_eq!(guard["decisions"], 0);
        let said = overview(&off.read);
        assert!(value_of(&said, "Actions run").is_some());
        assert_eq!(value_of(&said, "Memory holds"), None);
        // where there is a row, it starts by saying so
        let off = emitted_under_pressure(switched_off(true));
        assert_eq!(
            run_end(&off.rows)["args"]["guard"]["suspension"],
            "disabled"
        );
        let said = overview(&off.read);
        let said = value_of(&said, "Memory holds").expect("the scheduler decided something");
        assert!(
            said.starts_with(
                "buck2's memory-pressure scheduler was switched off for this command. buck2 \
                 held back 1 command"
            ),
            "{said}"
        );
        // a log whose events do not say so has no such key
        let rows = emitted_under_pressure(|_| {}).rows;
        assert_eq!(run_end(&rows)["args"]["guard"].get("suspension"), None);
    }

    /// The scheduler's events give their own time, and the log takes them in a moment
    /// later. Where an event has no time of its own, a start again falls a moment inside
    /// the run that it starts. That moment is not taken out of the run: only a command
    /// that is frozen is held inside its run.
    #[test]
    fn only_a_freeze_takes_time_out_of_the_run_that_counted() {
        use buck2_data::buck_event::Data;
        use buck2_data::instant_event::Data as Instant;
        let rows = emitted_under_pressure(|event| {
            if let Some(Data::Instant(instant)) = &mut event.data
                && let Some(Instant::ResourceControlEvent(said)) = &mut instant.data
            {
                said.time_event_generated = None;
            }
        })
        .rows;
        // let go to start 70 ms into its run of nine seconds
        let held = row_named(&rows, "t1 (");
        assert_eq!(
            held["args"]["guard"]["holds"],
            json!([["delayed_start", 2 * S, 8 * S + 70_000]])
        );
        assert_eq!(held["args"]["stages"]["execute_us"], 9 * S);
        // started again 70 ms into its run of eighteen seconds
        let retried = row_named(&rows, "Alpha.retried");
        assert_eq!(retried["args"]["stages"]["execute_us"], 18 * S);
        assert_eq!(retried["args"]["stages"]["discarded_run_us"], 8 * S);
        // a freeze is inside the run, and its twelve seconds are still taken out
        let frozen = row_named(&rows, "t2 (");
        assert_eq!(frozen["args"]["stages"]["execute_us"], 14 * S);
        assert_eq!(frozen["args"]["stages"]["memory_hold_us"], 12 * S);
    }

    /// buck2 can race an action's attempt on another machine against its attempt on this
    /// one. What the remote attempt covers of a hold of the local one is the remote
    /// stage's time: the stages of the row do not count it twice.
    #[test]
    fn a_hold_while_the_remote_attempt_of_an_action_runs_is_not_counted_twice() {
        use buck2_cli_proto::command_progress::Progress;
        use buck2_data::executor_stage_start::Stage;
        use buck2_data::span_end_event::Data as End;
        use buck2_data::span_start_event::Data as Start;
        let at = |record: &buck2_cli_proto::CommandProgress| match &record.progress {
            Some(Progress::Event(event)) => {
                event.timestamp.as_ref().map(crate::ingest::scan::ts_us)
            }
            _ => None,
        };
        let (dir, _scratch) = crate::scratch_dir();
        let log = testlog::memory_pressure_log(&dir);
        testlog::rewrite(&log, |records| {
            // A remote attempt of `t1` executes from 5 s to 19 s. Its local attempt is held
            // back from 3 s to 11 s, and then runs until 20 s.
            let remote = Start::ExecutorStage(buck2_data::ExecutorStageStart {
                stage: Some(Stage::Re(buck2_data::ReStage {
                    stage: Some(buck2_data::re_stage::Stage::Execute(Default::default())),
                })),
            });
            let ended = End::ExecutorStage(Default::default());
            for (off, data) in [
                (5 * S, testlog::span_start(remote)),
                (19 * S, testlog::span_end(14 * S, ended)),
            ] {
                let record = buck2_cli_proto::CommandProgress {
                    progress: Some(Progress::Event(Box::new(buck2_data::BuckEvent {
                        timestamp: Some(testlog::ts(off)),
                        trace_id: testlog::RUN_ID.to_owned(),
                        span_id: 115,
                        parent_id: 10,
                        data: Some(data),
                    }))),
                };
                let place = records
                    .iter()
                    .position(|other| at(other).is_none_or(|other| other > T0 + off))
                    .unwrap_or(records.len());
                records.insert(place, record);
            }
        });
        let rows = emitted_of(&log).rows;
        let raced = row_named(&rows, "t1 (");
        // the hold is what it was, and the stage counts the two seconds before the remote run
        assert_eq!(
            raced["args"]["guard"]["holds"],
            json!([["delayed_start", 2 * S, 8 * S]])
        );
        assert_eq!(raced["args"]["guard"]["held_us"], 8 * S);
        assert_eq!(raced["args"]["stages"]["memory_hold_us"], 2 * S);
        // on the timeline the bar is held for those two seconds, and at work from then on
        use crate::activity::Stretch;
        let stretches = crate::activity::Activity::from_record(raced).stretches();
        assert_eq!(
            stretches,
            [
                (0, 2 * S, Stretch::Worked),
                (4 * S, 19 * S, Stretch::Worked),
                (2 * S, 4 * S, Stretch::Held),
            ]
        );
    }

    /// A command that buck2 killed and ran again without end makes a row that can still be
    /// read back: the row keeps the first of its decisions, of its holds and of its
    /// discarded runs, and counts the rest. Every total is of them all.
    #[test]
    fn a_row_keeps_the_first_of_very_many_decisions_and_counts_the_rest() {
        use crate::activity::Activity;
        use crate::activity::Stretch;
        use crate::ingest::guard;
        const PAIRS: i64 = 30_000;
        let stage = |ts: i64, dur: i64| StageRec {
            name: "Local.Execute",
            ts,
            dur,
            cancelled: false,
            details: None,
            cache_timings_invalid: false,
        };
        let event = |decision: guard::Decision, ts: i64| guard::Event {
            ts,
            own_time: true,
            decision,
            digest: String::new(),
            memory: None,
            memory_peak: None,
            all_memory: 0,
            pressure: 0,
            running: 0,
            suspended: 0,
        };
        // a run of 8 ms, a kill at its end and a start again 1 ms later, over and over,
        // and then the run that counted, of a second
        let mut stages = Vec::new();
        let mut decisions = Vec::new();
        for pair in 0..PAIRS {
            let from = pair * 10_000;
            stages.push(stage(from, 8_000));
            decisions.push(event(guard::Decision::Kill, from + 8_000));
            decisions.push(event(guard::Decision::Retry, from + 9_000));
        }
        stages.push(stage(PAIRS * 10_000, S));
        let dur = PAIRS * 10_000 + S;
        let all = guard::Guard {
            decisions,
            ..Default::default()
        };
        let events: Vec<u32> = (0..all.decisions.len() as u32).collect();
        let held = guard::holds(&all.decisions, &events, 0, dur, &stages);
        let mut row = serde_json::Map::new();
        row.insert("name".to_owned(), json!("t1 (cxx_compile)"));
        row.insert("ts".to_owned(), json!(0));
        row.insert("dur".to_owned(), json!(dur));
        let activity = action_activity(&stages, 0);
        row.insert(
            "args".to_owned(),
            json!({"stages": {"execute_us": S}, "activity": activity}),
        );
        say_held(&mut row, &held, &all, 0, dur, &stages);
        let row = Value::Object(row);

        // the first thousand of each, and the count and the length of the rest
        let kept = GUARD_KEPT as i64;
        let said = &row["args"]["guard"];
        for list in ["events", "holds", "discarded"] {
            assert_eq!(said[list].as_array().unwrap().len(), GUARD_KEPT, "{list}");
        }
        assert_eq!(said["holds"][0], json!(["killed", 8_000, 1_000]));
        assert_eq!(
            said["discarded"][GUARD_KEPT - 1],
            json!([(kept - 1) * 10_000, 8_000])
        );
        assert_eq!(
            said["more"],
            json!({
                "events": 2 * PAIRS - kept,
                "holds": PAIRS - kept, "holds_us": (PAIRS - kept) * 1_000,
                "discarded": PAIRS - kept, "discarded_us": (PAIRS - kept) * 8_000,
                // the start of the first run that the row does not keep
                "from_us": kept * 10_000,
            })
        );
        // every total is of them all
        assert_eq!(said["held_us"], PAIRS * 1_000);
        assert_eq!(said["discarded_us"], PAIRS * 8_000);
        assert_eq!(
            row["args"]["stages"],
            json!({
                "execute_us": S, "memory_hold_us": PAIRS * 1_000,
                "discarded_run_us": PAIRS * 8_000,
                // the millisecond between each start again and the run after it
                "daemon_us": PAIRS * 1_000,
            })
        );
        // of the row's states, as many as a reader takes
        let activity = &row["args"]["activity"];
        assert_eq!(
            activity["spans"].as_array().unwrap().len(),
            MAX_ACTIVITY_SPANS
        );
        assert_eq!(activity["rejected"], PAIRS + 1 - MAX_ACTIVITY_SPANS as i64);
        // The row is far below the most that a window reads back. With every decision in
        // it, it would be many times as large.
        let size = serde_json::to_string(&row).unwrap().len();
        assert!(size < detail::MAX_DETAIL_RECORD_BYTES / 8, "{size} bytes");

        // What the window makes of the row. A hundred lines, and the number of the rest:
        let shown = detail_of(&row);
        let lines: Vec<&str> = value_of(&shown, "Memory hold").unwrap().lines().collect();
        assert_eq!(lines.len(), 101);
        assert_eq!(lines[100], "\u{2026} and 59,900 more");
        // a bar that is drawn as far as the holds that the row keeps, with nothing that
        // is passed off as work after them;
        let activity = Activity::from_record(&row);
        let until = kept * 10_000;
        assert_eq!(activity.holds_kept_until, Some(until));
        let stretches = activity.stretches();
        assert!(stretches.iter().all(|stretch| stretch.1 <= until));
        let of = |kind: Stretch| stretches.iter().filter(|s| s.2 == kind).count();
        assert_eq!(
            (
                of(Stretch::Held),
                of(Stretch::Discarded),
                of(Stretch::Worked)
            ),
            (GUARD_KEPT, GUARD_KEPT, 0)
        );
        assert!(activity.spans.iter().all(|span| span.start_us < until));
        assert!(!activity.has_complete_evidence());
        let why = "buck2 held or killed this command more often than retrace keeps one by one. \
                   Nothing is listed or drawn after the first 10.00s of its bar";
        assert!(activity.explanations.iter().any(|said| said.contains(why)));
        // and the pointer over the bar says so.
        assert_eq!(
            detail::bar_has(&row["args"]),
            [
                "held 30 s by buck2 for memory",
                "30,000 runs of 4.0 minutes in all were killed and discarded",
                "drawn for its first 10 s only: retrace keeps the first 1,000 holds and the \
                 first 1,000 discarded runs of a bar, and this one has more of each",
            ]
        );

        // A command with more discarded runs than decisions: one that was killed before
        // it ran, and started two thousand runs before it was started again.
        let runs: Vec<StageRec> = (0..2_000).map(|n| stage(S + n * 1_000, 500)).collect();
        let all = guard::Guard {
            decisions: vec![
                event(guard::Decision::Kill, S / 2),
                event(guard::Decision::Retry, 4 * S),
            ],
            ..Default::default()
        };
        let held = guard::holds(&all.decisions, &[0, 1], 0, 5 * S, &runs);
        let mut row = serde_json::Map::new();
        row.insert("args".to_owned(), json!({}));
        say_held(&mut row, &held, &all, 0, 5 * S, &runs);
        let said = &row["args"]["guard"];
        assert_eq!(said["events"].as_array().unwrap().len(), 2);
        assert_eq!(
            said["more"],
            json!({"discarded": 1_000, "discarded_us": 500_000, "from_us": 2 * S})
        );
        // the row has its one hold: what the bar is cut by is its discarded runs, and the
        // pointer over it says that
        assert_eq!(said["holds"].as_array().map(Vec::len), Some(1));
        assert_eq!(
            detail::bar_has(&row["args"]).last().map(String::as_str),
            Some(
                "drawn for its first 2.0 s only: retrace keeps the first 1,000 discarded runs of \
                 a bar, and this one has more"
            )
        );

        // a row that keeps everything says nothing of more
        let few = guard::holds(&all.decisions, &[0, 1], 0, 5 * S, &runs[..10]);
        let mut row = serde_json::Map::new();
        row.insert("args".to_owned(), json!({}));
        say_held(&mut row, &few, &all, 0, 5 * S, &runs[..10]);
        assert_eq!(row["args"]["guard"].get("more"), None);
        assert_eq!(action_activity(&runs[..10], 0).get("rejected"), None);
    }

    /// The gaps of a row are of what no stage and no hold covers. Where the holds close
    /// every gap, the row has no key for them, as a row with no gap has none.
    #[test]
    fn a_row_whose_holds_close_every_gap_has_no_key_for_the_gaps() {
        use crate::ingest::guard;
        let stage = |name: &'static str, ts: i64, dur: i64| StageRec {
            name,
            ts,
            dur,
            cancelled: false,
            details: None,
            cache_timings_invalid: false,
        };
        // inputs for two seconds, then held until the run, which ends with the row
        let stages = [
            stage("Local.MaterializeInputs", 0, 2 * S),
            stage("Local.Execute", 10 * S, 10 * S),
        ];
        let all = guard::Guard {
            decisions: vec![guard::Event {
                ts: 10 * S,
                own_time: true,
                decision: guard::Decision::DelayedStart,
                digest: String::new(),
                memory: None,
                memory_peak: None,
                all_memory: 0,
                pressure: 0,
                running: 0,
                suspended: 0,
            }],
            ..Default::default()
        };
        let held = guard::holds(&all.decisions, &[0], 0, 20 * S, &stages);
        let said = |re: Value, dur: i64| {
            let mut row = serde_json::Map::new();
            row.insert(
                "args".to_owned(),
                json!({"stages": {"execute_us": 10 * S, "daemon_us": 8 * S}, "re": re}),
            );
            say_held(&mut row, &held, &all, 0, dur, &stages);
            Value::Object(row)
        };
        let gaps = json!({
            "gap_pre_us": 0, "gap_inter_us": 8 * S, "gap_post_us": 0,
            "prepare_command_us": 7, "finish_action_us": 9,
        });
        // nothing else is said of the row's remote side: the key goes with the gaps
        let row = said(gaps.clone(), 20 * S);
        assert_eq!(row["args"].get("re"), None, "{row}");
        assert_eq!(row["args"]["stages"].get("daemon_us"), None);
        // what else is said of it stays
        let mut more = gaps.clone();
        more["kind"] = json!("local");
        let row = said(more, 20 * S);
        assert_eq!(row["args"]["re"], json!({"kind": "local"}));
        // a row with a second left over at its end keeps the three keys
        let row = said(gaps, 21 * S);
        assert_eq!(
            row["args"]["re"],
            json!({
                "gap_pre_us": 0, "gap_inter_us": 0, "gap_post_us": S,
                "prepare_command_us": 7, "finish_action_us": 9,
            })
        );
        assert_eq!(row["args"]["stages"]["memory_hold_us"], 8 * S);

        // A hold that a remote stage of the row covers whole is that stage's time: the row
        // says what was decided, and has no stage of the hold.
        let raced = [
            stage("Local.MaterializeInputs", 0, 2 * S),
            stage("Re.Execute", 2 * S, 17 * S),
            stage("Local.Execute", 10 * S, 10 * S),
        ];
        let held = guard::holds(&all.decisions, &[0], 0, 20 * S, &raced);
        let mut row = serde_json::Map::new();
        row.insert("args".to_owned(), json!({"stages": {"execute_us": 10 * S}}));
        say_held(&mut row, &held, &all, 0, 20 * S, &raced);
        assert_eq!(
            row["args"]["guard"]["holds"],
            json!([["delayed_start", 2 * S, 8 * S]])
        );
        assert_eq!(row["args"]["stages"], json!({"execute_us": 10 * S}));
    }

    #[test]
    fn the_detail_of_a_row_says_each_decision_of_the_scheduler_in_plain_words() {
        let rows = emitted_under_pressure(|_| {}).rows;
        let read = "had 3.0 GiB, buck2 and everything it ran had 30.0 GiB, memory pressure \
                    72%; 5 commands were running and 2 held";

        let held = detail_of(row_named(&rows, "t1 ("));
        assert_eq!(
            value_of(&held, "Memory hold"),
            Some("held for 8.0s before it started, until 11.0s into the command")
        );
        // the row comes after what the action is, and the stages name the hold
        let keys: Vec<&str> = held.iter().map(|(key, _)| *key).collect();
        let at = keys.iter().position(|key| *key == "Action").unwrap();
        assert_eq!(keys[at + 1], "Memory hold");
        let stages = value_of(&held, "Stages").unwrap();
        assert!(
            stages.contains("held back by buck2 (memory pressure) 8.00s"),
            "{stages}"
        );
        assert!(!stages.contains("discarded"), "{stages}");

        let frozen = detail_of(row_named(&rows, "t2 ("));
        assert_eq!(
            value_of(&frozen, "Memory hold"),
            Some(&*format!(
                "frozen 10.0s into the command: this command {read}\nran on 12.0s later (22.0s \
                 into the command)"
            ))
        );

        let retried = detail_of(row_named(&rows, "Alpha.retried"));
        assert_eq!(
            value_of(&retried, "Memory hold"),
            Some(
                "killed 49.8s into the command, 7.8s into its run; the run ended 0.2s later. At \
                 the kill: this process had 3.0 GiB, buck2 and everything it ran had 48.0 GiB, \
                 memory pressure 72%; 5 commands were running and 2 held\nstarted again 20.2s \
                 later (70.0s into the command)"
            )
        );
        // after what only a test has
        let keys: Vec<&str> = retried.iter().map(|(key, _)| *key).collect();
        let at = keys.iter().position(|key| *key == "Test time").unwrap();
        assert_eq!(keys[at + 1], "Memory hold");
        let stages = value_of(&retried, "Stages").unwrap();
        assert!(
            stages.contains("held back by buck2 (memory pressure) 20.00s"),
            "{stages}"
        );
        assert!(
            stages.contains("a run that buck2 killed and discarded 8.00s"),
            "{stages}"
        );
        // where each of the two comes from
        assert!(
            stages.contains(
                "memory hold: from the recorded decisions of buck2's memory-pressure scheduler"
            ),
            "{stages}"
        );

        let killed = detail_of(row_named(&rows, "Alpha.killed"));
        assert_eq!(
            value_of(&killed, "Memory hold"),
            Some(&*format!(
                "killed 55.0s into the command, 12.0s into its run; no start again is recorded. \
                 At the kill: this process {read}"
            ))
        );
        assert_eq!(
            value_of(&detail_of(row_named(&rows, "Alpha.alone")), "Memory hold"),
            None
        );
        // the row says what `args.guard` holds, so it is no field that is left over
        assert!(detail::covered_arg_keys().contains(&"guard"));

        // of two holds, a start again is said with the length of the hold that it ends
        let mut twice = row_named(&rows, "t1 (").clone();
        twice["args"]["guard"]["holds"] =
            json!([["delayed_start", 2 * S, 8 * S], ["killed", 12 * S, 3 * S]]);
        twice["args"]["guard"]["events"] = json!([
            {"kind": "wake_delayed_start", "offset_us": 10 * S},
            {"kind": "suspend_kill", "offset_us": 12 * S, "run_offset_us": 10 * S, "ran_us": 6 * S},
            {"kind": "wake_retry", "offset_us": 15 * S},
        ]);
        // the run went on for four seconds after it was killed: a command takes time to end
        assert_eq!(
            value_of(&detail_of(&twice), "Memory hold"),
            Some(
                "held for 8.0s before it started, until 11.0s into the command\n\
                 killed 13.0s into the command, 2.0s into its run; the run ended 4.0s later\n\
                 started again 3.0s later (16.0s into the command)"
            )
        );
        // of two holds that end at one time, a start is said with the length of the first
        let mut twins = twice.clone();
        twins["args"]["guard"]["holds"] = json!([
            ["delayed_start", 2 * S, 8 * S],
            ["delayed_start", 5 * S, 5 * S]
        ]);
        assert_eq!(
            value_of(&detail_of(&twins), "Memory hold").and_then(|said| said.lines().next()),
            Some("held for 8.0s before it started, until 11.0s into the command")
        );
        // a command that was killed before it ran, and still started a run for a moment
        twice["args"]["guard"]["events"][1] = json!({
            "kind": "suspend_kill", "offset_us": 12 * S,
            "run_offset_us": 12 * S + S / 2, "ran_us": S / 10,
            // a reading of nothing is not said
            "memory": 0, "all_memory": 0,
        });
        assert_eq!(
            value_of(&detail_of(&twice), "Memory hold").and_then(|said| said.lines().nth(1)),
            Some(
                "killed 13.0s into the command, before it ran; a run that it still started \
                 0.5s later lasted 0.1s"
            )
        );
        // a kill that the log has after the end of the run that it killed
        twice["args"]["guard"]["events"][1] = json!({
            "kind": "suspend_kill", "offset_us": 12 * S + S / 2,
            "run_offset_us": 4 * S, "ran_us": 8 * S,
        });
        assert_eq!(
            value_of(&detail_of(&twice), "Memory hold").and_then(|said| said.lines().nth(1)),
            Some("killed 13.5s into the command, 0.5s after its run of 8.0s had ended")
        );
        // one at the very end of its run is in it
        twice["args"]["guard"]["events"][1]["offset_us"] = json!(12 * S);
        assert_eq!(
            value_of(&detail_of(&twice), "Memory hold").and_then(|said| said.lines().nth(1)),
            Some("killed 13.0s into the command, 8.0s into its run")
        );

        // While the command's attempt on another machine was under way, the stages count
        // the time as that attempt's: the row says how much of each hold that is.
        let mut raced = twice.clone();
        raced["args"]["activity"]["spans"] = json!([
            ["Re.Queue", 3 * S, S, false],
            ["Re.Execute", 4 * S, 5 * S, false],
            ["Local.Execute", 10 * S, 2 * S, false],
            ["Re.WorkerUpload", 14 * S, 4 * S, true],
        ]);
        let said = detail_of(&raced);
        let lines: Vec<&str> = value_of(&said, "Memory hold").unwrap().lines().collect();
        assert_eq!(
            [lines[0], lines[2]],
            [
                "held for 8.0s before it started, until 11.0s into the command; for 6.0s of \
                 that its attempt on another machine was under way",
                "started again 3.0s later (16.0s into the command); for 1.0s of that its \
                 attempt on another machine was under way",
            ]
        );
        // a moment of it is not worth saying, and neither is what the command did here
        raced["args"]["activity"]["spans"] = json!([
            ["Re.Execute", 9 * S + 960_000, S, false],
            ["Local.MaterializeInputs", 2 * S, 8 * S, false],
        ]);
        assert_eq!(
            value_of(&detail_of(&raced), "Memory hold").and_then(|said| said.lines().next()),
            Some("held for 8.0s before it started, until 11.0s into the command")
        );
        // what a later version says is not read as if it were this one
        twice["args"]["guard"]["version"] = json!(2);
        assert_eq!(value_of(&detail_of(&twice), "Memory hold"), None);

        // A row with more decisions than a row of the detail says one by one: a hundred
        // are said, and how many more there are.
        let mut many = row_named(&rows, "t1 (").clone();
        many["args"]["guard"]["holds"] = json!([]);
        many["args"]["guard"]["events"] = (0..250)
            .map(|n| json!({"kind": "suspend_kill", "offset_us": n * S, "unpaired": true}))
            .collect();
        let said = detail_of(&many);
        let lines: Vec<&str> = value_of(&said, "Memory hold").unwrap().lines().collect();
        assert_eq!(lines.len(), 101);
        assert_eq!(
            lines[99],
            "killed 100.0s into the command; no start again is recorded"
        );
        assert_eq!(lines[100], "\u{2026} and 150 more");

        // what a row says of a decision with no counterpart, and of a row that lacks what
        // a decision is said with
        let mut odd = row_named(&rows, "Alpha.retried").clone();
        odd["args"]["guard"]["events"] = json!([
            {"kind": "wake_retry", "offset_us": S, "unpaired": true},
            {"kind": "wake_unfreeze", "offset_us": 2 * S, "unpaired": true},
            {"kind": "suspend_freeze", "offset_us": 3 * S, "unpaired": true, "pressure": 9},
            {"kind": "wake_delayed_start", "offset_us": 4 * S, "unpaired": true},
            {"kind": "suspend_kill", "offset_us": 5 * S, "running": 1, "suspended": 0},
            {"kind": "suspend_kill", "offset_us": 6 * S, "unpaired": true},
            {"kind": "of_a_later_buck2", "offset_us": 7 * S},
            {"kind": "wake_retry"},
        ]);
        assert_eq!(
            value_of(&detail_of(&odd), "Memory hold"),
            Some(
                "started again 41.0s into the command; no kill is recorded before it\n\
                 ran on 42.0s into the command; no freeze is recorded before it\n\
                 frozen 43.0s into the command: memory pressure 9%; no end of the freeze is \
                 recorded\n\
                 let go to start 44.0s into the command, while it was killed or frozen: not \
                 counted as a hold\n\
                 killed 45.0s into the command: 1 command was running and 0 held\n\
                 killed 46.0s into the command; no start again is recorded"
            )
        );
    }

    /// Adds stages of the local executor to the log at `log`. Each of `stages` is the span
    /// that it is a stage of, what the stage is, when it starts, in microseconds from the
    /// start of the log, and how long it takes. The log has each record where its time puts
    /// it, after the records of that instant.
    fn add_local_stages(
        log: &std::path::Path,
        stages: &[(u64, buck2_data::local_stage::Stage, i64, i64)],
    ) {
        use buck2_cli_proto::command_progress::Progress;
        use buck2_data::executor_stage_start::Stage;
        use buck2_data::span_end_event::Data as End;
        use buck2_data::span_start_event::Data as Start;
        let at = |record: &buck2_cli_proto::CommandProgress| match &record.progress {
            Some(Progress::Event(event)) => {
                event.timestamp.as_ref().map(crate::ingest::scan::ts_us)
            }
            _ => None,
        };
        testlog::rewrite(log, |records| {
            for (n, (parent, stage, from, took)) in stages.iter().enumerate() {
                let stage = Stage::Local(buck2_data::LocalStage {
                    stage: Some(stage.clone()),
                });
                let start =
                    Start::ExecutorStage(buck2_data::ExecutorStageStart { stage: Some(stage) });
                let end = End::ExecutorStage(Default::default());
                for (off, data) in [
                    (*from, testlog::span_start(start)),
                    (from + took, testlog::span_end(*took, end)),
                ] {
                    let record = buck2_cli_proto::CommandProgress {
                        progress: Some(Progress::Event(Box::new(buck2_data::BuckEvent {
                            timestamp: Some(testlog::ts(off)),
                            trace_id: testlog::RUN_ID.to_owned(),
                            span_id: 2_000 + n as u64,
                            parent_id: *parent,
                            data: Some(data),
                        }))),
                    };
                    let place = records
                        .iter()
                        .position(|other| at(other).is_none_or(|other| other > T0 + off))
                        .unwrap_or(records.len());
                    records.insert(place, record);
                }
            }
        });
    }

    /// A stage of an executor that ended normally.
    fn stage_of(name: &'static str, ts: i64, dur: i64) -> StageRec {
        StageRec {
            name,
            ts,
            dur,
            cancelled: false,
            details: None,
            cache_timings_invalid: false,
        }
    }

    /// The wait for a local slot is the time for which a command did nothing but wait: its
    /// waits that ended normally, clipped to its row, less what its other stages and its
    /// holds cover of them.
    #[test]
    fn the_wait_for_a_local_slot_is_the_time_for_which_a_command_did_nothing_else() {
        use crate::ingest::guard::Held;
        use crate::ingest::guard::Hold;
        let cancelled = |stage: StageRec| StageRec {
            cancelled: true,
            ..stage
        };
        let waited = |stages: &[StageRec]| local_queue_us(stages, 0, 20 * S, None);
        // a row with no wait has none, whatever else it has
        assert_eq!(waited(&[stage_of("Local.Execute", 0, 5 * S)]), None);
        // in the queue from 0 to 4 and waiting for a resource from 3 to 6, then the run
        let waits = [
            stage_of("Local.Queued", 0, 4 * S),
            stage_of("Local.AcquireLocalResource", 3 * S, 3 * S),
            stage_of("Local.Execute", 6 * S, 14 * S),
        ];
        assert_eq!(waited(&waits), Some(6 * S));
        // clipped to a row that starts a second later
        assert_eq!(local_queue_us(&waits, S, 19 * S, None), Some(5 * S));
        // A wait that was cancelled led to nothing: alone it is no wait, and beside one
        // that ended it adds nothing.
        let given_up = || cancelled(stage_of("Local.Queued", 8 * S, 4 * S));
        assert_eq!(waited(&[given_up()]), None);
        assert_eq!(
            waited(&[stage_of("Local.Queued", 0, 4 * S), given_up()]),
            Some(4 * S)
        );

        // What another state of the command covers of a wait is not the wait's. Waits from
        // 0 to 4 and from 6 to 10; an upload for the attempt on another machine from 2 to
        // 5, and a run there, which was cancelled, from 7 to 9.
        let raced = [
            stage_of("Local.Queued", 0, 4 * S),
            stage_of("ReUpload", 2 * S, 3 * S),
            stage_of("Local.Queued", 6 * S, 4 * S),
            cancelled(stage_of("Re.Execute", 7 * S, 2 * S)),
        ];
        assert_eq!(waited(&raced), Some(4 * S));
        // Neither is what a hold covers. One from 3 to 8 leaves the first two seconds and
        // the last.
        let held = RowGuard {
            holds: vec![Hold {
                held: Held::DelayedStart,
                start: 3 * S,
                end: 8 * S,
            }],
            ..Default::default()
        };
        assert_eq!(local_queue_us(&raced, 0, 20 * S, Some(&held)), Some(3 * S));
    }

    /// A command waits for a slot on the build machine in the local executor's queue, and
    /// for a local resource. Its row counts the wait as a stage of its own, where no stage
    /// counted it, and on the timeline its bar is not at work for as long. The footer of a
    /// run has what the test processes waited, together: a listing and an action wait too,
    /// and are not test processes.
    #[test]
    fn a_row_counts_its_wait_for_a_local_slot_and_the_footer_what_the_processes_waited() {
        use buck2_data::local_stage::Stage as L;

        use crate::activity::Stretch;
        fn named<'a>(rows: &'a [Value], name: &str) -> &'a Value {
            let row = rows.iter().find(|row| row["name"] == name);
            row.unwrap_or_else(|| panic!("no row is named {name}"))
        }
        let (dir, _scratch) = crate::scratch_dir();
        let log = testlog::test_command_log(&dir, BUILT);
        // The listing, from 10 s to 20 s, waits for a local resource for a second before
        // its command runs. The action `t1`, from 1 s to 5 s, is in the queue for half a
        // second.
        add_local_stages(
            &log,
            &[
                (
                    20,
                    L::AcquireLocalResource(Default::default()),
                    10 * S + S / 2,
                    S,
                ),
                (10, L::Queued(Default::default()), S + S / 4, S / 2),
            ],
        );
        let Emitted {
            rows,
            read,
            _scratch,
            ..
        } = emitted_of(&log);
        let waited = |name: &str| &named(&rows, name)["args"]["stages"]["local_queue_us"];
        assert_eq!(
            [
                "alpha_test (test listing)",
                "t1 (cxx_compile)",
                "alpha_test (test: Alpha.fails)",
                "alpha_test (test: 3 cases)",
            ]
            .map(waited),
            [&json!(S), &json!(S / 2), &json!(4 * S), &json!(9 * S)]
        );
        // A process that a remote worker ran waited for no local slot, and neither did one
        // whose command ran at once.
        for at_once in [
            "beta_test (test: Beta.only)",
            "alpha_test (test: Alpha.fails) ~2",
        ] {
            assert_eq!(waited(at_once), &Value::Null, "{at_once}");
        }

        // The stages of a process that waited count all of its row: the wait is what no
        // stage counted.
        let failed = named(&rows, "alpha_test (test: Alpha.fails)");
        assert_eq!(
            (staged_us(failed), failed["dur"].as_i64()),
            (16 * S, Some(16 * S))
        );
        // On the timeline its bar is at work from the end of the wait to the end of its
        // run, a second before the end of the row.
        assert_eq!(
            crate::activity::Activity::from_record(failed).stretches(),
            [
                (4 * S, 15 * S, Stretch::Worked),
                (0, 4 * S, Stretch::Waited)
            ]
        );

        // the footer has the waits of the two processes, and the overview says so
        assert_eq!(run_end(&rows)["args"]["tests"]["local_queue_us"], 13 * S);
        let tests = value_of(&overview(&read), "Tests").map(str::to_owned);
        let tests = tests.expect("an overview of a command with tests has a row of them");
        assert!(
            tests.contains(" They waited 13.0s for a local slot. "),
            "{tests}"
        );
    }

    /// A process that is in the queue for a local slot while buck2's memory-pressure
    /// scheduler holds it back is held, not waiting: its row has no stage of the wait, and
    /// the footer of the run does not count it.
    #[test]
    fn a_wait_under_a_hold_is_in_no_row_and_not_in_the_footer() {
        use buck2_data::local_stage::Stage as L;
        let (dir, _scratch) = crate::scratch_dir();
        let log = testlog::memory_pressure_log(&dir);
        // `Alpha.retried` is killed at 49.8 s and run again from 70 s: it is in the queue
        // from 55 s to 65 s. `Alpha.twin`, which is not held, is in the queue for half a
        // second before its run at 62 s.
        add_local_stages(
            &log,
            &[
                (30, L::Queued(Default::default()), 55 * S, 10 * S),
                (60, L::Queued(Default::default()), 61 * S + S / 5, S / 2),
            ],
        );
        let rows = emitted_of(&log).rows;
        let retried = row_named(&rows, "Alpha.retried");
        assert_eq!(
            retried["args"]["guard"]["holds"],
            json!([["killed", 9_800_000, 20_200_000]])
        );
        assert_eq!(retried["args"]["stages"].get("local_queue_us"), None);
        // each stretch of the row is counted by one stage still
        assert_eq!(
            (staged_us(retried), retried["dur"].as_i64()),
            (50 * S, Some(50 * S))
        );
        assert_eq!(run_end(&rows)["args"]["tests"]["local_queue_us"], S / 2);
    }

    /// What a hold covers of a wait for a local slot is the hold's time: the stages of the
    /// row do not count it twice.
    #[test]
    fn a_hold_over_a_wait_for_a_local_slot_is_not_counted_twice() {
        use crate::ingest::guard::Held;
        use crate::ingest::guard::Hold;
        // held back from 2 s to 10 s of a row of 20 s
        let held = RowGuard {
            holds: vec![Hold {
                held: Held::DelayedStart,
                start: 2 * S,
                end: 10 * S,
            }],
            held_us: 8 * S,
            ..Default::default()
        };
        // the wait of a row as it is before what the scheduler did is said of it, the hold
        // among its stages, and the wait as it is after
        let said = |stages: &[StageRec]| {
            let before = local_queue_us(stages, 0, 20 * S, None);
            let mut row = serde_json::Map::new();
            row.insert(
                "args".to_owned(),
                json!({"stages": {"local_queue_us": before}}),
            );
            say_held(&mut row, &held, &guard::Guard::default(), 0, 20 * S, stages);
            let stages = &row["args"]["stages"];
            (
                before,
                stages["memory_hold_us"].clone(),
                stages.get("local_queue_us").cloned(),
            )
        };
        // In the queue from 1 s to the run at 12 s, through the hold. The second before the
        // hold is the inputs', and the wait is the two seconds after it.
        let through = [
            stage_of("Local.MaterializeInputs", 0, 2 * S),
            stage_of("Local.Queued", S, 11 * S),
            stage_of("Local.Execute", 12 * S, 8 * S),
        ];
        assert_eq!(
            said(&through),
            (Some(10 * S), json!(8 * S), Some(json!(2 * S)))
        );
        // a wait that the hold covers whole is no stage of the row
        let within = [
            stage_of("Local.MaterializeInputs", 0, 2 * S),
            stage_of("Local.Queued", 3 * S, 6 * S),
            stage_of("Local.Execute", 10 * S, 10 * S),
        ];
        assert_eq!(said(&within), (Some(6 * S), json!(8 * S), None));
    }
}
