/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! `--json` export and the `--stats` text: every analysis as
//! machine-readable JSON (the same functions the GUI panels call, so
//! the surfaces cannot disagree).
//!
//! Every topic travels in the light honesty envelope
//! (docs/contract.md): `status` available/partial/refused, an optional
//! `bound` direction, counted `coverage` (numerator/denominator, no
//! stored percentages), and machine-carried `limitations`. A refused
//! topic is an explicit envelope with a reason — never a silent
//! omission.

use std::cell::OnceCell;
use std::io::Read as _;
use std::io::Seek as _;

use serde_json::Map;
use serde_json::Value;
use serde_json::json;

use crate::analyses;
use crate::analyses::Facts;
use crate::blast;
use crate::dag;
use crate::detail::MAX_DETAIL_RECORD_BYTES;
use crate::findings;
use crate::graph::Graph;
use crate::quality;
use crate::quality::Claim;
use crate::quality::Dep;
pub(crate) use crate::quality::envelope;
use crate::sim;
use crate::types::F_CACHE_HIT;
use crate::types::F_FAILED;
use crate::types::Trace;

pub const TOPICS: &[&str] = &[
    "overview",
    "command-profile",
    "action-detail",
    "breakdown",
    "rule-sites",
    "peers",
    "stall",
    "critical-path",
    "longest",
    "top-memory",
    "re-queue",
    "admission",
    "whatif",
    "cp-rank",
    "cp-cascade",
    "retries",
    "findings",
    "blast",
    "upload",
    "health",
];

pub const DEFAULT_TOPK: usize = 20;

/// Extra inputs for the `cp-rank` topic: `--simulate=<name>|node:N`
/// resolves an exact name or unique substring for a single what-if;
/// `--scale=<f>` sets its duration multiplier (default 0 = removed).
#[derive(Default)]
pub struct CpRankOpts {
    pub simulate: Option<String>,
    pub scale: Option<f64>,
    /// `--simulate-config=` — a whole-config what-if instead of a
    /// single action ("free-admission" = execution-admission waits
    /// removed)
    pub config: Option<String>,
}

/// Inputs some topics need beyond the trace itself.
pub struct TopicArgs<'a> {
    /// Exact action display name or `action:N` (index in this loaded trace).
    pub action: Option<&'a str>,
    /// `--target=` — scope the blast topic to one target label
    pub target: Option<&'a str>,
    /// the cp-rank topic's what-if inputs
    pub cprank: CpRankOpts,
    /// Number of sequential interventions, independent of display top-k.
    pub cascade_steps: usize,
}

impl Default for TopicArgs<'_> {
    fn default() -> Self {
        Self {
            action: None,
            target: None,
            cprank: CpRankOpts::default(),
            cascade_steps: sim::DEFAULT_CASCADE_STEPS,
        }
    }
}

/// The critical path buck2 reported during the build, for a capture without a dependency graph.
/// Action steps name the trace action they recorded, when the trace holds it.
fn reported_critical_path(tr: &Trace, path: &crate::command_profile::BuckCriticalPath) -> Value {
    let mut by_seq = vec![None; tr.acts.len()];
    for act in &tr.acts {
        if let Some(slot) = by_seq.get_mut(act.seq as usize) {
            *slot = Some(act.name);
        }
    }
    let steps: Vec<Value> = path
        .entries
        .iter()
        .map(|e| {
            let action = e
                .acts
                .first()
                .and_then(|&seq| by_seq.get(seq as usize).copied().flatten())
                .and_then(|name| tr.names.get(name as usize).cloned());
            json!({
                "kind": e.kind,
                "label": e.label,
                "action": action,
                "start_offset_us": e.start_offset_us,
                "duration_us": e.duration_us,
                "user_us": e.user_us,
                "potential_improvement_us": e.potential_improvement_us,
                "reused": e.reused,
            })
        })
        .collect();
    envelope(
        "available",
        None,
        Vec::new(),
        vec![
            "buck2's own critical-path model, reported during the build: the build was recorded \
             without --log-action-graph, so Retrace has no dependency graph to recompute it, \
             replay what-ifs or run the cascade"
                .into(),
        ],
        json!({
            "source": "buck2_reported",
            "backend": path.backend,
            "cp_us": path.model_duration_us(),
            "steps": steps,
        }),
    )
}

fn refused(limitations: Vec<String>) -> Value {
    envelope("refused", None, Vec::new(), limitations, Value::Null)
}

/// Selection stays graph-independent and never guesses between same-named
/// actions. Indices are local to this loaded trace, not stable build IDs.
///
/// The row that is found is an action of the selected run, or a test of its command, or
/// one of the command's own steps: it is given as its place in `Trace::acts`.
fn detail_action(f: &Facts, query: &str) -> Result<usize, String> {
    if query.trim().is_empty() {
        return Err("--action requires an exact action name or action:N".into());
    }
    let rows = || {
        let actions = f.sel.iter().map(|&e| f.ev[e as usize] as usize);
        actions.chain(f.own())
    };
    if let Some(index) = query.strip_prefix("action:") {
        return index
            .parse::<usize>()
            .ok()
            .filter(|index| rows().any(|act| act == *index))
            .ok_or_else(|| {
                "--action=action:N must name a row of the selected run: an action, a test or a part of the command's own work".into()
            });
    }
    let name = |act: usize| f.tr.names[f.tr.acts[act].name as usize].as_str();
    let mut count = 0;
    let matches: Vec<_> = rows()
        .filter(|&act| name(act) == query)
        .filter(|_| {
            count += 1;
            count <= 8
        })
        .collect();
    match matches.as_slice() {
        [act] => Ok(*act),
        [] => Err(format!(
            "No action, test or part of the command's own work has the exact name `{query}` \
             in the selected run"
        )),
        _ => Err(format!(
            "Action name `{query}` is ambiguous ({count} actions); choose {}{} from this loaded trace",
            matches
                .iter()
                .take(8)
                .map(|act| format!("action:{act}"))
                .collect::<Vec<_>>()
                .join(", "),
            if count > matches.len() {
                format!(" (+{} more)", count - matches.len())
            } else {
                String::new()
            }
        )),
    }
}

fn detail_record(f: &Facts, act: usize) -> anyhow::Result<Value> {
    let a = &f.tr.acts[act];
    anyhow::ensure!(
        a.len as usize <= MAX_DETAIL_RECORD_BYTES,
        "action record exceeds the {MAX_DETAIL_RECORD_BYTES}-byte detail limit"
    );
    anyhow::ensure!(
        f.tr.holds_row(a),
        "this build was read in one pass, which keeps the whole row of one action only: the \
         one that was asked for by name when the build was loaded"
    );
    let mut reader = f.tr.source_reader()?;
    reader.seek(std::io::SeekFrom::Start(a.off))?;
    let mut bytes = vec![0; a.len as usize];
    reader.read_exact(&mut bytes)?;
    let text = std::str::from_utf8(&bytes)?
        .trim_end()
        .trim_end_matches(',');
    let record: Value = serde_json::from_str(text)?;
    f.tr.validate_source()?;
    Ok(record)
}

/// What `--json=action-detail` says of a part of the command's own work, in the place of
/// what it says of the states of an action.
const OWN_WORK_HAS_NO_STATES: &str = "This is a part of the command's own work, not an action: it has no states and no stages of its own, so `activity` lists none and `stage_lines` is null.";

fn action_detail(f: &Facts, query: Option<&str>, q: &quality::Quality) -> Value {
    let Some(query) = query else {
        return refused(vec!["action-detail requires --action=<exact name> or --action=action:N; no remote inputs or outputs are downloaded".into()]);
    };
    let act = match detail_action(f, query) {
        Ok(act) => act,
        Err(error) => return refused(vec![error]),
    };
    let record = match detail_record(f, act) {
        Ok(record) => record,
        Err(error) => return refused(vec![format!("Cannot read action detail: {error:#}")]),
    };
    let row = &f.tr.acts[act];
    let activity = crate::activity::Activity::from_record(&record);
    let context = crate::detail::PopupCtx {
        t0: f.tr.run_origin_us(f.run.as_deref()),
        origin: f.tr.origin(),
        ..Default::default()
    };
    let rows = crate::detail::popup_rows(&record, &context);
    let stage_lines = crate::detail::stage_lines(&record["args"], row.dur, None, None);
    let intervals = |intervals: &[crate::activity::Interval]| {
        intervals
            .iter()
            .map(|i| {
                json!({
                    "start_offset_us": i.start_us, "end_offset_us": i.end_us,
                })
            })
            .collect::<Vec<_>>()
    };
    // A part of the command's own work has no states, by what it is. Its record lacks none
    // of them, and is no older record: of it, what is said of a record without them is not
    // so.
    let own_step = analyses::OwnWork::of_record(&record) == Some(analyses::OwnWork::Step);
    let (limits, complete, evidence, diagnosis) = if own_step {
        let none = OWN_WORK_HAS_NO_STATES.to_owned();
        (vec![none.clone()], true, "none by design", none)
    } else {
        let mut limits = activity.explanations.clone();
        limits.push("One source record, no remote downloads. Activity positions are offsets on the client clock; their union is observed coverage, not worker occupancy. Uncovered time has no measured cause. Stage counters can overlap and are not added to interval coverage. Build-wide comparison medians and modeled upload occupancy are not recomputed for this one-record report.".into());
        let complete = activity.has_complete_evidence();
        if !complete {
            limits.push(activity.evidence.label().to_owned());
        }
        let evidence = activity.evidence.label();
        (limits, complete, evidence, activity.diagnosis.clone())
    };
    let mut detail = q.seal(
        Dep::Trace,
        Claim::Measurement,
        if complete { "available" } else { "partial" },
        activity.covered_us.zip(activity.duration_us).map(|(n, d)| vec![("action-microseconds-covered-by-observations", n as u64, d as u64)]).unwrap_or_default(),
        limits,
        json!({
            "action_index": act,
            "action_sequence": row.seq,
            "target": f.tr.names[row.name as usize],
            "run": f.run,
            "start_us": f.tr.t0_abs.saturating_add(row.ts),
            "duration_us": row.dur,
            "span_id": record["args"]["span_id"],
            "rows": rows.into_iter().map(|r| json!({"key": r.key, "value": r.value, "failed": r.failed})).collect::<Vec<_>>(),
            "stage_lines": stage_lines.map(|lines| lines.into_iter().map(|line| {
                let stage = line.stage.and_then(|i| crate::detail::STAGES.get(i));
                let provenance = line.provenance.or_else(|| stage.map(|s| s.prov));
                json!({
                    "stage": stage.map(|s| s.key),
                    "parent_stage": line.parent.and_then(|i| crate::detail::STAGES.get(i)).map(|s| s.key),
                    "text": line.text,
                    "provenance": provenance.map(|p| p.text()),
                    "explanation": line.hover,
                })
            }).collect::<Vec<_>>()),
            "activity": {
                "evidence": evidence,
                "complete_observation_list": complete,
                "clock": "client clock, offsets relative to action start",
                "covered_us": activity.covered_us,
                "uncovered_us": activity.uncovered_us,
                "rejected_spans": activity.rejected_spans,
                "clipped_spans": activity.clipped_spans,
                "diagnosis": diagnosis,
                "highlights": activity.highlights,
                "spans": activity.spans.iter().map(|s| json!({
                    "name": s.name, "label": s.label, "lane": s.lane.label(),
                    "start_offset_us": s.start_us, "end_offset_us": s.end_us,
                    "cancelled": s.cancelled,
                })).collect::<Vec<_>>(),
                "covered": intervals(&activity.covered),
                "gaps": intervals(&activity.gaps),
            },
        }),
    );
    // a key that only the row of a test or of a step of the command has
    if let Some(own) = analyses::OwnWork::of_record(&record)
        && detail["data"].is_object()
    {
        detail["data"]["what"] = json!(own.in_json());
    }
    detail
}

/// Never pick a heavier action merely because several display names match.
fn simulation_node(b: &dag::DagBundle, query: &str) -> Result<u32, String> {
    let query = query.trim();
    if query.is_empty() {
        return Err("--simulate needs a nonempty exact action name or unique substring".into());
    }
    if let Some(node) = query.strip_prefix("node:") {
        let node = node.parse::<u32>().ok().filter(|&n| {
            b.dag
                .act_of_node
                .get(n as usize)
                .is_some_and(|&a| a != u32::MAX)
        });
        return node.ok_or_else(|| {
            "--simulate=node:N requires an action node in this loaded graph".into()
        });
    }
    let matches = |exact: bool| -> Vec<u32> {
        b.node_ev
            .iter()
            .enumerate()
            .filter_map(|(n, ev)| {
                let e = ev.as_ref()?;
                let name = &b.events[*e].name;
                (b.dag.act_of_node[n] != u32::MAX
                    && if exact {
                        name == query
                    } else {
                        name.contains(query)
                    })
                .then_some(n as u32)
            })
            .collect()
    };
    let exact = matches(true);
    let found = if exact.is_empty() {
        matches(false)
    } else {
        exact
    };
    match found.as_slice() {
        [node] => Ok(*node),
        [] => Err(format!("--simulate: no action matches `{query}`")),
        _ => Err(format!(
            "--simulate: `{query}` is ambiguous ({} actions); use a unique full name or node:N from this loaded graph. Candidates: {}",
            found.len(),
            found
                .iter()
                .take(5)
                .map(|&n| {
                    let e = b.node_ev[n as usize].expect("matched action has event");
                    format!("{} [node {n}]", b.events[e].name)
                })
                .collect::<Vec<_>>()
                .join("; ")
        )),
    }
}

/// The row at `act` of `Trace::acts`. The row of an action says under `type` what kind of
/// thing it built. The row of a test of the command, or of one of its own steps, has no
/// `type`: it says under `what` what it is, which no row of an action has.
fn ev_json(f: &Facts, act: usize) -> Value {
    let a = &f.tr.acts[act];
    let category = f.x.action_args(act).src;
    let mut row = json!({
        "target": f.tr.names[a.name as usize],
        "start_us": f.tr.t0_abs.saturating_add(a.ts),
        "duration_us": a.dur,
        "lane": a.lane,
        "failed": a.flags & F_FAILED != 0,
        "cache_hit": a.flags & F_CACHE_HIT != 0,
        "category": category.and_then(|src| f.x.srcs.get(src as usize)),
    });
    match f.own_work(act) {
        Some(own) => row["what"] = json!(own.in_json()),
        None => row["type"] = json!(f.x.ty.get(act).copied().unwrap_or("other")),
    }
    row
}

/// [`ev_json`] plus the data the action moved: logical input and output sizes,
/// and the transfers RE measured. `null` is "not recorded".
fn data_moved_json(f: &Facts, act: usize) -> Value {
    let a = f.x.action_args(act);
    let mut v = ev_json(f, act);
    v["bytes_in"] = json!(a.bytes_in_recorded.then_some(a.bytes_in));
    v["bytes_out"] = json!(a.bytes_out_recorded.then_some(a.bytes_out));
    v["uploaded_bytes"] = json!(a.iu_bytes_uploaded);
    v["worker_bytes_in"] = json!(a.worker_bytes_in);
    v["worker_bytes_out"] = json!(a.worker_bytes_out);
    v
}

/// A reproducible counterpart to the GUI cascade, starting from recorded
/// weights. Only compact rows survive, [`sim::MAX_CASCADE_STEPS`] at most; graph
/// edges and per-step weight/path snapshots are never copied into the output.
fn cascade_json(tr: &Trace, b: &dag::DagBundle, requested: usize, topk: usize) -> Value {
    let limit = requested.min(sim::MAX_CASCADE_STEPS);
    let mut cascade = sim::GreedyCascade::new(&b.dag, b.dag.weight_us.clone(), limit);
    let mut rows = Vec::with_capacity(limit);
    for step in cascade.by_ref() {
        let a = &tr.acts[step.act as usize];
        rows.push(json!({
            "index": step.index,
            "node": step.node,
            "action_index": step.act,
            "action_sequence": a.seq,
            "target": tr.names[a.name as usize],
            "run": tr.run_ids.get(a.run as usize),
            "start_us": tr.t0_abs.saturating_add(a.ts),
            "duration_us": step.duration_us,
            "cp_before_us": step.cp_before_us,
            "cp_after_us": step.cp_after_us,
            "marginal_saved_us": step.marginal_saved_us,
            "cumulative_saved_us": step.cumulative_saved_us,
            "total_saved_us": step.total_saved_us,
            "path_changed": step.path_changed,
            "entered_actions": step.entered_actions,
            "exited_actions": step.exited_actions,
        }));
    }
    let steps_completed = rows.len();
    rows.truncate(topk);
    json!({
        "estimate": "cp-replay",
        "strategy": "longest-positive-action-on-current-critical-path",
        "initial_state": "recorded-weights",
        "base_cp_us": cascade.base_cp_us(),
        "start_cp_us": cascade.start_cp_us(),
        "final_cp_us": cascade.cp_us(),
        "cumulative_saved_us": cascade.start_cp_us() - cascade.cp_us(),
        "total_saved_us": cascade.base_cp_us() - cascade.cp_us(),
        "requested_steps": requested,
        "step_limit": limit,
        "steps_completed": steps_completed,
        "rows_shown": rows.len(),
        "rows_truncated": rows.len() < steps_completed,
        "stop_reason": if cascade.cp_us() == 0 || steps_completed < limit {
            "no-positive-action-on-current-critical-path"
        } else {
            "step-limit"
        },
        "rows": rows,
        "assumptions": [
            "After each removal, recompute the CP and select its longest positive-duration action; not global duration or standalone-savings ranking.",
            "All nodes mapped to the chosen action become zero-duration; dependency edges and all other recorded durations remain unchanged.",
            "Tied durations choose the lower action index, then node id; tied paths use stable predecessor/topological order.",
            "Sequential marginal savings telescope to cumulative savings; these are not leave-one-out marginals or measured build-wall savings.",
            "Path changes describe one representative critical path, not every tied path; this greedy exploration is not an optimal choice of actions."
        ],
    })
}

