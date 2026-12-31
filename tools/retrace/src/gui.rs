/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! The window: app shell, menu bar, health chips, popup plumbing, the
//! analysis panels, the timeline canvas and the action-detail popup.
//! Everything a panel shows comes from the SAME `analyses`/`dag`
//! functions `--json` exports — the surfaces cannot disagree.

pub mod cache_ui;
pub mod canvas;
pub mod cascade;
pub mod colors;
pub mod command_ui;
pub mod detail_ui;
pub mod driver;
pub mod execution_ui;
pub mod help_menu;
pub mod keys;
mod load_pipeline;
pub mod looks;
pub mod markdown;
pub mod offscreen;
pub mod open;
pub mod panels;
pub mod prefs_ui;
pub mod reported_path;
pub mod rerun_ui;
#[cfg(test)]
mod scanned;
pub mod stagebar;
pub mod widgets;

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::Instant;

pub use load_pipeline::LoadedTrace;
use widgets::popup_raise;

use crate::analyses;
use crate::config;
use crate::dag;
use crate::detail;
use crate::graph;
use crate::humanize;
use crate::ingest;
use crate::loading;
use crate::parse;
use crate::quality;
use crate::sim;
use crate::types::CLASS_NAMES;
use crate::types::F_CACHE_HIT;
use crate::types::F_FAILED;
use crate::types::F_NOT_RECIPE;
use crate::types::F_STEP;
use crate::types::F_TEST;
use crate::types::Trace;

/// Dropping a request cancels its work without joining on the UI thread.
pub struct Worker<T> {
    rx: mpsc::Receiver<T>,
    cancel: Arc<AtomicBool>,
}

/// What [`Worker::poll`] says of work whose thread ended and sent nothing, as a panic on it
/// leaves it.
pub struct Gone;

impl<T> Worker<T> {
    /// A request for work that another thread does: what that thread sends its result
    /// with, the request to wait for the result with, and the flag that is set once nobody
    /// waits for it any more.
    pub fn channel() -> (mpsc::Sender<T>, Self, Arc<AtomicBool>) {
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        (
            tx,
            Self {
                rx,
                cancel: cancel.clone(),
            },
            cancel,
        )
    }

    /// Starts `work` on a thread called `name`. The work is handed what to send its results
    /// with, and the flag that is set once nobody waits for them any more.
    pub fn spawn<F>(name: &str, work: F) -> std::io::Result<Self>
    where
        T: Send + 'static,
        F: FnOnce(&mpsc::Sender<T>, &AtomicBool) + Send + 'static,
    {
        let (tx, worker, cancel) = Self::channel();
        std::thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || work(&tx, &cancel))?;
        Ok(worker)
    }

    /// A request for work that is done already: `sent` is what it has to give.
    pub fn done(sent: T) -> Self {
        let (tx, worker, _) = Self::channel();
        // `worker` holds the other end, so there is somewhere for it to go
        drop(tx.send(sent));
        worker
    }

    pub fn try_recv(&self) -> Result<T, mpsc::TryRecvError> {
        self.rx.try_recv()
    }

    /// What the work sent, once it has sent it, or that its thread is [`Gone`]. `None` while
    /// the work is still under way: nothing else wakes the window when it ends, so the window
    /// is asked to draw again after `again`.
    pub fn poll(&self, ctx: &egui::Context, again: std::time::Duration) -> Option<Result<T, Gone>> {
        match self.rx.try_recv() {
            Ok(sent) => Some(Ok(sent)),
            Err(mpsc::TryRecvError::Disconnected) => Some(Err(Gone)),
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(again);
                None
            }
        }
    }

    /// Asks the work to stop, and goes on waiting for what it still sends.
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    #[cfg(test)]
    fn recv_timeout(&self, timeout: std::time::Duration) -> Result<T, mpsc::RecvTimeoutError> {
        self.rx.recv_timeout(timeout)
    }
}

impl<T> Drop for Worker<T> {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// egui's proportional face is Ubuntu-Light, which carries no arrows or
/// triangles: `▸` and the sort carets reach the screen as the
/// replacement square. Hack is already linked in as the monospace face
/// and has them, so appending it to the proportional chain costs no
/// bytes and changes no glyph Ubuntu-Light already covers. Every
/// `egui::Context` the crate draws into needs this — the snapshot
/// harness builds its own.
fn install_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    if let Some(proportional) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
        proportional.push("Hack".to_owned());
    }
    ctx.set_fonts(fonts);
}

/// What every `egui::Context` that the crate draws into is given before its first frame: the
/// fonts, and the two looks. The picture tests build their own context, and give it the same.
pub fn set_up(ctx: &egui::Context) {
    install_fonts(ctx);
    looks::install(ctx);
}

/// Load one action's full record back from the trace file. There is none for a row that a
/// build read in one pass did not keep, which has no length.
pub fn load_full(tr: &Trace, off: u64, len: u32) -> Option<serde_json::Value> {
    use std::io::Read;
    use std::io::Seek;
    use std::io::SeekFrom;
    if len as usize > detail::MAX_DETAIL_RECORD_BYTES || off.checked_add(u64::from(len)).is_none() {
        return None;
    }
    let mut f = tr.source_reader().ok()?;
    f.seek(SeekFrom::Start(off)).ok()?;
    let mut buf = vec![0u8; len as usize];
    f.read_exact(&mut buf).ok()?;
    tr.validate_source().ok()?;
    let s = String::from_utf8_lossy(&buf);
    serde_json::from_str(s.trim_end().trim_end_matches(',')).ok()
}

fn digest_query(query: &str) -> bool {
    let (hash, size) = query
        .split_once(':')
        .map_or((query, None), |(h, s)| (h, Some(s)));
    hash.len() >= 8
        && hash.bytes().all(|b| b.is_ascii_hexdigit())
        && size.is_none_or(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
}

fn contains_folded(name: &str, query: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    if name.is_ascii() && query.is_ascii() {
        name.as_bytes()
            .windows(query.len())
            .any(|part| part.eq_ignore_ascii_case(query.as_bytes()))
    } else {
        name.to_lowercase().contains(query)
    }
}

/// The rows the Previous and Next step buttons select, given the visible rows in display order
/// and the selected row. Steps move only through visible rows, so a step never selects a row the
/// view hides; with no visible row selected, Next selects the first one.
fn step_targets(visible: &[usize], selected: Option<usize>) -> (Option<usize>, Option<usize>) {
    let position = selected.and_then(|s| visible.iter().position(|&i| i == s));
    let previous = position.and_then(|p| p.checked_sub(1)).map(|p| visible[p]);
    let next = visible.get(position.map_or(0, |p| p + 1)).copied();
    (previous, next)
}

/// Previous and Next step buttons over the visible rows; returns the row to select, if one was
/// clicked.
fn step_buttons(ui: &mut egui::Ui, visible: &[usize], selected: Option<usize>) -> Option<usize> {
    let (previous, next) = step_targets(visible, selected);
    let mut chosen = None;
    if ui
        .add_enabled(previous.is_some(), egui::Button::new("Previous step"))
        .clicked()
    {
        chosen = previous;
    }
    if ui
        .add_enabled(next.is_some(), egui::Button::new("Next step"))
        .clicked()
    {
        chosen = next;
    }
    chosen
}

fn load_digest_index(tr: &Trace, cancel: &AtomicBool) -> anyhow::Result<Vec<Option<String>>> {
    use std::io::Read;
    use std::io::Seek;
    use std::io::SeekFrom;
    #[derive(serde::Deserialize)]
    struct Args {
        digest: Option<String>,
    }
    #[derive(serde::Deserialize)]
    struct Row {
        args: Option<Args>,
    }
    anyhow::ensure!(
        tr.rows_are_in_a_file(),
        "{}: this build was read in one pass and has no trace file to read digests from",
        tr.path
    );
    let mut index = vec![None; tr.acts.len()];
    let mut reader = tr.source_reader()?;
    let mut order: Vec<_> = tr
        .acts
        .iter()
        .enumerate()
        .filter(|(_, a)| a.flags & F_NOT_RECIPE == 0)
        .map(|(i, a)| (a.off, i))
        .collect();
    order.sort_unstable();
    let mut bytes = Vec::new();
    for (off, i) in order {
        anyhow::ensure!(!cancel.load(Ordering::Relaxed), "digest indexing canceled");
        bytes.resize(tr.acts[i].len as usize, 0);
        reader.seek(SeekFrom::Start(off))?;
        reader.read_exact(&mut bytes)?;
        let raw = std::str::from_utf8(&bytes)?
            .trim_end()
            .trim_end_matches(',');
        if let Ok(row) = serde_json::from_str::<Row>(raw) {
            index[i] = row
                .args
                .and_then(|args| args.digest)
                .map(|d| d.to_ascii_lowercase());
        }
    }
    tr.validate_source()?;
    Ok(index)
}

/// Upload rows named for display, each paired with the act index it
/// opens; the index is `None` where the action is not in the trace.
pub type UploadWaits = Vec<(String, Option<usize>)>;

/// Compact admission weights retained after temporary decoded extras are released.
pub struct AdmissionWeights {
    pub weights: Vec<i64>,
    pub n_recorded: usize,
    pub n_actions: usize,
    pub n_modified: usize,
}

/// Advanced reports are independent requests. Completed empty reports also
/// count, so missing graph data does not cause repeated work or a spinner.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AnalysisReports {
    whatif: bool,
    findings: bool,
    blast: bool,
}

impl AnalysisReports {
    const ALL: Self = Self {
        whatif: true,
        findings: true,
        blast: true,
    };

    fn for_panels(panels: &Panels) -> Self {
        Self {
            whatif: panels.whatif,
            findings: panels.findings,
            blast: panels.blast,
        }
    }

    fn include(&mut self, other: Self) {
        self.whatif |= other.whatif;
        self.findings |= other.findings;
        self.blast |= other.blast;
    }

    fn pending(self, completed: Self) -> Self {
        Self {
            whatif: self.whatif && !completed.whatif,
            findings: self.findings && !completed.findings,
            blast: self.blast && !completed.blast,
        }
    }
}

/// Compact report results, computed on a worker. Expensive replay reports
/// are requested separately from the base overview; transient Facts/Extras
/// are released after each pass rather than retained for the whole session.
pub struct Analysis {
    pub reports: AnalysisReports,
    pub admission: Option<Arc<AdmissionWeights>>,
    pub ov_rows: Vec<analyses::OverviewRow>,
    pub breakdown: Vec<analyses::BreakdownRow>,
    pub rule_sites: Vec<analyses::RuleSiteRow>,
    pub top_mem: Vec<(analyses::MemRow, Option<usize>)>,
    pub queue: Option<(analyses::QueueOverview, Option<usize>, String)>,
    pub peers: Vec<analyses::PeerRow>,
    pub stall: analyses::StallReport,
    /// cohort samples resolved to act indices, parallel to
    /// `stall.cohorts`
    pub stall_samples: Vec<Option<usize>>,
    pub extras_unmatched: usize,
    /// sorted per-category duration distributions — the same data the
    /// peers table shows, kept for the detail popup's rank line
    pub peer_durs: fxhash::FxHashMap<String, Vec<i64>>,
    /// build-median effective input-fetch rate over >10 MiB transfers
    /// (bytes/s), for the popup's rate-in-context line
    pub fetch_med_bps: Option<f64>,
    /// CP-replay scenarios; `None` when no DAG was stitched yet
    pub whatif: Option<crate::sim::WhatIfReport>,
    /// retry census + each row's act index for navigation
    pub retries: Option<(crate::analyses::RetryCensus, Vec<Option<usize>>)>,
    /// attempts that lost a local-vs-remote race + each row's act index
    pub cancelled: Option<(crate::analyses::CancelledCensus, Vec<Option<usize>>)>,
    /// ranked findings + rows' act indices for navigation (opportunities
    /// degrade to bounds when the DAG was not stitched yet)
    pub findings: Option<(crate::findings::FindingsReport, Vec<Option<usize>>)>,
    /// top blast-radius candidates by recorded descendant path cost; `None`
    /// when no DAG was stitched yet
    pub blast: Option<Vec<crate::blast::Blast>>,
    /// input-upload sub-stage breakdown and its click-through targets: the
    /// worst permit waits, then the uploads that waited beside a local attempt
    pub upload: Option<(crate::upload::UploadReport, UploadWaits, UploadWaits)>,
}

impl Analysis {
    /// A new pass computes only missing reports. Move the compact earlier
    /// results forward without retaining their Facts/Extras or replaying them.
    fn retain_completed_reports(&mut self, previous: &mut Self) {
        if !self.reports.whatif {
            self.whatif = previous.whatif.take();
        }
        if !self.reports.findings {
            self.findings = previous.findings.take();
        }
        if !self.reports.blast {
            self.blast = previous.blast.take();
        }
        self.reports.include(previous.reports);
    }
}

/// The panel computation, callable synchronously (tests) or from the
/// worker thread (`ensure_analysis`).
pub fn compute_analysis(
    tr: &Trace,
    g: Option<&graph::Graph>,
    bundle: Option<&dag::DagBundle>,
    run_id: Option<&str>,
) -> anyhow::Result<Analysis> {
    let summary = g.map(|g| GraphSummary::new(g, g_and_chain(tr, g, run_id)));
    compute_analysis_cancellable(
        tr,
        summary.as_ref(),
        bundle,
        run_id,
        AnalysisReports::ALL,
        &|| false,
    )
}

// Match the displayed path's tie-breaking in the window and headless reports.
fn g_and_chain(tr: &Trace, g: &graph::Graph, run: Option<&str>) -> Option<dag::CpChain> {
    dag::build_full(tr, g, run).map(|(b, st)| dag::chain_from_bundle(&b, &st))
}

fn compute_analysis_cancellable(
    tr: &Trace,
    g: Option<&GraphSummary>,
    bundle: Option<&dag::DagBundle>,
    run_id: Option<&str>,
    reports: AnalysisReports,
    cancel: &(dyn Fn() -> bool + Sync),
) -> anyhow::Result<Analysis> {
    anyhow::ensure!(!cancel(), "analysis canceled");
    let x = analyses::load_extras_cancellable(tr, cancel)?;
    if let Some(e) = &x.source_error {
        anyhow::bail!("{e}");
    }
    if let Some(g) = g {
        graph::check_trace_pair(tr, run_id, &g.meta)?;
    }
    let f = analyses::Facts::for_run(tr, &x, run_id)?;
    let resolve = |ev: u32| -> Option<usize> { f.ev.get(ev as usize).map(|&a| a as usize) };
    let o = analyses::overview_facts(&f);
    let chain = g.and_then(|g| g.chain.as_ref());
    let ov_rows = analyses::overview_rows(&f, &o, chain, &fmt_when_local);
    let top_mem = analyses::top_memory(&f, analyses::TOP_MEMORY_N)
        .into_iter()
        .map(|r| {
            let a = Some(r.act);
            (r, a)
        })
        .collect();
    let queue = analyses::queue_overview(&f).map(|q| {
        let a = resolve(q.max_ev);
        let name = f.name(q.max_ev).to_owned();
        (q, a, name)
    });
    let stall = analyses::stall_audit(&f);
    let stall_samples = stall.cohorts.iter().map(|c| resolve(c.sample)).collect();
    let ps = analyses::peer_stats(&f);
    let peers = ps.table(&f);
    let peer_durs = ps.into_named(&f);
    anyhow::ensure!(!cancel(), "analysis canceled");
    let sim_input = bundle.map(|b| crate::sim::sim_input(b, &x));
    let admission = sim_input.as_ref().map(|si| {
        let (weights, n_modified) = sim::w_free_admission(si);
        let (n_recorded, n_actions) = sim::admission_coverage(si);
        Arc::new(AdmissionWeights {
            weights,
            n_recorded,
            n_actions,
            n_modified,
        })
    });
    let whatif = if reports.whatif {
        bundle
            .zip(sim_input.as_ref())
            .map(|(b, si)| {
                crate::sim::standard_whatifs_cancellable(b, si, &|| cancel())
                    .ok_or_else(|| anyhow::anyhow!("analysis canceled"))
            })
            .transpose()?
    } else {
        None
    };
    anyhow::ensure!(!cancel(), "analysis canceled");
    let retries = analyses::retry_census(&f, usize::MAX).map(|c| {
        let acts = c.rows.iter().map(|r| resolve(r.ev)).collect();
        (c, acts)
    });
    let cancelled = analyses::cancelled_census(&f).map(|c| {
        let acts = c.rows.iter().map(|r| resolve(r.ev)).collect();
        (c, acts)
    });
    let findings = if reports.findings {
        let d = bundle
            .zip(sim_input.as_ref())
            .map(|(b, si)| {
                crate::findings::DagCtx::new_cancellable(b, si, &|| cancel())
                    .ok_or_else(|| anyhow::anyhow!("analysis canceled"))
            })
            .transpose()?;
        let rep = crate::findings::findings_cancellable(&f, d.as_ref(), &|| cancel())
            .ok_or_else(|| anyhow::anyhow!("analysis canceled"))?;
        let acts: Vec<Option<usize>> = rep.rows.iter().map(|r| r.ev.and_then(resolve)).collect();
        Some((rep, acts))
    } else {
        None
    };
    anyhow::ensure!(!cancel(), "analysis canceled");
    let blast = if reports.blast {
        bundle
            .map(|b| {
                let bi = crate::blast::BlastIndex::new_cancellable(b, tr, &x, &|| cancel())
                    .ok_or_else(|| anyhow::anyhow!("analysis canceled"))?;
                bi.top_candidates_cancellable(b, &x, crate::blast::MAX_CANDIDATES, &|| cancel())
                    .ok_or_else(|| anyhow::anyhow!("analysis canceled"))
            })
            .transpose()?
    } else {
        None
    };
    anyhow::ensure!(!cancel(), "analysis canceled");
    let upload = crate::upload::upload_report(&f).map(|r| {
        let named = |rows: &[(u32, i64)]| -> UploadWaits {
            rows.iter()
                .map(|&(e, _)| (f.name(e).to_owned(), resolve(e)))
                .collect()
        };
        let tops = named(&r.top_wait);
        let race = named(&r.local_race);
        (r, tops, race)
    });
    Ok(Analysis {
        reports,
        admission,
        retries,
        cancelled,
        ov_rows,
        breakdown: analyses::breakdown(&f),
        rule_sites: analyses::rule_sites(&f, analyses::RULE_SITES_N),
        top_mem,
        queue,
        peers,
        stall,
        stall_samples,
        extras_unmatched: x.unmatched,
        peer_durs,
        fetch_med_bps: analyses::fetch_rate_median(&f),
        whatif,
        findings,
        blast,
        upload,
    })
}

/// The overview's `Date` row renders the run's wall clock in the local
/// zone with its abbreviation ("Wed 2026-08-27 17:30:00 PDT"); UTC
/// fallback when the timestamp or the system zone is unusable.
pub fn fmt_when_local(us: i64) -> String {
    let Ok(ts) = jiff::Timestamp::from_microsecond(us) else {
        return analyses::fmt_when_utc(us);
    };
    let z = ts.to_zoned_datetime(jiff::tz::TimeZone::system());
    jiff::fmt::strtime::format("%a %Y-%m-%d %H:%M:%S %Z", &z)
        .unwrap_or_else(|_| analyses::fmt_when_utc(us))
}

/// Once stitching is complete the viewer needs counts and provenance, not
/// another copy of every target name and dependency edge.
pub struct GraphSummary {
    pub meta: graph::GraphMeta,
    pub n_rows: usize,
    pub n_edges: usize,
    pub n_joins: usize,
    pub chain: Option<dag::CpChain>,
}

impl GraphSummary {
    pub fn new(g: &graph::Graph, chain: Option<dag::CpChain>) -> Self {
        Self {
            meta: g.meta.clone(),
            n_rows: g.n_rows,
            n_edges: g.n_edges,
            n_joins: g.is_join.iter().filter(|&&v| v).count(),
            chain,
        }
    }
}

pub enum GState {
    Absent,
    Loading(Worker<anyhow::Result<graph::Graph>>),
    Building(
        Worker<(
            Arc<graph::Graph>,
            Option<(Arc<dag::DagBundle>, dag::DagStats)>,
        )>,
    ),
    Ready {
        g: Arc<GraphSummary>,
        dag: Option<Arc<dag::DagBundle>>,
        /// the graph's and the stitch's shortfalls, the same decision
        /// the JSON envelopes make
        quality: Box<quality::Quality>,
    },
    Failed(String),
}

/// The health chips the quality decision owns: an incomplete capture,
/// an unrecorded outcome, and a graph that is not whole. Empty when
/// there is nothing to say.
pub(crate) fn quality_chips(q: &quality::Quality) -> Vec<(String, egui::Color32)> {
    let amber = config::ui_color(config::UI_CAUTION_FILL);
    let mut chips = Vec::new();
    if !q.capture_complete() {
        chips.push(("capture: incomplete".to_owned(), amber));
    }
    if q.outcome_unrecorded {
        chips.push(("outcome: unknown".to_owned(), amber));
    }
    if let Some(g) = &q.graph
        && !q.graph_complete()
    {
        let detail = match &q.stitch {
            Some(s) if s.n_defined < s.n_events => format!(
                "{}/{} actions with rows",
                humanize::count(s.n_defined as u64),
                humanize::count(s.n_events as u64)
            ),
            _ => match q.graph_limitations().first() {
                Some(reason) => humanize::mid_ellipsis(reason, 88),
                None => match g.declared_nodes {
                    Some(n) => format!(
                        "{}/{} rows",
                        humanize::count(g.loaded_rows as u64),
                        humanize::count(n.max(0) as u64)
                    ),
                    None => format!("{} rows", humanize::count(g.loaded_rows as u64)),
                },
            },
        };
        chips.push((format!("graph: PARTIAL {detail}"), amber));
    }
    chips
}

#[derive(Default)]
pub struct Panels {
    pub command: bool,
    pub overview: bool,
    pub longest: bool,
    pub failed: bool,
    pub retried: bool,
    pub cancelled: bool,
    pub breakdown: bool,
    pub top_mem: bool,
    pub rule_sites: bool,
    pub whatif: bool,
    pub findings: bool,
    pub blast: bool,
    pub upload: bool,
    pub peers: bool,
    pub stall: bool,
    pub cp: bool,
    /// Buck's reported path, for captures without a dependency graph.
    pub reported_cp: bool,
    /// Running the command again with its graph recorded.
    pub rerun: bool,
    pub cascade: bool,
    pub health: bool,
    pub help: bool,
    pub glossary: bool,
}

/// One or more live overrides on the critical path. The walker keeps a
/// stack of them rather than a single slot: two steps on the same chain
/// each showing "saves 66s" do not save 132s together, so the only way
/// to answer "what do I get if I fix all three" is to replay them at
/// once.
#[derive(Clone, Debug, PartialEq)]
pub enum CpOverride {
    /// one step's duration replaced; `label` is the menu wording
    /// ("at 50%", "removed") the banner reads back
    Node {
        act: usize,
        w_us: i64,
        label: String,
    },
    /// every node's execution-admission wait removed. Rewrites the whole
    /// weight vector rather than one entry, so it is the base any `Node`
    /// override is then applied on top of: a `Node` override on the same
    /// node wins, and that row's marginal restores the admission-free
    /// weight, not the measured one.
    FreeAdmission,
}

const FREE_ADMISSION_LABEL: &str = "execution_concurrency_limit waits removed";

/// How many top steps the walker's combined-savings caption replays at
/// once.
pub const N_TOP_SAVINGS: usize = 5;

/// The pair behind [`Ready::cp_savings_combined`]: the sum of the
/// `N_TOP_SAVINGS` largest single-step savings, and one replay with all
/// of them free. `None` when there is nothing to compare — fewer than
/// two steps, or no step that saves anything.
fn combined_top_savings(b: &dag::DagBundle, savings: &HashMap<usize, i64>) -> Option<(i64, i64)> {
    let mut top: Vec<(usize, i64)> = savings.iter().map(|(&a, &s)| (a, s)).collect();
    // ties break on act index so the caption is stable across runs
    top.sort_by(|x, y| y.1.cmp(&x.1).then(x.0.cmp(&y.0)));
    top.truncate(N_TOP_SAVINGS);
    if top.len() < 2 {
        return None;
    }
    let sum: i64 = top.iter().map(|&(_, s)| s).sum();
    if sum <= 0 {
        return None;
    }
    let edits: Vec<(u32, i64)> = b
        .dag
        .act_of_node
        .iter()
        .enumerate()
        .filter(|&(_, &a)| top.iter().any(|&(act, _)| act as u32 == a))
        .map(|(n, _)| (n as u32, 0))
        .collect();
    let s = sim::simulate_edits(b, &edits, "top steps free");
    Some((sum, s.base_cp_us - s.cp_us))
}

/// What each step of the critical path would save if it alone took no time, by the step's
/// act index: the Savings column. One pass over the graph finds them all, where a replay
/// for each step is a pass for each. `None` once `cancelled` says so.
fn step_savings(b: &dag::DagBundle, cancelled: &impl Fn() -> bool) -> Option<HashMap<usize, i64>> {
    let ranked = sim::cp_rank_topk_cancellable(b, usize::MAX, cancelled)?;
    Some(
        ranked
            .rows
            .iter()
            .filter(|row| row.act != u32::MAX)
            .map(|row| (row.act as usize, row.save_elim_us))
            .collect(),
    )
}

/// What the savings worker sends: each step's saving, then the pair behind
/// [`Ready::cp_savings_combined`], then that it is done. It sends nothing once `cancelled`
/// says so, and stops once nobody listens.
fn send_step_savings(
    b: &dag::DagBundle,
    tx: &mpsc::Sender<CpSavingsMsg>,
    cancelled: &impl Fn() -> bool,
) {
    let Some(all) = step_savings(b, cancelled) else {
        return;
    };
    for (&act, &saved) in &all {
        if tx.send(CpSavingsMsg::One(act, saved)).is_err() {
            return;
        }
    }
    if let Some((sum, together)) = combined_top_savings(b, &all) {
        drop(tx.send(CpSavingsMsg::Combined(sum, together)));
    }
    tx.send(CpSavingsMsg::Complete).ok();
}

/// One result from the savings worker.
pub enum CpSavingsMsg {
    /// (act index, wall saved if that step alone were free)
    One(usize, i64),
    /// the pair behind [`Ready::cp_savings_combined`], sent last
    Combined(i64, i64),
    Complete,
}

/// The what-if the CP walker displays in place of the live critical
/// path — the replayed result of every live [`CpOverride`]. Sim-vs-sim:
/// `base_cp_us` is the measured critical path, the same baseline for
/// every override count, so stacking a second one cannot re-score the
/// first.
#[derive(Clone)]
pub struct CpSimView {
    /// the edited step's act index; `None` when the scenario does not
    /// name one action (several steps at once, or a whole-graph replay)
    pub act: Option<usize>,
    pub label: String,
    pub base_cp_us: i64,
    pub cp_us: i64,
    /// the simulated critical path as act indices
    pub path: Vec<usize>,
    /// each `path` step's simulated duration, parallel to `path`. Every
    /// surface that totals or scales the path must read these — a
    /// simulated path drawn with measured durations sums to neither
    /// `cp_us` nor the measured wall.
    pub w_us: Vec<i64>,
}

impl CpSimView {
    pub fn has_consistent_duration(&self) -> bool {
        self.path.len() == self.w_us.len()
            && self.w_us.iter().all(|&weight| weight >= 0)
            && self
                .w_us
                .iter()
                .try_fold(0i64, |total, &weight| total.checked_add(weight))
                == Some(self.cp_us)
    }
}

/// What the scenario worker streams back: the replay first, then one
/// marginal per override as each extra replay lands. They arrive
/// separately because the scenario is one replay and the marginals are
/// N more — making the walker wait for all of them would stall the
/// numbers it already has.
pub enum CpSimMsg {
    View(CpSimView),
    /// (index into `cp_overrides`, that override's marginal saving)
    Margin(usize, i64),
    Complete,
}

/// The critical-path walker's steps and the duration of each: the live
/// path with measured durations, or the simulated path with its replayed
/// weights. The two come back together because a simulated path drawn
/// with measured durations sums to neither `cp_us` nor the measured
/// wall, and every surface that totals or scales the path reads this.
pub fn cp_walk_steps(
    sim: Option<&CpSimView>,
    cp_list: &[usize],
    acts: &[crate::types::Act],
) -> (Vec<usize>, Vec<i64>) {
    match sim {
        Some(s) => (s.path.clone(), s.w_us.clone()),
        None => (
            cp_list.to_vec(),
            cp_list.iter().map(|&i| acts[i].dur).collect(),
        ),
    }
}

pub struct Ready {
    pub command_view: command_ui::State,
    pub reported_path: reported_path::State,
    pub rerun: rerun_ui::State,
    pub tr: Arc<Trace>,
    pub run_id: Option<String>,
    /// the status-bar line, also quoted into the analysis prompt
    pub summary: String,
    pub selected: Option<usize>,
    /// navigation request the timeline consumes this frame
    pub nav_req: Option<usize>,
    /// previously selected actions, oldest first (Back / Backspace)
    pub hist: Vec<usize>,
    /// set by a Back navigation so `select` unwinds the history instead
    /// of extending it
    pub nav_back: bool,
    // ---- viewport ----
    pub t_left: f64,
    pub upp: f64,
    pub scroll: f32,
    pub row_h: f32,
    pub show_conc: bool,
    pub show_gutter: bool,
    pub cp_on: bool,
    pub painted: usize,
    // ---- filter ----
    pub filter: String,
    pub matches: Option<Vec<bool>>,
    pub match_list: Vec<usize>,
    pub match_cursor: usize,
    /// the Find overlay is open (Cmd/Ctrl+F, View menu)
    pub find_open: bool,
    /// What the View menu asked of the timeline since the timeline was last drawn.
    pub view_acts: Vec<keys::ViewAct>,
    /// focus the Find input on the frame it opens
    pub find_focus: bool,
    // ---- lazily built render data ----
    pub minimap: Option<egui::TextureHandle>,
    pub conc: Vec<u32>,
    pub conc_max: u32,
    /// The stretch of the timeline that [`Self::conc`] is spread over.
    pub conc_window: (i64, i64),
    /// act index -> its stage array (None = record has no stages)
    pub stage_cache: HashMap<usize, Option<[i64; crate::detail::STAGE_N]>>,
    /// Compact positioned coverage; stage counters never acquire timestamps.
    pub activity_cache: HashMap<usize, Vec<(i64, i64, crate::activity::Stretch)>>,
    pub activity_state: Vec<u8>,
    pub activity_cache_intervals: usize,
    /// How long a frame goes on reading the stretches of the bars in view, once it has
    /// read those of one. The rest are read in the frames after it.
    pub activity_read_limit: std::time::Duration,
    /// For the bar that the pointer was last over, by its index: what the pointer over it
    /// says that the bar has, which is read from the bar's record once.
    pub bar_has: Option<(usize, Vec<String>)>,
    /// per act, the recorded `stages.cache_query_us`: `None` when the
    /// record has no such key, which is distinct from a measured zero
    pub lookup_cache: HashMap<usize, Option<i64>>,
    /// ancestry highlight (right-click ▸ show/list)
    pub anc_set: Option<HashSet<usize>>,
    pub anc_list: Vec<usize>,
    pub anc_title: String,
    pub anc_window: bool,
    /// right-click context menu: (act index, where and when it opened)
    pub ctx_menu: Option<(usize, widgets::MenuAt)>,
    /// the open action-detail popup, built once per selection
    pub detail: Option<detail_ui::Detail>,
    /// recipe action count (prompt context)
    pub n_events: usize,
    selected_class_count: [usize; config::CLASS_N],
    /// critical-path walker slider position
    pub cp_step: usize,
    pub cp_selected: Option<usize>,
    /// pan/zoom of the critical-path strip, driven by the same gestures
    /// as the stage bar
    pub cp_view: stagebar::BarState,
    /// pan/zoom of the composition bar under the critical path
    pub cp_shares_view: stagebar::BarState,
    /// What each critical-path step recorded besides its stage counters, read from its record
    /// along with them
    pub cp_evidence: HashMap<usize, detail::StepEvidence>,
    pub panels: Panels,
    /// The longest rows of the command: its actions, its tests and its own steps
    pub longest: Vec<usize>,
    /// What each of `longest` moved, read from its record when the list is built
    pub longest_data: HashMap<usize, detail::DataMoved>,
    /// What each of `longest` is, as the list's `Type` column says it
    pub longest_kinds: HashMap<usize, &'static str>,
    pub failed_list: Vec<usize>,
    pub cp_list: Vec<usize>,
    /// act -> lowercase RE digest, built lazily by `ensure_digest_ix`
    pub digest_ix: Option<Vec<Option<String>>>,
    digest_running: Option<Worker<anyhow::Result<Vec<Option<String>>>>>,
    digest_error: Option<String>,
    /// The timeline plot's painted x range, recorded each canvas frame.
    /// The minimap, its brush, and the horizontal scrollbar are all
    /// drawn *outside* the central panel, so the only way they can share
    /// the plot's time axis is to be told where it is: the plot starts
    /// one lane gutter in from the window edge and stops one scrollbar
    /// short of the other, and anything that maps time to x with the
    /// window's own rect is off by both.
    pub canvas_x0: f32,
    pub canvas_w: f32,
    /// The top of the plot, under the ruler and the strip of actions in flight, recorded the
    /// same way: whatever points at an action on the timeline has to know where its lane is
    /// drawn.
    pub canvas_y0: f32,
    /// The plot's painted height, recorded the same way and for the same
    /// reason: the overview's brush has to bracket the lanes on screen,
    /// and how many those are is `canvas_h / row_h`.
    pub canvas_h: f32,
    pub gstate: GState,
    pub graph_warning: Option<String>,
    pub native_popups: bool,
    /// The Open menu's own state. It only ever records what was asked
    /// for; the app is what replaces the trace.
    pub open: open::OpenState,
    /// What converting this command's event log warned about, shown until dismissed.
    pub open_warnings: Vec<String>,
    /// The hold on this command in the local cache for as long as it is on screen. Never read:
    /// dropping it is what lets the command go.
    pub viewing: Option<ingest::store::Viewing>,
    pub toast: Option<(String, Instant)>,
    pub an: Option<Box<Analysis>>,
    pub an_running: Option<Worker<anyhow::Result<Box<Analysis>>>>,
    analysis_requested: bool,
    analysis_reports_requested: AnalysisReports,
    /// the current `an`/`an_running` was computed without the graph
    /// (kicked off while it was still loading)
    pub an_lacks_graph: bool,
    /// a failed (or panicked) analysis worker, rendered wherever a
    /// panel would otherwise spin forever
    pub an_error: Option<String>,
    pub ov_sort: (u8, bool),
    pub sorts: HashMap<&'static str, (u8, bool)>,
    pub cp_set: Option<HashSet<usize>>,
    /// every live what-if, in the order they were clicked. Mutate only
    /// through `set_cp_override` / `clear_cp_override(s)`, which respawn
    /// the replay — an edit that skips the respawn leaves the walker
    /// drawing the previous scenario's numbers.
    pub cp_overrides: Vec<CpOverride>,
    /// the replay of `cp_overrides` (None = live critical path)
    pub cp_sim: Option<CpSimView>,
    pub cp_sim_rx: Option<Worker<CpSimMsg>>,
    pub cp_sim_error: Option<String>,
    /// each override's marginal saving, parallel to `cp_overrides`;
    /// `None` until its replay lands. Reset by `respawn_cp_sim`, so a
    /// row can never show the previous scenario's number — and never
    /// `0`, which means reverting that override alone does not raise the
    /// current simulated critical path (not that the action is off-path).
    pub cp_margins: Vec<Option<i64>>,
    /// act idx -> simulated wall saved if that CP step were free
    pub cp_savings: HashMap<usize, i64>,
    pub cp_savings_rx: Option<Worker<CpSavingsMsg>>,
    pub cp_savings_error: Option<String>,
    /// (Σ of the five largest single-step savings, one replay with all
    /// five free). Only meaningful as a pair: the gap between them is
    /// the whole point, and neither number answers the question alone.
    pub cp_savings_combined: Option<(i64, i64)>,
    /// CP-walker context menu: (act index, where and when it opened, in
    /// the walker's own viewport)
    pub cp_ctx: Option<(usize, widgets::MenuAt)>,
    /// Compact results and the cancelable worker for greedy CP removals.
    pub cascade: cascade::CascadeState,
}

impl Ready {
    /// Test support: the window over `tr`, the trace of a fixture. The graph of the fixture
    /// that goes with it by its name is read on a thread of its own, as the graph of a
    /// build reaches the window after its trace. Nothing that the program opens comes this
    /// way: a build that the window loads brings its graph with it (`Ready::from_loaded`).
    pub fn new(tr: Trace, run_id: Option<String>) -> Self {
        // a conversion file holds its own graph: there is none to look for by its name
        let beside = match tr.conversion() {
            Some(_) => None,
            None => graph::sibling_graph_path(&tr.path),
        };
        let reading = beside.map(|path| {
            // the window can close while a worker is still running, so
            // a closed channel is an ordinary outcome and not an error
            Worker::spawn("retrace-graph", move |tx, _| {
                drop(tx.send(graph::load_graph(&path)))
            })
        });
        match reading.transpose() {
            Ok(reading) => Self::new_with_pending_graph(tr, run_id, reading),
            Err(e) => {
                let mut ready = Self::new_with_pending_graph(tr, run_id, None);
                ready.gstate = GState::Failed(format!("cannot start graph worker: {e}"));
                ready
            }
        }
    }

    fn from_loaded(loaded: LoadedTrace, run_sel: Option<&str>) -> anyhow::Result<Self> {
        // A run that the trace does not hold is refused before the window is made of it.
        // Whether the graph is that run's is judged in poll_graph.
        let run_id = parse::select_trace_run(&loaded.tr, run_sel)?;
        Ok(Self::from_validated_load(loaded, run_id))
    }

    fn from_validated_load(mut loaded: LoadedTrace, run_id: Option<String>) -> Self {
        let notices = std::mem::take(&mut loaded.notices);
        let viewing = loaded.viewing.take();
        let toast = loaded.toast.take();
        let (tr, pending) = loaded.into_parts();
        let mut ready = Self::new_with_pending_graph(tr, run_id, pending);
        ready.open_warnings = notices;
        ready.viewing = viewing;
        ready.toast = toast.map(|said| (said, Instant::now()));
        ready
    }

    /// The window over `tr`. `pending` is what its graph comes from, where it has one.
    fn new_with_pending_graph(
        tr: Trace,
        run_id: Option<String>,
        pending: Option<Worker<anyhow::Result<graph::Graph>>>,
    ) -> Self {
        let gstate = match pending {
            Some(rx) => GState::Loading(rx),
            None => GState::Absent,
        };
        let recipes = tr
            .acts
            .iter()
            .filter(|a| a.flags & F_NOT_RECIPE == 0 && tr.action_in_run(a, run_id.as_deref()));
        let busy: i64 = recipes
            .clone()
            .fold(0i64, |sum, a| sum.saturating_add(a.dur.max(0)));
        let n_events = recipes.count() as i64;
        let nhits = tr
            .acts
            .iter()
            .filter(|a| {
                a.flags & (F_CACHE_HIT | F_TEST) == F_CACHE_HIT
                    && tr.action_in_run(a, run_id.as_deref())
            })
            .count() as i64;
        let restored: f64 = tr
            .acts
            .iter()
            .filter(|a| tr.action_in_run(a, run_id.as_deref()))
            .filter_map(|a| a.cache_bytes)
            .sum();
        let selected = tr.selected_summary(run_id.as_deref());
        let summary = detail::summary_line(&detail::SummaryFacts {
            n_events,
            span: selected.span_us.max(1),
            busy,
            at_once: selected.at_once as i64,
            cache_events: Some((nhits, restored)),
        });
        // fit the *plot*, not the window: dividing the span by the
        // window width leaves the last gutter-plus-scrollbar worth of
        // the trace (4.4% of it, 10.2 s on a large capture) hanging off
        // the right edge before the user has touched anything.
        let upp = tr.span as f64 / f64::from(canvas::DEFAULT_CANVAS_W);
        let n_events_v = n_events as usize;
        let command_view = command_ui::State::new(&tr, run_id.as_deref());
        let n_acts = tr.acts.len();
        let mut selected_class_count = [0; config::CLASS_N];
        for a in &tr.acts {
            if tr.action_in_run(a, run_id.as_deref()) {
                selected_class_count[(a.color as usize).min(config::CLASS_N - 1)] += 1;
            }
        }
        let failed_list = tr
            .acts
            .iter()
            .enumerate()
            .filter(|(_, a)| {
                a.flags & (F_FAILED | F_TEST) == F_FAILED && tr.action_in_run(a, run_id.as_deref())
            })
            .map(|(i, _)| i)
            .collect();
        Ready {
            command_view,
            reported_path: Default::default(),
            rerun: Default::default(),
            tr: Arc::new(tr),
            run_id,
            summary,
            selected: None,
            nav_req: None,
            hist: Vec::new(),
            nav_back: false,
            t_left: 0.0,
            upp,
            scroll: 0.0,
            row_h: config::get()
                .appearance
                .row_height
                .unwrap_or(config::BUILTIN_ROW_HEIGHT),
            show_conc: config::get().appearance.concurrency_strip.unwrap_or(true),
            show_gutter: config::get().appearance.lane_gutter.unwrap_or(true),
            cp_on: false,
            painted: 0,
            filter: String::new(),
            matches: None,
            match_list: Vec::new(),
            match_cursor: 0,
            find_open: false,
            view_acts: Vec::new(),
            find_focus: false,
            minimap: None,
            conc: Vec::new(),
            conc_max: 1,
            conc_window: (0, 0),
            stage_cache: HashMap::new(),
            activity_cache: HashMap::new(),
            activity_state: vec![0; n_acts],
            activity_cache_intervals: 0,
            activity_read_limit: canvas::READING_IN_A_FRAME,
            bar_has: None,
            lookup_cache: HashMap::new(),
            anc_set: None,
            anc_list: Vec::new(),
            anc_title: String::new(),
            anc_window: false,
            ctx_menu: None,
            detail: None,
            n_events: n_events_v,
            selected_class_count,
            cp_step: 0,
            cp_selected: None,
            cp_view: stagebar::BarState::default(),
            cp_shares_view: stagebar::BarState::default(),
            cp_evidence: HashMap::new(),
            panels: Panels::default(),
            longest: Vec::new(),
            longest_data: HashMap::new(),
            longest_kinds: HashMap::new(),
            failed_list,
            cp_list: Vec::new(),
            digest_ix: None,
            digest_running: None,
            digest_error: None,
            // corrected by the first painted frame
            canvas_x0: canvas::GUTTER_W,
            canvas_w: canvas::DEFAULT_CANVAS_W,
            canvas_y0: 0.0,
            canvas_h: canvas::DEFAULT_CANVAS_H,
            gstate,
            graph_warning: None,
            native_popups: config::native_popups(),
            open: open::OpenState::default(),
            open_warnings: Vec::new(),
            viewing: None,
            toast: None,
            an: None,
            an_running: None,
            analysis_requested: false,
            analysis_reports_requested: AnalysisReports::default(),
            an_lacks_graph: false,
            an_error: None,
            ov_sort: (2, true),
            sorts: HashMap::new(),
            cp_set: None,
            cp_overrides: Vec::new(),
            cp_sim: None,
            cp_sim_rx: None,
            cp_sim_error: None,
            cp_margins: Vec::new(),
            cp_savings: HashMap::new(),
            cp_savings_rx: None,
            cp_savings_error: None,
            cp_savings_combined: None,
            cp_ctx: None,
            cascade: cascade::CascadeState::default(),
        }
    }

    /// What ⇧Esc does. Popup open-state that lives outside `Panels` has
    /// to be cleared here as well, or the key leaves those windows on
    /// screen while claiming otherwise.
    pub fn close_all_popups(&mut self) {
        self.cascade.cancel();
        self.panels = Panels::default();
        self.ctx_menu = None;
        // the prompt window hangs off the detail popup, so dropping the
        // detail closes it too
        self.detail = None;
        self.anc_window = false;
        self.cp_ctx = None;
        self.find_open = false;
        self.open.close_chooser();
        self.open.cache = None;
    }

    /// Takes up the settings that a save in the Preferences window changed, of those this
    /// window was started with. One that the save left alone stays as it is here: a row height
    /// set with the keys is not put back because another setting was saved.
    pub fn take_up(&mut self, applied: &prefs_ui::Applied) {
        let (before, now) = (&applied.before, &applied.now);
        if now.row_height != before.row_height {
            // the lane at the top of the view stays at its top
            self.scroll *= now.row_height / self.row_h.max(0.01);
            self.row_h = now.row_height;
        }
        if now.concurrency_strip != before.concurrency_strip {
            self.show_conc = now.concurrency_strip;
        }
        if now.lane_gutter != before.lane_gutter {
            self.show_gutter = now.lane_gutter;
        }
        if now.popups_inside != before.popups_inside {
            self.native_popups = !now.popups_inside;
        }
        if applied.recolored {
            // the overview is a picture in the colors that were in use when it was made
            self.minimap = None;
        }
    }

    /// Open the action-detail popup on act `idx`: re-read its record
    /// from the file by byte offset and build the row list once.
    pub fn select(&mut self, idx: usize) {
        // Re-clicking the selected action does not add a duplicate Back entry.
        if !std::mem::take(&mut self.nav_back)
            && let Some(prev) = self.selected
            && prev != idx
        {
            self.hist.push(prev);
            if self.hist.len() > 64 {
                self.hist.remove(0);
            }
        }
        self.selected = Some(idx);
        self.detail = detail_ui::build_detail(self, idx);
        if self.detail.is_none() {
            // the record could not be re-read from the file (truncated,
            // replaced, unreadable range): a click that selects but
            // opens nothing must say why
            self.toast = Some((
                "cannot re-read this action's record from the trace file (was it truncated or replaced?)"
                    .to_owned(),
                Instant::now(),
            ));
        }
    }

    /// Return to the previously selected action, if there is one.
    pub fn go_back(&mut self, width: f32, view_h: f32) {
        if let Some(prev) = self.hist.pop() {
            self.nav_back = true;
            self.navigate(prev, width, view_h);
        }
    }

    pub fn fit(&mut self, width: f32) {
        self.t_left = 0.0;
        self.upp = self.tr.span as f64 / width.max(100.0) as f64;
    }

    /// Hard limits on the viewport, applied once per frame AFTER all
    /// input so no individual path (drag, wheel, pinch, keys, minimap,
    /// scrollbar, navigate) can escape them.
    pub fn clamp_view(&mut self, width: f32, view_h: f32) {
        let span = self.tr.span.max(1) as f64;
        let w = width.max(1.0) as f64;
        // never zoom out past the whole trace; the max is data-derived
        // and f64::clamp panics when min > max (degenerate span on a
        // wide window), so order the bounds
        self.upp = self.upp.clamp(0.05, (span / w).max(0.05));
        let view_us = self.upp * w;
        self.t_left = if view_us >= span {
            0.0
        } else {
            self.t_left.clamp(0.0, span - view_us)
        };
        let total_h = self.tr.lanes.len() as f32 * self.row_h;
        self.scroll = self.scroll.clamp(0.0, (total_h - view_h).max(0.0));
    }

    pub fn zoom_at(&mut self, factor: f64, px: f32) {
        let t_at = self.t_left + self.upp * px as f64;
        self.upp = (self.upp / factor).clamp(0.05, (self.tr.span as f64).max(0.05));
        self.t_left = t_at - self.upp * px as f64;
    }

    /// The vertical counterpart of [`Ready::zoom_at`]: taller or shorter
    /// lane rows, holding the lane under the cursor still. `py` is the
    /// cursor's offset from the top of the lane area, not from the top
    /// of the window.
    pub fn zoom_rows_at(&mut self, factor: f32, py: f32) {
        let lane_at = (self.scroll + py.max(0.0)) / self.row_h.max(0.01);
        self.row_h = (self.row_h * factor).clamp(canvas::ROW_H_MIN, canvas::ROW_H_MAX);
        self.scroll = (lane_at * self.row_h - py.max(0.0)).max(0.0);
    }

    pub fn navigate(&mut self, idx: usize, width: f32, view_h: f32) {
        let a = self.tr.acts[idx];
        if self.upp > (a.dur as f64) / (0.15 * width as f64) {
            self.upp = ((a.dur as f64) / (0.3 * width as f64)).max(0.05);
        }
        self.t_left = a.ts as f64 + a.dur as f64 / 2.0 - self.upp * width as f64 / 2.0;
        self.scroll = (a.lane as f32 * self.row_h - view_h / 2.0).max(0.0);
        self.select(idx);
    }