/// Build the requested topics. `want` empty or containing "all" =
/// every topic. The caller validated topic names against [`TOPICS`].
pub fn export(
    tr: &Trace,
    f: &Facts,
    g: Option<&Graph>,
    run: Option<&str>,
    want: &[String],
    topk: usize,
    ta: &TopicArgs,
) -> Value {
    let cprank = &ta.cprank;
    let all = want.is_empty() || want.iter().any(|w| w == "all");
    let nsel = f.sel.len() as u64;
    let requested = |t: &str| all || want.iter().any(|w| w == t);
    // The tables that rank the rows of a command have its tests, and the one of how long
    // each took has its own steps too: a step has no peak memory. The detail of a row is
    // of any of them.
    let own = f.own().next().is_some();
    let tests = f
        .own()
        .any(|act| f.own_work(act) != Some(analyses::OwnWork::Step));
    let applicable = |t: &str| {
        nsel != 0
            || matches!(t, "overview" | "command-profile" | "health")
            || (own && matches!(t, "longest" | "action-detail"))
            || (tests && t == "top-memory")
    };
    let asked = |t: &str| requested(t) && applicable(t);

    // the selected run's record, or the sole run's
    let sel_run = f
        .run
        .as_deref()
        .and_then(|id| tr.runs.iter().find(|r| r.run == id))
        .or_else(|| (f.run.is_none() && tr.runs.len() == 1).then(|| &tr.runs[0]));
    let qq = quality::Quality::assess(tr, run, g);
    // the DAG is built once, and only when a topic asks for it
    let stitched: OnceCell<Option<(dag::DagBundle, dag::DagStats)>> = OnceCell::new();
    let stitch = || {
        stitched
            .get_or_init(|| g.and_then(|g| dag::build_full(tr, g, run)))
            .as_ref()
    };
    let sim_input: OnceCell<sim::SimInput> = OnceCell::new();
    let simulation = |b: &dag::DagBundle| sim_input.get_or_init(|| sim::sim_input(b, f.x));
    let mut out = Map::new();
    for &topic in TOPICS.iter().filter(|&&t| requested(t) && !applicable(t)) {
        out.insert(topic.replace('-', "_"), refused(vec![
            "Not applicable: this command recorded no completed actions. Use command-profile for recorded lifecycle, loading, analysis and resource evidence.".to_owned(),
        ]));
    }
    let selected = f.tr.selected_summary(f.run.as_deref());
    out.insert(
        "trace".into(),
        json!({
            "path": tr.path,
            "actions": nsel,
            "file_layout_lanes": tr.lanes.len(),
            "span_us": selected.span_us,
            "t0_abs_us": tr.run_origin_us(run),
            "timestamp_clock": "client epoch microseconds; executor timestamps are separately labelled",
            "failed": selected.failed,
            "cache_hits": selected.cache_hits,
            "run": f.run,
            "outcome": sel_run.map(|r| r.outcome.as_str()),
            // which conversion this is, as the trace's header has it
            "capture": sel_run.and_then(|r| r.capture.as_deref()),
            "dep_capture": sel_run.and_then(|r| r.dep_capture.as_ref()).map(|c| c.to_json()),
            "graph": g.map(|g| json!({
                "path": g.path,
                "nodes": g.n_rows,
                "joins": g.is_join.iter().filter(|&&b| b).count(),
                "edges": g.n_edges,
            })),
        }),
    );
    // a key that only a command that ran tests has
    if let Some(tests) = sel_run.and_then(|r| r.tests.as_ref()) {
        out["trace"]["tests"] = tests.clone();
    }
    // and one that only a log with events of buck2's memory-pressure scheduler has
    if let Some(guard) = sel_run.and_then(|r| r.guard.as_ref()) {
        out["trace"]["guard"] = guard.clone();
    }
    // and one that only a command with rows for its own steps has
    if let Some(steps) = sel_run.and_then(|r| r.steps.as_ref()) {
        out["trace"]["steps"] = steps.clone();
    }

    if let Some(e) = &f.x.source_error {
        for &topic in TOPICS.iter().filter(|&&topic| requested(topic)) {
            out.insert(topic.replace('-', "_"), refused(vec![e.clone()]));
        }
        return Value::Object(out);
    }

    // second-pass coverage feeds several envelopes
    let matched = f
        .sel
        .iter()
        .filter(|&&e| {
            f.x.args
                .get(f.ev[e as usize] as usize)
                .is_some_and(|a| a.decoded)
        })
        .count() as u64;
    let unmatched = nsel - matched;
    let args_cov = ("actions-with-args", matched, nsel);
    let args_lim = || {
        if unmatched > 0 {
            vec![format!(
                "{} action(s) did not re-decode on the second pass",
                unmatched
            )]
        } else {
            Vec::new()
        }
    };
    let part = if unmatched > 0 {
        "partial"
    } else {
        "available"
    };

    if asked("command-profile") {
        let value = match sel_run.and_then(|r| r.command_profile.as_ref()) {
            None => refused(vec![
                "no validated command profile was recorded for the selected run; \
                 action timestamps cannot reconstruct Buck's command-wide profile"
                    .to_owned(),
            ]),
            Some(profile) => match serde_json::to_value(profile) {
                Err(error) => refused(vec![format!(
                    "command profile could not be serialized: {error}"
                )]),
                Ok(data) => {
                    let incomplete = profile.has_incomplete_evidence();
                    let mut limitations = profile.warnings.clone();
                    limitations.push(
                        "Recorded command intervals, Buck critical-path model weights, and \
                         daemon-wide counters have different scopes; do not add them as \
                         exclusive wall-time phases or attribute daemon counters to actions."
                            .to_owned(),
                    );
                    if incomplete {
                        limitations.push(
                            "The profile reports rejected, dropped, or otherwise qualified evidence; \
                             consult its counters and warnings before interpreting missing data."
                                .to_owned(),
                        );
                    }
                    qq.seal(
                        Dep::Trace,
                        Claim::Measurement,
                        if incomplete { "partial" } else { "available" },
                        Vec::new(),
                        limitations,
                        data,
                    )
                }
            },
        };
        out.insert("command_profile".into(), value);
    }

    if asked("action-detail") {
        out.insert("action_detail".into(), action_detail(f, ta.action, &qq));
    }

    if asked("overview") {
        let o = analyses::overview_facts(f);
        let chain = stitch().map(|(b, st)| dag::chain_from_bundle(b, st));
        let overview_quality = stitch().map_or_else(|| qq.clone(), |(_, st)| qq.stitched(st));
        let rows = if nsel == 0 {
            command_rows(f)
        } else {
            analyses::overview_rows(f, &o, chain.as_ref(), &analyses::fmt_when_utc)
        };
        let lims = args_lim();
        out.insert(
            "overview".into(),
            overview_quality.seal(
                if g.is_some() { Dep::Graph } else { Dep::Trace },
                Claim::Measurement,
                part,
                if nsel == 0 {
                    Vec::new()
                } else {
                    vec![args_cov]
                },
                lims,
                Value::Array(
                    rows.into_iter()
                        .map(|r| json!({"key": r.key, "value": r.value, "link": r.link}))
                        .collect(),
                ),
            ),
        );
    }

    if asked("breakdown") {
        let rows = analyses::breakdown(f);
        out.insert(
            "breakdown".into(),
            qq.seal(
                Dep::Trace,
                Claim::Measurement,
                part,
                vec![args_cov],
                args_lim(),
                Value::Array(
                    rows.iter()
                        .map(|r| {
                            json!({
                                "type": r.ty, "actions": r.count, "total_us": r.total_us,
                                "share_pct": r.share_pct, "avg_us": r.avg_us,
                            })
                        })
                        .collect(),
                ),
            ),
        );
    }

    if asked("rule-sites") {
        let all = analyses::rule_sites(f, usize::MAX);
        let shown = all.len().min(analyses::RULE_SITES_N);
        let rows = &all[..shown];
        let with_cat = f.sel.iter().filter(|&&e| f.src(e).is_some()).count() as u64;
        let mut lims = args_lim();
        if with_cat < nsel {
            lims.push(format!("{} action(s) carry no category", nsel - with_cat));
        }
        // a machine-readable surface must not truncate invisibly
        if shown < all.len() {
            lims.push(format!("showing {shown} of {} categories", all.len()));
        }
        out.insert(
            "rule_sites".into(),
            qq.seal(
                Dep::Trace,
                Claim::Measurement,
                if with_cat < nsel { "partial" } else { part },
                vec![("actions-with-category", with_cat, nsel.max(1))],
                lims,
                Value::Array(
                    rows.iter()
                        .map(|r| {
                            json!({
                                "category": r.rule, "actions": r.count,
                                "total_us": r.total_us, "share_pct": r.share_pct,
                            })
                        })
                        .collect(),
                ),
            ),
        );
    }

    if asked("peers") {
        let ps = analyses::peer_stats(f);
        let rows = ps.table(f);
        out.insert(
            "peers".into(),
            qq.seal(
                Dep::Trace,
                Claim::Measurement,
                part,
                vec![args_cov],
                args_lim(),
                Value::Array(
                    rows.iter()
                        .map(|r| {
                            json!({
                                "category": r.cat, "actions": r.n, "p50_us": r.p50_us,
                                "p90_us": r.p90_us, "max_us": r.max_us, "total_us": r.total_us,
                            })
                        })
                        .collect(),
                ),
            ),
        );
    }

    if asked("stall") {
        let r = analyses::stall_audit(f);
        let mut lims = Vec::new();
        if r.with_stages < r.nacts {
            lims.push(format!(
                "{} action(s) carry no stage data; their time cannot be attributed",
                r.nacts - r.with_stages
            ));
        }
        out.insert(
            "stall".into(),
            qq.seal(
                Dep::Trace,
                Claim::Measurement,
                if r.with_stages < r.nacts {
                    "partial"
                } else {
                    "available"
                },
                vec![(
                    "actions-with-stages",
                    r.with_stages as u64,
                    r.nacts.max(1) as u64,
                )],
                lims,
                json!({
                    "total_dur_us": r.total_dur,
                    "staged_us": r.staged,
                    "cohorts": r.cohorts.iter().map(|c| json!({
                        "n": c.n,
                        "typical_dur_us": c.dur_typ,
                        "t0_us": tr.t0_abs.saturating_add(c.t0),
                        "t1_us": tr.t0_abs.saturating_add(c.t1),
                        "staged_frac": c.staged_frac,
                        "lost_us": c.lost_us,
                        "sample": f.name(c.sample),
                    })).collect::<Vec<_>>(),
                }),
            ),
        );
    }

    if asked("critical-path") {
        match g {
            None => out.insert(
                "critical_path".into(),
                match sel_run
                    .and_then(|r| r.command_profile.as_ref())
                    .and_then(|p| p.critical_path.as_ref())
                    .filter(|path| !path.entries.is_empty())
                {
                    Some(path) => reported_critical_path(tr, path),
                    None => refused(vec![
                        "needs the dependency graph (recorded with --log-action-graph); a \
                         graph that could not be used was left out with a warning on stderr"
                            .into(),
                    ]),
                },
            ),
            Some(_) => match stitch() {
                Some((b, st)) => {
                    let c = dag::chain_from_bundle(b, st);
                    out.insert(
                        "critical_path".into(),
                        qq.stitched(st).seal(
                            Dep::Graph,
                            Claim::LongestPath,
                            "available",
                            Vec::new(),
                            Vec::new(),
                            json!({
                                "summed_node_duration_us": b.dag.t1,
                                "cp_us": c.cp_us,
                                "steps": c.entries.len(),
                                // build-level execution-admission band:
                                // client-side queueing, parallel-lane
                                // time — do not read as wall
                                "exec_slot": analyses::exec_slot_overview(f).map(|o| json!({
                                    "actions": o.n,
                                    "submit_us": o.submit_us,
                                    "exec_slot_wait_us": o.sem_us,
                                    "actions_over_1s": o.over_1s,
                                    "actions_over_10s": o.over_10s,
                                    "max_us": o.max_us,
                                })),
                                "path": c.entries.iter().map(|en| {
                                    let e = &b.events[en.ev];
                                    json!({
                                        "target": e.name,
                                        "start_us": e.ts,
                                        "duration_us": en.us,
                                        "cache_hit": e.has_cache,
                                    })
                                }).collect::<Vec<_>>(),
                            }),
                        ),
                    )
                }
                _ => out.insert(
                    "critical_path".into(),
                    refused(vec!["nothing to stitch for the selected run".into()]),
                ),
            },
        };
    }

    if asked("longest") {
        let idx = analyses::longest(f, topk);
        // of the actions of a command that ran none, there is nothing to say
        let mut coverage = Vec::from_iter((nsel != 0).then_some(args_cov));
        coverage.extend(analyses::shown_of_each_kind(f, &idx, |_| true));
        out.insert(
            "longest".into(),
            qq.seal(
                Dep::Trace,
                Claim::Measurement,
                part,
                coverage,
                args_lim(),
                Value::Array(idx.iter().map(|&act| data_moved_json(f, act)).collect()),
            ),
        );
    }

    if asked("top-memory") {
        let rows = analyses::top_memory(f, analyses::TOP_MEMORY_N);
        if rows.is_empty() {
            out.insert(
                "top_memory".into(),
                refused({
                    let mut lims = args_lim();
                    lims.push("No decoded action in the selected run, and no test of its command, carries a positive peak-memory measurement; absent data is not zero memory use.".to_owned());
                    lims
                }),
            );
        } else {
            let with = f
                .sel
                .iter()
                .filter(|&&e| f.args(e).maxrss.unwrap_or(0) != 0)
                .count();
            // the tests of the command are ranked with its actions
            let tests: Vec<usize> = f
                .own()
                .filter(|&act| f.own_work(act) != Some(analyses::OwnWork::Step))
                .collect();
            let tests_with = tests
                .iter()
                .filter(|&&act| f.x.action_args(act).maxrss.unwrap_or(0) != 0)
                .count();
            let mut coverage = Vec::new();
            if nsel != 0 {
                coverage.push(("actions-with-maxrss", with as u64, nsel));
            }
            if !tests.is_empty() {
                coverage.push(("tests-with-maxrss", tests_with as u64, tests.len() as u64));
            }
            let shown: Vec<usize> = rows.iter().map(|row| row.act).collect();
            let has_a_figure = |act: usize| f.x.action_args(act).maxrss.unwrap_or(0) != 0;
            coverage.extend(analyses::shown_of_each_kind(f, &shown, has_a_figure));
            let short = with < nsel as usize || tests_with < tests.len();
            out.insert(
                "top_memory".into(),
                qq.seal(
                    Dep::Trace,
                    Claim::Measurement,
                    if short { "partial" } else { part },
                    coverage,
                    {
                        let mut lims = args_lim();
                        // of the kind that it is said of: the table ranks each by itself
                        let of_the_actions = match (tests.is_empty(), with) {
                            (true, _) => "ranking covers measured actions only",
                            (false, 0) => "the ranking is of the tests alone",
                            (false, _) => {
                                "of the actions, the ranking covers the measured ones only"
                            }
                        };
                        if with < nsel as usize {
                            lims.push(format!("{} action(s) carry no positive peak-memory measurement; {of_the_actions}", nsel - with as u64));
                        }
                        if tests_with < tests.len() {
                            lims.push(format!("{} test(s) carry no positive peak-memory measurement; of the tests, the ranking covers the measured ones only", tests.len() - tests_with));
                        }
                        if rows.iter().any(|row| row.own.is_some()) {
                            lims.push(analyses::TEST_MEMORY_IS.to_owned());
                        }
                        lims
                    },
                    Value::Array(
                        rows.iter()
                            .map(|r| {
                                // what the row is, in the place of the kind of thing an
                                // action built
                                let (key, kind) = match r.own {
                                    Some(own) => ("what", own.in_json()),
                                    None => ("type", r.ty),
                                };
                                json!({
                                    "target": r.target, "maxrss_bytes": r.maxrss,
                                    key: kind, "duration_us": r.dur_us,
                                    "exec_us": r.exec_us, "category": r.rule,
                                })
                            })
                            .collect(),
                    ),
                ),
            );
        }
    }

    if asked("re-queue") {
        match analyses::queue_overview(f) {
            None => out.insert(
                "re_queue".into(),
                refused(vec![
                    "no action carries stages.queue_us (not an RE build, or a producer \
                     without stage data)"
                        .into(),
                ]),
            ),
            Some(q) => out.insert(
                "re_queue".into(),
                qq.seal(
                    Dep::Trace,
                    Claim::Measurement,
                    if q.covered < q.total {
                        "partial"
                    } else {
                        "available"
                    },
                    vec![(
                        "actions-with-queue-stage",
                        q.covered as u64,
                        q.total.max(1) as u64,
                    )],
                    if q.covered < q.total {
                        vec![format!(
                            "{} action(s) recorded no queue stage (absent is not zero)",
                            q.total - q.covered
                        )]
                    } else {
                        Vec::new()
                    },
                    json!({
                        "total_us": q.total_us,
                        "measured_actions": q.covered,
                        "actions_with_positive_wait": q.waited,
                        "mean_us": q.mean_us,
                        "p90_us": q.p90_us,
                        "max_us": q.max_us,
                        "max_target": f.name(q.max_ev),
                    }),
                ),
            ),
        };
    }

    if asked("admission") {
        let value = match analyses::exec_slot_overview(f) {
            None => refused(vec!["No selected action carries execution-admission measurements; absence is not zero wait and does not establish the producer version.".into()]),
            Some(o) => qq.seal(
                Dep::Trace,
                Claim::Measurement,
                if o.n < nsel as usize { "partial" } else { part },
                vec![("actions-with-admission-measurements", o.n as u64, nsel)],
                vec!["Client-side execution admission, not the RE server queue. Sums overlap across actions and are not build wall time; measured zero waits remain included.".into()],
                json!({
                    "actions": o.n,
                    "submit_us": o.submit_us,
                    "exec_slot_wait_us": o.sem_us,
                    "actions_over_1s": o.over_1s,
                    "actions_over_10s": o.over_10s,
                    "max_us": o.max_us,
                }),
            ),
        };
        out.insert("admission".into(), value);
    }

    if asked("whatif") {
        match g {
            None => out.insert(
                "whatif".into(),
                refused(vec![
                    "needs the dependency graph (recorded with --log-action-graph)".into(),
                ]),
            ),
            Some(_) => match stitch() {
                None => out.insert(
                    "whatif".into(),
                    refused(vec!["nothing to stitch for the selected run".into()]),
                ),
                Some((b, st)) => {
                    let si = simulation(b);
                    let rep = sim::standard_whatifs(b, si);
                    let full = rep.n_with_stages == rep.n_action_nodes;
                    let mut lims = vec![
                        "cp-replay: the change to the dependency floor under otherwise \
                         recorded durations; scheduling overheads sit on top"
                            .to_owned(),
                    ];
                    if !full {
                        lims.push(format!(
                            "{} action node(s) carry no stage data and keep their observed \
                             durations where that scenario's measurements are absent",
                            rep.n_action_nodes - rep.n_with_stages
                        ));
                    }
                    out.insert(
                        "whatif".into(),
                        qq.stitched(st).seal(
                            Dep::Graph,
                            Claim::Savings,
                            if full { "available" } else { "partial" },
                            vec![(
                                "action-nodes-with-stages",
                                rep.n_with_stages as u64,
                                rep.n_action_nodes.max(1) as u64,
                            )],
                            lims,
                            json!({
                                "base_cp_us": rep.base_cp_us,
                                "summed_node_duration_us": rep.t1_us,
                                "scenarios": rep.rows.iter().map(|r| json!({
                                    "label": r.label,
                                    "status": if !r.is_priced() { "refused" } else if r.coverage.is_some_and(|(n, d)| n < d) { "partial" } else { "available" },
                                    "coverage": r.coverage.map(|(n, d)| json!({"scope": "scenario-observations", "numerator": n, "denominator": d})),
                                    "cp_us": r.is_priced().then_some(r.cp_us),
                                    "saved_us": r.is_priced().then_some(r.saved_us),
                                    "saved_pct": r.is_priced().then(|| if rep.base_cp_us > 0 {
                                        100.0 * r.saved_us as f64 / rep.base_cp_us as f64
                                    } else { 0.0 }),
                                    "n_modified": r.is_priced().then_some(r.n_modified),
                                    "estimate": "cp-replay",
                                    "basis": r.basis,
                                    "note": r.note,
                                    "missing_measurements": (!r.is_priced()).then_some("No relevant recorded measurements; zero savings is not established."),
                                })).collect::<Vec<_>>(),
                            }),
                        ),
                    )
                }
            },
        };
    }

    if asked("cp-rank") {
        let v = match g {
            None => refused(vec![
                "needs the dependency graph (recorded with --log-action-graph)".into(),
            ]),
            Some(_) => match stitch() {
                None => refused(vec!["nothing to stitch for the selected run".into()]),
                Some((b, st)) => {
                    let qg = qq.stitched(st);
                    let name_of = |node: u32| -> String {
                        b.node_ev[node as usize]
                            .map(|e| b.events[e].name.clone())
                            .unwrap_or_default()
                    };
                    let lims = vec![
                        "cp-replay: the change to the dependency floor under otherwise \
                         recorded durations; scheduling overheads sit on top"
                            .to_owned(),
                        "per-step sensitivities do not sum: removing one step changes \
                         every other step's shadow path"
                            .to_owned(),
                    ];
                    if cprank.scale.is_some() && cprank.simulate.is_none() {
                        refused(vec!["--scale requires --simulate; it does not alter --simulate-config or the ranked list".into()])
                    } else if cprank.simulate.is_some() && cprank.config.is_some() {
                        refused(vec![
                            "Choose --simulate or --simulate-config, not both".into(),
                        ])
                    } else if cprank.scale.is_some_and(|s| !s.is_finite() || s < 0.0) {
                        refused(vec![
                            "--scale must be a finite nonnegative multiplier".into(),
                        ])
                    } else if let Some(cfg) = &cprank.config {
                        if cfg != "free-admission" {
                            refused(vec![format!(
                                "--simulate-config: unknown config `{cfg}` (known: free-admission)"
                            )])
                        } else {
                            let si = simulation(b);
                            let (recorded, total) = sim::admission_coverage(si);
                            if recorded == 0 {
                                refused(vec!["free-admission cannot be priced: no action node carries execution-admission measurements (absent is not zero wait)".into()])
                            } else {
                                let base_cp = b.dag.cp;
                                let (w, n_modified) = sim::w_free_admission(si);
                                let (cp, path) = sim::replay_path(&b.dag, &w);
                                qg.seal(
                                Dep::Graph,
                                Claim::Savings,
                                if recorded < total { "partial" } else { "available" },
                                vec![("action-nodes-with-admission-measurements", recorded as u64, total as u64)],
                                {
                                    let mut lims = lims;
                                    if recorded < total {
                                        lims.push(format!("{} action node(s) carry no admission measurements and keep their recorded durations", total - recorded));
                                    }
                                    lims
                                },
                                json!({"simulate": {
                                    "config": "free-admission",
                                    "n_modified": n_modified,
                                    "base_cp_us": base_cp,
                                    "cp_us": cp,
                                    "saved_us": base_cp - cp,
                                    "estimate": "cp-replay",
                                    "note": "Hypothetical removal of recorded client admission counters, floored at recorded execution. Other durations and dependencies remain fixed; changing a real concurrency limit also changes contention, which this model does not simulate.",
                                    "new_cp_path": path.iter().take(topk).map(|&n| json!({
                                        "target": name_of(n),
                                        "duration_us": b.dag.weight_us[n as usize],
                                        "simulated_duration_us": w[n as usize],
                                    })).collect::<Vec<_>>(),
                                    "new_cp_steps": path.len(),
                                    "new_cp_rows_shown": path.len().min(topk),
                                    "new_cp_path_truncated": path.len() > topk,
                                }}),
                            )
                            }
                        }
                    } else if let Some(pat) = &cprank.simulate {
                        match simulation_node(b, pat) {
                            Err(error) => refused(vec![error]),
                            Ok(node) => {
                                let scale = cprank.scale.unwrap_or(0.0);
                                let w_node = (b.dag.weight_us[node as usize] as f64 * scale) as i64;
                                let s = sim::simulate_node(
                                    b,
                                    node,
                                    w_node,
                                    &format!("{:.0}%", scale * 100.0),
                                );
                                qg.seal(
                                    Dep::Graph,
                                    Claim::Savings,
                                    "available",
                                    Vec::new(),
                                    lims,
                                    json!({"simulate": {
                                        "target": name_of(node),
                                        "matched": 1,
                                        "node": node,
                                        "action_index": b.dag.act_of_node[node as usize],
                                        "scale": scale,
                                        "duration_us": b.dag.weight_us[node as usize],
                                        "simulated_duration_us": w_node,
                                        "base_cp_us": s.base_cp_us,
                                        "cp_us": s.cp_us,
                                        "saved_us": s.base_cp_us - s.cp_us,
                                        "estimate": "cp-replay",
                                        "new_cp_path": s.path.iter().take(topk).map(|&n| json!({
                                            "target": name_of(n),
                                            "duration_us": b.dag.weight_us[n as usize],
                                            "simulated_duration_us": if n == node {
                                                w_node
                                            } else {
                                                b.dag.weight_us[n as usize]
                                            },
                                        })).collect::<Vec<_>>(),
                                        "new_cp_steps": s.path.len(),
                                        "new_cp_rows_shown": s.path.len().min(topk),
                                        "new_cp_path_truncated": s.path.len() > topk,
                                    }}),
                                )
                            }
                        }
                    } else {
                        let rep = sim::cp_rank_topk(b, topk);
                        qg.seal(
                            Dep::Graph,
                            Claim::Savings,
                            "available",
                            Vec::new(),
                            lims,
                            json!({
                                "base_cp_us": rep.base_cp_us,
                                "cp_steps": rep.cp_steps,
                                "rows_shown": rep.rows.len(),
                                "rows_truncated": rep.rows.len() < rep.cp_steps,
                                "rows": rep.rows.iter().enumerate().map(|(i, r)| json!({
                                    "rank": i + 1,
                                    "target": name_of(r.node),
                                    "duration_us": r.dur_us,
                                    "exec_slot_wait_us": f.x.args
                                        .get(r.act as usize)
                                        .and_then(|a| a.admission_recorded.then_some(a.exec_sem_wait_us)),
                                    "pct_of_cp": if rep.base_cp_us > 0 {
                                        100.0 * r.dur_us as f64 / rep.base_cp_us as f64
                                    } else { 0.0 },
                                    "save_eliminated_us": r.save_elim_us,
                                    "save_at_50pct_us": r.save_half_us,
                                    "saved_pct": if rep.base_cp_us > 0 {
                                        100.0 * r.save_elim_us as f64 / rep.base_cp_us as f64
                                    } else { 0.0 },
                                    "estimate": "cp-replay",
                                })).collect::<Vec<_>>(),
                            }),
                        )
                    }
                }
            },
        };
        out.insert("cp_rank".into(), v);
    }

    if asked("cp-cascade") {
        let v = if cprank.simulate.is_some() || cprank.scale.is_some() || cprank.config.is_some() {
            refused(vec![
                "cp-cascade starts from recorded weights: --simulate, --scale and \
                 --simulate-config are not supported for this topic; use the GUI \
                 cascade to start from a composed override scenario"
                    .to_owned(),
            ])
        } else {
            match g {
                None => refused(vec![
                    "needs the dependency graph (recorded with --log-action-graph)".into(),
                ]),
                Some(_) => match stitch() {
                    None => refused(vec!["nothing to stitch for the selected run".into()]),
                    Some((b, st)) => {
                        let mut lims = vec![
                            "cp-replay: changes to the dependency critical path under otherwise \
                             recorded durations, not measured build-wall savings; scheduling \
                             and resource contention are not simulated"
                                .to_owned(),
                        ];
                        if ta.cascade_steps > sim::MAX_CASCADE_STEPS {
                            lims.push(format!(
                                "requested {} removals; cp-cascade is capped at {}",
                                ta.cascade_steps,
                                sim::MAX_CASCADE_STEPS
                            ));
                        }
                        qq.stitched(st).seal(
                            Dep::Graph,
                            Claim::Savings,
                            "available",
                            Vec::new(),
                            lims,
                            cascade_json(tr, b, ta.cascade_steps, topk),
                        )
                    }
                },
            }
        };
        out.insert("cp_cascade".into(), v);
    }
    if asked("retries") {
        let v = match analyses::retry_census(f, topk) {
            None => refused(vec!["no action in this run ran more than once".into()]),
            Some(c) => {
                let classified = (c.concurrent + c.rerun) as u64;
                let count_only = c
                    .extra_attempts
                    .saturating_sub(c.concurrent + c.rerun + c.unknown);
                let mut lims = vec![
                    "attempt statuses come from the log's per-attempt command \
                     records; captures older than that carry counts only"
                        .to_owned(),
                    "`lost_us` is the discarded attempts' command elapsed time as buck2 \
                     measured it (client queueing and download included), not worker \
                     occupancy"
                        .to_owned(),
                    "fates describe timing, not causality: `concurrent` overlaps the winner; \
                     `rerun` ended before it started; `unknown` lacks a comparable interval. \
                     `delay_us` sums classified pre-winner command elapsed budgets, not a \
                     bound on total build delay: concurrent, unknown and count-only attempts \
                     may also affect it. `client-interval` requires both client starts and \
                     their own valid command durations inside the action; `duration-overflow` \
                     only proves overlap when two valid durations cannot fit sequentially"
                        .to_owned(),
                ];
                if c.unknown > 0 {
                    lims.push(format!(
                        "{} discarded attempt(s) have no comparable interval; their \
                         fate is unknown",
                        c.unknown
                    ));
                }
                if count_only > 0 {
                    lims.push(format!(
                        "{count_only} discarded attempt(s) carry only a retry count with \
                         no attempt record"
                    ));
                }
                qq.seal(Dep::Trace, Claim::Measurement,
                    if classified < c.extra_attempts as u64 {
                        "partial"
                    } else {
                        "available"
                    },
                    vec![
                        ("actions-that-retried", c.actions as u64, nsel.max(1)),
                        (
                            "discarded-attempts-with-known-fate",
                            classified,
                            c.extra_attempts.max(1) as u64,
                        ),
                        (
                            "discarded-attempts-with-exact-interval",
                            c.exact_fates as u64,
                            c.extra_attempts.max(1) as u64,
                        ),
                    ],
                    lims,
                    json!({
                        "actions": c.actions,
                        "extra_attempts": c.extra_attempts,
                        "retried_duration_us": c.retried_dur_us,
                        "concurrent": c.concurrent,
                        "rerun": c.rerun,
                        "unknown": c.unknown,
                        "exact_fates": c.exact_fates,
                        "delay_us": c.delay_us,
                        "by_status": c.by_status.iter().map(|(k, n, ex)| json!({
                            "status": k, "actions": n, "extra_attempts": ex,
                        })).collect::<Vec<_>>(),
                        "by_category": c.by_category.iter().map(|(k, n, ex)| json!({
                            "category": k, "actions": n, "extra_attempts": ex,
                        })).collect::<Vec<_>>(),
                        "categories_shown": c.by_category.len(),
                        "categories_truncated": c.by_category.len() < c.n_categories,
                        "lost_us": c.lost_us,
                        "rows_shown": c.rows.len().min(topk),
                        "rows_truncated": c.rows.len() > topk,
                        "rows": c.rows.iter().take(topk).map(|r| json!({
                            "target": f.name(r.ev),
                            "attempts": r.tries,
                            "lost_us": r.lost_us,
                            "delay_us": r.delay_us,
                            "duration_us": f.act(r.ev).dur,
                            "discarded": r.attempts.iter().zip(&r.fates).map(|(at, (ft, basis))| json!({
                                "status": at.status,
                                "duration_us": at.dur_recorded.then_some(at.dur_us),
                                "executor_start_us": at.start_recorded.then_some(at.start_us),
                                "executor_start_clock": "executor epoch microseconds; may differ from the client clock",
                                "client_start_us": at.client_start_us,
                                "elastic_capacity": at.elastic.then_some(true),
                                "fate": ft.as_str(),
                                "fate_basis": basis.as_str(),
                            })).collect::<Vec<_>>(),
                        })).collect::<Vec<_>>(),
                    }),
                )
            }
        };
        out.insert("retries".into(), v);
    }

    if asked("findings") {
        let built = stitch();
        let rep = match built {
            Some((b, _)) => {
                let si = simulation(b);
                let d = findings::DagCtx::new(b, si);
                findings::findings(f, Some(&d))
            }
            None => findings::findings(f, None),
        };
        let mut lims = vec![
            "cp-replay opportunities are dependency-floor deltas; bound rows are upper \
             bounds, not replays"
                .to_owned(),
        ];
        if built.is_none() {
            lims.push(
                "no dependency graph: every opportunity degrades to a bound or none".to_owned(),
            );
        }
        if rep.with_stages < rep.nacts {
            lims.push(format!(
                "{} action(s) carry no stage data",
                rep.nacts - rep.with_stages
            ));
        }
        let qg = built.map(|(_, st)| qq.stitched(st));
        out.insert(
            "findings".into(),
            qg.as_ref().unwrap_or(&qq).seal(
                Dep::Graph,
                Claim::Savings,
                if built.is_none() || rep.with_stages < rep.nacts {
                    "partial"
                } else {
                    "available"
                },
                vec![(
                    "actions-with-stages",
                    rep.with_stages as u64,
                    rep.nacts.max(1) as u64,
                )],
                lims,
                json!({
                    "base_cp_us": rep.base_cp_us,
                    "rows_shown": rep.rows.len().min(topk),
                    "rows_truncated": rep.n_found > rep.rows.len().min(topk),
                    "findings": rep.rows.iter().take(topk).map(|r| json!({
                        "class": r.class,
                        "title": r.title,
                        "target": r.ev.map(|e| f.name(e)),
                        "cost_us": r.cost_us,
                        "opportunity_us": r.opportunity_us,
                        "estimate": r.estimate,
                        "detail": r.detail,
                    })).collect::<Vec<_>>(),
                }),
            ),
        );
    }

    if asked("blast") {
        let blast_json = |bl: &blast::Blast| {
            json!({
                "label": bl.label,
                "actions": bl.n_actions,
                "descendant_path_us": bl.warm_wall_us,
                "downstream_actions": bl.downstream_actions,
                "downstream_cache_hits": bl.downstream_cache_hits,
                "downstream_work_us": bl.downstream_work_us,
            })
        };
        let lims = || {
            vec![
                "Recorded descendant reachability and path cost, not an incremental-build forecast. Dependency reachability does not prove invalidation. Cached actions keep their recorded hit durations; execution on a miss is not estimated. Startup and analysis are outside this action graph."
                    .to_owned(),
            ]
        };
        let labeled = f.sel.iter().filter(|&&e| f.args(e).label.is_some()).count() as u64;
        match stitch() {
            None => {
                out.insert(
                    "blast".into(),
                    refused(vec![
                        "needs the dependency graph (recorded with --log-action-graph)".into(),
                    ]),
                );
            }
            Some((b, st)) => {
                let bi = blast::BlastIndex::new(b, tr, f.x);
                let data = match ta.target {
                    Some(q) => match bi.resolve(f.x, q) {
                        Err(e) => {
                            out.insert("blast".into(), refused(vec![format!("{e:#}")]));
                            None
                        }
                        Ok(l) => {
                            let mut vis = Vec::new();
                            match bi.blast_of(b, f.x, l, &mut vis, 1) {
                                Some(bl) => Some(json!({"target": blast_json(&bl)})),
                                None => {
                                    out.insert("blast".into(), refused(vec!["The selected label has no mapped actions in this dependency graph.".into()]));
                                    None
                                }
                            }
                        }
                    },
                    None => {
                        let top = bi.top_candidates(b, f.x, topk);
                        Some(json!({
                            "candidates": top.iter().map(blast_json).collect::<Vec<_>>(),
                        }))
                    }
                };
                if let Some(data) = data {
                    out.insert(
                        "blast".into(),
                        qq.stitched(st).seal(
                            Dep::Graph,
                            Claim::DescendantPath,
                            if labeled < nsel {
                                "partial"
                            } else {
                                "available"
                            },
                            vec![("actions-with-target-label", labeled, nsel.max(1))],
                            {
                                let mut lims = lims();
                                if ta.target.is_none() && topk > blast::MAX_CANDIDATES {
                                    lims.push(format!("Descendant analysis evaluates at most {} candidate labels to bound graph walks; use --target for a specific label.", blast::MAX_CANDIDATES));
                                }
                                if labeled < nsel {
                                    lims.push(format!("{} action(s) carry no target label and cannot be selected by label; no historical miss duration is inferred", nsel - labeled));
                                }
                                lims
                            },
                            data,
                        ),
                    );
                }
            }
        }
    }

    if asked("upload") {
        match crate::upload::upload_report(f) {
            None => {
                out.insert(
                    "upload".into(),
                    refused(vec![
                        "No selected action carries an input-upload stage or upload breakdown. The cause of absent measurements is not recorded."
                            .into(),
                    ]),
                );
            }
            Some(r) => {
                out.insert(
                    "upload".into(),
                    qq.seal(
                        Dep::Trace,
                        Claim::Measurement,
                        if r.n_with_breakdown < r.n_upload_actions || r.n_breakdown_without_stage > 0
                            || r.subs.iter().any(|s| s.n_measured < r.n_with_breakdown)
                            || r.absent_measured < r.n_with_breakdown {
                            "partial"
                        } else {
                            "available"
                        },
                        vec![(
                            "uploading-actions-with-breakdown",
                            r.n_with_breakdown as u64,
                            r.n_upload_actions.max(1) as u64,
                        )],
                        {
                            let mut lims = vec!["Client-side phase counters sum overlapping action time, not build wall time. Permit wait is admission, not transfer; unmeasured remainder has no established cause. Percentiles summarize positive observations; measured zeros are counted separately. Rejected fields are excluded individually from measurement counts and totals, not replaced by zeros.".into()];
                            if r.n_with_breakdown < r.n_upload_actions {
                                lims.push(format!("{} uploading action(s) lack phase breakdowns; absence is not zero", r.n_upload_actions - r.n_with_breakdown));
                            }
                            if r.n_breakdown_without_stage > 0 {
                                lims.push(format!("{} action(s) have a phase breakdown without a positive upload stage and are excluded from the uploading population", r.n_breakdown_without_stage));
                            }
                            lims
                        },
                        json!({
                            "stage_sum_us": r.stage_sum_us,
                            "uploading_actions": r.n_upload_actions,
                            "actions_with_breakdown": r.n_with_breakdown,
                            "breakdowns_without_upload_stage": r.n_breakdown_without_stage,
                            "sub_stages": (0..crate::upload::SUB_N).map(|i| {
                                let s = &r.subs[i];
                                json!({
                                    "label": crate::upload::SUB_CHIP[i],
                                    "n": s.n,
                                    "n_measured": s.n_measured,
                                    "n_zero": s.n_zero,
                                    "sum_us": (s.n_measured > 0).then_some(s.sum_us),
                                    "p50_us": (s.n_measured > 0).then_some(s.p50_us),
                                    "p90_us": (s.n_measured > 0).then_some(s.p90_us),
                                    "p99_us": (s.n_measured > 0).then_some(s.p99_us),
                                    "max_us": (s.n_measured > 0).then_some(s.max_us),
                                    "max_action": s.max_ev.map(|e| f.name(e)),
                                })
                            }).collect::<Vec<_>>(),
                            "digests_absent": (r.absent_measured > 0).then_some(r.absent),
                            "actions_with_digests_absent": r.absent_measured,
                            "top_permit_waits_truncated": r.n_waits > r.top_wait.len().min(topk),
                            "top_permit_waits": r.top_wait.iter().take(topk).map(|&(e, w)| json!({
                                "action": f.name(e), "sem_wait_us": w,
                            })).collect::<Vec<_>>(),
                            "uploads_beside_local_attempt_truncated": r.local_race.len() > topk,
                            "uploads_beside_local_attempt": r.local_race.iter().take(topk).map(|&(e, gather)| json!({
                                "action": f.name(e), "gathering_us": gather,
                            })).collect::<Vec<_>>(),
                        }),
                    ),
                );
            }
        }
    }
    if asked("health") {
        // the trace's own warnings already carry the capture strings;
        // this topic adds only the graph, stitch and pairing ones, so no
        // string appears twice
        let hq = if g.is_some() {
            stitch().map(|(_, st)| qq.stitched(st))
        } else {
            None
        };
        let hq = hq.as_ref().unwrap_or(&qq);
        out.insert(
            "health".into(),
            envelope(
                if hq.capture_complete() && hq.graph_complete() {
                    "available"
                } else {
                    "partial"
                },
                None,
                hq.coverage(Dep::Graph),
                hq.graph_limitations(),
                json!({
                    "warnings": tr.health.warnings,
                    "parse_ms": tr.parse_ms,
                    "index_ms": tr.index_ms,
                    "extras_unmatched": unmatched,
                    "file_extras_unmatched": f.x.unmatched,
                    "outcome": sel_run.map(|r| r.outcome.as_str()),
                    "dep_capture": sel_run.and_then(|r| r.dep_capture.as_ref()).map(|c| {
                        let mut v = c.to_json();
                        v["complete"] = json!(c.is_complete());
                        v
                    }),
                    "graph": g.map(|g| {
                        let cov = g.meta.coverage.clone().unwrap_or_default();
                        json!({
                            "declared": {
                                "nodes": cov.nodes, "edges": cov.edges,
                                "action_rows": cov.action_rows, "join_rows": cov.join_rows,
                                "dangling_deps": cov.dangling_deps,
                                "dangling_tsets": cov.dangling_tsets,
                            },
                            "loaded": {
                                "rows": g.n_rows, "edges": g.n_edges,
                                "dropped_lines": g.dropped_lines,
                                "dropped_interior": g.dropped_interior,
                                "bad_rows": g.bad_rows,
                                "undefined_joins": g.undefined_joins,
                                "undefined_deps": g.undefined_deps,
                                "targets_in_cycles": g.targets_in_cycles,
                            },
                            "dep_capture": cov.dep_capture.as_ref().map(|c| c.to_json()),
                        })
                    }),
                }),
            ),
        );
    }

    Value::Object(out)
}

fn command_rows(f: &Facts) -> Vec<analyses::OverviewRow> {
    let mut rows = Vec::new();
    let mut add = |key, value| {
        rows.push(analyses::OverviewRow {
            key,
            value,
            link: None,
        })
    };
    if let Some(run) = f
        .run
        .as_deref()
        .and_then(|id| f.tr.runs.iter().find(|r| r.run == id))
    {
        add("Command ID", run.run.clone());
        if let Some(argv) = &run.argv {
            add("Invocation", argv.clone());
        }
        add("Outcome", run.outcome.as_str().to_owned());
        if let Some(profile) = &run.command_profile {
            if let Some(kind) = &profile.command_kind {
                add("Command", kind.clone());
            }
            if let Some(error) = &profile.result_error {
                add("Diagnostic", error.clone());
            }
            match (
                profile.command_start_offset_us,
                profile.command_end_offset_us,
            ) {
                (Some(start), Some(end)) => match end.checked_sub(start).filter(|&d| d >= 0) {
                    Some(span) => add("Command span", analyses::fmt_dur(span)),
                    None => add(
                        "Command span",
                        "inconsistent: the recorded end precedes the start".into(),
                    ),
                },
                _ => add("Command span", "not fully recorded".into()),
            }
            for phase in &profile.phases {
                add("Recorded phase", phase_line(phase));
            }
        }
        let memory = analyses::tests_memory(f);
        if let Some(tests) =
            analyses::tests_overview(run.tests.as_ref(), run.clock(f.tr.t0_abs), memory)
        {
            for row in analyses::tests_rows(tests) {
                add(row.key, row.value);
            }
        }
        if let Some(held) = analyses::guard_overview(run.guard.as_ref()) {
            add("Memory holds", held.row);
        }
        let profile = run.command_profile.as_ref();
        if let Some(steps) = analyses::steps_overview(run.steps.as_ref(), profile) {
            add(analyses::OWN_WORK_ROW, steps);
        }
    }
    add("Action analyses", "not applicable: no completed actions recorded; use --json=command-profile for retained command evidence".into());
    rows
}