    pub fn clear_selection(&mut self) {
        if let Some(selected) = self.selected.take() {
            if self.hist.last() != Some(&selected) {
                self.hist.push(selected);
            }
        }
    }

    /// Recompute the match set for the current `filter`: case-insensitive
    /// substring over the full target string, plus digest-prefix matching
    /// so a digest copied out of another tool or a log jumps straight to its
    /// action. Clears the set when the query is empty.
    pub fn apply_filter(&mut self) {
        self.match_cursor = 0;
        if self.filter.is_empty() {
            self.matches = None;
            self.match_list.clear();
            return;
        }
        let q = self.filter.to_lowercase();
        let as_digest = digest_query(&q);
        if as_digest {
            self.ensure_digest_ix();
        }
        let dix = self.digest_ix.as_deref().unwrap_or(&[]);
        let mut flags = vec![false; self.tr.acts.len()];
        let mut list = Vec::new();
        for (i, a) in self.tr.acts.iter().enumerate() {
            if a.is_bookkeeping() || !self.tr.action_in_run(a, self.run_id.as_deref()) {
                continue;
            }
            let name = &self.tr.names[a.name as usize];
            let hit = contains_folded(name, &q)
                || (as_digest
                    && dix
                        .get(i)
                        .and_then(|d| d.as_deref())
                        .is_some_and(|d| d.starts_with(&q)));
            if hit {
                flags[i] = true;
                list.push(i);
            }
        }
        self.matches = Some(flags);
        self.match_list = list;
    }

    /// Names remain searchable while the optional digest index loads.
    fn ensure_digest_ix(&mut self) {
        if self.digest_ix.is_some() || self.digest_running.is_some() || self.digest_error.is_some()
        {
            return;
        }
        let tr = self.tr.clone();
        match Worker::spawn("retrace-digests", move |tx, cancel| {
            drop(tx.send(load_digest_index(&tr, cancel)));
        }) {
            Ok(worker) => self.digest_running = Some(worker),
            Err(e) => self.digest_error = Some(format!("cannot start digest index: {e}")),
        }
    }

    fn poll_digest_index(&mut self, ctx: &egui::Context) {
        let Some(worker) = &self.digest_running else {
            return;
        };
        let Some(done) = worker.poll(ctx, std::time::Duration::from_millis(100)) else {
            return;
        };
        self.digest_running = None;
        match done {
            Ok(Ok(index)) => {
                self.digest_ix = Some(index);
                self.apply_filter();
            }
            Ok(Err(e)) => self.digest_error = Some(format!("cannot index digests: {e:#}")),
            Err(Gone) => {
                self.digest_error = Some("digest index worker stopped; see stderr".into());
            }
        }
    }

    pub fn jump_match(&mut self, delta: isize, width: f32, view_h: f32) {
        if self.match_list.is_empty() {
            return;
        }
        let n = self.match_list.len() as isize;
        self.match_cursor = (((self.match_cursor as isize + delta) % n + n) % n) as usize;
        let idx = self.match_list[self.match_cursor];
        self.navigate(idx, width, view_h);
    }

    /// Kick the shared analysis computation if it is not already done or
    /// in flight. Every Analysis-menu item calls this.
    pub fn ensure_analysis(&mut self) {
        self.analysis_requested = true;
        self.analysis_reports_requested
            .include(AnalysisReports::for_panels(&self.panels));
        let completed = self
            .an
            .as_ref()
            .map_or(AnalysisReports::default(), |an| an.reports);
        let reports = self.analysis_reports_requested.pending(completed);
        if (self.an.is_some() && reports == AnalysisReports::default()) || self.an_running.is_some()
        {
            return;
        }
        // A pending graph would invalidate a graphless analysis immediately.
        if matches!(self.gstate, GState::Loading(_) | GState::Building(_)) {
            return;
        }
        self.an_error = None;
        let tr = self.tr.clone();
        let run_id = self.run_id.clone();
        let (g, bundle) = match &self.gstate {
            GState::Ready { g, dag, .. } => (Some(g.clone()), dag.clone()),
            _ => (None, None),
        };
        self.an_lacks_graph = g.is_none();
        let started = Worker::spawn("retrace-analysis", move |tx, cancel| {
            drop(
                tx.send(
                    compute_analysis_cancellable(
                        &tr,
                        g.as_deref(),
                        bundle.as_deref(),
                        run_id.as_deref(),
                        reports,
                        &|| cancel.load(Ordering::Relaxed),
                    )
                    .map(Box::new),
                ),
            );
        });
        match started {
            Ok(rx) => self.an_running = Some(rx),
            Err(e) => self.an_error = Some(format!("cannot start analysis worker: {e}")),
        }
    }

    /// Override one step, replacing whatever that step was set to
    /// before. Two weights for one action are not a scenario, so the
    /// same act never appears twice.
    pub fn set_cp_override(&mut self, act: usize, w_us: i64, label: String) {
        if w_us < 0 {
            self.cp_sim_error = Some("a simulated duration cannot be negative".into());
            return;
        }
        let o = CpOverride::Node { act, w_us, label };
        match self
            .cp_overrides
            .iter_mut()
            .find(|x| matches!(x, CpOverride::Node { act: a, .. } if *a == act))
        {
            Some(slot) => *slot = o,
            None => self.cp_overrides.push(o),
        }
        self.respawn_cp_sim();
    }

    /// Whether `act` currently carries an override — what the context
    /// menu keys its "reset" entry off.
    pub fn cp_override_of(&self, act: usize) -> Option<&CpOverride> {
        self.cp_overrides
            .iter()
            .find(|x| matches!(x, CpOverride::Node { act: a, .. } if *a == act))
    }

    pub fn clear_cp_override(&mut self, act: usize) {
        self.cp_overrides
            .retain(|x| !matches!(x, CpOverride::Node { act: a, .. } if *a == act));
        self.respawn_cp_sim();
    }

    /// Drop the `k`th override, so a scenario row can remove exactly the
    /// entry it names.
    pub fn remove_cp_override(&mut self, k: usize) {
        if k < self.cp_overrides.len() {
            self.cp_overrides.remove(k);
            self.respawn_cp_sim();
        }
    }

    pub fn clear_cp_overrides(&mut self) {
        self.cp_overrides.clear();
        self.respawn_cp_sim();
    }

    /// The banner's subject line: one act only when exactly one step is
    /// overridden, since the banner names a single action.
    fn cp_sim_subject(&self) -> (Option<usize>, String) {
        match &self.cp_overrides[..] {
            [CpOverride::Node { act, label, .. }] => return (Some(*act), label.clone()),
            [CpOverride::FreeAdmission] => return (None, FREE_ADMISSION_LABEL.to_owned()),
            _ => {}
        }
        let name = |act: usize| -> String {
            self.tr.names[self.tr.acts[act].name as usize]
                .chars()
                .take(28)
                .collect()
        };
        let mut parts: Vec<String> = self
            .cp_overrides
            .iter()
            .take(3)
            .map(|o| match o {
                CpOverride::Node { act, label, .. } => format!("{} {label}", name(*act)),
                CpOverride::FreeAdmission => FREE_ADMISSION_LABEL.to_owned(),
            })
            .collect();
        if self.cp_overrides.len() > parts.len() {
            parts.push(format!("+{} more", self.cp_overrides.len() - parts.len()));
        }
        (
            None,
            format!(
                "{} overrides: {}",
                self.cp_overrides.len(),
                parts.join(" + ")
            ),
        )
    }

    /// Replay every live override, on a worker thread: the replay walks
    /// a multi-million-node DAG and must never run on the UI thread.
    /// Called by every mutation of `cp_overrides`, so the displayed
    /// scenario is always the one the overrides describe.
    pub fn respawn_cp_sim(&mut self) {
        self.cascade.invalidate();
        self.cp_margins = vec![None; self.cp_overrides.len()];
        // the previous scenario's numbers must not sit under the NEW
        // override rows while the replay is in flight; `cp_sim_rx`
        // doubles as the walker's "replaying" indicator
        self.cp_sim = None;
        self.cp_sim_rx = None;
        self.cp_sim_error = None;
        if self.cp_overrides.is_empty() {
            return;
        }
        let GState::Ready { dag: Some(b), .. } = &self.gstate else {
            self.cp_sim_error = Some(
                match self.gstate {
                    GState::Loading(_) | GState::Building(_) => {
                        "Waiting for the action dependency graph\u{2026}"
                    }
                    _ => "No action dependency graph is available for scenario replay.",
                }
                .into(),
            );
            return;
        };
        let b = b.clone();
        let (act, label) = self.cp_sim_subject();
        // act indices, resolved to node ids on the worker: the lookup is
        // a pass over every node in the graph. The override's own index
        // rides along so its marginal can be streamed back to the row
        // that owns it.
        let mut want: Vec<(usize, usize, i64)> = Vec::new();
        let mut free_row = None;
        for (k, o) in self.cp_overrides.iter().enumerate() {
            match o {
                CpOverride::Node { act, w_us, .. } => want.push((k, *act, *w_us)),
                CpOverride::FreeAdmission => free_row = Some(k),
            }
        }
        let admission = if free_row.is_some() {
            match self.an.as_ref().and_then(|an| an.admission.clone()) {
                Some(a) if a.n_recorded > 0 => Some(a),
                Some(_) => {
                    self.cp_sim_error = Some("Execution-admission timing was not recorded; this scenario is unavailable.".into());
                    return;
                }
                None => {
                    self.ensure_analysis();
                    self.cp_sim_error = Some("Loading execution-admission measurements…".into());
                    return;
                }
            }
        } else {
            None
        };
        let started = Worker::spawn("retrace-scenario", move |tx, cancel| {
            let canceled = || cancel.load(Ordering::Relaxed);
            if canceled() {
                return;
            }
            let base = admission
                .as_ref()
                .map_or_else(|| b.dag.weight_us.clone(), |a| a.weights.clone());
            let acts: Vec<(usize, i64)> = want.iter().map(|&(_, act, w)| (act, w)).collect();
            let Some(sc) = sim::stack_overrides_cancellable(&b, base, &acts, &label, &canceled)
            else {
                return;
            };
            let mut w = sc.w;
            let s = sc.sim;
            let w_us = s.path.iter().map(|&n| w[n as usize]).collect();
            let path = s
                .path
                .iter()
                .map(|&n| b.dag.act_of_node[n as usize] as usize)
                .collect();
            let cp_us = s.cp_us;
            if tx
                .send(CpSimMsg::View(CpSimView {
                    act,
                    label: s.label,
                    base_cp_us: s.base_cp_us,
                    cp_us,
                    path,
                    w_us,
                }))
                .is_err()
            {
                return;
            }
            // N more replays, one per row. That is what a marginal costs;
            // they stream so the scenario's own numbers never wait on them.
            for (g, &(k, _, _)) in sc.groups.iter().zip(&want) {
                let Some(m) = sim::marginal_at_cancellable(&b.dag, &mut w, cp_us, g, &canceled)
                else {
                    return;
                };
                if tx.send(CpSimMsg::Margin(k, m)).is_err() {
                    return;
                }
            }
            if let Some(k) = free_row {
                let g = sim::whole_graph_group(&b.dag.weight_us, &w, &sc.edits);
                let Some(m) = sim::marginal_at_cancellable(&b.dag, &mut w, cp_us, &g, &canceled)
                else {
                    return;
                };
                drop(tx.send(CpSimMsg::Margin(k, m)));
            }
            tx.send(CpSimMsg::Complete).ok();
        });
        match started {
            Ok(rx) => self.cp_sim_rx = Some(rx),
            Err(e) => self.cp_sim_error = Some(format!("cannot start scenario worker: {e}")),
        }
    }

    /// The config-level what-if: every node's execution-admission wait
    /// removed (the "raise `execution_concurrency_limit`" replay). It
    /// stacks with per-step overrides, so it is a toggle rather than a
    /// scenario of its own.
    pub fn toggle_cp_free_admission(&mut self) {
        match self
            .cp_overrides
            .iter()
            .position(|o| *o == CpOverride::FreeAdmission)
        {
            Some(k) => {
                self.cp_overrides.remove(k);
            }
            None => self.cp_overrides.push(CpOverride::FreeAdmission),
        }
        self.respawn_cp_sim();
    }

    /// Fill the CP walker's "savings if eliminated" column, and the pair for the
    /// caption under it. Small graphs compute inline — instant, and deterministic
    /// for the snapshot fixture; big graphs go to a worker thread.
    pub fn ensure_cp_savings(&mut self) {
        // A worker that failed is not restarted on every frame; reopening the trace tries again.
        if !self.cp_savings.is_empty()
            || self.cp_savings_rx.is_some()
            || self.cp_savings_error.is_some()
        {
            return;
        }
        let GState::Ready { dag: Some(b), .. } = &self.gstate else {
            return;
        };
        let b = b.clone();
        // inline only when a pass over the graph is short: the column is one pass and
        // the caption's replay another, however many steps the path has
        if b.dag
            .weight_us
            .len()
            .saturating_add(b.dag.preds.len())
            .saturating_mul(2)
            <= 5_000_000
        {
            self.cp_savings =
                step_savings(&b, &|| false).expect("an uncancelled ranking completes");
            self.cp_savings_combined = combined_top_savings(&b, &self.cp_savings);
            return;
        }
        let started = Worker::spawn("retrace-cp-savings", move |tx, cancel| {
            send_step_savings(&b, tx, &|| cancel.load(Ordering::Relaxed))
        });
        match started {
            Ok(rx) => self.cp_savings_rx = Some(rx),
            Err(e) => self.cp_savings_error = Some(format!("cannot start savings worker: {e}")),
        }
    }

    pub fn poll_graph(&mut self) {
        match &self.gstate {
            GState::Loading(rx) => {
                match rx.try_recv() {
                    Err(mpsc::TryRecvError::Empty) => {}
                    // a dead channel means the worker panicked; an
                    // eternal spinner would hide it
                    Err(mpsc::TryRecvError::Disconnected) => {
                        self.reject_graph(
                            "reading the graph stopped before it was done; the terminal may \
                             say why"
                                .to_owned(),
                        );
                    }
                    Ok(res) => match res {
                        Ok(g) => {
                            // the selected run, or the sole run; a
                            // sidecar from another capture of the build
                            // is a load failure, not a graph
                            if let Err(e) =
                                graph::check_trace_pair(&self.tr, self.run_id.as_deref(), &g.meta)
                            {
                                self.reject_graph(format!("{e:#}"));
                                return;
                            }
                            let g = Arc::new(g);
                            let tr = self.tr.clone();
                            let g2 = g.clone();
                            let run_id = self.run_id.clone();
                            let started = Worker::spawn("retrace-stitch", move |tx, cancel| {
                                let Ok(d) = dag::build_full_cancellable(
                                    &tr,
                                    &g2,
                                    run_id.as_deref(),
                                    cancel,
                                ) else {
                                    return;
                                };
                                let d = d.map(|(b, st)| (Arc::new(b), st));
                                drop(tx.send((g2, d)));
                            });
                            match started {
                                Ok(rx2) => self.gstate = GState::Building(rx2),
                                Err(e) => {
                                    self.reject_graph(format!("cannot start stitch worker: {e}"))
                                }
                            }
                        }
                        Err(e) => self.reject_graph(format!("{e:#}")),
                    },
                }
            }
            GState::Building(rx) => match rx.try_recv() {
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.reject_graph(
                        "joining the graph to the actions stopped before it was done; the \
                         terminal may say why"
                            .to_owned(),
                    );
                }
                Ok((g, built)) => {
                    let mut quality =
                        quality::Quality::assess(&self.tr, self.run_id.as_deref(), Some(&g));
                    let chain = built.as_ref().map(|(b, st)| dag::chain_from_bundle(b, st));
                    let summary = Arc::new(GraphSummary::new(&g, chain));
                    let dag = built.map(|(b, st)| {
                        quality = quality.stitched(&st);
                        b
                    });
                    if let Some(b) = &dag {
                        let d = &b.dag;
                        self.cp_list = d
                            .cp_path
                            .iter()
                            .map(|&n| d.act_of_node[n as usize] as usize)
                            .collect();
                        self.cp_set = Some(self.cp_list.iter().copied().collect());
                    }
                    self.gstate = GState::Ready {
                        g: summary,
                        dag,
                        quality: Box::new(quality),
                    };
                    if self.an_lacks_graph {
                        self.an = None;
                        self.an_running = None;
                    }
                    if self.analysis_requested {
                        self.ensure_analysis();
                    }
                    if !self.cp_overrides.is_empty() {
                        self.respawn_cp_sim();
                    }
                }
            },
            _ => {}
        }
    }

    fn reject_graph(&mut self, error: String) {
        let warning = format!("ignoring the graph beside this trace: {error}");
        eprintln!("warning: {warning}");
        self.toast = Some((warning.clone(), Instant::now()));
        self.graph_warning = Some(warning);
        self.gstate = GState::Absent;
        if self.analysis_requested {
            self.ensure_analysis();
        }
        if !self.cp_overrides.is_empty() {
            self.respawn_cp_sim();
        }
    }
}

pub enum State {
    Loading {
        rx: Worker<anyhow::Result<LoadedTrace>>,
        since: Instant,
        path: String,
        converting: Arc<AtomicBool>,
        /// The candidate selector is committed only after the load is accepted.
        run_sel: Option<String>,
        /// the build that was on screen when this load started, held so a
        /// failure can put it back
        prev: Option<Box<Ready>>,
        /// The load is `--last` into a window with no command on screen. That is a guess at the
        /// command the person wants, so one that ran no actions gives way to the list of recent
        /// commands instead of being opened on.
        guess: bool,
    },
    /// No command on screen: retrace was started with no input, or the first load left nothing
    /// to show, with why.
    Empty(Option<open::Notice>),
    Ready(Box<Ready>),
}

pub struct App {
    pub state: State,
    /// the raw `--run` selector; resolved once the parse lands
    pub run_sel: Option<String>,
    /// The limits the first load ran under, kept so the Open menu
    /// reads a second build the same way.
    pub opts: parse::LoadOpts,
    pub ingest_out: Option<std::path::PathBuf>,
    pub ingest_phases: bool,
    empty: open::Chooser,
}

impl App {
    /// The app as it starts: loading `source`, or showing the empty window when there is none.
    fn initial(
        source: Option<open::Request>,
        run_sel: Option<String>,
        opts: &parse::LoadOpts,
        ingest_out: Option<std::path::PathBuf>,
        ingest_phases: bool,
    ) -> Self {
        let state = match source {
            Some(source) => {
                let request = LoadRequest {
                    source,
                    run_sel: run_sel.clone(),
                    opts: opts.clone(),
                    out: ingest_out.clone().unwrap_or_else(ingest::default_out_dir),
                    phases: ingest_phases,
                    // whoever started the window named what it opens on
                    by_program: false,
                };
                spawn_load(request, None, load)
            }
            None => State::Empty(None),
        };
        Self {
            state,
            run_sel,
            opts: opts.clone(),
            ingest_out,
            ingest_phases,
            empty: open::Chooser::default(),
        }
    }

    /// Start loading whatever the Open menu asked for.
    ///
    /// A load that succeeds replaces `State::Ready`, which drops the
    /// previous `Ready` and with it the trace, the dependency graph, the
    /// minimap texture and every cache keyed off them. That is the whole
    /// mechanism: there is no list of things to reset, so there is
    /// nothing to leave off it. Until then the previous build rides along
    /// in `prev`, because a load that fails must not be the thing that
    /// discards it.
    ///
    /// `by_program` is whether the load begins while the window is in the hands of a program
    /// that drives it. Such a load fetches nothing: see [`LoadRequest::by_program`].
    fn begin(&mut self, req: open::Request, by_program: bool) -> State {
        let reload = matches!((&req, &self.state), (open::Request::Trace(path), State::Ready(r)) if path == std::path::Path::new(&r.tr.path));
        let request = LoadRequest {
            source: req,
            run_sel: if reload { self.run_sel.clone() } else { None },
            opts: self.opts.clone(),
            out: self
                .ingest_out
                .clone()
                .unwrap_or_else(ingest::default_out_dir),
            phases: self.ingest_phases,
            by_program,
        };
        spawn_load(request, self.take_ready(), load)
    }

    /// Takes the build currently on screen, leaving the window with no
    /// state worth painting. Only [`App::begin`] calls this, and it puts
    /// a state back on the same expression.
    fn take_ready(&mut self) -> Option<Box<Ready>> {
        match std::mem::replace(&mut self.state, State::Empty(None)) {
            State::Ready(mut r) => {
                r.cascade.cancel();
                Some(r)
            }
            other => {
                self.state = other;
                None
            }
        }
    }

    /// Accept a completed request atomically with its selector. A rejected
    /// load or run must not change how the restored command is reloaded.
    ///
    /// `guess` is [`State::Loading`]'s: a guessed command that ran no actions is not opened.
    fn finish_load(
        &mut self,
        loaded: anyhow::Result<LoadedTrace>,
        run_sel: Option<String>,
        prev: Option<Box<Ready>>,
        guess: bool,
    ) -> State {
        match loaded.and_then(|tr| Ready::from_loaded(tr, run_sel.as_deref())) {
            Ok(ready) if guess && !ready.command_view.has_timeline() => {
                // a guessed command comes from one log, so its trace holds that one command
                let command_id = match ready.tr.runs.as_slice() {
                    [run] if !run.run.is_empty() => Some(run.run.clone()),
                    _ => None,
                };
                State::Empty(Some(open::Notice::NothingToShow { command_id }))
            }
            Ok(mut ready) => {
                // a file dialog still up on the screen this command replaces is not lost with
                // it, and neither is the Local cache popup
                let start_screen = std::mem::take(&mut self.empty);
                ready.open.inherit(start_screen, prev.map(|prev| prev.open));
                self.run_sel = run_sel;
                State::Ready(Box::new(ready))
            }
            Err(error) => restore(prev, format!("{error:#}")),
        }
    }
}

/// What a failed load leaves behind. A build that was already on screen
/// stays on screen and the error goes to a window over it, because the
/// person who asked for a second build did not ask to lose the first.
/// `State::Empty` is for a window that never had anything in it.
fn restore(prev: Option<Box<Ready>>, err: String) -> State {
    match prev {
        Some(mut r) => {
            r.open.err = Some(err);
            State::Ready(r)
        }
        None => State::Empty(Some(open::Notice::Failed(err))),
    }
}

/// Options captured before a load begins; later menu edits cannot change it.
struct LoadRequest {
    source: open::Request,
    run_sel: Option<String>,
    opts: parse::LoadOpts,
    out: std::path::PathBuf,
    phases: bool,
    /// The load began while the window was in the hands of a program that drives it. A
    /// program may cause nothing that acts outside the window, however long after its press
    /// the load gets to it: such a load fetches no log that is not on this machine.
    ///
    /// It does bring the local cache back under its limit once the command is in it, as a
    /// person's load does: the commands used least recently are removed to make room. So a
    /// program that opens large logs can have the person's other commands removed from the
    /// cache.
    by_program: bool,
}

/// The first command and later Open requests use the same nonblocking path.
fn spawn_load(
    request: LoadRequest,
    prev: Option<Box<Ready>>,
    loader: impl FnOnce(LoadRequest, &AtomicBool, &AtomicBool) -> anyhow::Result<LoadedTrace>
    + Send
    + 'static,
) -> State {
    let label = request.source.label();
    let run_sel = request.run_sel.clone();
    let guess = prev.is_none()
        && matches!(
            request.source,
            open::Request::Ingest(ingest::Source::Last, _)
        );
    let converting = Arc::new(AtomicBool::new(matches!(
        request.source,
        open::Request::Ingest(..)
    )));
    let phase = converting.clone();
    let started = Worker::spawn("retrace-open", move |tx, cancel| {
        let result = loader(request, cancel, &phase);
        if !cancel.load(Ordering::Relaxed) {
            drop(tx.send(result));
        }
    });
    match started {
        Ok(rx) => State::Loading {
            rx,
            since: Instant::now(),
            path: label,
            converting,
            run_sel,
            prev,
            guess,
        },
        Err(e) => restore(prev, format!("cannot start load worker: {e}")),
    }
}