/// One recorded command phase for `--stats`. Spans of one kind overlap and stay open while
/// waiting on other work, so their sum is neither work nor wall time; the union of the spans
/// comes first when it is exact.
fn phase_line(phase: &crate::command_profile::PhaseSummary) -> String {
    let active = phase
        .active_us()
        .map(|us| format!("{} with observed activity; ", analyses::fmt_dur(us)))
        .unwrap_or_default();
    format!(
        "{}: {} completed spans; {active}{} total span time (spans overlap and include waiting)",
        phase.kind,
        phase.completed,
        analyses::fmt_dur(phase.total_duration_us)
    )
}

/// The `--stats` text: the overview rows plus the top of each table —
/// the same analyses as `--json`, rendered for a terminal.
pub fn stats_text(tr: &Trace, f: &Facts, g: Option<&Graph>, run: Option<&str>) -> String {
    if let Some(e) = &f.x.source_error {
        return format!("refused: {e}\n");
    }
    if f.sel.is_empty() {
        let mut text: String = command_rows(f)
            .into_iter()
            .map(|r| format!("{:18} {}\n", r.key, r.value))
            .collect();
        append_health_text(&mut text, tr, run, g, None);
        return text;
    }
    let mut s = String::new();
    let o = analyses::overview_facts(f);
    let built = g.and_then(|g| dag::build_full(tr, g, run));
    let chain = built.as_ref().map(|(b, st)| dag::chain_from_bundle(b, st));
    for r in analyses::overview_rows(f, &o, chain.as_ref(), &analyses::fmt_when_utc) {
        s.push_str(&format!("{:18} {}\n", r.key, r.value));
    }
    s.push('\n');
    let b = analyses::breakdown(f);
    if !b.is_empty() {
        s.push_str("work by type:\n");
        for r in b.iter().take(7) {
            s.push_str(&format!(
                "  {:10} {:>8} actions  {:>12}  {:>3}%\n",
                r.ty,
                analyses::fmt_n(r.count as f64),
                analyses::fmt_dur(r.total_us),
                r.share_pct
            ));
        }
    }
    let rs = analyses::rule_sites(f, 5);
    if !rs.is_empty() {
        s.push_str("top categories:\n");
        for r in &rs {
            s.push_str(&format!(
                "  {:28} {:>8} actions  {:>12}  {:>3}%\n",
                r.rule,
                analyses::fmt_n(r.count as f64),
                analyses::fmt_dur(r.total_us),
                r.share_pct
            ));
        }
    }
    if let Some(q) = analyses::queue_overview(f) {
        s.push_str(&format!(
            "RE queue: {} of {} actions have measurements (zeros included); mean {}, p90 {}, max {} ({})\n",
            analyses::fmt_n(q.covered as f64),
            analyses::fmt_n(q.total as f64),
            analyses::fmt_dur(q.mean_us),
            analyses::fmt_dur(q.p90_us),
            analyses::fmt_dur(q.max_us),
            f.name(q.max_ev)
        ));
    }
    if let Some(o) = analyses::exec_slot_overview(f) {
        s.push_str(&format!(
            "execution admission: {} summed submit time, {} recorded permit wait across {} measured actions; {} waited >1s, {} >10s, max {} (parallel action time, not build wall)\n",
            analyses::fmt_dur(o.submit_us),
            analyses::fmt_dur(o.sem_us),
            analyses::fmt_n(o.n as f64),
            analyses::fmt_n(o.over_1s as f64),
            analyses::fmt_n(o.over_10s as f64),
            analyses::fmt_dur(o.max_us),
        ));
    }
    if let Some(c) = analyses::retry_census(f, 3) {
        let count_only = c
            .extra_attempts
            .saturating_sub(c.concurrent + c.rerun + c.unknown);
        let count_note = if count_only > 0 {
            format!(
                ", {} with only a retry count",
                analyses::fmt_n(count_only as f64)
            )
        } else {
            String::new()
        };
        s.push_str(&format!(
            "retries: {} actions re-ran ({} extra attempts: {} ran alongside the \
             winner, {} died before the re-run, {} with no comparable interval{}), {} of \
             command time on discarded attempts, classified pre-winner elapsed budget {} \
             (not a build-delay bound); worst {} \
             attempts ({})\n",
            analyses::fmt_n(c.actions as f64),
            analyses::fmt_n(c.extra_attempts as f64),
            analyses::fmt_n(c.concurrent as f64),
            analyses::fmt_n(c.rerun as f64),
            analyses::fmt_n(c.unknown as f64),
            count_note,
            analyses::fmt_dur(c.lost_us),
            analyses::fmt_dur(c.delay_us),
            c.rows.first().map(|r| r.tries).unwrap_or(0),
            c.rows.first().map(|r| f.name(r.ev)).unwrap_or("")
        ));
    }
    let sa = analyses::stall_audit(f);
    s.push_str(&format!(
        "stage coverage: {} of {} actions carry stage data ({:.0}% of work attributed)\n",
        analyses::fmt_n(sa.with_stages as f64),
        analyses::fmt_n(sa.nacts as f64),
        sa.staged as f64 / sa.total_dur.max(1) as f64 * 100.0
    ));
    for c in sa.cohorts.iter().take(3) {
        s.push_str(&format!(
            "  DURATION COHORT: {} actions of ~{} with {:.0}% stage coverage — {} unclassified (sum of actions), {} first-to-last window (e.g. {})\n",
            c.n,
            analyses::fmt_dur(c.dur_typ),
            c.staged_frac * 100.0,
            analyses::fmt_dur(c.lost_us),
            analyses::fmt_dur(c.t1.saturating_sub(c.t0).max(0)),
            f.name(c.sample)
        ));
    }
    if !sa.cohorts.is_empty() {
        s.push_str(
            "  (Grouping by similar durations does not establish overlap or a shared cause. Unclassified time is not measured idle, CPU, or wait time.)\n",
        );
    }
    append_health_text(&mut s, tr, run, g, built.as_ref().map(|(_, st)| st));
    s
}

fn append_health_text(
    text: &mut String,
    tr: &Trace,
    run: Option<&str>,
    g: Option<&Graph>,
    st: Option<&dag::DagStats>,
) {
    let q = quality::Quality::assess(tr, run, g);
    let q = st.map_or_else(|| q.clone(), |st| q.stitched(st));
    let mut warnings = tr.health.warnings.clone();
    warnings.extend(q.capture_limitations());
    warnings.extend(q.graph_limitations());
    let mut seen = std::collections::HashSet::new();
    for warning in warnings {
        if seen.insert(warning.clone()) {
            text.push_str(&format!("warning: {warning}\n"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdata as fixture;

    /// The headless pipeline over a fixture pair, the way main.rs runs it.
    fn run_export(trace: &str, graph: Option<&str>, want: &[&str]) -> Value {
        let tr = crate::parse::parse(trace).unwrap();
        let x = analyses::load_extras(&tr);
        let run = tr.runs.first().map(|r| r.run.clone());
        let f = Facts::for_run(&tr, &x, run.as_deref()).unwrap();
        let g = graph.map(|p| crate::graph::load_graph(p).unwrap());
        let want: Vec<String> = want.iter().map(|w| (*w).to_owned()).collect();
        export(
            &tr,
            &f,
            g.as_ref(),
            run.as_deref(),
            &want,
            10,
            &TopicArgs::default(),
        )
    }

    fn has_lim(v: &Value, needle: &str) -> bool {
        v["limitations"]
            .as_array()
            .is_some_and(|a| a.iter().any(|l| l.as_str().unwrap().contains(needle)))
    }

    fn cov(v: &Value, scope: &str) -> Option<(u64, u64)> {
        v["coverage"]
            .as_array()?
            .iter()
            .find(|c| c["scope"] == scope)
            .map(|c| {
                (
                    c["numerator"].as_u64().unwrap(),
                    c["denominator"].as_u64().unwrap(),
                )
            })
    }

    fn trace_rows(rows: &[Value]) -> (Trace, analyses::Extras) {
        let (path, _scratch) = crate::scratch_path("export-review-trace.json");
        let body = rows
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&path, format!("[\n{body}\n]\n")).unwrap();
        let tr = crate::parse::parse(path.to_str().unwrap()).unwrap();
        let x = analyses::load_extras(&tr);
        (tr, x)
    }

    #[test]
    fn a_phase_sum_is_not_reported_as_work() {
        let phase = crate::command_profile::PhaseSummary {
            kind: "Materialization".into(),
            completed: 3,
            total_duration_us: 9_000_000,
            union_intervals: vec![[0, 2_000_000]],
            union_complete: true,
            ..Default::default()
        };
        let line = phase_line(&phase);
        assert!(
            line.contains("2.00s with observed activity") && line.contains("9.00s total span time"),
            "the union leads and the overlapping sum is named for what it is: {line}"
        );
        assert!(!line.contains("work"), "{line}");
    }

    #[test]
    fn ambiguous_detail_names_disclose_candidates_not_shown() {
        for count in [3, 10] {
            let rows: Vec<_> = (0..count)
                .map(|i| {
                    json!({
                        "ph":"X", "cat":"recipe", "name":"duplicate", "ts":i, "dur":1,
                    })
                })
                .collect();
            let (tr, x) = trace_rows(&rows);
            let f = Facts::for_run(&tr, &x, None).unwrap();
            let error = detail_action(&f, "duplicate").unwrap_err();
            assert!(error.contains(&format!("({count} actions)")), "{error}");
            assert_eq!(error.contains("(+2 more)"), count == 10, "{error}");
        }
    }

    /// A command that compiled, listed tests, ran three test processes and waited for
    /// another command: `tests` leaves out the rows of its tests and of its wait.
    fn rows_of_a_test_command(tests: bool) -> Vec<Value> {
        let test = |name: &str, dur: i64, peak: Option<i64>| {
            json!({
                "ph":"X", "cat":"test", "name":name, "ts":1300, "dur":dur,
                "args":{"run":"r", "src":"test_run", "maxrss":peak, "test":{"what":"run"}},
            })
        };
        let mut rows = vec![
            json!({"ph":"M", "cat":"run", "name":"run_start", "ts":1000, "args":{"run":"r"}}),
            json!({
                "ph":"X", "cat":"recipe", "name":"compile", "ts":1000, "dur":150,
                "args":{"run":"r", "src":"cxx_compile", "maxrss":11000, "exec_us":140},
            }),
            json!({
                "ph":"X", "cat":"recipe", "name":"small", "ts":1010, "dur":10,
                "args":{"run":"r", "src":"cxx_compile", "maxrss":2500},
            }),
        ];
        if tests {
            rows.extend([
                json!({
                    "ph":"X", "cat":"test", "name":"alpha_test (test listing)", "ts":1200,
                    "dur":20,
                    "args":{"run":"r", "src":"test_listing", "maxrss":500,
                            "test":{"what":"listing"}},
                }),
                test("alpha_test (test: A)", 200, Some(2800)),
                test("alpha_test (test: B)", 180, Some(2500)),
                test("alpha_test (test: C)", 170, None),
                json!({
                    "ph":"X", "cat":"command", "name":"waited for another command",
                    "ts":1000, "dur":400,
                    "args":{"run":"r", "step":{"what":"ExclusiveCommandWait"}},
                }),
            ]);
        }
        rows.push(
            json!({"ph":"M", "cat":"run", "name":"run_end", "ts":2000, "args":{"run":"r", "exit":0}}),
        );
        rows
    }

    /// What `--json` gives for `topics` of the trace of `rows`, with `action` asked for.
    fn exported(rows: &[Value], topics: &[&str], action: Option<&str>) -> Value {
        exported_first(rows, topics, action, 10)
    }

    /// [`exported`], with `--topk=<topk>`.
    fn exported_first(rows: &[Value], topics: &[&str], action: Option<&str>, topk: usize) -> Value {
        // the file of the trace is there for as long as a row is read from it again
        let (path, _scratch) = crate::scratch_path("tables-trace.json");
        let body: Vec<String> = rows.iter().map(Value::to_string).collect();
        std::fs::write(&path, format!("[\n{}\n]\n", body.join("\n"))).unwrap();
        let tr = crate::parse::parse(path.to_str().unwrap()).unwrap();
        let x = analyses::load_extras(&tr);
        let f = Facts::for_run(&tr, &x, None).unwrap();
        let want: Vec<String> = topics.iter().map(|topic| (*topic).to_owned()).collect();
        let args = TopicArgs {
            action,
            ..Default::default()
        };
        export(&tr, &f, None, None, &want, topk, &args)
    }

    /// The tables that rank the rows of a command have its tests and its own steps beside
    /// its actions. The row of an action is what it is without them, key for key, and the
    /// row of a test or a step says what it is under a key that no row of an action has.
    #[test]
    fn the_tables_have_the_tests_and_the_steps_of_a_command_beside_its_actions() {
        let topics = ["longest", "top-memory"];
        let with = exported(&rows_of_a_test_command(true), &topics, None);
        let without = exported(&rows_of_a_test_command(false), &topics, None);
        let rows = |value: &Value, topic: &str| value[topic]["data"].as_array().unwrap().clone();
        let named = |rows: &[Value], name: &str| {
            let row = rows.iter().find(|row| row["target"] == name);
            row.unwrap_or_else(|| panic!("no row of {name}")).clone()
        };
        let said = |rows: &[Value]| -> Vec<(String, String)> {
            let word = |row: &Value, key: &str| row[key].as_str().unwrap_or("-").to_owned();
            let what = |row: &Value| format!("{}/{}", word(row, "type"), word(row, "what"));
            rows.iter()
                .map(|row| (word(row, "target"), what(row)))
                .collect()
        };
        let pairs = |rows: &[(&str, &str)]| -> Vec<(String, String)> {
            let pair = |(name, what): &(&str, &str)| ((*name).to_owned(), (*what).to_owned());
            rows.iter().map(pair).collect()
        };

        // by how long each took: the wait first, and the three processes before the compile
        let longest = rows(&with, "longest");
        assert_eq!(
            said(&longest),
            pairs(&[
                ("waited for another command", "-/step"),
                ("alpha_test (test: A)", "-/test"),
                ("alpha_test (test: B)", "-/test"),
                ("alpha_test (test: C)", "-/test"),
                ("compile", "object/-"),
                ("alpha_test (test listing)", "-/test listing"),
                ("small", "object/-"),
            ])
        );
        // by its peak memory, each that has one: of two with one figure, the action first
        let top_memory = rows(&with, "top_memory");
        assert_eq!(
            said(&top_memory),
            pairs(&[
                ("compile", "object/-"),
                ("alpha_test (test: A)", "-/test"),
                ("small", "object/-"),
                ("alpha_test (test: B)", "-/test"),
                ("alpha_test (test listing)", "-/test listing"),
            ])
        );
        assert_eq!(
            named(&top_memory, "alpha_test (test: A)")["maxrss_bytes"],
            2800
        );
        assert_eq!(
            named(&top_memory, "alpha_test (test: A)")["category"],
            "test_run"
        );

        // the row of an action is the one that a command with no test and no step has
        for (topic, table) in [("longest", &longest), ("top_memory", &top_memory)] {
            let alone = rows(&without, topic);
            assert_eq!(
                said(&alone),
                pairs(&[("compile", "object/-"), ("small", "object/-")])
            );
            for action in ["compile", "small"] {
                // but for its lane: the wait is in the first lane, and the actions after it
                let mut beside = named(table, action);
                let alone = named(&alone, action);
                if topic == "longest" {
                    let lane = |row: &Value| row["lane"].as_u64().unwrap();
                    assert_eq!(lane(&beside), lane(&alone) + 1, "{action}");
                    beside["lane"] = alone["lane"].clone();
                }
                assert_eq!(beside, alone, "{topic} {action}");
                assert!(beside.get("what").is_none(), "{topic} {action}");
            }
        }
        // the keys of the row of an action, and what they hold
        assert_eq!(
            without["longest"]["data"][0],
            json!({
                "target": "compile", "start_us": 1000, "duration_us": 150, "lane": 0,
                "failed": false, "cache_hit": false, "category": "cxx_compile",
                "type": "object", "bytes_in": null, "bytes_out": null,
                "uploaded_bytes": null, "worker_bytes_in": null, "worker_bytes_out": null,
            })
        );
        assert_eq!(
            without["top_memory"]["data"][0],
            json!({
                "target": "compile", "maxrss_bytes": 11000, "type": "object",
                "duration_us": 150, "exec_us": 140, "category": "cxx_compile",
            })
        );
        // and those of the row of a test: `what` in the place of `type`
        assert_eq!(
            named(&longest, "alpha_test (test: A)"),
            json!({
                "target": "alpha_test (test: A)", "start_us": 1300, "duration_us": 200,
                "lane": 1, "failed": false, "cache_hit": false, "category": "test_run",
                "what": "test", "bytes_in": null, "bytes_out": null,
                "uploaded_bytes": null, "worker_bytes_in": null, "worker_bytes_out": null,
            })
        );
        assert_eq!(
            named(&top_memory, "alpha_test (test listing)"),
            json!({
                "target": "alpha_test (test listing)", "maxrss_bytes": 500,
                "what": "test listing", "duration_us": 20, "exec_us": null,
                "category": "test_listing",
            })
        );
        assert_eq!(
            without["top_memory"]["coverage"],
            json!([{"scope": "actions-with-maxrss", "numerator": 2, "denominator": 2}])
        );
        assert_eq!(without["top_memory"]["status"], "available");

        assert_eq!(
            without["longest"]["coverage"],
            json!([{"scope": "actions-with-args", "numerator": 2, "denominator": 2}])
        );

        // How many of the tests have a figure is said beside how many of the actions do,
        // and of each kind how many of the rows that were ranked the table has.
        assert_eq!(
            with["top_memory"]["coverage"],
            json!([
                {"scope": "actions-with-maxrss", "numerator": 2, "denominator": 2},
                {"scope": "tests-with-maxrss", "numerator": 3, "denominator": 4},
                {"scope": "actions-shown", "numerator": 2, "denominator": 2},
                {"scope": "tests-shown", "numerator": 3, "denominator": 3},
            ])
        );
        assert_eq!(
            with["longest"]["coverage"],
            json!([
                {"scope": "actions-with-args", "numerator": 2, "denominator": 2},
                {"scope": "actions-shown", "numerator": 2, "denominator": 2},
                {"scope": "tests-shown", "numerator": 4, "denominator": 4},
                {"scope": "steps-shown", "numerator": 1, "denominator": 1},
            ])
        );
        assert_eq!(with["top_memory"]["status"], "partial");
        // what is not ranked is said of the kind that it is, and what the figure of a test is
        assert_eq!(
            with["top_memory"]["limitations"],
            json!([
                "1 test(s) carry no positive peak-memory measurement; of the tests, the \
                 ranking covers the measured ones only",
                analyses::TEST_MEMORY_IS,
            ])
        );
        assert_eq!(without["top_memory"]["limitations"], json!([]));
    }

    /// What the table of the most memory does not rank is said of the kind that it is.
    /// The table of a command with tests ranks each kind by itself, so the sentence about
    /// its actions is about its actions alone.
    #[test]
    fn what_is_not_ranked_is_said_of_its_kind() {
        let unmeasured = |tests: bool| {
            let mut rows = rows_of_a_test_command(tests);
            let small = rows.iter_mut().find(|row| row["name"] == "small");
            let args = small.expect("the row of the action").get_mut("args");
            args.and_then(Value::as_object_mut)
                .unwrap()
                .remove("maxrss");
            exported(&rows, &["top-memory"], None)["top_memory"]["limitations"].clone()
        };
        assert_eq!(
            unmeasured(false),
            json!([
                "1 action(s) carry no positive peak-memory measurement; ranking covers \
                    measured actions only"
            ])
        );
        // a command of which no action has a figure: its table is of its tests
        let mut none = rows_of_a_test_command(true);
        for row in none.iter_mut().filter(|row| row["cat"] == "recipe") {
            let args = row.get_mut("args").and_then(Value::as_object_mut);
            args.unwrap().remove("maxrss");
        }
        let none = exported(&none, &["top-memory"], None);
        assert_eq!(
            none["top_memory"]["limitations"][0],
            "2 action(s) carry no positive peak-memory measurement; the ranking is of the tests \
             alone"
        );
        assert_eq!(
            unmeasured(true),
            json!([
                "1 action(s) carry no positive peak-memory measurement; of the actions, the \
                 ranking covers the measured ones only",
                "1 test(s) carry no positive peak-memory measurement; of the tests, the \
                 ranking covers the measured ones only",
                analyses::TEST_MEMORY_IS,
            ])
        );
    }

    /// Each kind is ranked by itself, and `--topk` is how many rows of each kind the list
    /// of what took longest has: the tests of a command, whose rows are as long as their
    /// waits, leave its longest actions in the list. `coverage` says how many of each kind
    /// the list has. Of an action and a test of one length, the action is first.
    #[test]
    fn the_list_of_what_took_longest_has_the_first_rows_of_each_kind() {
        let named = |value: &Value| -> Vec<String> {
            let rows = value["longest"]["data"].as_array().unwrap();
            let name = |row: &Value| row["target"].as_str().unwrap().to_owned();
            rows.iter().map(name).collect()
        };
        let rows = rows_of_a_test_command(true);
        let one = exported_first(&rows, &["longest"], None, 1);
        assert_eq!(
            named(&one),
            [
                "waited for another command",
                "alpha_test (test: A)",
                "compile"
            ]
        );
        assert_eq!(
            one["longest"]["coverage"],
            json!([
                {"scope": "actions-with-args", "numerator": 2, "denominator": 2},
                {"scope": "actions-shown", "numerator": 1, "denominator": 2},
                {"scope": "tests-shown", "numerator": 1, "denominator": 4},
                {"scope": "steps-shown", "numerator": 1, "denominator": 1},
            ])
        );
        assert_eq!(one["longest"]["status"], "available");

        // a command with actions alone: its list is cut as one list, as it was
        let alone = exported_first(&rows_of_a_test_command(false), &["longest"], None, 1);
        assert_eq!(named(&alone), ["compile"]);
        assert_eq!(
            alone["longest"]["coverage"],
            json!([{"scope": "actions-with-args", "numerator": 2, "denominator": 2}])
        );

        // A build with more actions than the list has room for, whose command did
        // something of its own that took less than the shortest action in the list: the
        // list is what it is without that, rows and coverage, and so says nothing of kinds.
        let step = rows.iter().find(|row| row["cat"] == "command");
        let step = step.expect("the row of the command's own work");
        let with_a_step = |took: i64, topk: usize| {
            let mut step = step.clone();
            // before the actions, so that it is in the way of none of them
            (step["ts"], step["dur"]) = (json!(10), json!(took));
            let mut rows = rows_of_a_test_command(false);
            rows.insert(1, step);
            exported_first(&rows, &["longest"], None, topk)
        };
        let compile = alone["longest"]["data"][0]["duration_us"].as_i64().unwrap();
        assert_eq!(with_a_step(compile - 1, 1)["longest"], alone["longest"]);
        // one that took as long as that action is in the list, after it
        let as_long = with_a_step(compile, 1);
        assert_eq!(named(&as_long), ["compile", "waited for another command"]);
        assert_eq!(
            as_long["longest"]["coverage"],
            json!([
                {"scope": "actions-with-args", "numerator": 2, "denominator": 2},
                {"scope": "actions-shown", "numerator": 1, "denominator": 2},
                {"scope": "steps-shown", "numerator": 1, "denominator": 1},
            ])
        );
        // and where the list has room for every action, so is one that took a microsecond
        let all = with_a_step(1, 2);
        assert_eq!(named(&all).len(), 3);
        assert_eq!(named(&all)[2], "waited for another command");
        // Beside tests, a part that took less than the shortest action in the list is not
        // in it either, and the coverage says that none of the one is.
        let mut brief = rows_of_a_test_command(true);
        let step = brief.iter_mut().find(|row| row["cat"] == "command");
        step.expect("the row of the command's own work")["dur"] = json!(1);
        let brief = exported_first(&brief, &["longest"], None, 1);
        assert_eq!(named(&brief), ["alpha_test (test: A)", "compile"]);
        assert_eq!(
            brief["longest"]["coverage"][3],
            json!({"scope": "steps-shown", "numerator": 0, "denominator": 1})
        );
        // the contract says so, and that `--topk` is not how many rows Top memory has
        for contract in crate::with_each_line_end(include_str!("../docs/contract.md")) {
            let contract = contract.split_whitespace().collect::<Vec<_>>().join(" ");
            for said in [
                "a part of the command's own work is in it only where it took at least as \
                 long as the shortest action that is",
                "Where a table has a row that is no action, `coverage` says how many rows of",
                "`steps-shown`, which is 0 of some where every part of the command's own \
                 work took less than the shortest action in the list",
                "A table of actions alone is the table that it always was, one list cut at \
                 N, with no such counts",
                "in the window and in `--json=top-memory`, whatever `--topk` says",
            ] {
                assert!(contract.contains(said), "docs/contract.md: {said}");
            }
        }

        // the compile and a test process of one length
        let mut tied = rows_of_a_test_command(true);
        let process = tied
            .iter_mut()
            .find(|row| row["name"] == "alpha_test (test: C)");
        let process = process.expect("the row of the test process");
        process["dur"] = json!(150);
        let tied = exported(&tied, &["longest"], None);
        assert_eq!(
            named(&tied)[2..5],
            ["alpha_test (test: B)", "compile", "alpha_test (test: C)"]
        );
    }

    /// A command that ran tests and no action has the tables that rank its rows, and no
    /// table of what is worked out from actions.
    #[test]
    fn a_command_that_ran_no_action_has_the_tables_of_its_tests_and_steps() {
        let no_action = |row: &&Value| row["cat"] != "recipe";
        let rows: Vec<Value> = rows_of_a_test_command(true);
        let rows: Vec<Value> = rows.iter().filter(no_action).cloned().collect();
        let value = exported(&rows, &["longest", "top-memory", "breakdown"], None);
        let names = |topic: &str| -> Vec<String> {
            let rows = value[topic]["data"].as_array().unwrap();
            let name = |row: &Value| row["target"].as_str().unwrap().to_owned();
            rows.iter().map(name).collect()
        };
        assert_eq!(
            names("longest"),
            [
                "waited for another command",
                "alpha_test (test: A)",
                "alpha_test (test: B)",
                "alpha_test (test: C)",
                "alpha_test (test listing)",
            ]
        );
        assert_eq!(
            names("top_memory"),
            [
                "alpha_test (test: A)",
                "alpha_test (test: B)",
                "alpha_test (test listing)",
            ]
        );
        // of the actions that there are none of, nothing is said
        assert_eq!(
            value["top_memory"]["coverage"],
            json!([
                {"scope": "tests-with-maxrss", "numerator": 3, "denominator": 4},
                {"scope": "tests-shown", "numerator": 3, "denominator": 3},
            ])
        );
        assert_eq!(value["breakdown"]["status"], "refused");

        // where no row has a figure, the refusal is about the tests as about the actions
        let mut unmeasured = rows_of_a_test_command(true);
        for row in &mut unmeasured {
            if let Some(args) = row["args"].as_object_mut() {
                args.remove("maxrss");
            }
        }
        let refused = exported(&unmeasured, &["top-memory"], None);
        assert_eq!(refused["top_memory"]["status"], "refused");
        assert!(has_lim(
            &refused["top_memory"],
            "No decoded action in the selected run, and no test of its command, carries a \
             positive peak-memory measurement; absent data is not zero memory use."
        ));

        // a command with steps alone has the one table: no step has a peak memory
        let steps_only: Vec<Value> = rows
            .iter()
            .filter(|row| row["cat"] != "test")
            .cloned()
            .collect();
        let value = exported(&steps_only, &["longest", "top-memory"], None);
        assert_eq!(value["longest"]["data"][0]["what"], "step");
        assert_eq!(
            value["longest"]["coverage"],
            json!([{"scope": "steps-shown", "numerator": 1, "denominator": 1}])
        );
        assert_eq!(value["top_memory"]["status"], "refused");
        let why = value["top_memory"]["limitations"][0].as_str().unwrap();
        assert!(why.starts_with("Not applicable: this command recorded no completed actions."));

        // and a command with no row at all has neither, as it had
        let bare: Vec<Value> = rows
            .iter()
            .filter(|row| row["ph"] == "M")
            .cloned()
            .collect();
        let value = exported(&bare, &["longest", "top-memory"], None);
        for topic in ["longest", "top_memory"] {
            assert_eq!(value[topic]["status"], "refused", "{topic}");
            let why = value[topic]["limitations"][0].as_str().unwrap();
            assert!(why.starts_with("Not applicable: this command recorded no completed actions."));
        }
    }

    /// The detail of a test of a command, and of one of its own steps, is found by its name
    /// as the detail of an action is, and says what it is the detail of.
    #[test]
    fn the_detail_of_a_test_or_a_step_is_found_by_its_name() {
        let rows = rows_of_a_test_command(true);
        let detail = |action: &str| {
            exported(&rows, &["action-detail"], Some(action))["action_detail"].clone()
        };
        for (name, what) in [
            ("alpha_test (test: A)", Some("test")),
            ("alpha_test (test listing)", Some("test listing")),
            ("waited for another command", Some("step")),
            ("compile", None),
        ] {
            let found = detail(name);
            assert_ne!(found["status"], "refused", "{name}: {found}");
            assert_eq!(found["data"]["target"], name);
            assert_eq!(found["data"]["what"].as_str(), what, "{name}");
        }
        assert_eq!(detail("alpha_test (test: A)")["data"]["duration_us"], 200);
        // A part of the command's own work has no states, by what it is: its detail is
        // whole, and says nothing of a record that lacks them or of an older record.
        let step = detail("waited for another command");
        assert_eq!(step["status"], "available");
        assert_eq!(step["limitations"], json!([OWN_WORK_HAS_NO_STATES]));
        let activity = &step["data"]["activity"];
        assert_eq!(activity["evidence"], "none by design");
        assert_eq!(activity["complete_observation_list"], true);
        assert_eq!(activity["diagnosis"], OWN_WORK_HAS_NO_STATES);
        assert_eq!(activity["spans"], json!([]));
        assert_eq!(step["data"]["stage_lines"], Value::Null);
        let said = step["data"]["rows"].as_array().unwrap();
        let keys: Vec<&str> = said
            .iter()
            .map(|row| row["key"].as_str().unwrap())
            .collect();
        assert_eq!(keys, ["Category", "Started", "Wall time"]);
        assert_eq!(said[0]["value"], "the command's own work, not an action");
        assert_eq!(said[1]["value"], "at the start of the command");
        // the record of an action or of a test that has no states does lack them
        for with_states in ["compile", "alpha_test (test: A)"] {
            let found = detail(with_states);
            assert_eq!(found["status"], "partial", "{with_states}");
            assert!(
                has_lim(&found, "activity intervals not recorded"),
                "{with_states}"
            );
            assert!(!has_lim(&found, "the command's own work"), "{with_states}");
        }
        // by its number too, which is its place among all the rows
        let place = detail("alpha_test (test: B)")["data"]["action_index"]
            .as_u64()
            .unwrap();
        let again = detail(&format!("action:{place}"));
        assert_eq!(again["data"]["target"], "alpha_test (test: B)");
        assert_eq!(again["data"]["what"], "test");
        // a name that no row has is not found, and neither is a number that no row has
        for missing in ["alpha_test (test: Z)", "action:99"] {
            assert_eq!(detail(missing)["status"], "refused", "{missing}");
        }
        // a name can be that of a test or of a part of the command's own work
        assert_eq!(
            detail("alpha_test (test: Z)")["limitations"][0],
            "No action, test or part of the command's own work has the exact name \
             `alpha_test (test: Z)` in the selected run"
        );
        // what a number can name is said as it is: a test and a step have one too
        assert_eq!(
            detail("action:99")["limitations"][0],
            "--action=action:N must name a row of the selected run: an action, a test or a part \
             of the command's own work"
        );

        // a command that ran no action finds its tests all the same
        let no_action: Vec<Value> = rows
            .iter()
            .filter(|row| row["cat"] != "recipe")
            .cloned()
            .collect();
        let found = exported(&no_action, &["action-detail"], Some("alpha_test (test: A)"));
        assert_eq!(found["action_detail"]["data"]["what"], "test");
    }

    #[test]
    fn retries_report_display_limits_and_count_only_attempts() {
        let rows: Vec<_> = ["b", "a"]
            .into_iter()
            .map(|name| {
                json!({
                    "ph":"X", "cat":"recipe", "name":name, "ts":0, "dur":10,
                    "args":{"src":name, "tries":2},
                })
            })
            .collect();
        let (tr, x) = trace_rows(&rows);
        let f = Facts::for_run(&tr, &x, None).unwrap();
        for topk in [1, 20] {
            let value = export(
                &tr,
                &f,
                None,
                None,
                &["retries".into()],
                topk,
                &TopicArgs::default(),
            );
            let d = &value["retries"]["data"];
            assert_eq!(d["rows_shown"], topk.min(2));
            assert_eq!(d["categories_shown"], topk.min(2));
            assert_eq!(d["rows_truncated"], topk == 1);
            assert_eq!(d["categories_truncated"], topk == 1);
        }
        assert!(stats_text(&tr, &f, None, None).contains("2 with only a retry count"));
    }

    #[test]
    fn findings_and_permit_waits_respect_topk() {
        // Twelve waits: more than the census keeps, so even --topk=20 is a truncated list.
        let rows: Vec<_> = (0..12)
            .map(|i| {
                json!({
                    "ph":"X", "cat":"recipe", "name":format!("a{i}"), "ts":0, "dur":10_000_000,
                    "args":{
                        "stages":{"input_upload_us":6_000_000},
                        "re":{"iu_sem_wait_us":5_000_000, "iu_cas_call_us":1_000_000},
                    },
                })
            })
            .collect();
        let (tr, x) = trace_rows(&rows);
        let f = Facts::for_run(&tr, &x, None).unwrap();
        for topk in [1, 20] {
            let value = export(
                &tr,
                &f,
                None,
                None,
                &["findings".into(), "upload".into()],
                topk,
                &TopicArgs::default(),
            );
            let findings = &value["findings"]["data"];
            let shown = findings["findings"].as_array().unwrap().len();
            assert!(shown <= topk, "{findings}");
            assert_eq!(findings["rows_shown"], shown);
            let waits = &value["upload"]["data"]["top_permit_waits"];
            assert_eq!(waits.as_array().unwrap().len(), topk.min(10), "{waits}");
            assert_eq!(value["upload"]["data"]["top_permit_waits_truncated"], true);
        }
    }

    #[test]
    fn upload_json_lists_uploads_that_waited_beside_a_local_attempt() {
        let (tr, x) = trace_rows(&[json!({
            "ph":"X", "cat":"recipe", "name":"raced", "ts":0, "dur":90_000_000,
            "args":{
                "stages":{"input_upload_us":71_000_000},
                "re":{
                    "iu_materialize_us":69_000_000,
                    "cancelled_stages":[{"name":"Local.MaterializeInputs","ts":1,"dur":83_000_000}],
                },
            },
        })]);
        let f = Facts::for_run(&tr, &x, None).unwrap();
        let value = export(
            &tr,
            &f,
            None,
            None,
            &["upload".into(), "findings".into()],
            20,
            &TopicArgs::default(),
        );
        let data = &value["upload"]["data"];
        assert_eq!(
            data["uploads_beside_local_attempt"],
            json!([{"action": "raced", "gathering_us": 69_000_000}]),
            "{data}"
        );
        assert_eq!(data["uploads_beside_local_attempt_truncated"], false);
        let findings = value["findings"]["data"]["findings"].as_array().unwrap();
        assert!(
            findings
                .iter()
                .any(|f| f["class"] == "local_race_upload_wait"),
            "{findings:?}"
        );
    }

    #[test]
    fn the_header_and_the_overview_count_the_failures_and_cache_hits_of_the_selected_run() {
        let mut tr = crate::parse::parse(&fixture("smoke-trace.json")).unwrap();
        // one failure more: the fixture has one failure and one cache hit
        let y = tr.names.iter().position(|n| n == "y (rustc emit)").unwrap();
        for act in tr.acts.iter_mut().filter(|a| a.name as usize == y) {
            act.flags |= F_FAILED;
        }
        let x = analyses::load_extras(&tr);
        let f = Facts::for_run(&tr, &x, None).unwrap();
        let value = export(
            &tr,
            &f,
            None,
            None,
            &["overview".into()],
            10,
            &TopicArgs::default(),
        );
        assert_eq!(value["trace"]["failed"], 2);
        assert_eq!(value["trace"]["cache_hits"], 1);
        assert_eq!(value["trace"]["span_us"], 900);
        let overview = value["overview"]["data"].to_string();
        assert!(overview.contains("; 2 failed action(s)"), "{overview}");
    }

    #[test]
    fn upload_breakdown_without_stage_has_nonzero_coverage_denominator() {
        let (tr, x) = trace_rows(&[json!({
            "ph":"X", "cat":"recipe", "name":"upload", "ts":0, "dur":10,
            "args":{"re":{"iu_sem_wait_us":1}},
        })]);
        let f = Facts::for_run(&tr, &x, None).unwrap();
        let value = export(
            &tr,
            &f,
            None,
            None,
            &["upload".into()],
            20,
            &TopicArgs::default(),
        );
        let topic = &value["upload"];
        assert_eq!(topic["status"], "partial", "{topic}");
        assert!(
            topic["coverage"]
                .as_array()
                .unwrap()
                .iter()
                .all(|c| c["denominator"].as_u64().unwrap() > 0)
        );
    }

    #[test]
    fn blast_discloses_candidate_cap_without_refusing_large_topk() {
        let tr = crate::parse::parse(&fixture("smoke-trace.json")).unwrap();
        let x = analyses::load_extras(&tr);
        let f = Facts::for_run(&tr, &x, None).unwrap();
        let g = crate::graph::load_graph(&fixture("smoke-graph.jsonl")).unwrap();
        let v = export(
            &tr,
            &f,
            Some(&g),
            None,
            &["blast".into()],
            1000,
            &TopicArgs::default(),
        );
        assert_ne!(v["blast"]["status"], "refused", "{v}");
        assert!(has_lim(&v["blast"], "at most 20"), "{v}");
    }

    const GRAPH_TOPICS: &[&str] = &[
        "critical-path",
        "whatif",
        "cp-rank",
        "cp-cascade",
        "findings",
        "blast",
    ];
    const TRACE_TOPICS: &[&str] = &["overview", "breakdown", "peers", "longest"];

    #[test]
    fn action_detail_reproduces_positioned_evidence_without_extras_or_graph() {
        let t = fixture("activity-trace.json");
        let tr = crate::parse::parse(&t).unwrap();
        let x = analyses::Extras::default();
        let f = Facts::for_run(&tr, &x, None).unwrap();
        let get = |action| {
            export(
                &tr,
                &f,
                None,
                None,
                &["action-detail".into()],
                20,
                &TopicArgs {
                    action,
                    ..Default::default()
                },
            )
        };
        let value = get(Some("fallback (rustc)"));
        let topic = &value["action_detail"];
        assert_eq!(topic["status"], "available", "{topic}");
        let data = &topic["data"];
        assert_eq!(data["span_id"], 10);
        assert_eq!(data["start_us"], 1_000_000);
        assert_eq!(data["activity"]["covered_us"], 599_999_000);
        assert_eq!(data["activity"]["uncovered_us"], 1_000);
        assert_eq!(data["activity"]["complete_observation_list"], true);
        assert!(
            data["activity"]["spans"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s["name"] == "Re.WorkerDownload" && s["cancelled"] == true)
        );
        assert!(
            data["rows"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["key"] == crate::detail::RE_OBSERVATIONS_KEY)
        );
        assert!(
            data["stage_lines"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["stage"] == "materialize_us"
                    && r["provenance"].as_str().unwrap().contains("this machine"))
        );
        let index = format!("action:{}", data["action_index"].as_u64().unwrap());
        assert_eq!(get(Some(&index))["action_detail"]["data"], *data);
        assert_eq!(
            get(Some("fallback"))["action_detail"]["status"],
            "refused",
            "no substring guessing"
        );
        assert_eq!(
            get(Some("action:999999"))["action_detail"]["status"],
            "refused"
        );
        assert_eq!(get(None)["action_detail"]["status"], "refused");
    }

    #[test]
    fn action_detail_qualifies_legacy_data_and_refuses_ambiguity_large_or_changed_records() {
        let t = fixture("smoke-trace.json");
        let (path, _scratch) = crate::scratch_path("action-detail-generation.json");
        std::fs::write(&path, std::fs::read(&t).unwrap()).unwrap();
        let mut tr = crate::parse::parse(path.to_str().unwrap()).unwrap();
        let x = analyses::Extras::default();
        let i = tr
            .acts
            .iter()
            .position(|a| tr.names[a.name as usize] == "y (rustc emit)")
            .unwrap();
        let query = format!("action:{i}");
        let get = |tr: &Trace, action| {
            let f = Facts::for_run(tr, &x, None).unwrap();
            export(
                tr,
                &f,
                None,
                None,
                &["action-detail".into()],
                20,
                &TopicArgs {
                    action,
                    ..Default::default()
                },
            )
        };
        let legacy = get(&tr, Some(query.as_str()));
        assert_eq!(legacy["action_detail"]["status"], "partial");
        assert!(legacy["action_detail"]["data"]["activity"]["uncovered_us"].is_null());
        assert!(legacy["action_detail"]["data"]["stage_lines"].is_array());
        let another = tr
            .acts
            .iter()
            .position(|a| tr.names[a.name as usize] == "z (cxx_link)")
            .unwrap();
        let saved_name = tr.acts[another].name;
        tr.acts[another].name = tr.acts[i].name;
        assert!(has_lim(
            &get(&tr, Some("y (rustc emit)"))["action_detail"],
            "ambiguous"
        ));
        tr.acts[another].name = saved_name;
        let saved_len = tr.acts[i].len;
        tr.acts[i].len = MAX_DETAIL_RECORD_BYTES as u32 + 1;
        assert!(has_lim(
            &get(&tr, Some(&query))["action_detail"],
            "detail limit"
        ));
        tr.acts[i].len = saved_len;
        std::fs::write(&path, "changed generation").unwrap();
        assert_eq!(get(&tr, Some(&query))["action_detail"]["status"], "refused");
    }

    #[test]
    fn graph_exports_keep_action_identity_when_file_time_and_lane_order_differ() {
        let (t, g) = (fixture("chain-trace.json"), fixture("chain-graph.jsonl"));
        let tr = crate::parse::parse(&t).unwrap();
        let mut file_order: Vec<_> = tr.acts.iter().collect();
        file_order.sort_by_key(|a| a.seq);
        assert!(file_order.windows(2).any(|w| w[0].ts > w[1].ts));
        let value = run_export(&t, Some(&g), &["critical-path", "cp-cascade", "longest"]);
        let path = &value["critical_path"]["data"];
        assert_eq!(path["cp_us"], 5_850);
        let short = |v: &Value| {
            v["target"]
                .as_str()
                .unwrap()
                .split(" (")
                .next()
                .unwrap()
                .to_owned()
        };
        assert_eq!(
            path["path"]
                .as_array()
                .unwrap()
                .iter()
                .map(short)
                .collect::<Vec<_>>(),
            [
                "fbcode//buck2/app/buck2_core:buck2_core",
                "fbcode//buck2/app/buck2_build_api:buck2_build_api",
                "fbcode//buck2/app/buck2_server_commands:buck2_server_commands",
                "fbcode//buck2/app/buck2_execute_impl:buck2_execute_impl",
                "fbcode//buck2/app/buck2_action_impl:buck2_action_impl",
                "fbcode//buck2/app/buck2_client:buck2_client",
                "fbcode//buck2/app/buck2_daemon:buck2_daemon",
                "fbcode//buck2/cli:buck2",
                "fbcode//buck2/cli:buck2",
            ]
        );
        let cascade = value["cp_cascade"]["data"]["rows"].as_array().unwrap();
        assert_eq!(
            short(&cascade[0]),
            "fbcode//buck2/app/buck2_build_api:buck2_build_api"
        );
        assert_eq!(
            short(&cascade[1]),
            "fbcode//buck2/app/buck2_server_commands:buck2_server_commands"
        );
        for row in cascade {
            let act = &tr.acts[row["action_index"].as_u64().unwrap() as usize];
            assert_eq!(row["target"], tr.names[act.name as usize]);
            assert_eq!(row["action_sequence"], act.seq);
            assert_eq!(row["start_us"], tr.t0_abs + act.ts);
        }
    }

    #[test]
    fn all_topics_have_envelopes_and_action_timestamps_share_a_clock() {
        let (t, g) = (fixture("smoke-trace.json"), fixture("smoke-graph.jsonl"));
        let value = run_export(&t, Some(&g), &["all"]);
        for topic in TOPICS {
            let emitted = &value[topic.replace('-', "_")];
            assert!(emitted["status"].is_string(), "missing envelope: {topic}");
        }
        let longest = value["longest"]["data"].as_array().unwrap();
        let emit = longest
            .iter()
            .find(|a| a["target"] == "y (rustc emit)")
            .unwrap();
        assert_eq!(
            (&emit["bytes_in"], &emit["bytes_out"]),
            (&json!(5_000_000), &json!(1000))
        );
        assert!(
            emit["worker_bytes_in"].is_null(),
            "a local action has no RE worker transfer: {emit}"
        );
        let link = longest
            .iter()
            .find(|a| a["target"] == "z (cxx_link)")
            .unwrap();
        assert!(
            link["bytes_in"].is_null() && link["bytes_out"].is_null(),
            "sizes the log never recorded are null, not 0: {link}"
        );
        for row in value["critical_path"]["data"]["path"].as_array().unwrap() {
            let same = longest
                .iter()
                .find(|a| a["target"] == row["target"])
                .unwrap();
            assert_eq!(same["start_us"], row["start_us"]);
        }
        for row in value["cp_cascade"]["data"]["rows"].as_array().unwrap() {
            let same = longest
                .iter()
                .find(|a| a["target"] == row["target"])
                .unwrap();
            assert_eq!(same["start_us"], row["start_us"]);
        }
        assert!(value["trace"]["t0_abs_us"].is_i64());
        assert_eq!(cov(&value["longest"], "actions-with-args"), Some((3, 3)));
        assert_eq!(value["top_memory"]["status"], "partial");
        assert!(has_lim(
            &value["top_memory"],
            "carry no positive peak-memory measurement; ranking covers measured actions only"
        ));
        assert!(value["critical_path"]["data"].get("t1_us").is_none());
        assert!(value["critical_path"]["data"]["summed_node_duration_us"].is_i64());
        assert!(
            value["whatif"]["data"]["scenarios"]
                .as_array()
                .unwrap()
                .iter()
                .all(|r| r["basis"].is_string())
        );
    }

    #[test]
    fn rank_inputs_are_explicit_and_topk_does_not_change_cascade_experiment() {
        let (t, g) = (fixture("smoke-trace.json"), fixture("smoke-graph.jsonl"));
        let tr = crate::parse::parse(&t).unwrap();
        let x = analyses::load_extras(&tr);
        let f = Facts::for_run(&tr, &x, None).unwrap();
        let g = crate::graph::load_graph(&g).unwrap();
        let rank = |cprank| {
            export(
                &tr,
                &f,
                Some(&g),
                None,
                &["cp-rank".into()],
                1,
                &TopicArgs {
                    cprank,
                    ..Default::default()
                },
            )
        };
        let plain = rank(CpRankOpts::default());
        assert_eq!(plain["cp_rank"]["data"]["cp_steps"], 2);
        assert_eq!(plain["cp_rank"]["data"]["rows_shown"], 1);
        assert_eq!(plain["cp_rank"]["data"]["rows_truncated"], true);
        let simulated = rank(CpRankOpts {
            simulate: Some("z (cxx_link)".into()),
            scale: Some(0.5),
            ..Default::default()
        });
        assert_eq!(
            simulated["cp_rank"]["data"]["simulate"]["simulated_duration_us"],
            400
        );
        assert_eq!(simulated["cp_rank"]["data"]["simulate"]["matched"], 1);
        assert_eq!(
            simulated["cp_rank"]["data"]["simulate"]["new_cp_path_truncated"],
            true
        );
        for (input, expected) in [
            ("", "nonempty"),
            ("(", "ambiguous"),
            ("not-a-target", "no action matches"),
        ] {
            let result = rank(CpRankOpts {
                simulate: Some(input.into()),
                ..Default::default()
            });
            assert_eq!(result["cp_rank"]["status"], "refused");
            assert!(has_lim(&result["cp_rank"], expected));
        }
        for cprank in [
            CpRankOpts {
                scale: Some(0.5),
                ..Default::default()
            },
            CpRankOpts {
                simulate: Some("z".into()),
                scale: Some(f64::NAN),
                ..Default::default()
            },
            CpRankOpts {
                config: Some("free-admission".into()),
                ..Default::default()
            },
        ] {
            assert_eq!(rank(cprank)["cp_rank"]["status"], "refused");
        }
        let cascade = |topk| {
            export(
                &tr,
                &f,
                Some(&g),
                None,
                &["cp-cascade".into()],
                topk,
                &TopicArgs::default(),
            )
        };
        let one = cascade(1);
        let all = cascade(20);
        assert_eq!(
            one["cp_cascade"]["data"]["final_cp_us"],
            all["cp_cascade"]["data"]["final_cp_us"]
        );
        assert_eq!(one["cp_cascade"]["data"]["steps_completed"], 3);
        assert_eq!(one["cp_cascade"]["data"]["rows_shown"], 1);
        assert_eq!(one["cp_cascade"]["data"]["rows_truncated"], true);
    }

    #[test]
    fn zero_admission_and_upload_phases_are_measured_not_missing() {
        let (t, g) = (fixture("smoke-trace.json"), fixture("smoke-graph.jsonl"));
        let tr = crate::parse::parse(&t).unwrap();
        let mut x = analyses::load_extras(&tr);
        let i = tr
            .acts
            .iter()
            .position(|a| tr.names[a.name as usize] == "y (rustc emit)")
            .unwrap();
        x.args[i].admission_recorded = true;
        x.args[i].iu = Some(analyses::UploadSub::default());
        x.args[i].stages.as_mut().unwrap().input_upload_us = 10;
        let f = Facts::for_run(&tr, &x, None).unwrap();
        let g = crate::graph::load_graph(&g).unwrap();
        let value = export(
            &tr,
            &f,
            Some(&g),
            None,
            &["admission".into(), "upload".into(), "cp-rank".into()],
            10,
            &TopicArgs {
                cprank: CpRankOpts {
                    config: Some("free-admission".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        assert_eq!(
            cov(&value["admission"], "actions-with-admission-measurements"),
            Some((1, 3))
        );
        assert_eq!(value["admission"]["data"]["exec_slot_wait_us"], 0);
        assert_eq!(value["cp_rank"]["status"], "partial");
        assert_eq!(value["cp_rank"]["data"]["simulate"]["n_modified"], 0);
        assert_eq!(value["cp_rank"]["data"]["simulate"]["saved_us"], 0);
        for row in value["upload"]["data"]["sub_stages"].as_array().unwrap() {
            assert_eq!(row["n_measured"], 1);
            assert_eq!(row["n_zero"], 1);
            assert_eq!(row["n"], 0);
            assert!(row["max_action"].is_null());
        }
    }

    #[test]
    fn selected_scope_and_args_coverage_exclude_other_runs_and_bookkeeping() {
        let t = fixture("smoke-trace.json");
        let mut tr = crate::parse::parse(&t).unwrap();
        let mut x = analyses::load_extras(&tr);
        tr.run_ids.push("other".to_owned());
        let other = (tr.run_ids.len() - 1) as u32;
        let mut retained = None;
        for (i, act) in tr.acts.iter_mut().enumerate() {
            if tr.names[act.name as usize] == "y (rustc emit)" {
                retained = Some(i);
            } else {
                act.run = other;
            }
        }
        let i = retained.unwrap();
        x.args[i].decoded = false;
        let f = Facts::for_run(&tr, &x, Some("aaaa-bbbb")).unwrap();
        let value = export(
            &tr,
            &f,
            None,
            Some("aaaa-bbbb"),
            &["longest".into()],
            10,
            &TopicArgs::default(),
        );
        assert_eq!(value["trace"]["actions"], 1);
        assert_eq!(value["trace"]["failed"], 0);
        assert_eq!(value["trace"]["cache_hits"], 0);
        assert_eq!(value["trace"]["span_us"], 500);
        assert_eq!(cov(&value["longest"], "actions-with-args"), Some((0, 1)));
        assert_eq!(value["longest"]["status"], "partial");
        assert!(has_lim(&value["longest"], "did not re-decode"));
    }

    #[test]
    fn command_only_stats_retains_capture_warnings_and_profile_needs_no_extras() {
        let t = fixture("smoke-trace.json");
        let mut tr = crate::parse::parse(&t).unwrap();
        tr.health
            .warnings
            .push("test: command capture ended early".into());
        tr.runs[0].command_profile = Some(crate::command_profile::CommandProfile::default());
        let x = analyses::Extras::default();
        let mut f = Facts::for_run(&tr, &x, None).unwrap();
        let value = export(
            &tr,
            &f,
            None,
            None,
            &["command-profile".into()],
            10,
            &TopicArgs::default(),
        );
        assert!(value["command_profile"]["data"].is_object());
        f.sel.clear();
        let stats = stats_text(&tr, &f, None, None);
        assert!(stats.contains("no completed actions"));
        assert!(stats.contains("command capture ended early"));
    }

    #[test]
    fn blast_exports_reachability_basis_and_always_answers_target_requests() {
        let (t, g) = (fixture("smoke-trace.json"), fixture("smoke-graph.jsonl"));
        let tr = crate::parse::parse(&t).unwrap();
        let mut x = analyses::load_extras(&tr);
        x.labels.push("fbcode//scope:root".into());
        let label = (x.labels.len() - 1) as u32;
        for a in &mut x.args {
            a.label = Some(label);
        }
        let f = Facts::for_run(&tr, &x, None).unwrap();
        let g = crate::graph::load_graph(&g).unwrap();
        let get = |target| {
            export(
                &tr,
                &f,
                Some(&g),
                None,
                &["blast".into()],
                10,
                &TopicArgs {
                    target,
                    ..Default::default()
                },
            )
        };
        let targeted = get(Some("scope:root"));
        assert!(targeted["blast"]["data"]["target"]["descendant_path_us"].is_i64());
        assert!(targeted["blast"]["data"]["target"]["downstream_cache_hits"].is_u64());
        assert!(has_lim(
            &targeted["blast"],
            "not an incremental-build forecast"
        ));
        assert!(get(None)["blast"]["data"]["candidates"].is_array());
        assert_eq!(get(Some("missing"))["blast"]["status"], "refused");
    }

    #[test]
    fn command_profile_export_is_explicitly_unavailable_for_legacy_captures() {
        let t = fixture("smoke-trace.json");
        let value = run_export(&t, None, &["command-profile"]);
        let topic = &value["command_profile"];
        assert_eq!(topic["status"], "refused");
        assert!(topic["data"].is_null());
        assert!(has_lim(topic, "no validated command profile"));
        for limitation in topic["limitations"].as_array().unwrap() {
            let text = limitation.as_str().unwrap();
            assert!(!text.contains('\\'), "{text:?}");
            assert!(!text.contains('\n'), "{text:?}");
        }
        assert!(!TOPICS.contains(&"serial-chain"));
        assert!(!TOPICS.contains(&"levers"));
    }

    #[test]
    fn command_profile_export_preserves_the_selected_typed_evidence_and_zeros() {
        let t = fixture("smoke-trace.json");
        let mut tr = crate::parse::parse(&t).unwrap();
        let x = analyses::load_extras(&tr);
        let selected = tr.runs[0].run.clone();
        let profile = crate::command_profile::CommandProfile {
            run: Some(selected.clone()),
            origin_us: tr.t0_abs,
            command_kind: Some("install".to_owned()),
            command_start_offset_us: Some(0),
            command_end_offset_us: Some(0),
            client_wall_us: Some(0),
            lifecycle: vec![crate::command_profile::ObservedInterval {
                kind: "command".to_owned(),
                label: None,
                path: None,
                start_offset_us: 0,
                duration_us: 0,
                cancelled: false,
            }],
            ..Default::default()
        };
        tr.runs[0].command_profile = Some(profile.clone());
        tr.runs.push(crate::types::RunInfo {
            run: "not-selected".to_owned(),
            command_profile: Some(crate::command_profile::CommandProfile {
                run: Some("not-selected".to_owned()),
                client_wall_us: Some(987654),
                ..Default::default()
            }),
            ..Default::default()
        });
        let f = Facts::for_run(&tr, &x, Some(&selected)).unwrap();
        let value = export(
            &tr,
            &f,
            None,
            Some(&selected),
            &["command-profile".to_owned()],
            10,
            &TopicArgs::default(),
        );
        let topic = &value["command_profile"];
        assert_eq!(topic["status"], "available");
        assert_eq!(topic["data"], serde_json::to_value(&profile).unwrap());
        assert_eq!(topic["data"]["client_wall_us"], 0);
        assert!(topic.get("bound").is_none());
    }

    #[test]
    fn command_profile_export_preserves_reported_gaps_as_partial() {
        let t = fixture("smoke-trace.json");
        let mut tr = crate::parse::parse(&t).unwrap();
        let x = analyses::load_extras(&tr);
        tr.runs[0].command_profile = Some(crate::command_profile::CommandProfile {
            run: Some(tr.runs[0].run.clone()),
            rejected_records: 2,
            warnings: vec!["one retained observation could not be positioned".to_owned()],
            ..Default::default()
        });
        let f = Facts::for_run(&tr, &x, None).unwrap();
        let value = export(
            &tr,
            &f,
            None,
            None,
            &["command-profile".to_owned()],
            10,
            &TopicArgs::default(),
        );
        let topic = &value["command_profile"];
        assert_eq!(topic["status"], "partial");
        assert_eq!(topic["data"]["rejected_records"], 2);
        assert!(has_lim(topic, "could not be positioned"));
        assert!(topic.get("bound").is_none());
        for limitation in topic["limitations"].as_array().unwrap() {
            let text = limitation.as_str().unwrap();
            assert!(!text.contains('\\'), "{text:?}");
            assert!(!text.contains('\n'), "{text:?}");
        }
    }

    #[test]
    fn command_profile_numeric_gaps_are_partial_without_warning_strings() {
        let mut tr = crate::parse::parse(&fixture("smoke-trace.json")).unwrap();
        let x = analyses::Extras::default();
        for profile in [
            crate::command_profile::CommandProfile {
                lifecycle_open_at_eof: 1,
                ..Default::default()
            },
            crate::command_profile::CommandProfile {
                phases: vec![crate::command_profile::PhaseSummary {
                    union_complete: true,
                    unmatched_ends: 1,
                    ..Default::default()
                }],
                ..Default::default()
            },
        ] {
            assert!(profile.warnings.is_empty());
            tr.runs[0].command_profile = Some(profile);
            let f = Facts::for_run(&tr, &x, None).unwrap();
            let value = export(
                &tr,
                &f,
                None,
                None,
                &["command-profile".into()],
                10,
                &TopicArgs::default(),
            );
            assert_eq!(value["command_profile"]["status"], "partial");
        }
    }

    #[test]
    fn action_only_run_does_not_inherit_another_runs_metadata() {
        let (trace_path, _scratch) = crate::scratch_path("mixed-run-export-trace.json");
        let (graph_path, _graph_scratch) = crate::scratch_path("mixed-run-export-graph.json");
        std::fs::write(&trace_path, concat!(
            "[\n",
            r#"{"ph":"M","cat":"run","name":"run_start","ts":100,"args":{"run":"A"}},"#, "\n",
            r#"{"ph":"X","name":"b","ts":110,"dur":20,"args":{"run":"B"}},"#, "\n",
            r#"{"ph":"M","cat":"run","name":"run_end","ts":150,"args":{"run":"A","outcome":"success","exit":0}}"#, "\n",
            "]\n",
        )).unwrap();
        std::fs::write(
            &graph_path,
            "{\"graph\":{\"enc\":2,\"run\":\"B\"}}\n{\"t\":\"b\",\"d\":[]}\n",
        )
        .unwrap();
        let tr = crate::parse::parse(trace_path.to_str().unwrap()).unwrap();
        let x = analyses::load_extras(&tr);
        let f = Facts::for_run(&tr, &x, Some("B")).unwrap();
        let g = crate::graph::load_graph(graph_path.to_str().unwrap()).unwrap();
        let q = quality::Quality::assess(&tr, Some("B"), Some(&g));
        assert_eq!(q.outcome, crate::types::Outcome::Unknown);
        assert!(matches!(q.pairing, Some(quality::Pairing::Verified)));
        let value = export(
            &tr,
            &f,
            Some(&g),
            Some("B"),
            &["critical-path".into(), "command-profile".into()],
            10,
            &TopicArgs::default(),
        );
        assert_eq!(value["trace"]["actions"], 1);
        assert!(value["trace"]["outcome"].is_null());
        assert_eq!(value["command_profile"]["status"], "refused");
        assert_eq!(value["critical_path"]["data"]["cp_us"], 20);
    }
    #[test]
    fn cascade_export_is_a_sequential_replay_with_action_identity() {
        let (t, g) = (fixture("smoke-trace.json"), fixture("smoke-graph.jsonl"));
        let v = run_export(&t, Some(&g), &["cp-cascade"]);
        let topic = &v["cp_cascade"];
        assert_eq!(topic["status"], "available");
        assert!(topic.get("bound").is_none());
        assert!(has_lim(topic, "not measured build-wall savings"));
        let data = &topic["data"];
        assert_eq!(data["initial_state"], "recorded-weights");
        assert_eq!(data["base_cp_us"], 1300);
        assert_eq!(data["start_cp_us"], 1300);
        assert_eq!(data["final_cp_us"], 0);
        assert_eq!(data["steps_completed"], 3);
        let rows = data["rows"].as_array().unwrap();
        assert_eq!(
            rows.iter()
                .map(|r| r["target"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["z (cxx_link)", "y (rustc emit)", "w (genrule)"]
        );
        assert_eq!(
            rows.iter()
                .map(|r| r["cp_after_us"].as_i64().unwrap())
                .collect::<Vec<_>>(),
            [800, 300, 0]
        );
        assert_eq!(
            rows.iter()
                .map(|r| r["marginal_saved_us"].as_i64().unwrap())
                .sum::<i64>(),
            1300
        );
        for (i, row) in rows.iter().enumerate() {
            assert_eq!(row["index"], i + 1);
            assert!(row["action_index"].is_u64());
            assert!(row["action_sequence"].is_u64());
            assert_eq!(row["run"], "aaaa-bbbb");
            assert!(row["start_us"].as_i64().unwrap() >= 1000000);
            assert!(row["path_changed"].is_boolean());
            assert_eq!(row["cumulative_saved_us"], row["total_saved_us"]);
        }
        let no_graph = run_export(&t, None, &["cp-cascade"]);
        assert_eq!(no_graph["cp_cascade"]["status"], "refused");
        assert!(has_lim(
            &no_graph["cp_cascade"],
            "needs the dependency graph"
        ));
    }

    /// What a topic that needs the dependency graph says where there is none is true of a
    /// build that was read from its event log: it says what records a graph, and speaks of
    /// no file to put beside a trace and of no option that names one.
    #[test]
    fn a_topic_that_needs_the_graph_says_what_records_one_and_speaks_of_no_file() {
        let topics = ["critical-path", "whatif", "cp-rank", "cp-cascade", "blast"];
        let no_graph = run_export(&fixture("smoke-trace.json"), None, &topics);
        for topic in topics {
            let topic = &no_graph[topic.replace('-', "_")];
            assert_eq!(topic["status"], "refused", "{topic}");
            let said = topic["limitations"].to_string();
            assert!(
                said.contains("needs the dependency graph (recorded with --log-action-graph)"),
                "{said}"
            );
            for of_a_file in ["json", "--graph", "sidecar", "sibling", "file"] {
                assert!(!said.contains(of_a_file), "{of_a_file}: {said}");
            }
        }
        assert!(has_lim(
            &no_graph["critical_path"],
            "a graph that could not be used was left out with a warning on stderr"
        ));
    }

    #[test]
    fn cascade_export_caps_steps_and_refuses_unsupported_initial_overrides() {
        let (t, g) = (fixture("smoke-trace.json"), fixture("smoke-graph.jsonl"));
        let tr = crate::parse::parse(&t).unwrap();
        let x = analyses::load_extras(&tr);
        let f = Facts::for_run(&tr, &x, None).unwrap();
        let graph = crate::graph::load_graph(&g).unwrap();
        let get = |steps, cprank| {
            export(
                &tr,
                &f,
                Some(&graph),
                None,
                &["cp-cascade".to_owned()],
                10,
                &TopicArgs {
                    cascade_steps: steps,
                    cprank,
                    ..Default::default()
                },
            )
        };
        let one = get(1, CpRankOpts::default());
        assert_eq!(one["cp_cascade"]["data"]["step_limit"], 1);
        assert_eq!(one["cp_cascade"]["data"]["steps_completed"], 1);
        assert_eq!(one["cp_cascade"]["data"]["final_cp_us"], 800);
        assert_eq!(one["cp_cascade"]["data"]["stop_reason"], "step-limit");
        let most = sim::MAX_CASCADE_STEPS;
        let within = get(most - 1, CpRankOpts::default());
        assert_eq!(within["cp_cascade"]["data"]["step_limit"], most - 1);
        assert!(!has_lim(&within["cp_cascade"], "capped at"));
        let capped = get(most + 1, CpRankOpts::default());
        assert_eq!(capped["cp_cascade"]["data"]["requested_steps"], most + 1);
        assert_eq!(capped["cp_cascade"]["data"]["step_limit"], most);
        assert!(has_lim(&capped["cp_cascade"], &format!("capped at {most}")));
        assert_eq!(
            TopicArgs::default().cascade_steps,
            sim::DEFAULT_CASCADE_STEPS
        );
        for cprank in [
            CpRankOpts {
                simulate: Some("z".to_owned()),
                ..Default::default()
            },
            CpRankOpts {
                scale: Some(0.5),
                ..Default::default()
            },
            CpRankOpts {
                config: Some("free-admission".to_owned()),
                ..Default::default()
            },
        ] {
            let v = get(20, cprank);
            let topic = &v["cp_cascade"];
            assert_eq!(topic["status"], "refused");
            assert!(topic["data"].is_null());
            assert!(has_lim(topic, "not supported for this topic"));
        }
    }

    #[test]
    fn declared_header_counts_gate_every_graph_topic_to_partial() {
        let (t, g) = (
            fixture("review-trace.json"),
            fixture("review-declared-missing-graph.jsonl"),
        );
        let want: Vec<&str> = GRAPH_TOPICS
            .iter()
            .chain(TRACE_TOPICS)
            .chain(&["health"])
            .copied()
            .collect();
        let v = run_export(&t, Some(&g), &want);
        let cp = &v["critical_path"];
        assert_eq!(cp["status"], "partial", "{cp}");
        assert_eq!(cp["bound"], "lower", "{cp}");
        assert_eq!(cov(cp, "graph-rows-declared"), Some((2, 200)), "{cp}");
        assert_eq!(cov(cp, "graph-edges-declared"), Some((0, 100)), "{cp}");
        assert_eq!(cov(cp, "actions-with-graph-nodes"), Some((2, 2)), "{cp}");
        assert!(
            has_lim(cp, "declares 200 node row(s), 2 were loaded"),
            "{cp}"
        );
        for topic in ["whatif", "cp_rank", "cp_cascade", "findings"] {
            let tv = &v[topic];
            assert_eq!(tv["status"], "partial", "{topic}: {tv}");
            assert!(tv.get("bound").is_none(), "{topic}: {tv}");
            assert!(
                has_lim(tv, "conditional on the captured graph"),
                "{topic}: {tv}"
            );
        }
        assert_eq!(v["blast"]["status"], "partial");
        let h = &v["health"];
        assert_eq!(h["status"], "partial", "{h}");
        assert!(has_lim(h, "200 node row(s)"), "{h}");
        assert!(has_lim(h, "10 dangling reference(s)"), "{h}");
        // Overview includes the dependency CP; genuinely trace-only
        // topics remain independent of graph quality.
        assert_eq!(v["overview"]["status"], "partial");
        assert!(has_lim(&v["overview"], "declares 200 node row(s)"));
        for topic in ["breakdown", "peers", "longest"] {
            assert_eq!(v[topic]["status"], "available", "{topic}: {}", v[topic]);
        }
    }

    #[test]
    fn a_torn_defining_row_reaches_the_json_envelopes() {
        let (t, g) = (
            fixture("review-trace.json"),
            fixture("review-torn-ref-graph.jsonl"),
        );
        let v = run_export(&t, Some(&g), &["critical-path", "health"]);
        let cp = &v["critical_path"];
        assert_eq!(cp["status"], "partial", "{cp}");
        assert_eq!(cp["bound"], "lower", "{cp}");
        assert!(has_lim(cp, "torn tail"), "{cp}");
        assert!(has_lim(cp, "tset:missing"), "{cp}");
        assert!(has_lim(cp, "declares 3 node row(s), 2 were loaded"), "{cp}");
        assert!(
            !v["health"]["limitations"].as_array().unwrap().is_empty(),
            "{}",
            v["health"]
        );
    }

    #[test]
    fn partial_join_drops_the_bound_from_every_savings_topic() {
        let t = fixture("partial-trace.json");
        let g = fixture("partial-graph.jsonl");
        let v = run_export(
            &t,
            Some(&g),
            &[
                "critical-path",
                "whatif",
                "cp-rank",
                "cp-cascade",
                "findings",
                "retries",
                "upload",
            ],
        );
        let cp = &v["critical_path"];
        assert_eq!(cp["status"], "partial", "{cp}");
        assert_eq!(cp["bound"], "lower", "{cp}");
        assert_eq!(cov(cp, "actions-with-graph-nodes"), Some((1, 2)), "{cp}");
        // the header names no run: said, not silently accepted
        assert!(has_lim(cp, "could not be checked"), "{cp}");
        for topic in ["whatif", "cp_rank", "cp_cascade", "findings"] {
            let tv = &v[topic];
            assert_eq!(tv["status"], "partial", "{topic}: {tv}");
            assert!(tv.get("bound").is_none(), "{topic}: {tv}");
            assert!(
                has_lim(tv, "conditional on the captured graph"),
                "{topic}: {tv}"
            );
        }
        for topic in ["retries", "upload"] {
            assert!(
                !has_lim(&v[topic], "conditional on the captured graph"),
                "{topic}: {}",
                v[topic]
            );
        }
    }

    #[test]
    fn a_known_incomplete_capture_makes_trace_only_topics_partial() {
        let (p, _scratch) = crate::scratch_path("export-incomplete.json");
        std::fs::write(
            &p,
            concat!(
                "[\n",
                r#"{"ph":"M","cat":"run","name":"run_start","ts":0,"pid":1,"args":{"v":1,"run":"a"}},"#,
                "\n",
                r#"{"ph":"X","cat":"recipe","name":"x","ts":0,"dur":5,"args":{"run":"a"}},"#,
                "\n",
                r#"{"ph":"X","cat":"recipe","name":"y","ts":5,"dur":5,"args":{"run":"a"}},"#,
                "\n",
                r#"{"ph":"M","cat":"run","name":"run_end","ts":10,"pid":1,"args":{"v":1,"run":"a","exit":0,"outcome":"success","dep_capture":{"state":"started","footer_present":false,"finality":"unknown","declared":{},"observed":{"actions_recorded":2},"command_result_seen":true,"command_end_seen":true}}}"#,
                "\n]\n"
            ),
        )
        .unwrap();
        let v = run_export(p.to_str().unwrap(), None, TRACE_TOPICS);
        for topic in TRACE_TOPICS {
            let tv = &v[*topic];
            assert_eq!(tv["status"], "partial", "{topic}: {tv}");
            assert!(has_lim(tv, "no dependency-capture footer"), "{topic}: {tv}");
            assert!(
                cov(tv, "actions-recorded-vs-declared").is_none(),
                "nothing declared"
            );
        }

        // a trace from before the record existed keeps every status
        {
            let t = fixture("smoke-trace.json");
            let v = run_export(&t, None, TRACE_TOPICS);
            for topic in TRACE_TOPICS {
                assert_eq!(v[*topic]["status"], "available", "{topic}");
            }
        }
    }

    /// One rule says what kind an action is, so everything that says it says the same: the
    /// class of the action's bar on the timeline, which the chips on the menu bar name, the
    /// type in the tables and in `--json`, the `Category` row of the action's detail, and the
    /// prompt that is copied from the detail.
    #[test]
    fn everything_that_says_what_kind_an_action_is_says_the_same() {
        // Every category whose kind is fixed, under a name whose words are of other kinds;
        // then the categories that are read by their words, one that is not known, names as
        // recorded builds have them, and two actions with no category.
        let mut actions: Vec<(String, String)> = crate::parse::CATEGORY_KINDS
            .iter()
            .map(|(category, _)| {
                let name = format!("a_library_compile_link_script ({category} out/libx.so)");
                ((*category).to_owned(), name)
            })
            .collect();
        actions.extend(
            [
                ("genrule_x", "record (genrule_x)"),
                ("genrule_compile_x", "tree (genrule_compile_x)"),
                ("kotlincd_jar", "names (kotlincd_jar)"),
                (
                    "source_only_abi_javacd_jar",
                    "type (source_only_abi_javacd_jar)",
                ),
                ("cxx_link", "z (cxx_link)"),
                ("cxx_link", "z (cxx_link libz.so)"),
                ("cxx_link_rust_shared", "core (cxx_link_rust_shared)"),
                (
                    "link_groups_extract_syms",
                    "t (link_groups_extract_syms libt.so)",
                ),
                (
                    "thin_lto_opt_archive_x",
                    "main (thin_lto_opt_archive_x libx.a)",
                ),
                ("archive_thin", "x (archive_thin libx.a)"),
                ("cxx_compile", "kill (cxx_compile Kill.cpp)"),
                (
                    "cxx_compilation_database",
                    "libpython (cxx_compilation_database)",
                ),
                ("generate_hmap", "a_library (generate_hmap buck-headers)"),
                ("rustc", "retrace_lib (rustc metadata [pic])"),
                ("rustc", "_ref-cast-1-build-script-build (rustc link [pic])"),
                (
                    "write",
                    "_std-build-script-run-library (write link_args.txt)",
                ),
                ("symlinked_dir", "core (symlinked_dir __empty__)"),
                ("", "out/libx.a"),
                ("", "mystery"),
            ]
            .map(|(category, name)| (category.to_owned(), name.to_owned())),
        );
        let mut rows: Vec<Value> = actions
            .iter()
            .enumerate()
            .map(|(nth, (category, name))| {
                // each has a peak memory, so that each is a row of the table of the most memory
                let mut args = json!({"run": "r", "kind": "local", "maxrss": 1_000 + nth});
                if !category.is_empty() {
                    args["src"] = json!(category);
                }
                json!({
                    "ph": "X", "cat": "recipe", "name": name, "ts": 1_000 + nth, "dur": 10,
                    "args": args,
                })
            })
            .collect();
        // A test and a part of the command's own work are no actions and are of no kind,
        // whatever their rows say: the tables that have them beside the actions say what
        // they are.
        let others = [
            (
                "test",
                "a_library_compile_link_script (test: 2 cases)",
                json!({"run": "r", "src": "test_run", "maxrss": 500, "test": {"what": "run"}}),
            ),
            (
                "command",
                "install: send libx.so",
                json!({"run": "r", "src": "cxx_link", "step": {"what": "InstallEventInfo"}}),
            ),
        ];
        rows.extend(others.iter().map(|(cat, name, args)| {
            json!({"ph": "X", "cat": cat, "name": name, "ts": 9_000, "dur": 10, "args": args})
        }));
        let (path, _scratch) = crate::scratch_path("kinds-trace.json");
        let body: Vec<String> = rows.iter().map(Value::to_string).collect();
        std::fs::write(&path, format!("[\n{}\n]\n", body.join(",\n"))).unwrap();
        let tr = crate::parse::parse(path.to_str().unwrap()).unwrap();
        let x = analyses::load_extras(&tr);
        let f = Facts::for_run(&tr, &x, None).unwrap();
        let asked = |topic: &str, action| {
            let args = TopicArgs {
                action,
                ..Default::default()
            };
            export(&tr, &f, None, None, &[topic.to_owned()], rows.len(), &args)
        };
        let longest = asked("longest", None);
        let longest = longest["longest"]["data"].as_array().unwrap();
        assert_eq!(longest.len(), rows.len());
        // the two tables that rank the rows of a command: their Type column
        let most_memory = analyses::top_memory(&f, usize::MAX);
        let type_in_top_memory = |name: &str| {
            let row = most_memory.iter().find(|row| row.target == name);
            row.map(|row| row.cells()[2].clone())
        };
        assert_eq!(analyses::TOP_MEMORY_COLUMNS[2].0, "type");
        let type_in_what_took_longest = |name: &str| {
            let row = rows.iter().find(|row| row["name"] == name).unwrap();
            analyses::type_in_a_table(row)
        };

        let mut of_kind = std::collections::BTreeMap::new();
        for (category, name) in &actions {
            let kind = crate::parse::kind_name(category, name);
            *of_kind.entry(kind).or_insert(0) += 1;
            let at = (0..tr.acts.len())
                .find(|&at| tr.names[tr.acts[at].name as usize] == *name)
                .unwrap();
            let class = crate::types::CLASS_NAMES[usize::from(tr.acts[at].color)];
            assert_eq!(class, kind, "the bar of {name}");
            assert_eq!(x.ty[at], kind, "{name} in the tables");
            let row = longest.iter().find(|row| row["target"] == **name).unwrap();
            assert_eq!(row["type"], kind, "{name} in --json");
            assert!(row.get("what").is_none(), "{name} in --json");
            assert_eq!(
                type_in_top_memory(name).as_deref(),
                Some(kind),
                "{name} in the table of the most memory"
            );
            assert_eq!(
                type_in_what_took_longest(name),
                kind,
                "{name} in the list of what took longest"
            );
            let detail = asked("action-detail", Some(name.as_str()));
            let said = detail["action_detail"]["data"]["rows"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["key"] == "Category")
                .unwrap();
            let named = if category.is_empty() {
                "(unrecorded)"
            } else {
                category
            };
            assert_eq!(
                said["value"],
                format!("{named} \u{2014} {kind}"),
                "the detail of {name}"
            );
            let row = rows.iter().find(|row| row["name"] == **name).unwrap();
            let prompt = crate::detail::analysis_prompt(row, "Why?", &Default::default());
            assert!(
                prompt.contains(&format!("\n  build type:  {kind} (heuristic)\n")),
                "the prompt of {name}: {prompt}"
            );
        }
        // A test and a part of the command's own work: the class of its bar, what the two
        // tables call it, and what `--json` says of it, which is no `type`.
        let class = |name: &str| {
            let at = (0..tr.acts.len()).find(|&at| tr.names[tr.acts[at].name as usize] == name);
            crate::types::CLASS_NAMES[usize::from(tr.acts[at.unwrap()].color)]
        };
        for (name, of_class, in_a_table, in_json, in_top_memory) in [
            (others[0].1, "test", "test", "test", Some("test")),
            // it has no peak memory, so it is no row of that table
            (others[1].1, "command", "command", "step", None),
        ] {
            assert_eq!(class(name), of_class, "the bar of {name}");
            assert_eq!(type_in_what_took_longest(name), in_a_table, "{name}");
            assert_eq!(type_in_top_memory(name).as_deref(), in_top_memory, "{name}");
            let row = longest.iter().find(|row| row["target"] == name).unwrap();
            assert_eq!(row["what"], in_json, "{name} in --json");
            assert!(row.get("type").is_none(), "{name} in --json");
        }
        assert_eq!(most_memory.len(), actions.len() + 1);

        // the breakdown by type counts the actions of each kind, and knows no other kind
        let breakdown = asked("breakdown", None);
        let breakdown = breakdown["breakdown"]["data"].as_array().unwrap();
        assert_eq!(breakdown.len(), of_kind.len());
        for row in breakdown {
            let kind = row["type"].as_str().unwrap();
            assert_eq!(row["actions"], of_kind[kind], "{kind} in the breakdown");
        }
        // The rule gives each of the six kinds, so each was held.
        assert_eq!(
            of_kind.keys().copied().collect::<Vec<_>>(),
            [
                "binary",
                "generated",
                "library",
                "object",
                "other",
                "script"
            ]
        );
    }

    #[test]
    fn every_emitted_topic_is_reachable_via_topics() {
        // an asked-block whose name is missing from TOPICS is dead
        // surface area: `--json=<name>` exits 2 as an unknown topic
        let src = include_str!("export.rs");
        for (i, _) in src.match_indices("asked(\"") {
            let rest = &src[i + 7..];
            let t = &rest[..rest.find('"').expect("the literal closes on this line")];
            assert!(
                TOPICS.contains(&t),
                "topic {t:?} is emitted but not in TOPICS — `--json={t}` would be refused"
            );
        }
    }
}