/// Resolve and load on the loader thread, keeping conversion off the UI thread.
fn load(
    request: LoadRequest,
    cancel: &AtomicBool,
    converting: &AtomicBool,
) -> anyhow::Result<LoadedTrace> {
    load_trimming(request, cancel, converting, ingest::store::keep_under)
}

/// [`load`], with `keep_under` as what brings the local cache back under its limit once a
/// command has been opened into it.
fn load_trimming(
    request: LoadRequest,
    cancel: &AtomicBool,
    converting: &AtomicBool,
    keep_under: impl Fn(u64, &std::path::Path) -> Option<ingest::store::Removed>,
) -> anyhow::Result<LoadedTrace> {
    // Through the door that the command line comes through: an event log is converted, or
    // its conversion found, and a conversion file is read as it is. Any other file is
    // refused there. The command is held from there on, so that no retrace removes it while
    // it loads.
    let input = match &request.source {
        open::Request::Trace(path) => loading::Input::Trace(
            path.to_str()
                .ok_or_else(|| anyhow::anyhow!("{}: path is not utf-8", path.display()))?,
        ),
        open::Request::Ingest(source, from) => loading::Input::Log {
            source,
            from,
            cache: &request.out,
            phases: request.phases,
            // this load sees to the limit itself, once the conversion is in the cache
            cache_limit: None,
            fetch: if request.by_program {
                ingest::Fetch::LocalOnly
            } else {
                ingest::Fetch::Allowed
            },
        },
    };
    let mut warnings = Vec::new();
    let mut toast = None;
    let read = loading::read(
        &loading::Request {
            input,
            graph: loading::GraphFrom::Beside,
            extras: false,
            run: request.run_sel.as_deref(),
            repair_cycles: false,
            limits: &request.opts,
            cancel: Some(cancel),
            // a conversion that is found is read, which is what the window then says it does
            found: Some(&|reading| converting.store(!reading, Ordering::Relaxed)),
        },
        &mut |note| match note {
            loading::Note::Status(status) => eprintln!("{status}"),
            loading::Note::Warning(warning) => warnings.push(warning),
        },
        // Opening a command into the cache is when the cache is brought back under its
        // limit, whoever opened it, and whether or not its build is then read: the
        // conversion is in the cache by now. The limit is the person's, and what a
        // program opens fills the disk as what a person opens does.
        &mut |conversion| {
            if let Some(limit) = config::cache_limit()
                && let Some(removed) = keep_under(limit, conversion)
            {
                toast = Some(ingest::store::trimmed_note(removed, limit));
            }
        },
    );
    let read = match read {
        Ok(read) => read,
        Err(loading::LoadError::Cancelled) => anyhow::bail!("load canceled"),
        Err(loading::LoadError::Refused(why)) => return Err(why),
    };
    converting.store(false, Ordering::Relaxed);
    anyhow::ensure!(!cancel.load(Ordering::Relaxed), "load canceled");
    let mut loaded = LoadedTrace::read(read.trace, read.graph);
    loaded.notices = warnings;
    loaded.viewing = read.viewing;
    loaded.toast = toast;
    Ok(loaded)
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.frame(ui);
    }

    /// A window that is covered by another window or minimized is not drawn: `ui`
    /// is not called for it, and this is. A program is answered from here then, and a
    /// picture that it asks for is drawn from here.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if driver::unseen(ctx)
            && let Some(driver) = driver::of(ctx)
        {
            driver.serve_unseen(ctx, self);
        }
    }
}

impl App {
    /// One frame of the window. A window that a program can drive serves the program before it
    /// draws, says above everything else that it can be driven, and draws the program's notes
    /// over the rest.
    fn frame(&mut self, ui: &mut egui::Ui) {
        if let Some(driver) = driver::of(ui.ctx()) {
            driver.serve(ui.ctx(), self);
        }
        self.drawn(ui);
    }

    /// What a frame draws. A window that a program can drive says so above everything
    /// else, and has the program's notes over the rest.
    fn drawn(&mut self, ui: &mut egui::Ui) {
        let driver = driver::of(ui.ctx());
        if let Some(driver) = &driver {
            driver.banner(ui);
        }
        self.window(ui);
        if let Some(driver) = &driver {
            driver.notes(ui.ctx(), self);
        }
    }

    /// Draws the window for the state it is in, and acts on what was asked of it.
    fn window(&mut self, ui: &mut egui::Ui) {
        // collected inside the match and acted on after it, because
        // acting on it replaces the very state the match borrows
        let mut open_req = None;
        let mut cancel_load = false;
        match &mut self.state {
            State::Loading {
                rx,
                since,
                path,
                converting,
                run_sel,
                prev,
                guess,
            } => {
                match rx.try_recv() {
                    Err(mpsc::TryRecvError::Empty) => {}
                    Err(mpsc::TryRecvError::Disconnected) => {
                        let prev = prev.take();
                        self.state =
                            restore(prev, "the parse worker panicked; see stderr".to_owned());
                        ui.ctx().request_repaint();
                        return;
                    }
                    Ok(res) => {
                        let prev = prev.take();
                        let run_sel = run_sel.take();
                        let guess = *guess;
                        self.state = self.finish_load(res, run_sel, prev, guess);
                        let capture = match &self.state {
                            // the parse is what knows the command's ID and its name
                            State::Ready(r) => Some(Some(capture_name(&r.tr, r.run_id.as_deref()))),
                            // the window was titled for the command it has just declined to open
                            State::Empty(Some(open::Notice::NothingToShow { .. })) => Some(None),
                            _ => None,
                        };
                        if let Some(capture) = capture {
                            ui.ctx()
                                .send_viewport_cmd(egui::ViewportCommand::Title(title(
                                    capture.as_deref(),
                                )));
                        }
                        ui.ctx().request_repaint();
                        return;
                    }
                }
                let elapsed = since.elapsed().as_secs_f32();
                let path = path.clone();
                let mut release_previous = false;
                egui::CentralPanel::default().show(ui, |ui| {
                    ui.centered_and_justified(|ui| {
                        ui.vertical_centered(|ui| {
                            ui.add_space(200.0);
                            ui.spinner();
                            ui.label(format!("Opening {path}"));
                            ui.weak(if converting.load(Ordering::Relaxed) {
                                "Resolving / converting event log (including download when needed)…"
                            } else {
                                "Loading trace and graph…"
                            });
                            ui.label(format!("{elapsed:.1}s"));
                            cancel_load = ui.button("Cancel open").clicked();
                            if prev.is_some() {
                                release_previous = ui.button("Release previous command to reduce memory").clicked();
                                ui.weak("After release, canceling or failing this Open cannot restore the previous command.");
                            }
                        });
                    });
                });
                if release_previous {
                    drop(prev.take());
                }
                // ⇧Esc closes every popup here too: the Help window, and those of the command
                // that comes back if this load fails.
                if help_menu::close_on_shift_escape(ui.ctx())
                    && let Some(previous) = prev
                {
                    previous.close_all_popups();
                }
                // a help page that was up stays up while the command loads
                let native = prev
                    .as_ref()
                    .map_or_else(config::native_popups, |ready| ready.native_popups);
                // no command is on screen while one loads
                help_menu::window(ui.ctx(), native, None);
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_millis(60));
            }
            State::Empty(notice) => {
                // with nothing on screen to say which checkout this is,
                // it is the one retrace was started in
                let root = std::env::current_dir().unwrap_or_default();
                open_req = open::empty_screen(&mut self.empty, notice.as_ref(), &root, ui);
            }
            State::Ready(r) => {
                update_ready(r, ui);
                open_req = r.open.req.take();
            }
        }
        if cancel_load {
            if let State::Loading { prev, .. } = &mut self.state {
                let previous = prev.take();
                self.state = restore(
                    previous,
                    "Open canceled. You can open another command below.".into(),
                );
            }
        }
        if let Some(req) = open_req {
            self.state = self.begin(req, driver::in_hands(ui.ctx()));
            ui.ctx().request_repaint();
        }
    }
}

/// The Find overlay: the input that feeds the existing match set
/// (`filter` / `match_list`, navigated by N / Shift+N). Cmd/Ctrl+F and the View
/// menu open it, Esc closes it and keeps the selection.
fn show_find(app: &mut Ready, ctx: &egui::Context) {
    app.poll_digest_index(ctx);
    let toggled =
        ctx.input(|i| i.key_pressed(egui::Key::F) && (i.modifiers.command || i.modifiers.ctrl));
    if toggled {
        app.find_open = true;
        app.find_focus = true;
    }
    if !app.find_open {
        return;
    }
    if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
        app.find_open = false;
        return;
    }
    let screen = ctx
        .input(|i| i.viewport().inner_rect)
        .unwrap_or(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1500.0, 950.0),
        ));
    let mut nav: Option<usize> = None;
    let mut close = false;
    egui::Area::new(egui::Id::new("find_overlay"))
        .order(egui::Order::Foreground)
        .fixed_pos(egui::pos2(screen.center().x - 260.0, screen.top() + 56.0))
        .show(ctx, |ui| {
            egui::Frame::popup(ui.style()).show(ui, |ui| {
                ui.set_width(520.0);
                if app.digest_running.is_some() {
                    ui.weak("Indexing digests… Name search remains available.");
                }
                if let Some(error) = &app.digest_error {
                    ui.label(error);
                }
                ui.horizontal(|ui| {
                    ui.label("Find action:");
                    let r = ui.add(
                        egui::TextEdit::singleline(&mut app.filter)
                            .desired_width(340.0)
                            .hint_text("substring, or a digest prefix"),
                    );
                    if app.find_focus {
                        r.request_focus();
                        app.find_focus = false;
                    }
                    if r.changed() {
                        app.apply_filter();
                    }
                    if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        if let Some(&first) = app.match_list.first() {
                            nav = Some(first);
                            close = true;
                        }
                    }
                });
                // by the keys the View menu shows for them
                let cycle = format!(
                    "{} / {} cycle",
                    keys::ViewAct::NextMatch.key(),
                    keys::ViewAct::PreviousMatch.key()
                );
                ui.label(
                    egui::RichText::new(if app.filter.is_empty() {
                        format!("type to match action names; {cycle} matches")
                    } else if app.match_list.is_empty() {
                        "no matches".to_owned()
                    } else {
                        format!(
                            "{} matches \u{2014} Enter jumps to the first, {cycle}",
                            humanize::count(app.match_list.len() as u64)
                        )
                    })
                    .size(10.5)
                    .weak(),
                );
                if !app.match_list.is_empty() {
                    egui::ScrollArea::vertical()
                        .max_height(260.0)
                        .show(ui, |ui| {
                            for &i in app.match_list.iter().take(30) {
                                let a = app.tr.acts[i];
                                if ui
                                    .add(
                                        egui::Label::new(
                                            egui::RichText::new(format!(
                                                "{}   {}",
                                                humanize::dur(a.dur as f64),
                                                app.tr.names[a.name as usize]
                                            ))
                                            .monospace()
                                            .size(10.5),
                                        )
                                        .sense(egui::Sense::click()),
                                    )
                                    .clicked()
                                {
                                    nav = Some(i);
                                    close = true;
                                }
                            }
                        });
                }
            });
        });
    if let Some(i) = nav {
        let w = screen.width();
        let h = screen.height();
        app.navigate(i, w, h);
    }
    if close {
        app.find_open = false;
    }
}

pub fn update_ready(app: &mut Ready, root: &mut egui::Ui) {
    open::poll(app);
    open::error_window(app, &root.ctx().clone());
    if app.command_view.has_timeline() {
        show_find(app, &root.ctx().clone());
    }
    {
        // popup palette-level management: demote to Normal when the app
        // deactivates, promote back when it reactivates — floating
        // popups must not shadow OTHER apps.
        let ctx = root.ctx().clone();
        let popups: Vec<egui::ViewportId> = ctx.data_mut(|dd| {
            std::mem::take(
                dd.get_temp_mut_or_default::<Vec<egui::ViewportId>>(egui::Id::new(
                    "open_popups_prev",
                )),
            )
        });
        let any_popup_focused = ctx
            .data_mut(|dd| dd.remove_temp::<bool>(egui::Id::new("popup_focused")))
            .unwrap_or(false);
        let active = ctx.input(|i| i.viewport().focused.unwrap_or(false)) || any_popup_focused;
        let was = ctx
            .data(|dd| dd.get_temp::<bool>(egui::Id::new("app_was_active")))
            .unwrap_or(true);
        if active != was {
            let lvl = if active {
                egui::WindowLevel::AlwaysOnTop
            } else {
                egui::WindowLevel::Normal
            };
            for id in &popups {
                ctx.send_viewport_cmd_to(*id, egui::ViewportCommand::WindowLevel(lvl));
            }
            ctx.data_mut(|dd| dd.insert_temp(egui::Id::new("app_was_active"), active));
        }
        ctx.data_mut(|dd| {
            let cur = std::mem::take(
                dd.get_temp_mut_or_default::<Vec<egui::ViewportId>>(egui::Id::new("open_popups")),
            );
            dd.insert_temp(egui::Id::new("open_popups_prev"), cur);
        });
    }

    let ctx = &root.ctx().clone();
    // Both halves of ⇧Esc land here: the root viewport only sees the press
    // while the main window has OS keyboard focus, so a popup in front
    // raises the same request from its own viewport.
    let close_all =
        widgets::take_close_all(ctx) | ctx.input(|i| keys::ViewAct::CloseEveryPopup.is_pressed(i));
    if close_all {
        app.close_all_popups();
        help_menu::close(ctx);
        prefs_ui::close(ctx);
    }
    app.poll_graph();
    reported_path::give_way(app, ctx);
    app.cascade.poll(ctx);
    if matches!(app.gstate, GState::Loading(_) | GState::Building(_)) {
        ctx.request_repaint_after(std::time::Duration::from_millis(120));
    }
    if let Some(rx) = &app.an_running
        && let Some(done) = rx.poll(ctx, std::time::Duration::from_millis(100))
    {
        app.an_running = None;
        match done {
            Ok(Ok(mut an)) => {
                if let Some(previous) = app.an.as_deref_mut() {
                    an.retain_completed_reports(previous);
                }
                app.an = Some(an);
                // A panel opened while this worker ran may need another
                // report. Preserve completed reports and launch only that gap.
                app.ensure_analysis();
                if app.cp_overrides.contains(&CpOverride::FreeAdmission) {
                    app.respawn_cp_sim();
                }
            }
            Ok(Err(e)) => app.an_error = Some(format!("{e:#}")),
            // a worker that panicked drops its sender without a send;
            // swallowing that would leave every panel spinning forever
            // behind a busy repaint loop
            Err(Gone) => {
                app.an_error = Some("the analysis worker panicked; see stderr".to_owned());
            }
        }
    }
    while let Some(rx) = &app.cp_sim_rx
        && let Some(sent) = rx.poll(ctx, std::time::Duration::from_millis(100))
    {
        match sent {
            Ok(CpSimMsg::View(sim)) => app.cp_sim = Some(sim),
            // the worker addresses rows by position and the receiver
            // is replaced on every mutation, so a margin can only
            // belong to the list that is on screen
            Ok(CpSimMsg::Margin(k, m)) => {
                if let Some(slot) = app.cp_margins.get_mut(k) {
                    *slot = Some(m);
                }
            }
            Ok(CpSimMsg::Complete) => app.cp_sim_rx = None,
            Err(Gone) => {
                app.cp_sim_error = Some(
                    "Scenario worker stopped before all results completed; see stderr.".into(),
                );
                app.cp_sim_rx = None;
            }
        }
    }
    while let Some(rx) = &app.cp_savings_rx
        && let Some(sent) = rx.poll(ctx, std::time::Duration::from_millis(150))
    {
        match sent {
            Ok(CpSavingsMsg::One(act, save)) => {
                app.cp_savings.insert(act, save);
            }
            Ok(CpSavingsMsg::Combined(sum, together)) => {
                app.cp_savings_combined = Some((sum, together));
            }
            Ok(CpSavingsMsg::Complete) => app.cp_savings_rx = None,
            Err(Gone) => {
                app.cp_savings_error =
                    Some("Savings worker stopped before all results completed; see stderr.".into());
                app.cp_savings_rx = None;
            }
        }
    }

    // ---- health banner (capture warnings are never silent) ----
    if !app.open_warnings.is_empty() {
        let mut dismiss = false;
        egui::Panel::top("open-warnings").show(root, |ui| {
            ui.horizontal(|ui| {
                ui.strong("Event-log warnings");
                dismiss = ui.small_button("Dismiss").clicked();
            });
            for warning in &app.open_warnings {
                ui.label(warning);
            }
        });
        if dismiss {
            app.open_warnings.clear();
        }
    }
    if !app.tr.health.warnings.is_empty() {
        let ground = config::ui_color(config::UI_CAUTION_FILL);
        egui::Panel::top("health")
            .frame(egui::Frame::NONE.fill(ground).inner_margin(4.0))
            .show(root, |ui| {
                looks::on(ui, ground);
                for w in &app.tr.health.warnings {
                    ui.label(egui::RichText::new(format!("▲ capture: {w}")).size(11.0));
                }
            });
    }

    if app.command_view.has_timeline() && app.minimap.is_none() {
        canvas::build_minimap(app, ctx);
    }
    if app.command_view.has_timeline() && app.conc.is_empty() {
        let (c, m) = canvas::build_concurrency(&app.tr);
        app.conc = c;
        app.conc_max = m;
        app.conc_window = canvas::actions_window(&app.tr);
    }

    menu_bar(app, root, ctx);
    show_toast(app, ctx);
    open::chooser_window(app, ctx);
    cache_ui::window(app, ctx);
    help_menu::window(
        ctx,
        app.native_popups,
        command_id_of(&app.tr, app.run_id.as_deref()),
    );
    if let Some(applied) = prefs_ui::window(ctx, app.native_popups) {
        app.take_up(&applied);
        if let Some(chooser) = &mut app.open.chooser {
            // the list on screen was asked for as many commands as the settings said then
            chooser.take_up(ctx, &applied);
        }
    }
    if !app.command_view.has_timeline() {
        panels::show_panels(app, ctx);
        command_ui::show_inline(app, root);
        return;
    }
    command_ui::show(app, ctx);
    panels::show_panels(app, ctx);
    cascade::show(app, ctx);
    // nav_req only: navigate() in show_canvas records the CURRENT selection in
    // the Back history before moving — pre-assigning `selected` here
    // made every popup/walker navigation vanish from that history
    if let Some(n) = detail_ui::show_detail_ui(app, ctx) {
        app.nav_req = Some(n);
    }
    if let Some(n) = detail_ui::show_cp_walker(app, ctx) {
        app.nav_req = Some(n);
    }
    if let Some(n) = reported_path::show(app, ctx) {
        app.nav_req = Some(n);
    }
    rerun_ui::show(app, ctx);
    let nav = app.nav_req.take();
    canvas::show_minimap(app, root);
    canvas::show_canvas(app, root, nav);
}

fn show_toast(app: &mut Ready, ctx: &egui::Context) {
    if let Some((msg, at)) = &app.toast {
        let age = at.elapsed().as_secs_f32();
        if age < 2.2 {
            let a = ((2.2 - age) / 0.6).clamp(0.0, 1.0);
            egui::Area::new(egui::Id::new("toast"))
                .anchor(egui::Align2::CENTER_BOTTOM, egui::vec2(0.0, -70.0))
                .show(ctx, |ui| {
                    let (ground, ink) = colors::toast(a);
                    egui::Frame::popup(ui.style()).fill(ground).show(ui, |ui| {
                        ui.label(egui::RichText::new(msg).color(ink));
                    });
                });
            ctx.request_repaint_after(std::time::Duration::from_millis(60));
        } else {
            app.toast = None;
        }
    }
}

/// Whether the command is offered a critical path: it ran actions, or it has a timeline and
/// its log has the path that buck2 reports.
fn offers_critical_path(app: &Ready) -> bool {
    app.command_view.actions.is_some()
        || (app.command_view.has_timeline() && reported_path::available(app))
}

/// The critical path's button for a command that is offered none: disabled, saying why.
fn no_critical_path_button(ui: &mut egui::Ui, label: &str) {
    ui.add_enabled(false, egui::Button::new(label))
        .on_disabled_hover_text(
            "Not applicable: no completed actions are attributed to this command.",
        );
}

/// A button that opens the critical path: the walker over the recorded dependency graph when the
/// command has one, otherwise the path buck2 reported in its log. Disabled, saying why, when the
/// command has neither. Returns whether it was clicked.
fn critical_path_button(
    app: &mut Ready,
    ui: &mut egui::Ui,
    ctx: &egui::Context,
    label: &str,
) -> bool {
    let have_dag = matches!(&app.gstate, GState::Ready { dag: Some(_), .. });
    let reported = !have_dag && reported_path::available(app);
    let unavailable = if matches!(&app.gstate, GState::Loading(_) | GState::Building(_)) {
        "The dependency graph is still loading"
    } else {
        "Needs the recorded dependency graph (buck2 build --log-action-graph) \
         or the critical path buck2 reports in its log"
    };
    let clicked = ui
        .add_enabled(have_dag || reported, egui::Button::new(label))
        .on_hover_text("The longest chain of dependent actions")
        .on_disabled_hover_text(unavailable)
        .clicked();
    if clicked {
        if have_dag {
            app.panels.cp = true;
            popup_raise(ctx, "Critical path (dependency graph)");
        } else {
            app.panels.reported_cp = true;
            popup_raise(ctx, reported_path::TITLE);
        }
    }
    clicked
}

/// How many rows of each kind the list of what took longest has, at most.
const LONGEST_OF_A_KIND: usize = 60;

/// The rows of the list of what took longest, of the run `run`: its longest actions, the
/// longest tests of its command and the longest parts of the command's own work, each
/// kind ranked by itself and [`LONGEST_OF_A_KIND`] of each at most, as `--json=longest`
/// has them: where the actions are cut short, a part of the command's own work is among
/// them only where it took at least as long as the shortest action that is. They are in
/// the order of how long each took: of two of one length an action is before a test or a
/// part of the command's own work, and the one that started first before the other.
fn longest_rows(tr: &Trace, run: Option<&str>) -> Vec<usize> {
    let in_run = |&i: &usize| {
        let row = &tr.acts[i];
        !row.is_bookkeeping() && tr.action_in_run(row, run)
    };
    let rows: Vec<usize> = (0..tr.acts.len()).filter(in_run).collect();
    let kind = |i: usize| analyses::Ranked::of_flags(tr.acts[i].flags);
    let order = |i: usize| {
        let row = &tr.acts[i];
        let own = row.flags & F_NOT_RECIPE != 0;
        (std::cmp::Reverse(row.dur), (own, row.ts, row.seq))
    };
    analyses::longest_of_each_kind(&rows, kind, order, LONGEST_OF_A_KIND)
}

/// The entry of the Analysis menu that opens the list of the longest rows of the command:
/// see [`longest_rows`]. The list is made as it is first asked for.
fn longest_button(app: &mut Ready, ui: &mut egui::Ui, ctx: &egui::Context) {
    if !ui.button(panels::LONGEST.title).clicked() {
        return;
    }
    if app.longest.is_empty() {
        let idx = longest_rows(&app.tr, app.run_id.as_deref());
        for &i in &idx {
            let row = &app.tr.acts[i];
            let record = load_full(&app.tr, row.off, row.len);
            // what the row is: by its record, and for a row that cannot be read by its flags
            let own = match &record {
                Some(record) => analyses::OwnWork::of_record(record),
                None if row.flags & F_STEP != 0 => Some(analyses::OwnWork::Step),
                None if row.flags & F_TEST != 0 => Some(analyses::OwnWork::Test),
                None => None,
            };
            let kind = match (own, &record) {
                (Some(own), _) => own.in_a_table(),
                (None, Some(record)) => analyses::type_in_a_table(record),
                // an action whose row cannot be read does not say what it builds
                (None, None) => "action",
            };
            app.longest_kinds.insert(i, kind);
            if let Some(record) = record {
                let moved = detail::DataMoved::of(&record["args"]);
                app.longest_data.insert(i, moved);
            }
        }
        app.longest = idx;
    }
    panels::LONGEST.open(app, ctx);
    ui.close();
}

fn menu_bar(app: &mut Ready, root: &mut egui::Ui, ctx: &egui::Context) {
    egui::Panel::top("bar").show(root, |ui| {
        ui.horizontal(|ui| {
            ui.menu_button("Open", |ui| open::menu(app, ui));
            ui.menu_button("Analysis", |ui| {
                let timeline = app.command_view.has_timeline();
                let actions = app.command_view.actions.is_some();
                // the path that buck2 reports has the steps of a command's tests too
                let path = offers_critical_path(app);
                if timeline {
                    if ui.button("Build Overview").clicked() {
                        panels::OVERVIEW.open(app, ctx);
                        app.ensure_analysis();
                        ui.close();
                    }
                } else {
                    ui.label("Command profile is shown in the main window");
                }
                if path && critical_path_button(app, ui, ctx, "Critical Path") {
                    ui.close();
                }
                if timeline && ui.button("Build Timeline").clicked() {
                    app.panels.command = true;
                    popup_raise(ctx, "Build timeline");
                    ui.close();
                }
                if !actions {
                    // What is worked out from the actions of a command is not offered for one
                    // that ran none, whether or not it ran tests. The tables that rank the
                    // rows of a command have its tests.
                    if timeline {
                        ui.separator();
                        if ui.button(panels::TOP_MEM.title).clicked() {
                            panels::TOP_MEM.open(app, ctx);
                            app.ensure_analysis();
                            ui.close();
                        }
                        longest_button(app, ui, ctx);
                    }
                    if !path {
                        no_critical_path_button(ui, "Critical Path");
                    }
                    ui.add_enabled(false, egui::Button::new("Simulation"))
                        .on_disabled_hover_text(
                            "Simulation requires a recorded action dependency graph.",
                        );
                    return;
                }
                ui.separator();
                for panel in panels::ANALYSES {
                    if ui.button(panel.title).clicked() {
                        panel.open(app, ctx);
                        app.ensure_analysis();
                        ui.close();
                    }
                }
                ui.separator();
                longest_button(app, ui, ctx);
                let entry = format!("{} ({})", panels::FAILED.title, app.failed_list.len());
                if ui
                    .add_enabled(!app.failed_list.is_empty(), egui::Button::new(entry))
                    .clicked()
                {
                    panels::FAILED.open(app, ctx);
                    ui.close();
                }
                {
                    let n = app
                        .an
                        .as_ref()
                        .and_then(|a| a.retries.as_ref())
                        .map(|(c, _)| c.actions)
                        .unwrap_or(0);
                    let entry = format!("{} ({n})", panels::RETRIED.title);
                    if ui.add_enabled(n > 0, egui::Button::new(entry)).clicked() {
                        panels::RETRIED.open(app, ctx);
                        ui.close();
                    }
                }
                {
                    let n = app
                        .an
                        .as_ref()
                        .and_then(|a| a.cancelled.as_ref())
                        .map(|(c, _)| c.actions)
                        .unwrap_or(0);
                    if ui
                        .add_enabled(
                            n > 0,
                            egui::Button::new(format!("{} ({n})", panels::CANCELLED.title)),
                        )
                        .on_hover_text(
                            "Actions where buck2 raced a local and a remote attempt and \
                             cancelled the one that lost",
                        )
                        .clicked()
                    {
                        panels::CANCELLED.open(app, ctx);
                        ui.close();
                    }
                }
            });
            ui.menu_button("View", |ui| {
                {
                    // A program that drives the window is told of what is inside it, so
                    // every popup of a window that can be driven is.
                    let driven = driver::can_be_driven(ctx);
                    let mut embedded = driven || !app.native_popups;
                    if ui
                        .add_enabled(
                            !driven,
                            egui::Checkbox::new(&mut embedded, "Popups inside main window"),
                        )
                        .on_disabled_hover_text(
                            "A program can drive this window, and it sees only what is inside \
                             the window: so every popup is, until \u{201c}Stop it\u{201d} is \
                             pressed in the strip above.",
                        )
                        .changed()
                    {
                        app.native_popups = !embedded;
                    }
                }
                ui.separator();
                // the only mouse path to Find: an always-on-top popup can own
                // the keyboard, and then the chord never reaches the canvas
                let chord = if cfg!(target_os = "macos") {
                    "\u{2318}F"
                } else {
                    "Ctrl+F"
                };
                let timeline = app.command_view.has_timeline();
                // A key beside an item is in the ink of the item's name: the fainter ink that
                // a menu gives it by default is hard to read.
                let ink = ui.visuals().widgets.inactive.text_color();
                let key = |key: &str| egui::RichText::new(key).color(ink);
                if ui
                    .add_enabled(
                        timeline,
                        egui::Button::new("Find action\u{2026}").shortcut_text(key(chord)),
                    )
                    .clicked()
                {
                    app.find_open = true;
                    app.find_focus = true;
                    ui.close();
                }
                ui.separator();
                // what the timeline does at a key, each with its key beside it
                for act in keys::ViewAct::ALL {
                    let offered = match act {
                        keys::ViewAct::CloseEveryPopup => true,
                        keys::ViewAct::OutlineCriticalPath => timeline && app.cp_set.is_some(),
                        keys::ViewAct::NextMatch | keys::ViewAct::PreviousMatch => {
                            timeline && !app.match_list.is_empty()
                        }
                        keys::ViewAct::Back => timeline && !app.hist.is_empty(),
                        _ => timeline,
                    };
                    let clicked = match act {
                        // ticked while the outline is on
                        keys::ViewAct::OutlineCriticalPath => {
                            let mut outlined = app.cp_on && app.cp_set.is_some();
                            let item = egui::Checkbox::new(
                                &mut outlined,
                                (act.name(), egui::Atom::grow(), key(act.key())),
                            );
                            // as far from the edge of the menu as a button keeps its key
                            let edge = ui.spacing().button_padding.x
                                - ui.visuals().widgets.inactive.bg_stroke.width;
                            egui::Frame::new()
                                .inner_margin(egui::Margin {
                                    right: edge.round() as i8,
                                    ..Default::default()
                                })
                                .show(ui, |ui| ui.add_enabled(offered, item).clicked())
                                .inner
                        }
                        _ => {
                            let item = egui::Button::new(act.name()).shortcut_text(key(act.key()));
                            ui.add_enabled(offered, item).clicked()
                        }
                    };
                    if clicked {
                        match act {
                            keys::ViewAct::CloseEveryPopup => widgets::ask_close_all(ui.ctx()),
                            _ => app.view_acts.push(act),
                        }
                        ui.close();
                    }
                }
                ui.separator();
                prefs_ui::menu_item(ui);
            });
            if !app.command_view.has_timeline() {
                ui.menu_button("Help", |ui| help_menu::menu(ui, Some(app)));
                ui.label("Command profile · no attributed completed actions");
                if let Some(warning) = &app.graph_warning {
                    ui.label(warning);
                }
                if let GState::Failed(error) = &app.gstate {
                    ui.label(format!("Graph unavailable: {error}"));
                }
                help_menu::bar_end(ui);
                return;
            }
            if offers_critical_path(app) {
                critical_path_button(app, ui, ctx, "Critical path");
            } else {
                no_critical_path_button(ui, "Critical path");
            }
            if ui
                .button("Build timeline")
                .on_hover_text("Startup, analysis, actions and installation on one recorded clock")
                .clicked()
            {
                app.panels.command = true;
                popup_raise(ctx, "Build timeline");
            }
            ui.menu_button("Help", |ui| help_menu::menu(ui, Some(app)));

            ui.separator();
            for (c, name) in CLASS_NAMES.iter().enumerate() {
                if app.selected_class_count[c] == 0 {
                    continue;
                }
                ui.label(widgets::chip(*name, config::class_color(c)));
            }
            ui.separator();

            // ---- health chips: the envelope, compact, with drill-in ----
            let mut chips: Vec<(String, egui::Color32)> = Vec::new();
            if !app.tr.health.warnings.is_empty() {
                chips.push((
                    format!("▲ {} warning(s)", app.tr.health.warnings.len()),
                    config::ui_color(config::UI_CAUTION_FILL),
                ));
            }
            if let Some(an) = &app.an {
                if an.extras_unmatched > 0 {
                    chips.push((
                        format!("args {} unmatched", an.extras_unmatched),
                        config::ui_color(config::UI_CAUTION_FILL),
                    ));
                }
                let st = &an.stall;
                if st.with_stages < st.nacts {
                    chips.push((
                        format!(
                            "stages {}/{}",
                            humanize::count(st.with_stages as u64),
                            humanize::count(st.nacts as u64)
                        ),
                        config::ui_color(config::UI_NEUTRAL_FILL),
                    ));
                }
            }
            // capture and outcome chips come from the trace alone, so they
            // show before and without a graph
            let tq = quality::Quality::assess(&app.tr, app.run_id.as_deref(), None);
            chips.extend(quality_chips(&tq));
            let gchip = match &app.gstate {
                GState::Absent => match &app.graph_warning {
                    Some(w) => (
                        format!("graph: ignored ({w})"),
                        config::ui_color(config::UI_CAUTION_FILL),
                    ),
                    None => (
                        "graph: none".to_owned(),
                        config::ui_color(config::UI_NEUTRAL_FILL),
                    ),
                },
                GState::Loading(_) => (
                    "graph: loading…".to_owned(),
                    config::ui_color(config::UI_NEUTRAL_FILL),
                ),
                GState::Building(_) => (
                    "graph: stitching…".to_owned(),
                    config::ui_color(config::UI_NEUTRAL_FILL),
                ),
                GState::Failed(e) => (
                    format!("graph: failed ({e})"),
                    config::ui_color(config::UI_FAILURE_FILL),
                ),
                // a graph with a known gap never reads green
                GState::Ready { g, dag, quality } if !quality.graph_complete() => {
                    let (t, c) = quality_chips(quality)
                        .into_iter()
                        .find(|(t, _)| t.starts_with("graph:"))
                        .unwrap_or_else(|| {
                            (
                                format!(
                                    "graph: PARTIAL {} edges",
                                    humanize::count(g.n_edges as u64)
                                ),
                                config::ui_color(config::UI_CAUTION_FILL),
                            )
                        });
                    match dag {
                        Some(b) => (format!("{t} | CP {}", humanize::dur(b.dag.cp as f64)), c),
                        None => (t, c),
                    }
                }
                GState::Ready { g, dag, quality } => match dag {
                    Some(b) => (
                        format!(
                            "{}: {} edges | CP {}",
                            quality.graph_label(),
                            humanize::count(g.n_edges as u64),
                            humanize::dur(b.dag.cp as f64),
                        ),
                        config::ui_color(config::UI_SUCCESS_FILL),
                    ),
                    None => (
                        format!(
                            "{}: {} edges (no DAG)",
                            quality.graph_label(),
                            humanize::count(g.n_edges as u64)
                        ),
                        config::ui_color(config::UI_NEUTRAL_FILL),
                    ),
                },
            };
            chips.push(gchip);
            for (text, color) in chips {
                if ui
                    .add(egui::Label::new(widgets::chip(text, color)).sense(egui::Sense::click()))
                    .on_hover_text("click for capture health detail")
                    .clicked()
                {
                    panels::HEALTH.open(app, ctx);
                    app.ensure_analysis();
                }
            }
            help_menu::bar_end(ui);
        });
    });
}

/// The short name for a capture: the target patterns the build was
/// launched with, e.g. `igios-no-extensions`. Long lists are elided —
/// the Build overview carries the full set, and the full artifact path.
/// `None` when the capture records no patterns, which is every capture
/// written before the ingester started recording them and whose argv
/// defeats the recovery heuristic.
pub fn build_label(tr: &Trace, run_id: Option<&str>) -> Option<String> {
    let t = tr.run_targets(run_id);
    let label = match t.len() {
        0 => return None,
        1 | 2 => t.join(", "),
        n => format!("{}, {} +{} more", t[0], t[1], n - 2),
    };
    Some(match label.char_indices().nth(90) {
        Some((i, _)) => format!("{}\u{2026}", &label[..i]),
        None => label,
    })
}

/// What the title bar calls the command on screen: its Command ID, then its own name, which
/// is its targets when it recorded any and the file it was read from when it did not.
fn capture_name(tr: &Trace, run_id: Option<&str>) -> String {
    let name = build_label(tr, run_id).unwrap_or_else(|| tr.path.clone());
    match command_id_of(tr, run_id) {
        Some(id) => format!("{id} \u{2014} {name}"),
        None => name,
    }
}

/// The Command ID of the command on screen: `run_id` when the trace has such a run. When none
/// was asked for it is the first run's, or failing a record of any run, that of the one run the
/// actions name. A trace can know a run by its actions alone, with no record of the run itself.
/// A run's record can come without an ID: that is no ID to show.
fn command_id_of<'a>(tr: &'a Trace, run_id: Option<&'a str>) -> Option<&'a str> {
    let id = match run_id {
        Some(id) => {
            let known = tr.runs.iter().any(|run| run.run == id)
                || tr.run_ids.iter().any(|known| known == id);
            known.then_some(id)
        }
        None => match (tr.runs.first(), tr.run_ids.as_slice()) {
            (Some(run), _) => Some(run.run.as_str()),
            (None, [only]) => Some(only.as_str()),
            // with several runs and none chosen, no one command is on screen
            (None, _) => None,
        },
    };
    id.filter(|id| !id.is_empty())
}

impl Ready {
    /// What the title bar says while this command is on screen.
    pub fn title(&self) -> String {
        title(Some(&capture_name(&self.tr, self.run_id.as_deref())))
    }
}

/// The titlebar text: the program's name, then what names the `capture` on screen. A window
/// with no command in it has none.
fn title(capture: Option<&str>) -> String {
    match capture {
        Some(capture) => format!("retrace \u{2014} {capture}"),
        None => "retrace".to_owned(),
    }
}

/// Open the window on an unresolved CLI source without blocking on ingestion, or on the empty
/// window when there is no source.
pub fn run_request(
    request: Option<open::Request>,
    run_sel: Option<String>,
    opts: &parse::LoadOpts,
    ingest_out: Option<std::path::PathBuf>,
    ingest_phases: bool,
) -> anyhow::Result<()> {
    // A window's lists may ask the record of commands, where this build has one.
    crate::remote::allow();
    // Until the command is read, the window is titled for what was asked for.
    let title = title(request.as_ref().map(open::Request::label).as_deref());
    let app = App::initial(request, run_sel, opts, ingest_out, ingest_phases);
    let native = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([1500.0, 950.0]),
        // wgpu (Metal on macOS, Vulkan/GL elsewhere), NOT the default
        // glow backend: glow's CGL context loses its current NSView when
        // a macOS window's backing scale changes (a native popup viewport
        // opening on another display, a Retina<->non-Retina drag) and
        // aborts in glutin. The certified proto shipped on egui/wgpu for
        // the same reason.
        renderer: eframe::Renderer::Wgpu,
        ..Default::default()
    };
    // What eframe makes the window's renderer with, for what draws a picture with it.
    let made_with = eframe::egui_wgpu::RendererOptions {
        msaa_samples: native.multisampling.into(),
        depth_stencil_format: eframe::egui_wgpu::depth_format_from_bits(
            native.depth_buffer,
            native.stencil_buffer,
        ),
        dithering: native.dithering,
        ..Default::default()
    };
    // The driver of a window that a program can drive, kept to stop listening once the window
    // has closed: the process exits without dropping what holds the socket.
    let driven = Arc::new(std::sync::OnceLock::new());
    let created = driven.clone();
    let titled = title.clone();
    let result = eframe::run_native(
        &title,
        native,
        Box::new(move |cc| {
            set_up(&cc.egui_ctx);
            if crate::drive::control_asked() {
                created.get_or_init(|| {
                    let driver = driver::start(&cc.egui_ctx, &titled);
                    // The renderer that paints the window also draws it for a program that
                    // asks for a picture, in view or not.
                    match &cc.wgpu_render_state {
                        Some(renderer) => driver.draws_with(offscreen::WithRenderer {
                            renderer: renderer.clone(),
                            made_with,
                            ground: eframe::App::clear_color(
                                &app,
                                &cc.egui_ctx.global_style().visuals,
                            ),
                        }),
                        None => driver,
                    }
                });
            }
            Ok(Box::new(app))
        }),
    );
    if let Some(driver) = driven.get() {
        driver.close();
    }
    // The process exits without unwinding the workers that would stop these.
    crate::interrupt::stop_children();
    // `eframe::Error` is not guaranteed Send+Sync, so it is formatted
    // rather than wrapped
    result.map_err(|e| {
        anyhow::anyhow!("cannot open a window here ({e}); use --stats or --json instead")
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn steps_move_only_through_visible_rows() {
        let visible = [2, 5, 9];
        assert_eq!(super::step_targets(&visible, Some(5)), (Some(2), Some(9)));
        assert_eq!(super::step_targets(&visible, Some(2)), (None, Some(5)));
        assert_eq!(super::step_targets(&visible, Some(9)), (Some(5), None));
        assert_eq!(
            super::step_targets(&visible, Some(3)),
            (None, Some(2)),
            "a hidden selection steps to the first visible row"
        );
        assert_eq!(super::step_targets(&visible, None), (None, Some(2)));
        assert_eq!(super::step_targets(&[], Some(1)), (None, None));
    }

    #[test]
    fn full_record_read_is_bounded_before_allocating() {
        let (app, _source) = analysis_app();
        let act = app.tr.acts[0];
        assert!(load_full(&app.tr, act.off, act.len).is_some());
        assert!(load_full(&app.tr, act.off, detail::MAX_DETAIL_RECORD_BYTES as u32 + 1).is_none());
        assert!(load_full(&app.tr, u64::MAX, 1).is_none());
    }

    #[test]
    fn a_build_read_in_one_pass_gives_back_only_the_row_it_kept() {
        use crate::loading;
        let (dir, _scratch) = crate::scratch_dir();
        let log = crate::ingest::testlog::demo_log(&dir, Some(1), true, true);
        let source = crate::ingest::Source::Path(log);
        let limits = parse::LoadOpts::default();
        let load = |keep| {
            let request = loading::Request {
                input: loading::Input::LogInOnePass {
                    source: &source,
                    from: &dir,
                    phases: false,
                    keep,
                },
                graph: loading::GraphFrom::Nowhere,
                extras: false,
                run: None,
                repair_cycles: false,
                limits: &limits,
                cancel: None,
                found: None,
            };
            loading::load(&request, &mut |_| {}).unwrap().trace
        };
        let bare = load(None);
        assert!(!bare.acts.is_empty());
        for act in &bare.acts {
            assert!(load_full(&bare, act.off, act.len).is_none());
        }
        let error = load_digest_index(&bare, &AtomicBool::new(false)).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("read in one pass and has no trace file"),
            "{error:#}"
        );

        let name = bare.names[bare.acts[0].name as usize].clone();
        let kept = load(Some(&name));
        let rows: Vec<_> = kept
            .acts
            .iter()
            .filter_map(|act| load_full(&kept, act.off, act.len))
            .collect();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0]["name"], name.as_str());
        // no record was made of what the action ran, and its row does not point into one
        assert!(crate::execution::load(&kept, &rows[0]).unwrap().is_none());
    }

    #[test]
    fn pending_node_override_replays_when_the_graph_finishes_loading() {
        let trace = parse::parse(&crate::testdata("smoke-trace.json")).unwrap();
        let graph = Arc::new(graph::load_graph(&crate::testdata("smoke-graph.jsonl")).unwrap());
        let (bundle, stats) = dag::build_full(&trace, &graph, None).unwrap();
        let mut app = Ready::new(trace, None);
        let (tx, rx, _) = Worker::channel();
        app.gstate = GState::Building(rx);
        app.set_cp_override(0, 0, "removed".into());
        assert!(app.cp_sim_error.as_deref().unwrap().contains("Waiting for"));
        assert!(app.cp_sim_rx.is_none());
        tx.send((graph, Some((Arc::new(bundle), stats)))).unwrap();
        app.poll_graph();
        assert!(app.cp_sim_error.is_none());
        let worker = app
            .cp_sim_rx
            .as_ref()
            .expect("loading must start the queued replay");
        let CpSimMsg::View(result) = worker
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap()
        else {
            panic!("the replay view must precede marginal results")
        };
        assert_eq!(result.act, Some(0));
        assert_eq!(result.path.len(), result.w_us.len());
        assert_eq!(result.w_us.iter().sum::<i64>(), result.cp_us);
    }

    #[test]
    fn rejected_graph_finishes_pending_scenario_with_an_unavailable_status() {
        for disconnected in [false, true] {
            let trace = parse::parse(&crate::testdata("smoke-trace.json")).unwrap();
            let mut app = Ready::new(trace, None);
            let (tx, rx, _) = Worker::channel();
            app.gstate = GState::Loading(rx);
            app.set_cp_override(0, 0, "removed".into());
            assert!(app.cp_sim_error.as_deref().unwrap().contains("Waiting for"));
            if disconnected {
                drop(tx);
            } else {
                tx.send(Err(anyhow::anyhow!("test graph refusal"))).unwrap();
            }
            app.poll_graph();
            assert!(matches!(app.gstate, GState::Absent));
            assert_eq!(
                app.cp_sim_error.as_deref(),
                Some("No action dependency graph is available for scenario replay.")
            );
            assert!(app.cp_sim.is_none() && app.cp_sim_rx.is_none());
            assert_eq!(app.cp_overrides.len(), 1);
        }
    }

    #[test]
    fn simulated_path_duration_validation_rejects_mismatch_and_overflow() {
        let mut view = CpSimView {
            act: None,
            label: "test".into(),
            base_cp_us: 100,
            cp_us: 30,
            path: vec![0, 1],
            w_us: vec![10, 20],
        };
        assert!(view.has_consistent_duration());
        view.cp_us = 31;
        assert!(!view.has_consistent_duration());
        view.cp_us = 30;
        view.path.pop();
        assert!(!view.has_consistent_duration());
        view.path.push(1);
        view.w_us = vec![i64::MAX, 1];
        assert!(!view.has_consistent_duration());
        view.w_us = vec![-1, 31];
        assert!(!view.has_consistent_duration());
    }

    #[test]
    fn no_initial_source_opens_the_empty_window_without_loading() {
        let app = App::initial(None, None, &parse::LoadOpts::default(), None, false);
        assert!(
            matches!(app.state, State::Empty(None)),
            "with nothing to open, the window offers a choice and no error"
        );
    }

    #[test]
    fn initial_open_preserves_cli_selectors_before_any_result() {
        let opts = parse::LoadOpts {
            threads: 1,
            ..Default::default()
        };
        let (dir, _scratch) = crate::scratch_dir();
        let out = dir.join("initial-open-cache");
        let app = App::initial(
            Some(open::Request::Trace(dir.join("missing-initial.retrace"))),
            Some("chosen-run".into()),
            &opts,
            Some(out.clone()),
            true,
        );
        assert_eq!(app.run_sel.as_deref(), Some("chosen-run"));
        assert_eq!(app.ingest_out.as_ref(), Some(&out));
        assert!(app.ingest_phases);
        assert_eq!(app.opts.threads, 1);
        let State::Loading {
            converting,
            prev,
            guess,
            ..
        } = &app.state
        else {
            panic!("initial source should be resolved asynchronously")
        };
        assert!(!converting.load(Ordering::Relaxed));
        assert!(prev.is_none());
        assert!(!guess, "a trace named on the command line is not a guess");
    }

    #[test]
    fn initial_native_loader_is_nonblocking_reports_phase_and_cancels() {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (advance_tx, advance_rx) = mpsc::channel();
        let (phase_tx, phase_rx) = mpsc::channel();
        let (canceled_tx, canceled_rx) = mpsc::channel();
        let timeout = std::time::Duration::from_secs(60);
        let request = LoadRequest {
            source: open::Request::Ingest(ingest::Source::Last, "checkout".into()),
            run_sel: Some("chosen-run".into()),
            opts: parse::LoadOpts {
                threads: 1,
                ..Default::default()
            },
            out: "chosen-cache".into(),
            phases: true,
            by_program: false,
        };
        let state = spawn_load(request, None, move |request, cancel, converting| {
            assert!(matches!(
                request.source,
                open::Request::Ingest(ingest::Source::Last, _)
            ));
            assert_eq!(request.run_sel.as_deref(), Some("chosen-run"));
            assert_eq!(request.opts.threads, 1);
            assert_eq!(request.out, std::path::PathBuf::from("chosen-cache"));
            assert!(request.phases);
            entered_tx.send(()).unwrap();
            advance_rx.recv_timeout(timeout).unwrap();
            converting.store(false, Ordering::Relaxed);
            phase_tx.send(()).unwrap();
            let deadline = Instant::now() + timeout;
            while !cancel.load(Ordering::Relaxed) {
                assert!(
                    Instant::now() < deadline,
                    "dropping the loader did not cancel it"
                );
                std::thread::yield_now();
            }
            canceled_tx.send(()).unwrap();
            anyhow::bail!("test load canceled")
        });
        entered_rx.recv_timeout(timeout).unwrap();
        let State::Loading {
            rx,
            converting,
            path,
            prev,
            guess,
            ..
        } = &state
        else {
            panic!("loader must return while its work is still blocked")
        };
        assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
        assert!(converting.load(Ordering::Relaxed));
        assert_eq!(path, "the newest local command");
        assert!(prev.is_none());
        assert!(guess, "`--last` into an empty window is a guess");
        advance_tx.send(()).unwrap();
        phase_rx.recv_timeout(timeout).unwrap();
        assert!(!converting.load(Ordering::Relaxed));
        drop(state);
        canceled_rx.recv_timeout(timeout).unwrap();
    }

    fn app_with_reload_selectors() -> App {
        App {
            state: State::Ready(Box::new(one_bar_app(10))),
            run_sel: Some("old-run".into()),
            opts: parse::LoadOpts {
                threads: 1,
                ..Default::default()
            },
            ingest_out: None,
            ingest_phases: false,
            empty: open::Chooser::default(),
        }
    }

    fn assert_reload_retains_selectors(app: &mut App) {
        assert_eq!(app.run_sel.as_deref(), Some("old-run"));
        let State::Ready(ready) = &app.state else {
            panic!("the previous command must be restored")
        };
        let path = std::path::PathBuf::from(&ready.tr.path);
        let reload = app.begin(open::Request::Trace(path), false);
        let State::Loading { run_sel, .. } = &reload else {
            panic!("reload should start with the restored command's selectors")
        };
        assert_eq!(run_sel.as_deref(), Some("old-run"));
    }

    #[test]
    fn failed_new_open_preserves_previous_reload_selectors() {
        let mut app = app_with_reload_selectors();
        let (missing, _scratch) = crate::scratch_path("missing-next.retrace");
        let pending = app.begin(open::Request::Trace(missing), false);
        let State::Loading {
            rx, run_sel, prev, ..
        } = pending
        else {
            panic!("new Open must start asynchronously")
        };
        assert!(run_sel.is_none());
        let result = rx.recv_timeout(std::time::Duration::from_secs(60)).unwrap();
        assert!(result.is_err());
        app.state = app.finish_load(result, run_sel, prev, false);
        assert_reload_retains_selectors(&mut app);
    }

    #[test]
    fn canceled_new_open_preserves_previous_reload_selectors() {
        let mut app = app_with_reload_selectors();
        let (missing, _scratch) = crate::scratch_path("cancel-next.retrace");
        let pending = app.begin(open::Request::Trace(missing), false);
        let State::Loading { prev, .. } = pending else {
            panic!("new Open must start asynchronously")
        };
        app.state = restore(prev, "Open canceled".into());
        assert_reload_retains_selectors(&mut app);
    }

    #[test]
    fn open_commits_selectors_only_after_run_selection_succeeds() {
        let mut app = app_with_reload_selectors();
        app.empty.text = "stale recovery path".to_owned();
        // a file dialog that the start screen has up
        let (dialog, picking) = std::sync::mpsc::channel();
        app.empty.picking = Some(picking);
        let path = crate::testdata("smoke-trace.json");
        let loaded = loaded_fixture(&path);
        let previous = app.take_ready();
        app.state = app.finish_load(loaded, Some("missing-run".into()), previous, false);
        assert_eq!(app.run_sel.as_deref(), Some("old-run"));
        let State::Ready(ready) = &app.state else {
            panic!("invalid run selection must restore the previous command")
        };
        assert!(ready.open.err.is_some());
        assert_eq!(app.empty.text, "stale recovery path");
        assert!(
            app.empty.picking.is_some(),
            "a load that fails leaves the dialog with the start screen"
        );

        let loaded = loaded_fixture(&path);
        let previous = app.take_ready();
        app.state = app.finish_load(loaded, None, previous, false);
        assert!(matches!(app.state, State::Ready(_)));
        assert!(app.run_sel.is_none());
        assert!(app.empty.text.is_empty());

        // The dialog went with the window: what is picked in it opens over the command.
        let picked = std::path::PathBuf::from("/tmp/picked-later.retrace");
        dialog.send(Some(picked.clone())).unwrap();
        let State::Ready(ready) = &mut app.state else {
            panic!("the command should be open")
        };
        open::poll(ready);
        assert!(
            matches!(&ready.open.req, Some(open::Request::Trace(path)) if *path == picked),
            "a file picked in the start screen's dialog after a command opened should open"
        );

        // A dialog that the open command has up goes on to the command that replaces it.
        let (dialog, picking) = std::sync::mpsc::channel();
        ready.open.req = None;
        ready.open.picking = Some(picking);
        let loaded = loaded_fixture(&path);
        let previous = app.take_ready();
        app.state = app.finish_load(loaded, None, previous, false);
        let picked = std::path::PathBuf::from("/tmp/picked-over-the-next.retrace");
        dialog
            .send(Some(picked.clone()))
            .expect("the dialog should still have a window to tell what was picked");
        let State::Ready(ready) = &mut app.state else {
            panic!("the next command should be open")
        };
        open::poll(ready);
        assert!(
            matches!(&ready.open.req, Some(open::Request::Trace(path)) if *path == picked),
            "a file picked in a dialog that the replaced command had up should open"
        );
    }

    #[test]
    fn a_guessed_command_that_ran_no_actions_gives_way_to_the_command_list() {
        let opts = parse::LoadOpts::default();
        let load = |name: &str| loaded_fixture(&crate::testdata(name));
        let load_at = |path: &std::path::Path| loaded_fixture(path.to_str().unwrap());
        let mut app = App::initial(None, None, &opts, None, false);

        app.state = app.finish_load(load("command-only-trace.json"), None, None, true);
        let State::Empty(Some(open::Notice::NothingToShow { command_id })) = &app.state else {
            panic!("`--last` should not open on a command with no timeline")
        };
        let declined = command_id.clone();
        assert!(
            declined.is_some(),
            "the notice should name the command that was not opened"
        );

        app.state = app.finish_load(load("command-only-trace.json"), None, None, false);
        let State::Ready(ready) = &app.state else {
            panic!("the same command chosen on purpose should open")
        };
        assert!(
            ready.command_view.actions.is_none(),
            "the same command chosen on purpose should open on its command profile"
        );
        assert_eq!(
            declined.as_deref(),
            ready.tr.runs.first().map(|run| run.run.as_str()),
            "the notice should name the command by its Command ID"
        );

        app.state = app.finish_load(load("smoke-trace.json"), None, None, true);
        assert!(
            matches!(&app.state, State::Ready(r) if r.command_view.actions.is_some()),
            "a guessed command with actions should open as before"
        );

        // What the command itself did makes no timeline: a command that waited for another
        // and ran no action and no test gives way too.
        let (path, _scratch) = crate::scratch_path("steps-alone.json");
        let waited = "[\n{\"ph\":\"X\",\"cat\":\"command\",\
                      \"name\":\"waited for another command\",\"ts\":0,\"dur\":5000000},\n";
        std::fs::write(&path, waited).unwrap();
        app.state = app.finish_load(load_at(&path), None, None, true);
        assert!(
            matches!(
                &app.state,
                State::Empty(Some(open::Notice::NothingToShow { .. }))
            ),
            "`--last` should not open on a command with steps of its own alone"
        );
        app.state = app.finish_load(load_at(&path), None, None, false);
        let State::Ready(ready) = &app.state else {
            panic!("the same command chosen on purpose should open")
        };
        assert!(ready.command_view.steps.is_some());
        assert!(
            !ready.command_view.has_timeline(),
            "a command with steps of its own alone should open on its command profile"
        );
    }

    /// A program has a command opened: the window answers once the command is on screen. A
    /// command that would have to be fetched is not opened, and the one on screen stays.
    #[test]
    fn a_program_opens_a_command_and_none_that_has_to_be_fetched() {
        use crate::drive::Outside;
        use crate::drive::Refused;
        use crate::drive::Reply;
        use crate::drive::Request;

        let (dir, _scratch) = crate::scratch_dir();
        let ctx = egui::Context::default();
        let driver = driver::Driver::install(&ctx);
        let mut app = App {
            state: State::Ready(Box::new(one_bar_app(10))),
            run_sel: None,
            opts: parse::LoadOpts {
                threads: 1,
                ..Default::default()
            },
            ingest_out: Some(dir.join("cache")),
            ingest_phases: false,
            empty: open::Chooser::default(),
        };
        let mut ask = |request: Request| -> Reply {
            let answer = driver.submit(request);
            let deadline = Instant::now() + std::time::Duration::from_secs(60);
            loop {
                let mut out = ctx.run_ui(egui::RawInput::default(), |ui| app.frame(ui));
                out.textures_delta.clear();
                if let Ok(reply) = answer.try_recv() {
                    return reply;
                }
                assert!(Instant::now() < deadline, "the window did not answer");
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        };

        let json = crate::testdata("smoke-trace.json");
        let trace = crate::ingest::testlog::conversion_of(
            json.as_ref(),
            Some(crate::testdata("smoke-graph.jsonl").as_ref()),
            None,
            &dir.join("smoke.retrace"),
        );
        let trace = trace.display().to_string();
        let reply = ask(Request::Open {
            what: trace.clone(),
        });
        assert!(reply.ok, "{reply:?}");
        assert_eq!(reply.result["showing"], "command");
        assert_eq!(reply.result["command"]["id"], "aaaa-bbbb");
        assert_eq!(reply.result["command"]["trace"], trace.as_str());

        let reply = ask(Request::Open {
            what: "what names nothing".to_owned(),
        });
        let why = reply.error.expect("nothing is opened");
        assert!(
            why.starts_with("what names nothing names nothing to open"),
            "{why}"
        );

        // a trace JSON is no file that the window opens: it says what it opens
        let reply = ask(Request::Open { what: json.clone() });
        assert_eq!(reply.error, Some(loading::not_opened(&json)));

        // a Command ID that has no log on this machine
        let reply = ask(Request::Open {
            what: "0f0e0d0c-0b0a-4000-8000-00000000000a".to_owned(),
        });
        let why = reply.error.expect("the command is not opened");
        assert!(
            why.ends_with(&Refused(Outside::FetchLog).to_string()),
            "{why}"
        );
        let reply = ask(Request::State);
        assert_eq!(
            reply.result["command"]["id"], "aaaa-bbbb",
            "the command that was on screen is still there"
        );

        // A window with no command in it opens one for a program in the same way.
        let mut empty = App {
            state: State::Empty(None),
            run_sel: None,
            opts: parse::LoadOpts {
                threads: 1,
                ..Default::default()
            },
            ingest_out: Some(dir.join("cache")),
            ingest_phases: false,
            empty: open::Chooser::default(),
        };
        driver::Driven::open(&mut empty, "0f0e0d0c-0b0a-4000-8000-00000000000a").unwrap();
        let deadline = Instant::now() + std::time::Duration::from_secs(60);
        // no further than the answer: the screen of a window with no command lists this
        // checkout's commands
        while matches!(empty.state, State::Loading { .. }) {
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| empty.frame(ui));
            out.textures_delta.clear();
            assert!(Instant::now() < deadline, "the load did not end");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let why = driver::Driven::open_failure(&empty).expect("the command is not opened");
        assert!(
            why.ends_with(&Refused(Outside::FetchLog).to_string()),
            "{why}"
        );
    }

    /// A program may cause nothing that acts outside the window, however long after its press
    /// the load gets to it: a load that began in a program's hands fetches no log. It does
    /// bring the cache back under its limit, as every open into the cache does: the limit is
    /// the person's.
    #[test]
    fn a_load_that_a_program_began_fetches_no_log_and_keeps_the_cache_under_its_limit() {
        use crate::drive::Outside;
        use crate::drive::Refused;
        use crate::ingest::testlog;

        let (dir, _scratch) = crate::scratch_dir();
        let cache = dir.join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let request = |id: &str, by_program| LoadRequest {
            // the directory is in no checkout: the command has no log to be found there
            source: open::Request::Ingest(ingest::Source::TraceId(id.to_owned()), dir.clone()),
            run_sel: None,
            opts: parse::LoadOpts {
                threads: 1,
                ..Default::default()
            },
            out: cache.clone(),
            phases: false,
            by_program,
        };
        let (cancel, converting) = (AtomicBool::new(false), AtomicBool::new(true));
        let fetches = || ingest::FETCHES.with(std::cell::Cell::get);
        let trimmed = std::cell::Cell::new(0);
        let trim = |_: u64, _: &std::path::Path| {
            trimmed.set(trimmed.get() + 1);
            None
        };
        let why = |loaded: anyhow::Result<LoadedTrace>| match loaded {
            Ok(_) => panic!("a command with no log on this machine should not open"),
            Err(error) => format!("{error:#}"),
        };

        // A Command ID that has no log on this machine.
        let elsewhere = "0f0e0d0c-0b0a-4000-8000-00000000000a";
        let refused = Refused(Outside::FetchLog).to_string();
        let error = why(load_trimming(
            request(elsewhere, true),
            &cancel,
            &converting,
            trim,
        ));
        assert!(error.ends_with(&refused), "{error}");
        assert_eq!(fetches(), 0, "nothing is fetched for a program");
        let error = why(load_trimming(
            request(elsewhere, false),
            &cancel,
            &converting,
            trim,
        ));
        assert!(!error.contains(&refused), "{error}");
        assert_eq!(fetches(), 1, "for a person, the log is fetched");

        // What an earlier fetch left in the cache is on this machine: a program has it opened.
        let log = testlog::zstd_copy(&testlog::demo_log(&dir, Some(1), true, true), true);
        std::fs::copy(&log, cache.join(format!("{}.pb.zst", testlog::RUN_ID))).unwrap();
        let loaded = load_trimming(request(testlog::RUN_ID, true), &cancel, &converting, trim);
        assert!(loaded.is_ok(), "{:?}", loaded.err());
        assert_eq!(fetches(), 1, "it is opened without a fetch");
        assert_eq!(
            trimmed.get(),
            1,
            "and the cache is brought back under its limit"
        );

        // As it is for a person.
        let loaded = load_trimming(request(testlog::RUN_ID, false), &cancel, &converting, trim);
        assert!(loaded.is_ok(), "{:?}", loaded.err());
        assert_eq!(trimmed.get(), 2);
    }

    /// A load that is refused once its log is converted leaves the conversion in the cache:
    /// the cache is brought back under its limit then too.
    #[test]
    fn a_load_that_is_refused_once_its_log_is_converted_keeps_the_cache_under_its_limit() {
        use crate::ingest::testlog;

        let (dir, _scratch) = crate::scratch_dir();
        let cache = dir.join("cache");
        let log = testlog::demo_log(&dir, Some(1), true, true);
        let conversion = cache.join(format!("{}.retrace", testlog::RUN_ID));
        let (cancel, converting) = (AtomicBool::new(false), AtomicBool::new(true));
        let trimmed = std::cell::Cell::new(0);
        let trim = |_: u64, opened: &std::path::Path| {
            assert_eq!(opened, conversion);
            trimmed.set(trimmed.get() + 1);
            None
        };
        // a run that the log does not hold, and rows over the limit on the size of an input
        for (run, max_input_bytes, said) in [
            (Some("no-such-run"), 0, "no-such-run"),
            (None, 16, "over the 16 byte input cap"),
        ] {
            let request = LoadRequest {
                source: open::Request::Ingest(ingest::Source::Path(log.clone()), dir.clone()),
                run_sel: run.map(str::to_owned),
                opts: parse::LoadOpts {
                    max_input_bytes,
                    ..Default::default()
                },
                out: cache.clone(),
                phases: false,
                by_program: false,
            };
            let Err(refused) = load_trimming(request, &cancel, &converting, trim) else {
                panic!("{said}: the load should be refused");
            };
            assert!(format!("{refused:#}").contains(said), "{refused:#}");
            assert!(conversion.is_file(), "{said}: the conversion is kept");
        }
        assert_eq!(trimmed.get(), 2, "each load saw to the limit");
    }

    /// A log, and the conversion that its first open keeps, reach the window the same way: as
    /// a build that was read whole, with its own graph. A trace JSON does not reach it.
    #[test]
    fn a_log_and_its_conversion_reach_the_window_with_their_own_graph() {
        use crate::ingest::testlog;

        let (dir, _scratch) = crate::scratch_dir();
        let cache = dir.join("cache");
        let log = testlog::demo_log(&dir, Some(1), true, true);
        let conversion = cache.join(format!("{}.retrace", testlog::RUN_ID));
        let (cancel, converting) = (AtomicBool::new(false), AtomicBool::new(true));
        // whether the window still says that it converts, at the end of the load
        let said_to_convert = std::cell::Cell::new(false);
        let trim = |_: u64, _: &std::path::Path| {
            said_to_convert.set(converting.load(Ordering::Relaxed));
            None
        };
        let load = |source: open::Request| {
            converting.store(true, Ordering::Relaxed);
            let request = LoadRequest {
                source,
                run_sel: None,
                opts: parse::LoadOpts::default(),
                out: cache.clone(),
                phases: false,
                by_program: false,
            };
            load_trimming(request, &cancel, &converting, trim)
        };
        // the rows and the edges of the graph that the window has once it has taken it
        let graph_of = |source: open::Request| {
            let loaded = load(source).expect("should load the build");
            let mut ready = Ready::from_loaded(loaded, None).expect("should settle the run");
            assert_eq!(ready.tr.path, conversion.display().to_string());
            assert!(
                matches!(ready.gstate, GState::Loading(_)),
                "the graph came with the build"
            );
            let started = Instant::now();
            loop {
                ready.poll_graph();
                match &ready.gstate {
                    GState::Ready { g, .. } => return (g.n_rows, g.n_edges),
                    GState::Loading(_) | GState::Building(_) => {
                        assert!(started.elapsed().as_secs() < 60, "the graph never came");
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    GState::Absent | GState::Failed(_) => panic!("the graph was left out"),
                }
            }
        };
        let by_log = || open::Request::Ingest(ingest::Source::Path(log.clone()), dir.clone());
        let own = graph_of(by_log());
        assert!(own.1 > 0, "{own:?}");
        assert!(said_to_convert.get(), "the log was converted");

        // the log again: its conversion is found
        assert_eq!(graph_of(by_log()), own);
        assert!(
            !said_to_convert.get(),
            "the conversion was found: the window says that it loads, not that it converts"
        );

        // the conversion by its path: no log is looked for
        std::fs::remove_file(&log).unwrap();
        assert_eq!(graph_of(open::Request::Trace(conversion.clone())), own);

        // a trace JSON is not opened, and the load says what is
        let json = crate::testdata("smoke-trace.json");
        let Err(refused) = load(open::Request::Trace(json.clone().into())) else {
            panic!("a trace JSON should not be loaded");
        };
        assert_eq!(format!("{refused:#}"), loading::not_opened(&json));
    }

    /// A window that is covered by another window or minimized is not drawn, and a program
    /// is answered all the same. A window that is drawn answers as it is drawn, and not here.
    #[test]
    fn a_window_that_is_not_drawn_answers_a_program() {
        use crate::drive::Request;
        use crate::gui::driver::Driver;

        let ctx = egui::Context::default();
        let driver = Driver::install(&ctx);
        let mut app = App::initial(None, None, &parse::LoadOpts::default(), None, false);
        let mut frame = eframe::Frame::_new_kittest();
        // As eframe has it for such a window: no frame is drawn, and the window is told
        // what the window system says of it.
        let mut told = |covered: bool| {
            let window = egui::ViewportInfo {
                minimized: Some(false),
                occluded: Some(covered),
                ..Default::default()
            };
            let input = egui::RawInput {
                viewports: std::iter::once((egui::ViewportId::ROOT, window)).collect(),
                ..Default::default()
            };
            drop(ctx.run_logic(&input, |ctx| {
                eframe::App::logic(&mut app, ctx, &mut frame);
            }));
        };

        let asked = driver.submit(Request::Hello);
        told(false);
        assert!(
            asked.try_recv().is_err(),
            "a window that is drawn answers as it is drawn"
        );
        told(true);
        let reply = asked
            .try_recv()
            .expect("a window that is not drawn answers");
        assert!(reply.ok, "{reply:?}");
        assert_eq!(reply.result["program"], "retrace");
    }

    #[test]
    fn conversion_warnings_reach_the_window() {
        let path = crate::testdata("smoke-trace.json");
        let mut loaded = loaded_fixture(&path).expect("should load the smoke trace");
        loaded.notices = vec!["only the readable prefix is shown".to_owned()];
        let ready = Ready::from_loaded(loaded, None).expect("should select the only run");
        assert_eq!(ready.open_warnings, ["only the readable prefix is shown"]);
    }

    #[test]
    fn find_queries_and_receiver_cancellation_are_bounded() {
        assert!(super::contains_folded("A TARGET", "target"));
        assert!(super::contains_folded("short", ""));
        assert!(!super::contains_folded("short", "longer"));
        assert!(super::digest_query("ABCDEF0123:1234"));
        assert!(!super::digest_query("ABCDEF0123:-1"));
        assert!(!super::digest_query("bad:12"));
        let (_, worker, cancel) = super::Worker::<()>::channel();
        assert!(!cancel.load(super::Ordering::Relaxed));
        drop(worker);
        assert!(cancel.load(super::Ordering::Relaxed));
    }

    #[test]
    fn opening_a_panel_sets_its_flag_and_brings_its_popup_to_the_front() {
        let mut app = one_bar_app(10);
        let ctx = egui::Context::default();
        panels::HEALTH.open(&mut app, &ctx);
        assert!(app.panels.health);
        let popup = egui::ViewportId::from_hash_of(("popup", "Capture health", 0u64));
        let asked = ctx.viewport_for(popup, |popup| popup.commands.clone());
        assert_eq!(asked, [egui::ViewportCommand::Focus]);
    }

    #[test]
    fn a_worker_is_polled_until_it_has_sent_or_its_thread_is_gone() {
        let ctx = egui::Context::default();
        let woken = Arc::new(AtomicBool::new(false));
        let wakes = woken.clone();
        ctx.set_request_repaint_callback(move |_| wakes.store(true, Ordering::Relaxed));
        let again = std::time::Duration::from_millis(100);
        let (go, held) = mpsc::channel::<()>();
        let worker = Worker::spawn("retrace-test-worker", move |tx, _| {
            held.recv().unwrap();
            drop(tx.send(std::thread::current().name().map(str::to_owned)));
        })
        .unwrap();
        assert!(worker.poll(&ctx, again).is_none(), "the work is under way");
        assert!(
            woken.load(Ordering::Relaxed),
            "nothing else wakes the window when the work ends"
        );

        go.send(()).unwrap();
        let deadline = Instant::now() + std::time::Duration::from_secs(60);
        let mut polled = Vec::new();
        while polled.len() < 2 {
            polled.extend(worker.poll(&ctx, again));
            assert!(Instant::now() < deadline, "the worker did not end");
            std::thread::yield_now();
        }
        let [Ok(Some(name)), Err(Gone)] = polled.as_slice() else {
            panic!("a worker sends what it has, and then its thread is gone")
        };
        assert_eq!(name, "retrace-test-worker");
    }

    #[test]
    fn graph_pairing_is_checked_before_gui_stitching_for_action_only_traces() {
        let (tp, gp) = (
            crate::testdata("review-trace.json"),
            crate::testdata("review-mismatched-run-graph.jsonl"),
        );
        let tr = parse::parse(&tp).unwrap();
        assert!(tr.runs.is_empty());
        let mut app = Ready::new(tr, None);
        let (tx, rx, _) = Worker::channel();
        tx.send(graph::load_graph(&gp)).unwrap();
        app.gstate = GState::Loading(rx);
        app.poll_graph();
        assert!(app.cp_set.is_none());
        assert!(matches!(app.gstate, GState::Absent));
        assert!(app.graph_warning.as_ref().unwrap().contains("ignoring"));
    }

    #[test]
    fn quality_chips_show_partial_graph_and_unknown_outcome() {
        use crate::quality::GraphQuality;
        use crate::quality::Pairing;
        use crate::quality::Quality;
        use crate::quality::StitchQuality;
        use crate::types::CaptureState;
        use crate::types::CaptureStatus;
        use crate::types::Outcome;
        let q = Quality {
            capture: Some(CaptureState::Started(CaptureStatus::default())),
            outcome: Outcome::Unknown,
            outcome_unrecorded: true,
            dropped_trace_lines: 0,
            unended_runs: 0,
            graph: Some(GraphQuality {
                declared_nodes: Some(2),
                loaded_rows: 2,
                ..Default::default()
            }),
            stitch: Some(StitchQuality {
                n_events: 2,
                n_defined: 1,
                ..Default::default()
            }),
            pairing: Some(Pairing::Verified),
            graph_warning: None,
        };
        let texts: Vec<String> = quality_chips(&q).into_iter().map(|(t, _)| t).collect();
        assert_eq!(
            texts,
            [
                "capture: incomplete",
                "outcome: unknown",
                "graph: PARTIAL 1/2 actions with rows"
            ]
        );
        let whole = Quality {
            capture: Some(CaptureState::NotEnabled),
            outcome: Outcome::Success,
            outcome_unrecorded: false,
            dropped_trace_lines: 0,
            unended_runs: 0,
            graph: Some(GraphQuality {
                declared_nodes: Some(2),
                loaded_rows: 2,
                ..Default::default()
            }),
            stitch: Some(StitchQuality {
                n_events: 2,
                n_defined: 2,
                ..Default::default()
            }),
            pairing: Some(Pairing::Verified),
            graph_warning: None,
        };
        assert!(quality_chips(&whole).is_empty());
        let mut torn = whole;
        torn.graph.as_mut().unwrap().dropped_lines = 1;
        let texts: Vec<String> = quality_chips(&torn).into_iter().map(|(t, _)| t).collect();
        assert!(texts.iter().any(|t| t.contains("line(s)")));
        assert!(!texts.iter().any(|t| t.contains("2/2 actions")));
    }

    use super::*;

    /// The fixture at `path` as a load hands a build over: its trace, with the graph of the
    /// fixture that goes with it by its name.
    /// The list of what took longest has the longest rows of each kind, 60 of each at most:
    /// the tests of a command, whose bars are as long as their waits, leave its longest
    /// actions in the list. Of two rows of one length an action is before a test, and of
    /// two actions the one that started first.
    #[test]
    fn the_list_of_what_took_longest_has_the_longest_rows_of_each_kind() {
        let row = |cat: &str, name: &str, ts: i64, dur: i64, args: &str| {
            format!(
                "{{\"ph\":\"X\",\"cat\":\"{cat}\",\"name\":\"{name}\",\"ts\":{ts},\"dur\":{dur},\
                 \"args\":{{\"run\":\"r\"{args}}}}}"
            )
        };
        let mut rows = vec![
            "[".to_owned(),
            "{\"ph\":\"M\",\"cat\":\"run\",\"name\":\"run_start\",\"ts\":1000,\"args\":{\"run\":\"r\"}}".to_owned(),
        ];
        // 70 actions of 100 to 169 µs and 70 tests of 1000 to 1069 µs: every test is
        // longer than every one of these actions
        for i in 0..70 {
            rows.push(row("recipe", &format!("a{i}"), 2000 + i, 100 + i, ""));
            let test = ",\"src\":\"test_run\",\"test\":{\"what\":\"run\"}";
            rows.push(row("test", &format!("t{i}"), 3000 + i, 1000 + i, test));
        }
        // an action as long as the shortest test that the list has, and one as long as
        // the longest of the 70 actions that started before it
        rows.push(row("recipe", "long", 2500, 1010, ""));
        rows.push(row("recipe", "twin", 1500, 169, ""));
        // Parts of the command's own work: one that took longer than every action, one as
        // long as the shortest action that the list has, and two that took less.
        for (name, dur) in [
            ("waited", 5000),
            ("as long", 112),
            ("synced", 50),
            ("linked", 1),
        ] {
            let step = ",\"step\":{\"what\":\"FileWatcher\"}";
            rows.push(row("command", name, 1000, dur, step));
        }
        rows.push("{\"ph\":\"M\",\"cat\":\"run\",\"name\":\"run_end\",\"ts\":9000,\"args\":{\"run\":\"r\",\"exit\":0}}".to_owned());
        rows.push("]\n".to_owned());
        let (path, _scratch) = crate::scratch_path("longest-of-each-kind.json");
        std::fs::write(&path, rows.join("\n")).unwrap();
        let tr = parse::parse(path.to_str().unwrap()).unwrap();

        let longest = longest_rows(&tr, None);
        let name = |i: &usize| tr.names[tr.acts[*i].name as usize].as_str();
        let of_kind = |kind: analyses::Ranked| {
            let is = |i: &&usize| analyses::Ranked::of_flags(tr.acts[**i].flags) == kind;
            longest.iter().filter(is).map(name).collect::<Vec<_>>()
        };
        let (actions, tests) = (
            of_kind(analyses::Ranked::Action),
            of_kind(analyses::Ranked::Test),
        );
        assert_eq!((actions.len(), tests.len()), (60, 60));
        // The actions are cut short, at `a12` of 112 us: a part of the command's own work
        // that took less than that is not among what took longest.
        assert_eq!(of_kind(analyses::Ranked::OwnWork), ["waited", "as long"]);
        // the longest of each kind, down to the sixtieth
        assert_eq!(actions[..4], ["long", "twin", "a69", "a68"]);
        assert_eq!(actions[59], "a12");
        assert_eq!((tests[0], tests[59]), ("t69", "t10"));
        // together, in the order of how long each took
        let took: Vec<i64> = longest.iter().map(|i| tr.acts[*i].dur).collect();
        assert!(took.is_sorted_by(|a, b| a >= b), "{took:?}");
        let names: Vec<&str> = longest.iter().map(name).collect();
        assert_eq!(names[..2], ["waited", "t69"]);
        assert_eq!(names[59..63], ["t11", "long", "t10", "twin"]);
        // of two of one length, the action is first
        assert_eq!(names[120..], ["a12", "as long"]);

        // A command with fewer actions than the list has room for: every part of its own
        // work is in the list, however little it took.
        let few: Vec<String> = rows
            .iter()
            .filter(|row| !row.contains("\"cat\":\"recipe\"") || row.contains("\"name\":\"a1"))
            .cloned()
            .collect();
        let (path, _scratch) = crate::scratch_path("longest-with-few-actions.json");
        std::fs::write(&path, few.join("\n")).unwrap();
        let tr = parse::parse(path.to_str().unwrap()).unwrap();
        let longest = longest_rows(&tr, None);
        let names: Vec<&str> = longest
            .iter()
            .map(|i| tr.names[tr.acts[*i].name as usize].as_str())
            .collect();
        // `a1` and `a10` to `a19`, the 60 tests and the four parts
        assert_eq!(names.len(), 11 + 60 + 4);
        assert_eq!(names[names.len() - 2..], ["synced", "linked"]);
    }

    /// A bar that starts before its command does: the ruler of such a trace starts with
    /// the bar. A program that selects the bar is told where it starts on the ruler, which
    /// is what it gives to be shown a stretch, and what the pointer over the bar says of
    /// its start, in the same words.
    #[test]
    fn a_program_is_told_of_a_bar_before_its_command_what_the_pointer_says() {
        let trace = |command_starts: i64| {
            let rows = [
                "[".to_owned(),
                format!(
                    "{{\"ph\":\"M\",\"cat\":\"run\",\"name\":\"run_start\",\"ts\":{command_starts},\
                     \"args\":{{\"run\":\"r\"}}}}"
                ),
                "{\"ph\":\"X\",\"cat\":\"command\",\"name\":\"file watcher sync\",\"ts\":1000000,\
                 \"dur\":7000000,\"args\":{\"run\":\"r\",\"step\":{\"what\":\"FileWatcher\"}}}"
                    .to_owned(),
                "{\"ph\":\"X\",\"cat\":\"recipe\",\"name\":\"compile\",\"ts\":8000000,\"dur\":2000000,\
                 \"args\":{\"run\":\"r\"}}"
                    .to_owned(),
                "{\"ph\":\"M\",\"cat\":\"run\",\"name\":\"run_end\",\"ts\":20000000,\
                 \"args\":{\"run\":\"r\",\"exit\":0}}"
                    .to_owned(),
                "]\n".to_owned(),
            ];
            let (path, _scratch) = crate::scratch_path("a-bar-before-its-command.json");
            std::fs::write(&path, rows.join("\n")).unwrap();
            Ready::new(parse::parse(path.to_str().unwrap()).unwrap(), None)
        };
        // the sync starts 5 s before its command, which starts 6 s into the log
        let mut app = trace(6_000_000);
        assert_eq!(app.tr.origin(), crate::types::Origin::Command);
        let selected = |app: &mut Ready, name: &str| driver::Driven::select(app, name).unwrap();
        assert_eq!(
            selected(&mut app, "file watcher sync"),
            "selected file watcher sync, which starts at 0.000 s on the ruler and takes 7.000 s; \
             it started 5.0 s before the command"
        );
        assert_eq!(
            selected(&mut app, "compile"),
            "selected compile, which starts at 7.000 s on the ruler and takes 2.000 s; it \
             started 2.0 s into the command"
        );
        // where the ruler starts with the command, the one time is the time of both
        let mut app = trace(1_000_000);
        assert_eq!(
            selected(&mut app, "file watcher sync"),
            "selected file watcher sync, which starts at 0.000 s and takes 7.000 s"
        );
        assert_eq!(
            selected(&mut app, "compile"),
            "selected compile, which starts at 7.000 s and takes 2.000 s"
        );
    }

    fn loaded_fixture(path: &str) -> anyhow::Result<LoadedTrace> {
        let graph = graph::sibling_graph_path(path).map(|graph| graph::load_graph(&graph));
        Ok(LoadedTrace::read(parse::parse(path)?, graph))
    }

    /// The readers of a trace JSON and of a graph JSON are for the fixtures of the tests:
    /// the window reads no such file of a build. The one place of its code that names them
    /// is [`Ready::new`], the door of the tests, which looks for the graph fixture that goes
    /// with a trace fixture.
    #[test]
    fn the_window_reads_no_json_of_a_build_but_for_the_door_of_the_tests() {
        let readers = [
            "parse::parse(",
            "load_graph(",
            "load_graph_opts(",
            "sibling_graph_path(",
        ];
        let found: Vec<(&str, &str, usize)> = readers
            .iter()
            .flat_map(|reader| {
                // no file is left out: this one is counted too
                scanned::written_outside("", reader)
                    .into_iter()
                    .map(|(file, times)| (file, *reader, times))
            })
            .collect();
        assert_eq!(
            found,
            [
                ("gui.rs", "load_graph(", 1),
                ("gui.rs", "sibling_graph_path(", 1),
            ],
            "The window's code reads a trace JSON or a graph JSON here, or `Ready::new` no \
             longer does. Those readers are test support: a build that the window opens \
             comes through `loading::read`, from an event log or a conversion file."
        );
    }

    pub(super) fn one_bar_app(dur: i64) -> Ready {
        let (path, _scratch) = crate::scratch_path(&format!("fit-{dur}.json"));
        std::fs::write(
            &path,
            format!(
                "[\n{{\"ph\":\"X\",\"cat\":\"recipe\",\"name\":\"a\",\
                 \"ts\":0,\"dur\":{dur}}},\n"
            ),
        )
        .unwrap();
        let tr = parse::parse(path.to_str().unwrap()).unwrap();
        Ready::new(tr, None)
    }

    #[test]
    fn a_test_is_not_counted_among_the_actions_that_failed_or_that_a_cache_served() {
        let row = |cat: &str, name: &str, ts: i64, args: &str| {
            format!(
                "{{\"ph\":\"X\",\"cat\":\"{cat}\",\"name\":\"{name}\",\"ts\":{ts},\
                 \"dur\":10,\"args\":{{{args}}}}},\n"
            )
        };
        // an action that a cache served, a test listing that one served, and a test process
        // that failed
        let rows = [
            row("recipe", "a", 0, "\"cache\":{\"bytes\":5}"),
            row("test", "t (test listing)", 20, "\"cache\":{\"bytes\":0}"),
            row("test", "t (test: x)", 40, "\"failed\":true"),
        ];
        let (path, _scratch) = crate::scratch_path("tests-and-an-action.json");
        std::fs::write(&path, format!("[\n{}", rows.concat())).unwrap();
        let app = Ready::new(parse::parse(path.to_str().unwrap()).unwrap(), None);
        assert!(app.summary.starts_with("1 actions | "), "{}", app.summary);
        assert!(app.summary.contains(" | 1 cache hits, "), "{}", app.summary);
        assert!(app.failed_list.is_empty());
        // the three are on the timeline
        assert_eq!(app.tr.acts.len(), 3);
        assert!(app.command_view.has_timeline());
    }

    #[test]
    fn overview_does_not_request_advanced_replay_reports() {
        let (app, _source) = analysis_app();
        let base = compute_analysis_cancellable(
            &app.tr,
            None,
            None,
            None,
            AnalysisReports::default(),
            &|| false,
        )
        .unwrap();
        assert_eq!(base.reports, AnalysisReports::default());
        assert!(base.whatif.is_none() && base.findings.is_none() && base.blast.is_none());
        let full = compute_analysis(&app.tr, None, None, None).unwrap();
        assert_eq!(full.reports, AnalysisReports::ALL);
        assert!(full.findings.is_some());
        assert_eq!(base.ov_rows, full.ov_rows);
    }

    #[test]
    fn report_demand_tracks_panels_independently() {
        let mut panels = Panels {
            whatif: true,
            ..Panels::default()
        };
        let whatif = AnalysisReports::for_panels(&panels);
        assert!(whatif.whatif && !whatif.findings && !whatif.blast);

        panels.whatif = false;
        panels.findings = true;
        let findings = AnalysisReports::for_panels(&panels);
        assert!(!findings.whatif && findings.findings && !findings.blast);

        panels.findings = false;
        panels.blast = true;
        let blast = AnalysisReports::for_panels(&panels);
        assert!(!blast.whatif && !blast.findings && blast.blast);

        let mut requested = whatif;
        requested.include(findings);
        assert_eq!(requested.pending(whatif), findings);
        assert_eq!(requested.pending(requested), AnalysisReports::default());
    }

    #[test]
    fn completed_reports_are_retained_without_requesting_other_panels() {
        let (app, _source) = analysis_app();
        let findings = AnalysisReports {
            findings: true,
            ..AnalysisReports::default()
        };
        let whatif = AnalysisReports {
            whatif: true,
            ..AnalysisReports::default()
        };
        let mut previous =
            compute_analysis_cancellable(&app.tr, None, None, None, findings, &|| false).unwrap();
        assert!(previous.findings.is_some());
        assert!(previous.whatif.is_none() && previous.blast.is_none());
        let previous_count = previous.findings.as_ref().unwrap().0.nacts;

        let mut next =
            compute_analysis_cancellable(&app.tr, None, None, None, whatif, &|| false).unwrap();
        assert!(next.findings.is_none());
        next.retain_completed_reports(&mut previous);

        assert!(next.reports.whatif && next.reports.findings && !next.reports.blast);
        assert_eq!(next.findings.as_ref().unwrap().0.nacts, previous_count);
        assert!(
            previous.findings.is_none(),
            "the compact report was moved, not copied"
        );
        assert!(
            next.whatif.is_none(),
            "a completed graphless report is still absent"
        );
        assert!(next.blast.is_none(), "an unopened panel must not run");
    }

    #[test]
    fn missing_graph_report_is_complete_and_does_not_restart() {
        let (mut app, _source) = analysis_app();
        app.panels.whatif = true;
        let requested = AnalysisReports::for_panels(&app.panels);
        app.an = Some(Box::new(
            compute_analysis_cancellable(&app.tr, None, None, None, requested, &|| false).unwrap(),
        ));
        assert!(app.an.as_ref().unwrap().whatif.is_none());
        app.ensure_analysis();
        assert!(app.an_running.is_none());
        assert_eq!(app.analysis_reports_requested, requested);
    }

    #[test]
    fn canceled_report_does_not_mark_requested_work_complete() {
        let (app, _source) = analysis_app();
        let mut previous = compute_analysis_cancellable(
            &app.tr,
            None,
            None,
            None,
            AnalysisReports::default(),
            &|| false,
        )
        .unwrap();
        let requested = AnalysisReports {
            findings: true,
            ..AnalysisReports::default()
        };
        let canceled = compute_analysis_cancellable(&app.tr, None, None, None, requested, &|| true);
        assert_eq!(canceled.err().unwrap().to_string(), "analysis canceled");
        assert_eq!(requested.pending(previous.reports), requested);

        let mut retried =
            compute_analysis_cancellable(&app.tr, None, None, None, requested, &|| false).unwrap();
        retried.retain_completed_reports(&mut previous);
        assert_eq!(
            requested.pending(retried.reports),
            AnalysisReports::default()
        );
        assert!(retried.findings.is_some());
    }

    #[test]
    fn analysis_cancellation_is_returned_before_loading_reports() {
        let (app, _source) = analysis_app();
        let result =
            compute_analysis_cancellable(&app.tr, None, None, None, AnalysisReports::ALL, &|| true);
        assert_eq!(result.err().unwrap().to_string(), "analysis canceled");
    }

    fn analysis_app() -> (Ready, tempfile::TempDir) {
        let (path, source) = crate::scratch_path("gui-analysis.json");
        std::fs::write(
            &path,
            "[\n{\"ph\":\"X\",\"cat\":\"recipe\",\"name\":\"a\",\"ts\":0,\"dur\":600}\n]\n",
        )
        .unwrap();
        let tr = parse::parse(path.to_str().unwrap()).unwrap();
        (Ready::new(tr, None), source)
    }

    #[test]
    fn cancelled_attempts_and_the_uploads_beside_them_open_their_actions() {
        let (path, _scratch) = crate::scratch_path("gui-cancelled.json");
        std::fs::write(
            &path,
            concat!(
                "[\n",
                r#"{"ph":"X","cat":"recipe","name":"raced","ts":100,"dur":90000000,"args":{"run":"r","stages":{"input_upload_us":71000000},"re":{"iu_materialize_us":69000000,"iu_digests_queried":1,"cancelled_stages":[{"name":"Local.MaterializeInputs","ts":101,"dur":83000000}]}}}"#,
                "\n]\n",
            ),
        )
        .unwrap();
        let tr = parse::parse(path.to_str().unwrap()).unwrap();
        let app = Ready::new(tr, None);
        let an = compute_analysis_cancellable(
            &app.tr,
            None,
            None,
            None,
            AnalysisReports::default(),
            &|| false,
        )
        .unwrap();
        let (c, acts) = an
            .cancelled
            .as_ref()
            .expect("the lost local attempt is listed");
        assert_eq!((c.actions, c.local), (1, 1));
        let act = acts[0].expect("the row opens its action");
        assert_eq!(app.tr.names[app.tr.acts[act].name as usize], "raced");
        let (_, _, race) = an.upload.as_ref().expect("the upload has a breakdown");
        assert_eq!(race, &vec![("raced".to_owned(), Some(act))]);
    }

    #[test]
    fn overview_uses_the_displayed_chain_when_longest_paths_tie() {
        let (dir, _scratch) = crate::scratch_dir();
        let trace_path = dir.join("overview-tied-chain.json");
        let graph_path = dir.join("overview-tied-chain.jsonl");
        std::fs::write(
            &trace_path,
            concat!(
                "[\n",
                "{\"ph\":\"X\",\"cat\":\"recipe\",\"name\":\"a2\",\"ts\":0,\"dur\":5},\n",
                "{\"ph\":\"X\",\"cat\":\"recipe\",\"name\":\"a\",\"ts\":5,\"dur\":5},\n",
                "{\"ph\":\"X\",\"cat\":\"recipe\",\"name\":\"b\",\"ts\":0,\"dur\":10},\n",
                "{\"ph\":\"X\",\"cat\":\"recipe\",\"name\":\"c\",\"ts\":10,\"dur\":1}\n]\n",
            ),
        )
        .expect("should write tied-path trace");
        std::fs::write(
            &graph_path,
            concat!(
                "{\"graph\":{\"enc\":2}}\n",
                "{\"t\":\"a2\",\"d\":[]}\n",
                "{\"t\":\"a\",\"d\":[\"a2\"]}\n",
                "{\"t\":\"b\",\"d\":[]}\n",
                "{\"t\":\"c\",\"d\":[\"a\",\"b\"]}\n",
            ),
        )
        .expect("should write tied-path graph");
        let tr = parse::parse(trace_path.to_str().expect("should have a UTF-8 test path"))
            .expect("should parse tied-path trace");
        let g = graph::load_graph(graph_path.to_str().expect("should have a UTF-8 test path"))
            .expect("should parse tied-path graph");
        let an = compute_analysis(&tr, Some(&g), None, None).expect("should compute overview");
        let cp = an
            .ov_rows
            .iter()
            .find(|row| row.key == "Action model CP")
            .expect("should report the action-model critical path");
        assert!(cp.value.contains("over 3 steps"), "{}", cp.value);
    }

    #[test]
    fn scenario_worker_routes_node_and_admission_marginals_to_original_rows() {
        let (mut app, _source) = analysis_app();
        let mut an = compute_analysis(&app.tr, None, None, None).unwrap();
        an.admission = Some(Arc::new(AdmissionWeights {
            weights: vec![80, 150, 200],
            n_recorded: 3,
            n_actions: 3,
            n_modified: 3,
        }));
        app.an = Some(Box::new(an));
        Arc::get_mut(&mut app.tr).unwrap().acts = vec![act_of(100), act_of(200), act_of(300)];
        let b = dag::DagBundle {
            dag: dag::Dag {
                act_of_node: vec![0, 1, 2],
                weight_us: vec![100, 200, 300],
                pred_off: vec![0, 0, 1, 2],
                preds: vec![0, 1],
                succ_off: vec![0, 1, 2, 2],
                succs: vec![1, 2],
                t1: 600,
                cp: 600,
                up: vec![100, 300, 600],
                down: vec![600, 500, 300],
                cp_path: vec![0, 1, 2],
            },
            node_ev: vec![Some(0), Some(1), Some(2)],
            events: (0..3)
                .map(|_| dag::Ev {
                    name: "action".into(),
                    ts: 0,
                    has_cache: false,
                })
                .collect(),
        };
        app.gstate = GState::Ready {
            g: Arc::new(GraphSummary {
                meta: Default::default(),
                n_rows: 3,
                n_edges: 2,
                n_joins: 0,
                chain: None,
            }),
            dag: Some(Arc::new(b)),
            quality: Box::new(quality::Quality::assess(&app.tr, None, None)),
        };
        app.cp_overrides = vec![
            CpOverride::Node {
                act: 2,
                w_us: 100,
                label: "first".into(),
            },
            CpOverride::FreeAdmission,
            CpOverride::Node {
                act: 0,
                w_us: 50,
                label: "last".into(),
            },
        ];
        app.respawn_cp_sim();
        let rx = app.cp_sim_rx.take().unwrap();
        loop {
            match rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("scenario completion")
            {
                CpSimMsg::View(v) => app.cp_sim = Some(v),
                CpSimMsg::Margin(k, m) => app.cp_margins[k] = Some(m),
                CpSimMsg::Complete => break,
            }
        }
        assert_eq!(app.cp_sim.as_ref().unwrap().cp_us, 300);
        assert_eq!(app.cp_margins, vec![Some(100), Some(50), Some(30)]);
    }

    /// A path of forty steps, with a way around every third one that takes three less.
    fn path_with_ways_around() -> dag::DagBundle {
        let (mut weights, mut preds) = (Vec::new(), Vec::<Vec<u32>>::new());
        let (mut last, mut around) = (None, None);
        for step in 0..40i64 {
            let weight = 10 + step * 7 % 11;
            let before: Vec<u32> = last.into_iter().collect();
            weights.push(weight);
            preds.push(before.iter().copied().chain(around.take()).collect());
            last = Some(weights.len() as u32 - 1);
            if step % 3 == 1 {
                weights.push(weight - 3);
                preds.push(before);
                around = Some(weights.len() as u32 - 1);
            }
        }
        dag::bundle_of_nodes(&weights, &preds, &vec![false; weights.len()])
    }

    /// The Savings column takes no replay of the graph for each step of the path: on the
    /// largest builds those replays took a minute and more. The one replay is the caption's.
    #[test]
    fn the_savings_column_is_filled_without_a_replay_for_each_step() {
        let b = Arc::new(path_with_ways_around());
        assert_eq!(b.dag.cp_path.len(), 40);
        let mut w = b.dag.weight_us.clone();
        let by_replays: HashMap<usize, i64> = b
            .dag
            .cp_path
            .iter()
            .map(|&node| {
                let act = b.dag.act_of_node[node as usize] as usize;
                (act, sim::savings_at(&b.dag, &mut w, b.dag.cp, node, 0))
            })
            .collect();
        // a step with a way around it saves what the way around is shorter by
        assert_eq!(by_replays.values().filter(|&&saved| saved == 3).count(), 13);
        assert!(by_replays.values().any(|&saved| saved > 3));
        let caption = combined_top_savings(&b, &by_replays);
        assert!(caption.is_some());
        let replays = || sim::REPLAYS.with(std::cell::Cell::get);

        // in the window, for a graph as small as this one
        let (mut app, _source) = analysis_app();
        app.gstate = GState::Ready {
            g: Arc::new(GraphSummary {
                meta: Default::default(),
                n_rows: 53,
                n_edges: 65,
                n_joins: 0,
                chain: None,
            }),
            dag: Some(b.clone()),
            quality: Box::new(quality::Quality::assess(&app.tr, None, None)),
        };
        let before = replays();
        app.ensure_cp_savings();
        assert_eq!(replays() - before, 1, "the caption's replay and no other");
        assert!(app.cp_savings_rx.is_none());
        assert_eq!(app.cp_savings, by_replays);
        assert_eq!(app.cp_savings_combined, caption);

        // and as the worker of a larger graph sends them
        let (tx, rx) = mpsc::channel();
        let before = replays();
        send_step_savings(&b, &tx, &|| false);
        assert_eq!(replays() - before, 1, "the caption's replay and no other");
        drop(tx);
        let (mut steps, mut after_them) = (HashMap::new(), Vec::new());
        for message in rx {
            match message {
                CpSavingsMsg::One(act, saved) => {
                    assert!(after_them.is_empty(), "a step came after the caption");
                    steps.insert(act, saved);
                }
                CpSavingsMsg::Combined(sum, together) => after_them.push(Some((sum, together))),
                CpSavingsMsg::Complete => after_them.push(None),
            }
        }
        assert_eq!(steps, by_replays);
        assert_eq!(after_them, [caption, None]);

        // a worker that nobody waits for any more sends nothing
        let (tx, rx) = mpsc::channel();
        send_step_savings(&b, &tx, &|| true);
        drop(tx);
        assert!(rx.try_iter().next().is_none());
    }

    /// A build that is open stays open. Typing a path that does not
    /// exist used to swap the whole window for the error text, so a
    /// misremembered build id cost the analysis on screen and there was
    /// no way back to it.
    #[test]
    fn a_failed_open_keeps_the_build_that_was_already_on_screen() {
        match restore(Some(Box::new(one_bar_app(10))), "no such file".to_owned()) {
            State::Ready(r) => assert_eq!(r.open.err.as_deref(), Some("no such file")),
            _ => panic!("a failed Open discarded the build that was already open"),
        }
        // ...but the first load has nothing to keep, so it still gets
        // the full-window message
        assert!(matches!(
            restore(None, "no such file".to_owned()),
            State::Empty(Some(open::Notice::Failed(_)))
        ));
    }

    /// The opening view has to show the whole trace. Seeding `upp` from
    /// the window width rather than the plot width left the last gutter
    /// plus scrollbar of the span off the right edge — 4.4% of it, ten
    /// seconds on a large capture — before the user touched anything.
    #[test]
    fn the_opening_zoom_fits_the_plot_not_the_window() {
        let app = one_bar_app(232_911_256);
        let shown = app.upp * f64::from(canvas::DEFAULT_CANVAS_W);
        assert!(
            shown >= app.tr.span as f64,
            "opening view shows {shown} us of a {} us trace",
            app.tr.span
        );
        // and it does not overshoot so far that the trace floats in
        // whitespace: one plot width, to the point
        assert!(shown < app.tr.span as f64 * 1.001);
    }

    /// Vertical zoom is the counterpart of `zoom_at`: the lane under the
    /// cursor is the one that must not move.
    #[test]
    fn row_zoom_holds_the_lane_under_the_cursor() {
        let mut app = one_bar_app(1_000_000);
        app.row_h = 11.0;
        app.scroll = 110.0; // lane 10 at the top of the lane area
        app.zoom_rows_at(2.0, 0.0);
        assert_eq!(app.row_h, 22.0);
        assert_eq!(app.scroll, 220.0, "lane 10 is still the top lane");

        // a lane halfway down a 300 pt viewport stays halfway down
        app.row_h = 10.0;
        app.scroll = 100.0;
        let lane_at_py = (app.scroll + 150.0) / app.row_h;
        app.zoom_rows_at(1.5, 150.0);
        assert!(((app.scroll + 150.0) / app.row_h - lane_at_py).abs() < 1e-3);
    }

    #[test]
    fn row_zoom_cannot_collapse_or_run_away() {
        let mut app = one_bar_app(1_000_000);
        for _ in 0..50 {
            app.zoom_rows_at(0.5, 0.0);
        }
        assert_eq!(app.row_h, canvas::ROW_H_MIN);
        for _ in 0..50 {
            app.zoom_rows_at(2.0, 0.0);
        }
        assert_eq!(app.row_h, canvas::ROW_H_MAX);
        assert!(app.scroll.is_finite() && app.scroll >= 0.0);
    }

    /// Degenerate inputs (empty trace, zero/near-zero span) must never
    /// panic in the viewport math: `f64::clamp` aborts when the
    /// data-derived max falls below the fixed min (seen live with an
    /// empty trace).
    #[test]
    fn viewport_clamps_survive_degenerate_span() {
        let (path, _scratch) = crate::scratch_path("gui-degenerate.json");
        std::fs::write(
            &path,
            "[\n{\"ph\":\"M\",\"cat\":\"run\",\"name\":\"run_start\",\
             \"ts\":1000,\"pid\":1,\"args\":{\"run\":\"r1\"}},\n",
        )
        .unwrap();
        let tr = parse::parse(path.to_str().unwrap()).unwrap();
        let mut app = Ready::new(tr, None);
        app.clamp_view(1434.0, 800.0);
        app.zoom_at(2.0, 700.0);
        app.zoom_at(0.5, 700.0);
        app.clamp_view(1.0, 1.0);
        assert!(app.upp >= 0.05, "upp stays at or above the min bound");
    }

    /// Aaron's ask: the titlebar names the build, not the artifact. The
    /// path moves to the Build overview, so the fallback here is the
    /// only place it can still surface.
    #[test]
    fn titlebar_names_the_build_and_falls_back_to_the_path() {
        let (dir, _scratch) = crate::scratch_dir();
        let write = |stem: &str, args: &str| -> Trace {
            let path = dir.join(format!("retrace-title-{stem}.json"));
            std::fs::write(
                &path,
                format!(
                    "[\n{{\"ph\":\"M\",\"cat\":\"run\",\"name\":\"run_start\",                     \"ts\":1000,\"pid\":1,\"args\":{{\"run\":\"r1\",{args}}}}},\n"
                ),
            )
            .unwrap();
            parse::parse(path.to_str().unwrap()).unwrap()
        };

        // recorded outright by the ingester
        let tr = write("recorded", "\"targets\":[\"igios-no-extensions\"]");
        assert_eq!(
            build_label(&tr, None).as_deref(),
            Some("igios-no-extensions")
        );
        assert_eq!(
            title(Some(&capture_name(&tr, None))),
            "retrace \u{2014} r1 \u{2014} igios-no-extensions",
            "the title names the command by its ID, then by its targets"
        );

        // recovered from a pre-existing capture's argv
        let tr = write(
            "argv",
            "\"argv\":[\"buck2\",\"build\",\"--log-action-deps\",\"igios-no-extensions\"]",
        );
        assert_eq!(
            build_label(&tr, None).as_deref(),
            Some("igios-no-extensions")
        );

        // three or more targets elide; the overview keeps the full set
        let tr = write(
            "many",
            "\"targets\":[\"//a:a\",\"//b:b\",\"//c:c\",\"//d:d\"]",
        );
        assert_eq!(
            build_label(&tr, None).as_deref(),
            Some("//a:a, //b:b +2 more")
        );

        // nothing recoverable: the window still says which file it holds
        let tr = write("none", "\"argv\":[\"buck2\",\"build\"]");
        assert_eq!(build_label(&tr, None), None);
        assert_eq!(capture_name(&tr, None), format!("r1 \u{2014} {}", tr.path));
    }

    #[test]
    fn the_title_names_the_command_on_screen() {
        assert_eq!(title(None), "retrace", "a window with no command in it");
        assert_eq!(
            title(Some("the newest local command")),
            "retrace \u{2014} the newest local command",
            "while a command loads, the window is titled for what was asked for"
        );
        assert_eq!(
            title(Some("b3a1820a-d7e2-42e9-a266-b15533946c01 \u{2014} //a:a")),
            "retrace \u{2014} b3a1820a-d7e2-42e9-a266-b15533946c01 \u{2014} //a:a"
        );
    }

    /// A trace can hold several commands: the title names the one on screen.
    #[test]
    fn the_title_names_the_run_that_was_asked_for() {
        let (dir, _scratch) = crate::scratch_dir();
        let path = dir.join("retrace-title-runs.json");
        let run = |id: &str, target: &str| {
            format!(
                "{{\"ph\":\"M\",\"cat\":\"run\",\"name\":\"run_start\",\"ts\":1000,\"pid\":1,\
                 \"args\":{{\"run\":\"{id}\",\"targets\":[\"{target}\"]}}}},\n"
            )
        };
        std::fs::write(
            &path,
            format!("[\n{}{}", run("first", "//a:a"), run("second", "//b:b")),
        )
        .unwrap();
        let tr = parse::parse(path.to_str().unwrap()).unwrap();
        assert_eq!(capture_name(&tr, None), "first \u{2014} //a:a");
        assert_eq!(capture_name(&tr, Some("second")), "second \u{2014} //b:b");
        assert_eq!(
            capture_name(&tr, Some("no such run")),
            tr.path,
            "a run the trace does not have has no ID to show"
        );

        // A trace can know a run by its actions alone, with no record of the run itself.
        let path = dir.join("retrace-title-actions.json");
        std::fs::write(
            &path,
            "[\n{\"ph\":\"X\",\"cat\":\"recipe\",\"name\":\"a (rustc)\",\"ts\":1000,\"dur\":10,\
             \"pid\":1,\"tid\":0,\"args\":{\"run\":\"only-on-actions\"}},\n",
        )
        .unwrap();
        let tr = parse::parse(path.to_str().unwrap()).unwrap();
        assert!(tr.runs.is_empty(), "the trace has no record of a run");
        assert_eq!(
            capture_name(&tr, Some("only-on-actions")),
            format!("only-on-actions \u{2014} {}", tr.path)
        );
        assert_eq!(
            capture_name(&tr, None),
            format!("only-on-actions \u{2014} {}", tr.path),
            "the one run the actions name is the one on screen, chosen or not"
        );

        // A run whose record gives no ID has none to show.
        let path = dir.join("retrace-title-unnamed.json");
        std::fs::write(
            &path,
            "[\n{\"ph\":\"M\",\"cat\":\"run\",\"name\":\"run_start\",\"ts\":1000,\"pid\":1,\
             \"args\":{\"targets\":[\"//a:a\"]}},\n",
        )
        .unwrap();
        let tr = parse::parse(path.to_str().unwrap()).unwrap();
        assert_eq!(capture_name(&tr, None), "//a:a");
    }

    /// The frontier is both the button count and the list behind it, so
    /// a duplicated edge must count once and a join node must resolve to
    /// the action behind it.
    #[test]
    fn direct_frontier_dedups_and_resolves_joins() {
        let p = crate::testdata("smoke-trace.json");
        let tr = parse::parse(&p).unwrap();
        let g = crate::graph::load_graph(&crate::testdata("smoke-graph.jsonl")).unwrap();
        let (b, _) = crate::dag::build_full(&tr, &g, None).unwrap();
        let act = |n: usize| b.dag.act_of_node[n] as usize;
        let (y, z, w) = (act(0), act(1), act(2));
        assert_eq!(detail_ui::direct_neighbors(&b, z, true), vec![y]);
        // w's pred list carries y twice: direct, and through the tset row
        assert_eq!(detail_ui::direct_neighbors(&b, w, true), vec![y]);
        let mut want = vec![z, w];
        want.sort_unstable();
        // the exit node is a pure join: it contributes nothing of its own
        assert_eq!(detail_ui::direct_neighbors(&b, y, false), want);
    }

    /// Back unwinds the history rather than extending it, and one
    /// re-clicking the selected action is still one history entry.
    #[test]
    fn select_records_one_history_entry_per_navigation() {
        let p = crate::testdata("smoke-trace.json");
        let tr = parse::parse(&p).unwrap();
        let mut app = Ready::new(tr, None);
        app.select(0);
        app.select(1);
        app.select(1);
        assert_eq!(app.hist, vec![0]);
        app.go_back(1434.0, 800.0);
        assert_eq!(app.selected, Some(0));
        assert!(app.hist.is_empty());
        // and the Back jump itself is not a place to come back to
        app.select(0);
        assert!(app.hist.is_empty());
    }

    fn act_of(dur: i64) -> crate::types::Act {
        crate::types::Act {
            ts: 0,
            dur,
            lane: 0,
            color: 0,
            flags: 0,
            name: 0,
            off: 0,
            len: 0,
            seq: 0,
            dir: crate::types::NO_STR,
            why: crate::types::NO_STR,
            run: crate::types::NO_STR,
            cache_bytes: None,
        }
    }

    /// The walker's header total is only checked against `cp_us` by a
    /// `debug_assert!`, so a release build would show a wrong total in
    /// silence.
    #[test]
    fn the_walker_totals_the_simulated_weights_not_the_measured_ones() {
        let acts = [act_of(500), act_of(800), act_of(300)];
        let (list, w) = cp_walk_steps(None, &[0, 2], &acts);
        assert_eq!(list, vec![0, 2]);
        assert_eq!(w.iter().sum::<i64>(), 800);

        let sim = CpSimView {
            act: Some(1),
            label: "at 50%".to_owned(),
            base_cp_us: 1300,
            cp_us: 900,
            path: vec![0, 1],
            w_us: vec![500, 400],
        };
        let (list, w) = cp_walk_steps(Some(&sim), &[0, 2], &acts);
        assert_eq!(list, sim.path);
        assert_eq!(w.iter().sum::<i64>(), sim.cp_us);
        // the measured durations of those same steps do not
        assert_ne!(
            list.iter().map(|&i| acts[i].dur).sum::<i64>(),
            sim.cp_us,
            "the fixture has to make the two totals differ"
        );
    }

    /// The scenario rows address overrides by position, so removing one
    /// has to drop exactly that entry and leave the rest of the scenario
    /// standing.
    #[test]
    fn removing_one_override_leaves_the_rest_of_the_scenario() {
        let p = crate::testdata("smoke-trace.json");
        let tr = parse::parse(&p).unwrap();
        let mut app = Ready::new(tr, None);
        app.set_cp_override(0, 0, "removed".to_owned());
        app.set_cp_override(1, 50, "at 50%".to_owned());
        app.set_cp_override(2, 0, "removed".to_owned());
        app.remove_cp_override(1);
        let acts: Vec<usize> = app
            .cp_overrides
            .iter()
            .filter_map(|o| match o {
                CpOverride::Node { act, .. } => Some(*act),
                CpOverride::FreeAdmission => None,
            })
            .collect();
        assert_eq!(acts, vec![0, 2]);
        // the chips are built one frame and clicked the next, so an index
        // past the end is a no-op rather than a panic
        app.remove_cp_override(9);
        assert_eq!(app.cp_overrides.len(), 2);
    }

    /// Free admission is a config-level replay and the step overrides are
    /// per-action, so the two have to compose instead of replacing each
    /// other.
    #[test]
    fn free_admission_stacks_with_step_overrides_and_toggles_off() {
        let p = crate::testdata("smoke-trace.json");
        let tr = parse::parse(&p).unwrap();
        let mut app = Ready::new(tr, None);
        app.set_cp_override(0, 0, "removed".to_owned());
        app.toggle_cp_free_admission();
        assert_eq!(app.cp_overrides.len(), 2);
        assert!(app.cp_overrides.contains(&CpOverride::FreeAdmission));
        app.toggle_cp_free_admission();
        assert_eq!(app.cp_overrides.len(), 1);
        assert!(!app.cp_overrides.contains(&CpOverride::FreeAdmission));
    }

    /// Modules whose symbols never reach the screen: `graph.rs` spells
    /// JSON unescaping with `\u{fffd}` and `\u{000c}`, `ingest` writes
    /// files and terminal status lines only, `config` hands its
    /// complaints about a bad file to stderr before the window opens,
    /// `cli` prints to the terminal, `colors` and `looks` name colours and
    /// draw nothing, `picture` writes an image file, `offscreen` draws
    /// what the others put out and words nothing of its own for the window,
    /// `pair` reads files for the output modes that have no window,
    /// `conversion` reads and writes the file of a conversion and hands its
    /// refusals to its caller, and `loading` hands what it has to say to its
    /// caller, which is the command line.
    const NO_DRAWN_TEXT: &[&str] = &[
        "build_id",
        "cli",
        "colors",
        "config",
        "conversion",
        "graph",
        "ingest",
        "interrupt",
        "loading",
        "looks",
        "offscreen",
        "picture",
    ];

    /// Every source that produces text the window draws. A symbol is
    /// only ever a `\u{...}` escape or a literal in one of these, so
    /// scanning them catches an uncovered one the day it is written
    /// rather than the day someone looks at a screenshot.
    const SOURCES: &[(&str, &str)] = &[
        ("activity.rs", include_str!("activity.rs")),
        ("command_profile.rs", include_str!("command_profile.rs")),
        ("gui.rs", include_str!("gui.rs")),
        ("gui/cache_ui.rs", include_str!("gui/cache_ui.rs")),
        ("gui/canvas.rs", include_str!("gui/canvas.rs")),
        ("gui/cascade.rs", include_str!("gui/cascade.rs")),
        ("gui/command_ui.rs", include_str!("gui/command_ui.rs")),
        ("gui/detail_ui.rs", include_str!("gui/detail_ui.rs")),
        // what a program was refused is said in the strip, and what it last did
        ("drive.rs", include_str!("drive.rs")),
        ("gui/driver.rs", include_str!("gui/driver.rs")),
        ("gui/execution_ui.rs", include_str!("gui/execution_ui.rs")),
        ("gui/help_menu.rs", include_str!("gui/help_menu.rs")),
        ("gui/keys.rs", include_str!("gui/keys.rs")),
        ("gui/prefs_ui.rs", include_str!("gui/prefs_ui.rs")),
        ("prefs.rs", include_str!("prefs.rs")),
        ("report.rs", include_str!("report.rs")),
        ("gui/markdown.rs", include_str!("gui/markdown.rs")),
        // the Help menu's pages
        ("README.md", include_str!("../README.md")),
        ("docs/contract.md", include_str!("../docs/contract.md")),
        ("docs/execution.md", include_str!("../docs/execution.md")),
        (
            "docs/getting-started.md",
            include_str!("../docs/getting-started.md"),
        ),
        (
            "docs/integrations.md",
            include_str!("../docs/integrations.md"),
        ),
        ("docs/driving.md", include_str!("../docs/driving.md")),
        ("docs/stages.md", include_str!("../docs/stages.md")),
        ("gui/reported_path.rs", include_str!("gui/reported_path.rs")),
        ("gui/rerun_ui.rs", include_str!("gui/rerun_ui.rs")),
        ("rerun.rs", include_str!("rerun.rs")),
        ("gui/open.rs", include_str!("gui/open.rs")),
        // why a record of commands gave no answer is said in the list
        ("remote.rs", include_str!("remote.rs")),
        ("gui/panels.rs", include_str!("gui/panels.rs")),
        ("gui/stagebar.rs", include_str!("gui/stagebar.rs")),
        ("gui/widgets.rs", include_str!("gui/widgets.rs")),
        ("analyses.rs", include_str!("analyses.rs")),
        ("blast.rs", include_str!("blast.rs")),
        ("command_line.rs", include_str!("command_line.rs")),
        ("dag.rs", include_str!("dag.rs")),
        ("detail.rs", include_str!("detail.rs")),
        ("execution.rs", include_str!("execution.rs")),
        ("execution_fetch.rs", include_str!("execution_fetch.rs")),
        ("export.rs", include_str!("export.rs")),
        ("findings.rs", include_str!("findings.rs")),
        ("humanize.rs", include_str!("humanize.rs")),
        ("lanes.rs", include_str!("lanes.rs")),
        ("parse.rs", include_str!("parse.rs")),
        ("quality.rs", include_str!("quality.rs")),
        ("sim.rs", include_str!("sim.rs")),
        ("transfer.rs", include_str!("transfer.rs")),
        ("types.rs", include_str!("types.rs")),
        ("upload.rs", include_str!("upload.rs")),
        // CLASS_NAMES feeds the menu-bar legend; health warnings are
        // drawn in the banner and the Capture health panel
        ("types.rs", include_str!("types.rs")),
        ("parse.rs", include_str!("parse.rs")),
    ];

    fn symbols() -> Vec<(&'static str, char)> {
        let mut out = Vec::new();
        for (file, src) in SOURCES {
            for line in src.lines() {
                if line.trim_start().starts_with("//") {
                    continue;
                }
                let bytes = line.as_bytes();
                let mut i = 0;
                while i < bytes.len() {
                    // the escape opener is ASCII, so `i + 3` is a char
                    // boundary and the hex slice below cannot split one
                    if bytes[i..].starts_with(br"\u{") {
                        if let Some(end) = line[i + 3..].find('}') {
                            if let Some(c) = u32::from_str_radix(&line[i + 3..i + 3 + end], 16)
                                .ok()
                                .and_then(char::from_u32)
                            {
                                out.push((*file, c));
                            }
                            i += 3 + end + 1;
                            continue;
                        }
                    }
                    i += 1;
                }
                out.extend(line.chars().filter(|c| !c.is_ascii()).map(|c| (*file, c)));
            }
        }
        out
    }

    /// `SOURCES` is written by hand, so a module added without an entry
    /// would never be scanned and the guard below would quietly stop
    /// covering it. Both crate roots declare their modules and both are
    /// already included, so the list can check itself.
    #[test]
    fn the_scan_list_covers_every_module() {
        let scanned: Vec<&str> = SOURCES
            .iter()
            .map(|(f, _)| f.rsplit('/').next().unwrap().trim_end_matches(".rs"))
            .collect();
        let missing: Vec<&str> = [include_str!("lib.rs"), include_str!("gui.rs")]
            .iter()
            .flat_map(|src| src.lines())
            .filter_map(|l| l.strip_prefix("pub mod ")?.strip_suffix(';'))
            .filter(|m| !NO_DRAWN_TEXT.contains(m) && !scanned.contains(m))
            .collect();
        assert!(
            missing.is_empty(),
            "these modules are never scanned for uncovered glyphs; add them to \
             SOURCES, or to NO_DRAWN_TEXT with the reason: {missing:?}"
        );
    }

    #[test]
    fn every_symbol_the_ui_draws_has_a_glyph() {
        let syms = symbols();
        assert!(syms.len() > 8, "the source scan found nothing to check");

        let ctx = egui::Context::default();
        super::set_up(&ctx);
        // fonts do not exist until a pass has run; the pass's texture
        // deltas must be consumed before drop (epaint asserts on it)
        let mut out = ctx.run_ui(egui::RawInput::default(), |_| {});
        out.textures_delta.clear();

        // Monospace carries the same four faces in a different order,
        // so the proportional family answers for both.
        let id = egui::FontId::proportional(12.0);
        let mut missing: Vec<String> = ctx.fonts_mut(|f| {
            syms.iter()
                .filter(|(_, c)| !f.has_glyph(&id, *c))
                .map(|(file, c)| format!("{file}: U+{:04X} {c}", *c as u32))
                .collect()
        });
        missing.sort();
        missing.dedup();
        assert!(
            missing.is_empty(),
            "no bundled font covers these, so egui draws its replacement square instead:\n  {}",
            missing.join("\n  ")
        );
    }
}
