/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! A bounded, streamed experiment; no DAG traversal runs on the UI thread.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::mpsc;

use egui::scroll_area::ScrollAreaOutput;
use egui_extras::Column;
use egui_extras::TableBuilder;
use egui_extras::TableRow;

use super::CpOverride;
use super::GState;
use super::Ready;
use super::widgets;
use crate::dag;
use crate::sim;
use crate::types::Trace;

pub const TITLE: &str = "Greedy CP cascade";

/// How many removals the window asks for until it is told otherwise. Steps that ran side by
/// side come off the path one removal at a time, so this is more than the command line
/// makes unasked: the rows come in as they are made, and Cancel keeps those that are there.
const WINDOW_REMOVALS: usize = 100;

// more than the command line makes unasked, and no more than can be made
const _: () = assert!(
    sim::DEFAULT_CASCADE_STEPS < WINDOW_REMOVALS && WINDOW_REMOVALS <= sim::MAX_CASCADE_STEPS
);

/// A run of removals is folded into one row for as long as it saves less than this share of
/// the path that the experiment started from: one part in this many.
const FOLD_UNDER_ONE_IN: i64 = 100;

/// The shortest run that is folded. A shorter one takes few more rows unfolded, and those
/// rows name its actions.
const SHORTEST_RUN: usize = 3;

const FOLDS: &str = "A run of three or more removals in a row that save under 1% of the \
    starting path between them is one row. Steps that ran side by side take one line that way, \
    and no row hides 1% or more. The arrow of such a row lists its removals. Rows are folded \
    in the order of the experiment only.";

/// How many names the box over a folded run lists before it says how many more there are.
const NAMES_LISTED: usize = 12;

/// How far the removals of a run are set in where they are listed under it: past the run's
/// arrow, to under the run's own numbers.
const SET_IN: f32 = 30.0;

/// The least room the table takes, however small the window.
const SHORTEST_TABLE: f32 = 120.0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum CascadeColumn {
    #[default]
    Step,
    Action,
    Entered,
    Exited,
    Duration,
    CpAfter,
    Marginal,
    Cumulative,
    Total,
}

const COLUMNS: [(CascadeColumn, &str); 9] = [
    (CascadeColumn::Step, "Step"),
    (CascadeColumn::Action, "Chosen action"),
    (CascadeColumn::Entered, "Entered CP"),
    (CascadeColumn::Exited, "Left CP"),
    (CascadeColumn::Duration, "Removed duration"),
    (CascadeColumn::CpAfter, "CP after"),
    (CascadeColumn::Marginal, "Marginal saving"),
    (CascadeColumn::Cumulative, "Saving from start"),
    (CascadeColumn::Total, "Total modeled CP savings"),
];

const PATH_CHANGES: &str = "Distinct actions entering or leaving the selected representative \
    critical path after this removal, compared with the preceding step. This is not the union \
    of all equally critical paths and does not mean work was created or deleted. A zero-duration \
    action can remain on the path because its dependencies still exist.";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct CascadeSort {
    column: CascadeColumn,
    descending: bool,
}

impl CascadeSort {
    fn select(&mut self, column: CascadeColumn) {
        self.descending = if self.column == column {
            !self.descending
        } else {
            !matches!(column, CascadeColumn::Step | CascadeColumn::Action)
        };
        self.column = column;
    }

    /// Sorting is a view over the report; prefix application always reads the
    /// untouched experiment-order steps. Equal keys retain original step order.
    fn row_order<'a>(
        self,
        steps: &[sim::CascadeStep],
        name_of: impl Fn(u32) -> &'a str,
    ) -> Vec<usize> {
        let mut order: Vec<usize> = (0..steps.len()).collect();
        order.sort_by(|&a, &b| {
            let (left, right) = (&steps[a], &steps[b]);
            let comparison = match self.column {
                CascadeColumn::Step => left.index.cmp(&right.index),
                CascadeColumn::Action => name_of(left.act).cmp(name_of(right.act)),
                CascadeColumn::Entered => left.entered_actions.cmp(&right.entered_actions),
                CascadeColumn::Exited => left.exited_actions.cmp(&right.exited_actions),
                CascadeColumn::Duration => left.duration_us.cmp(&right.duration_us),
                CascadeColumn::CpAfter => left.cp_after_us.cmp(&right.cp_after_us),
                CascadeColumn::Marginal => left.marginal_saved_us.cmp(&right.marginal_saved_us),
                CascadeColumn::Cumulative => {
                    left.cumulative_saved_us.cmp(&right.cumulative_saved_us)
                }
                CascadeColumn::Total => left.total_saved_us.cmp(&right.total_saved_us),
            };
            let comparison = if self.descending {
                comparison.reverse()
            } else {
                comparison
            };
            comparison.then_with(|| left.index.cmp(&right.index))
        });
        order
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Status {
    #[default]
    Idle,
    Running,
    Canceling,
    Complete,
    Canceled,
    Invalidated,
    Failed(String),
}

enum Message {
    Baseline { measured: i64, start: i64 },
    Step(sim::CascadeStep),
    Finished(Result<Option<&'static str>, String>),
}

struct Worker {
    rx: mpsc::Receiver<Message>,
    cancel: Arc<AtomicBool>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        // Never join on the UI thread. The worker releases its Arc<DagBundle>
        // and scratch at its next cooperative check, even when Ready is dropped.
        self.cancel.store(true, Ordering::Relaxed);
    }
}

pub struct CascadeState {
    pub limit: usize,
    /// Whether a run of removals that saves little is one row.
    pub fold: bool,
    /// The folded runs whose removals are listed under them, each by the number of its
    /// first removal.
    opened: BTreeSet<usize>,
    pub measured_cp_us: Option<i64>,
    pub start_cp_us: Option<i64>,
    pub steps: Vec<sim::CascadeStep>,
    pub prefix: usize,
    pub status: Status,
    pub source_overrides: Vec<CpOverride>,
    stop_reason: Option<&'static str>,
    sort: CascadeSort,
    worker: Option<Worker>,
    valid: bool,
}

impl Default for CascadeState {
    fn default() -> Self {
        Self {
            limit: WINDOW_REMOVALS,
            fold: true,
            opened: BTreeSet::new(),
            measured_cp_us: None,
            start_cp_us: None,
            steps: Vec::new(),
            prefix: 0,
            status: Status::Idle,
            source_overrides: Vec::new(),
            stop_reason: None,
            sort: CascadeSort::default(),
            worker: None,
            valid: true,
        }
    }
}

impl CascadeState {
    pub fn is_running(&self) -> bool {
        self.worker.is_some()
    }

    pub fn cancel(&mut self) {
        if let Some(worker) = &self.worker {
            worker.cancel.store(true, Ordering::Relaxed);
            if self.valid {
                self.status = Status::Canceling;
            }
        }
    }

    /// Keep the old receiver only until its worker finishes. Its messages are
    /// ignored, and another worker cannot start in parallel with its scratch.
    pub fn invalidate(&mut self) {
        self.cancel();
        if self.start_cp_us.is_some() || self.is_running() {
            self.status = Status::Invalidated;
        }
        self.valid = false;
        self.measured_cp_us = None;
        self.start_cp_us = None;
        self.steps.clear();
        self.opened.clear();
        self.prefix = 0;
        self.stop_reason = None;
    }

    /// The rows of the table, top to bottom. Runs are folded only in the order of the
    /// experiment, whichever way up: in another order the removals of a run are apart.
    fn shown<'a>(&self, name_of: impl Fn(u32) -> &'a str) -> Vec<Shown> {
        match self.start_cp_us {
            Some(start) if self.fold && self.sort.column == CascadeColumn::Step => folded(
                &self.steps,
                fold_under(start),
                &self.opened,
                self.sort.descending,
            ),
            _ => self
                .sort
                .row_order(&self.steps, name_of)
                .into_iter()
                .map(|at| Shown::Removal { at, in_run: false })
                .collect(),
        }
    }

    pub fn poll(&mut self) {
        loop {
            let Some(worker) = &self.worker else {
                return;
            };
            let message = worker.rx.try_recv();
            match message {
                Ok(Message::Baseline { measured, start }) if self.valid => {
                    self.measured_cp_us = Some(measured);
                    self.start_cp_us = Some(start);
                }
                Ok(Message::Step(step)) if self.valid => {
                    // The core is capped too; never retain an unbounded stream.
                    if self.steps.len() < sim::MAX_CASCADE_STEPS {
                        let follow = self.prefix == self.steps.len();
                        self.steps.push(step);
                        if follow {
                            self.prefix = self.steps.len();
                        }
                    }
                }
                Ok(Message::Finished(outcome)) => {
                    self.worker = None;
                    if self.valid {
                        self.status = match outcome {
                            Ok(Some(reason)) => {
                                self.stop_reason = Some(reason);
                                Status::Complete
                            }
                            Ok(None) => Status::Canceled,
                            Err(error) => Status::Failed(error),
                        };
                    }
                    return;
                }
                Ok(_) => {} // stale scenario's compact results
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.worker = None;
                    if self.valid {
                        self.status = Status::Failed(
                            "Cascade worker stopped unexpectedly; see stderr".to_owned(),
                        );
                    }
                    return;
                }
            }
        }
    }
}

/// Same composition as the manual scenario: admission-free base first,
/// absolute per-action edits last. No replay and no per-override marginals.
fn weights(
    b: &dag::DagBundle,
    admission: Option<&super::AdmissionWeights>,
    overrides: &[CpOverride],
    canceled: &impl Fn() -> bool,
) -> anyhow::Result<Option<Vec<i64>>> {
    if canceled() {
        return Ok(None);
    }
    let base = if overrides.contains(&CpOverride::FreeAdmission) {
        let Some(admission) = admission.filter(|a| a.n_recorded > 0) else {
            anyhow::bail!(
                "Execution-admission timing was not recorded; this scenario is unavailable."
            );
        };
        admission.weights.clone()
    } else {
        b.dag.weight_us.clone()
    };
    let edits: Vec<(usize, i64)> = overrides
        .iter()
        .filter_map(|o| match o {
            CpOverride::Node { act, w_us, .. } => Some((*act, *w_us)),
            CpOverride::FreeAdmission => None,
        })
        .collect();
    if edits.iter().any(|&(_, w)| w < 0) {
        anyhow::bail!("Scenario durations must be non-negative.");
    }
    Ok(sim::stack_overrides_cancellable(b, base, &edits, "cascade start", canceled).map(|s| s.w))
}

fn run(
    b: &dag::DagBundle,
    admission: Option<&super::AdmissionWeights>,
    overrides: &[CpOverride],
    limit: usize,
    cancel: &AtomicBool,
    tx: &mpsc::Sender<Message>,
) -> anyhow::Result<Option<&'static str>> {
    let canceled = || cancel.load(Ordering::Relaxed);
    let Some(w) = weights(b, admission, overrides, &canceled)? else {
        return Ok(None);
    };
    let Some(mut cascade) = sim::GreedyCascade::new_with_cancel(&b.dag, w, limit, canceled) else {
        return Ok(None);
    };
    if tx
        .send(Message::Baseline {
            measured: cascade.base_cp_us(),
            start: cascade.start_cp_us(),
        })
        .is_err()
    {
        return Ok(None);
    }
    let mut completed = 0;
    while let Some(step) = cascade.next_with_cancel(canceled) {
        if canceled() || tx.send(Message::Step(step)).is_err() {
            return Ok(None);
        }
        completed += 1;
    }
    Ok(
        (!canceled()).then_some(if cascade.cp_us() == 0 || completed < limit {
            "no positive-duration action remains on the representative critical path"
        } else {
            "reached the requested removal limit"
        }),
    )
}

/// Construct all prefix edits in one batch. Repeated actions replace rather
/// than duplicate manual rows, exactly as set_cp_override does.
fn prefix_overrides(
    source: &[CpOverride],
    steps: &[sim::CascadeStep],
    prefix: usize,
) -> Vec<CpOverride> {
    let mut overrides = source.to_vec();
    for step in steps.iter().take(prefix.min(sim::MAX_CASCADE_STEPS)) {
        let act = step.act as usize;
        let new = CpOverride::Node {
            act,
            w_us: 0,
            label: "removed by cascade".to_owned(),
        };
        match overrides
            .iter_mut()
            .find(|o| matches!(o, CpOverride::Node { act: a, .. } if *a == act))
        {
            Some(old) => *old = new,
            None => overrides.push(new),
        }
    }
    overrides
}

impl Ready {
    pub fn start_cp_cascade(&mut self) {
        if self.cascade.is_running() {
            return;
        }
        let GState::Ready { dag: Some(b), .. } = &self.gstate else {
            return;
        };
        let b = b.clone();
        let source = self.cp_overrides.clone();
        let admission = self.an.as_ref().and_then(|an| an.admission.clone());
        if source.contains(&CpOverride::FreeAdmission) && admission.is_none() {
            self.ensure_analysis();
            self.cascade.status = Status::Failed(
                "Loading admission measurements; run the experiment when analysis is ready.".into(),
            );
            return;
        }
        let limit = self.cascade.limit.clamp(1, sim::MAX_CASCADE_STEPS);
        let cancel = Arc::new(AtomicBool::new(false));
        let canceled = cancel.clone();
        let (tx, rx) = mpsc::channel();
        self.cascade = CascadeState {
            limit,
            source_overrides: source.clone(),
            status: Status::Running,
            sort: self.cascade.sort,
            fold: self.cascade.fold,
            worker: Some(Worker { rx, cancel }),
            ..CascadeState::default()
        };
        let started = std::thread::Builder::new()
            .name("retrace-cascade".into())
            .spawn(move || {
                let result = run(&b, admission.as_deref(), &source, limit, &canceled, &tx);
                // Release graph/trace references before permitting another experiment.
                drop(b);
                drop(tx.send(Message::Finished(
                    result.map_err(|error| format!("{error:#}")),
                )));
            });
        if let Err(e) = started {
            self.cascade.worker = None;
            self.cascade.status = Status::Failed(format!("cannot start cascade worker: {e}"));
        }
    }

    pub fn apply_cp_cascade_prefix(&mut self, prefix: usize) -> bool {
        if self.cascade.is_running()
            || !self.cascade.valid
            || self.cp_overrides != self.cascade.source_overrides
            || prefix == 0
            || prefix > self.cascade.steps.len()
        {
            return false;
        }
        self.cp_overrides = prefix_overrides(&self.cp_overrides, &self.cascade.steps, prefix);
        // One respawn, not N O(V+E) worker launches. This also invalidates the
        // experiment, so another click cannot apply a prefix from a stale base.
        self.respawn_cp_sim();
        self.panels.cp = true;
        true
    }
}

pub fn show(app: &mut Ready, ctx: &egui::Context) {
    let mut open = app.panels.cascade;
    widgets::popup(
        ctx,
        app.native_popups,
        TITLE,
        TITLE,
        &mut open,
        // every column of the table, and under the headings some twenty rows
        [1160.0, 640.0],
        |ui| {
            contents(app, ui);
        },
    );
    app.panels.cascade = open;
    if !open {
        app.cascade.cancel();
    }
}

fn action_name(tr: &Trace, act: u32) -> &str {
    tr.acts
        .get(act as usize)
        .and_then(|act| tr.names.get(act.name as usize))
        .map(String::as_str)
        .unwrap_or("Action unavailable")
}

/// A row of the table.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Shown {
    /// One removal, by its place in the steps. `in_run` is whether it is listed under the run
    /// that it is folded into.
    Removal { at: usize, in_run: bool },
    /// A run of removals as one row, by their places in the steps.
    Run(Range<usize>),
}

/// What a removal has to save to have a row of its own in any case, in an experiment that
/// started from a path of `start_cp_us`.
fn fold_under(start_cp_us: i64) -> i64 {
    (start_cp_us / FOLD_UNDER_ONE_IN).max(1)
}

/// The runs of `steps` that are folded into one row each, as places in `steps`: a run is
/// [`SHORTEST_RUN`] or more removals in a row that save less than `under` between them. So a
/// folded row hides less than `under` of saving, however many removals it holds, and a
/// string of steps that each save a little is not folded away. A run is as long as it can
/// be from where it starts, and one is looked for from every removal that is in none: no
/// [`SHORTEST_RUN`] removals in a row that save less than `under` are left with a row each.
fn runs(steps: &[sim::CascadeStep], under: i64) -> Vec<Range<usize>> {
    let mut runs = Vec::new();
    let mut at = 0;
    while at < steps.len() {
        let mut saved = 0;
        let run = steps[at..]
            .iter()
            .take_while(|step| {
                saved += step.marginal_saved_us;
                saved < under
            })
            .count();
        if run >= SHORTEST_RUN {
            runs.push(at..at + run);
            at += run;
        } else {
            at += 1;
        }
    }
    runs
}

/// The rows of the table in the order of the experiment, with each of the [`runs`] as one
/// row. A run that is in `opened`, by the number of its first removal, has its removals
/// listed under it. `descending` has the last removal first.
fn folded(
    steps: &[sim::CascadeStep],
    under: i64,
    opened: &BTreeSet<usize>,
    descending: bool,
) -> Vec<Shown> {
    let alone = |at| vec![Shown::Removal { at, in_run: false }];
    // each row with what is listed under it
    let mut rows: Vec<Vec<Shown>> = Vec::new();
    let mut at = 0;
    for run in runs(steps, under) {
        rows.extend((at..run.start).map(alone));
        at = run.end;
        let listed = opened.contains(&steps[run.start].index);
        let under_it = run
            .clone()
            .filter(|_| listed)
            .map(|at| Shown::Removal { at, in_run: true });
        rows.push(
            std::iter::once(Shown::Run(run.clone()))
                .chain(under_it)
                .collect(),
        );
    }
    rows.extend((at..steps.len()).map(alone));
    if descending {
        rows.reverse();
        for row in &mut rows {
            row[1..].reverse();
        }
    }
    rows.concat()
}

/// The kind of step that an action's name says it is: the first word in its brackets, as
/// `cxx_compile` in `lib (cxx_compile a.cpp)`.
fn kind_of(name: &str) -> Option<&str> {
    let (_, in_brackets) = name.split_once(" (")?;
    in_brackets
        .split([' ', ')'])
        .next()
        .filter(|kind| !kind.is_empty())
}

/// What the row of a folded run says in place of an action: how many removals it holds, and
/// of which kinds, the two commonest by name.
fn run_summary<'a>(names: impl Iterator<Item = &'a str>) -> String {
    let mut kinds: BTreeMap<&str, usize> = BTreeMap::new();
    for name in names {
        *kinds.entry(kind_of(name).unwrap_or("other")).or_default() += 1;
    }
    let removals: usize = kinds.values().sum();
    let mut kinds: Vec<(&str, usize)> = kinds.into_iter().collect();
    kinds.sort_by_key(|&(kind, removals)| (Reverse(removals), kind));
    if let [(kind, _)] = kinds.as_slice() {
        return format!("{removals} removals, all {kind}");
    }
    let named: Vec<String> = kinds
        .iter()
        .take(2)
        .map(|(kind, removals)| format!("{removals} {kind}"))
        .collect();
    let rest: usize = kinds.iter().skip(2).map(|(_, removals)| removals).sum();
    let rest = if rest > 0 {
        format!(", {rest} more")
    } else {
        String::new()
    };
    format!("{removals} removals: {}{rest}", named.join(", "))
}

/// The names of a folded run's actions for the box over its row, one to a line: the first
/// [`NAMES_LISTED`] of them, and how many more there are.
fn run_names<'a>(names: impl ExactSizeIterator<Item = &'a str>) -> String {
    let more = names.len().saturating_sub(NAMES_LISTED);
    let more = (more > 0).then(|| format!("and {more} more: the row's arrow lists them all"));
    names
        .take(NAMES_LISTED)
        .map(str::to_owned)
        .chain(more)
        .collect::<Vec<_>>()
        .join("\n")
}

fn seconds(us: i64) -> String {
    format!("{:.3}s", us as f64 / 1e6)
}

/// Draws the heading of `column`: a click puts the rows in the column's order, and another
/// click turns that order round.
fn heading(ui: &mut egui::Ui, column: CascadeColumn, title: &str, sort: &mut CascadeSort) {
    let arrow = if column == sort.column {
        if sort.descending {
            " \u{25be}"
        } else {
            " \u{25b4}"
        }
    } else {
        ""
    };
    let help = match column {
        CascadeColumn::Step => {
            "Original experiment order. Select a step to apply all removals through it, regardless of display sorting. Runs are folded in this order only."
        }
        CascadeColumn::Entered | CascadeColumn::Exited => PATH_CHANGES,
        CascadeColumn::Duration => {
            "Duration removed in this scenario, after any starting overrides; not necessarily the original recorded duration."
        }
        CascadeColumn::Marginal => {
            "Additional dependency-model saving from this step, conditional on every preceding removal. This is not an independent saving or a wall-time prediction."
        }
        _ => "Sorting changes only the display, not the experiment or the removals applied.",
    };
    let title = egui::RichText::new(format!("{title}{arrow}")).strong();
    if ui
        .add(egui::Label::new(title).sense(egui::Sense::click()))
        .on_hover_text(format!("Click to sort; click again to reverse.\n{help}"))
        .clicked()
    {
        sort.select(column);
    }
}

/// The table of removals. Its headings stay where they are and its rows scroll under them,
/// and only the rows that are in view are drawn, so a thousand removals cost no more to
/// show than twenty.
struct StepTable<'a> {
    tr: &'a Trace,
    steps: &'a [sim::CascadeStep],
    shown: &'a [Shown],
    /// The most room the table takes, headings and all.
    height: f32,
    sort: &'a mut CascadeSort,
    prefix: &'a mut usize,
    opened: &'a mut BTreeSet<usize>,
    navigate: &'a mut Option<usize>,
}

impl StepTable<'_> {
    /// Draws the table. What comes back is the room it has across, and in that the room its
    /// rows have.
    fn show(mut self, ui: &mut egui::Ui) -> ScrollAreaOutput<ScrollAreaOutput<()>> {
        let shown = self.shown;
        egui::ScrollArea::horizontal()
            .id_salt("cascade_steps_scroll")
            .auto_shrink([false, true])
            .max_width(ui.available_width())
            .show(ui, |ui| {
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                let heading_height = ui.text_style_height(&egui::TextStyle::Body) + 4.0;
                let row_height = ui.spacing().interact_size.y;
                // under the headings there is a gap, and under the rows the bar that scrolls
                // the table across
                let rows_height = self.height
                    - heading_height
                    - ui.spacing().item_spacing.y
                    - ui.spacing().scroll.allocated_width();
                TableBuilder::new(ui)
                    .id_salt("cascade_steps")
                    .striped(true)
                    .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
                    .min_scrolled_height(0.0)
                    .max_scroll_height(rows_height.max(row_height))
                    .auto_shrink([true, true])
                    // a folded run's numbers, and those of the removals set in under it
                    .column(Column::auto().at_least(84.0))
                    // the names are cut at one length, so that the column keeps its width
                    .column(Column::auto().at_least(300.0))
                    .columns(Column::auto().at_least(64.0), COLUMNS.len() - 2)
                    .header(heading_height, |mut headings| {
                        for (column, title) in COLUMNS {
                            headings.col(|ui| heading(ui, column, title, self.sort));
                        }
                    })
                    .body(|body| {
                        body.rows(row_height, shown.len(), |mut row| {
                            match &shown[row.index()] {
                                Shown::Removal { at, in_run } => {
                                    self.removal(&mut row, *at, *in_run);
                                }
                                Shown::Run(run) => self.run(&mut row, run.clone()),
                            }
                        });
                    })
            })
    }

    /// Draws the row of the removal at `at` in the steps.
    fn removal(&mut self, row: &mut TableRow<'_, '_>, at: usize, in_run: bool) {
        let (tr, steps) = (self.tr, self.steps);
        let step = &steps[at];
        row.col(|ui| {
            if in_run {
                ui.add_space(SET_IN);
            }
            if ui
                .selectable_label(*self.prefix == step.index, step.index.to_string())
                .on_hover_text(format!(
                    "Select removals 1 through {} in experiment order",
                    step.index
                ))
                .clicked()
            {
                *self.prefix = step.index;
            }
        });
        row.col(|ui| {
            if tr.acts.get(step.act as usize).is_none() {
                ui.label("Action unavailable");
                return;
            }
            let name = action_name(tr, step.act);
            let short: String = name.chars().take(42).collect();
            let short = if short.len() < name.len() {
                format!("{short}…")
            } else {
                short
            };
            if ui.link(short).on_hover_text(name).clicked() {
                *self.navigate = Some(step.act as usize);
            }
        });
        let path_help = format!(
            "{PATH_CHANGES}\nPath {} after this removal; CP before: {:.3}s.",
            if step.path_changed {
                "changed"
            } else {
                "unchanged"
            },
            step.cp_before_us as f64 / 1e6,
        );
        row.col(|ui| {
            ui.monospace(format!("+{}", step.entered_actions))
                .on_hover_text(&path_help);
        });
        row.col(|ui| {
            ui.monospace(format!("-{}", step.exited_actions))
                .on_hover_text(&path_help);
        });
        for duration in [
            step.duration_us,
            step.cp_after_us,
            step.marginal_saved_us,
            step.cumulative_saved_us,
            step.total_saved_us,
        ] {
            row.col(|ui| {
                ui.monospace(seconds(duration));
            });
        }
    }

    /// Draws the one row of the removals at `run` in the steps.
    fn run(&mut self, row: &mut TableRow<'_, '_>, run: Range<usize>) {
        let (tr, steps) = (self.tr, &self.steps[run]);
        let (first, last) = (&steps[0], &steps[steps.len() - 1]);
        row.col(|ui| {
            let (arrow, does) = if self.opened.contains(&first.index) {
                ("\u{25be}", "Fold these removals into one row")
            } else {
                ("\u{25b8}", "List these removals")
            };
            let does = format!("{does}: {} to {}", first.index, last.index);
            let arrow = ui.small_button(arrow).on_hover_text(&does);
            arrow.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, &does));
            if arrow.clicked() && !self.opened.remove(&first.index) {
                self.opened.insert(first.index);
            }
            if ui
                .selectable_label(
                    *self.prefix == last.index,
                    format!("{} to {}", first.index, last.index),
                )
                .on_hover_text(format!(
                    "Select removals 1 through {} in experiment order",
                    last.index
                ))
                .clicked()
            {
                *self.prefix = last.index;
            }
        });
        row.col(|ui| {
            let names = || steps.iter().map(|step| action_name(tr, step.act));
            ui.label(run_summary(names()))
                .on_hover_text(run_names(names()));
        });
        // What entered and left the path is known for each removal, against the one before
        // it, and those do not add up to what the run changed.
        for _ in 0..2 {
            row.col(|ui| {
                ui.monospace("\u{2014}").on_hover_text(
                    "Known for each removal of the run, against the removal before it: the \
                     row's arrow lists them.",
                );
            });
        }
        let longest = steps.iter().map(|step| step.duration_us).max().unwrap_or(0);
        row.col(|ui| {
            ui.monospace(format!("up to {}", seconds(longest)))
                .on_hover_text(
                    "The longest of the durations that the removals of this run took out. They \
                     are not added up: steps that ran side by side hold the path up together, \
                     and it gets shorter by one such duration, not by their sum.",
                );
        });
        row.col(|ui| {
            ui.monospace(seconds(last.cp_after_us));
        });
        row.col(|ui| {
            ui.monospace(seconds(first.cp_before_us - last.cp_after_us))
                .on_hover_text(
                    "What the removals of this run save between them: the path before the first \
                     of them, less the path after the last.",
                );
        });
        for saved in [last.cumulative_saved_us, last.total_saved_us] {
            row.col(|ui| {
                ui.monospace(seconds(saved));
            });
        }
    }
}

/// Separate from popup plumbing so snapshot tests can draw deterministic rows.
pub fn contents(app: &mut Ready, ui: &mut egui::Ui) {
    let have_dag = matches!(&app.gstate, GState::Ready { dag: Some(_), .. });
    let running = app.cascade.is_running();
    let mut start = false;
    let mut cancel = false;
    let mut apply = false;
    let mut navigate = None;
    ui.label("Recompute the critical path after every removal, then choose its longest remaining action.");
    ui.weak("Remove means zero duration for that action, not a cache hit with lookup cost. This changes no build or source files.");
    ui.weak("Keeps other recorded durations and dependencies fixed; assumes unlimited resources. Not a build-duration forecast or a globally optimal selection.");
    if let GState::Ready { quality, .. } = &app.gstate {
        if !quality.graph_complete() {
            ui.label("Graph completeness is unverified or incomplete; this experiment uses only recorded dependencies.");
        }
    }
    ui.horizontal(|ui| {
        ui.label("Maximum removals");
        ui.add_enabled(
            !running,
            egui::DragValue::new(&mut app.cascade.limit).range(1..=sim::MAX_CASCADE_STEPS),
        );
        start = ui
            .add_enabled(have_dag && !running, egui::Button::new("Run experiment"))
            .clicked();
        cancel = ui
            .add_enabled(running, egui::Button::new("Cancel"))
            .clicked();
        if running {
            ui.spinner();
        }
        ui.checkbox(&mut app.cascade.fold, "Fold runs that save little")
            .on_hover_text(FOLDS);
    });
    ui.label(format!(
        "Starting from {} current override(s)",
        app.cp_overrides.len()
    ));
    let status = match &app.cascade.status {
        Status::Idle => "Ready; the current manual scenario remains unchanged".to_owned(),
        Status::Running => format!(
            "Replaying: {} completed removal(s)",
            app.cascade.steps.len()
        ),
        Status::Canceling => "Canceling; waiting for the worker to release its scratch".to_owned(),
        Status::Complete => format!(
            "Finished: {} removal(s); {}",
            app.cascade.steps.len(),
            app.cascade.stop_reason.unwrap_or("experiment complete")
        ),
        Status::Canceled => "Canceled; completed rows remain available".to_owned(),
        Status::Invalidated if running => {
            "Scenario changed; previous results discarded. Waiting for the worker to finish"
                .to_owned()
        }
        Status::Invalidated => {
            "Scenario changed; previous results discarded. Run again for the current overrides"
                .to_owned()
        }
        Status::Failed(error) => format!("Experiment failed: {error}"),
    };
    ui.label(status);
    if let (Some(measured), Some(initial)) = (app.cascade.measured_cp_us, app.cascade.start_cp_us) {
        ui.label(format!(
            "Baseline CP (recorded durations): {:.3}s | Starting scenario CP (step 0): {:.3}s",
            measured as f64 / 1e6,
            initial as f64 / 1e6
        ));
    }
    ui.separator();
    // The table has the room that the lines under it leave, and its rows scroll in that.
    let under_table = 2.0 * ui.text_style_height(&egui::TextStyle::Body)
        + ui.spacing().interact_size.y
        + 4.0 * ui.spacing().item_spacing.y;
    let height = (ui.available_height() - under_table).max(SHORTEST_TABLE);
    let shown = app.cascade.shown(|act| action_name(&app.tr, act));
    StepTable {
        tr: &app.tr,
        steps: &app.cascade.steps,
        shown: &shown,
        height,
        sort: &mut app.cascade.sort,
        prefix: &mut app.cascade.prefix,
        opened: &mut app.cascade.opened,
        navigate: &mut navigate,
    }
    .show(ui);
    ui.weak("A zero marginal saving can expose a tied critical path; subsequent removals may still help. Savings are recomputed, never added as independent estimates.");
    let can_apply = !running
        && app.cascade.valid
        && app.cascade.prefix > 0
        && app.cascade.prefix <= app.cascade.steps.len()
        && app.cp_overrides == app.cascade.source_overrides;
    if ui
        .add_enabled(
            can_apply,
            egui::Button::new(format!(
                "Apply first {} removal(s) in experiment order",
                app.cascade.prefix
            )),
        )
        .clicked()
    {
        apply = true;
    }
    if let Some(act) = navigate {
        app.nav_req = Some(act);
    }
    if cancel {
        app.cascade.cancel();
    }
    if start {
        app.start_cp_cascade();
    }
    if apply && app.apply_cp_cascade_prefix(app.cascade.prefix) {
        widgets::popup_raise(ui.ctx(), "Critical path (dependency graph)");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(index: usize, act: u32) -> sim::CascadeStep {
        sim::CascadeStep {
            index,
            node: act,
            act,
            duration_us: 10,
            cp_before_us: 20,
            cp_after_us: 10,
            marginal_saved_us: 10,
            cumulative_saved_us: 10,
            total_saved_us: 10,
            path_changed: true,
            entered_actions: 1,
            exited_actions: 1,
        }
    }

    #[test]
    fn headers_toggle_sort_without_changing_default_experiment_order() {
        let mut sort = CascadeSort::default();
        assert_eq!(sort.column, CascadeColumn::Step);
        assert!(!sort.descending);
        sort.select(CascadeColumn::Step);
        assert!(sort.descending);
        sort.select(CascadeColumn::Step);
        assert!(!sort.descending);
        sort.select(CascadeColumn::Marginal);
        assert!(sort.descending);
        sort.select(CascadeColumn::Marginal);
        assert!(!sort.descending);
        sort.select(CascadeColumn::Action);
        assert!(!sort.descending);
        sort.select(CascadeColumn::Step);
        assert!(!sort.descending);
    }

    #[test]
    fn numeric_sort_uses_exact_keys_and_step_order_for_ties() {
        let steps: Vec<_> = [
            10_000_000_000_000_001,
            10_000_000_000_000_000,
            10_000_000_000_000_001,
        ]
        .into_iter()
        .enumerate()
        .map(|(index, value)| sim::CascadeStep {
            entered_actions: if index == 1 { 2 } else { 11 },
            exited_actions: if index == 1 { 2 } else { 11 },
            duration_us: value,
            cp_after_us: value,
            marginal_saved_us: value,
            cumulative_saved_us: value,
            total_saved_us: value,
            ..step(index + 1, index as u32)
        })
        .collect();
        for column in [
            CascadeColumn::Entered,
            CascadeColumn::Exited,
            CascadeColumn::Duration,
            CascadeColumn::CpAfter,
            CascadeColumn::Marginal,
            CascadeColumn::Cumulative,
            CascadeColumn::Total,
        ] {
            let mut sort = CascadeSort {
                column,
                descending: false,
            };
            assert_eq!(sort.row_order(&steps, |_| ""), [1, 0, 2], "{column:?}");
            sort.descending = true;
            assert_eq!(sort.row_order(&steps, |_| ""), [0, 2, 1], "{column:?}");
        }
        let mut negative = steps;
        negative[0].total_saved_us = -10;
        negative[1].total_saved_us = -2;
        negative[2].total_saved_us = 0;
        assert_eq!(
            CascadeSort {
                column: CascadeColumn::Total,
                descending: true
            }
            .row_order(&negative, |_| ""),
            [2, 1, 0],
        );
    }

    #[test]
    fn action_sort_uses_full_names_not_the_short_display_label() {
        let prefix = "x".repeat(42);
        let names = [
            format!("{prefix}z"),
            format!("{prefix}a"),
            format!("{prefix}a"),
        ];
        let steps = [step(1, 0), step(2, 1), step(3, 2)];
        let mut sort = CascadeSort {
            column: CascadeColumn::Action,
            descending: false,
        };
        assert_eq!(
            sort.row_order(&steps, |act| &names[act as usize]),
            [1, 2, 0]
        );
        sort.descending = true;
        assert_eq!(
            sort.row_order(&steps, |act| &names[act as usize]),
            [0, 1, 2]
        );
    }

    #[test]
    fn display_sort_does_not_reorder_report_or_applied_prefix() {
        let steps = vec![
            sim::CascadeStep {
                marginal_saved_us: 1,
                ..step(1, 5)
            },
            sim::CascadeStep {
                marginal_saved_us: 20,
                ..step(2, 9)
            },
            sim::CascadeStep {
                marginal_saved_us: 300,
                ..step(3, 2)
            },
        ];
        let original = steps.clone();
        let sort = CascadeSort {
            column: CascadeColumn::Marginal,
            descending: true,
        };
        let order = sort.row_order(&steps, |_| "");
        assert_eq!(order, [2, 1, 0]);
        let selected_step = steps[order[1]].index;
        let overrides = prefix_overrides(&[], &steps, selected_step);
        let acts: Vec<_> = overrides
            .iter()
            .filter_map(|o| match o {
                CpOverride::Node { act, .. } => Some(*act),
                CpOverride::FreeAdmission => None,
            })
            .collect();
        assert_eq!(
            acts,
            [5, 9],
            "first two removals, not first two displayed rows"
        );
        assert_eq!(steps, original, "algorithm/report order stays intact");
        assert_eq!(CascadeSort::default().row_order(&steps, |_| ""), [0, 1, 2]);
    }

    /// Draws a table of `steps`, each a row, with `height` to draw it in, in a window of
    /// `window`, as often as it takes the columns to find their widths. What comes back is
    /// the room the table had across, and in that the room its rows had.
    fn drawn(
        steps: &[sim::CascadeStep],
        window: egui::Vec2,
        height: f32,
    ) -> ScrollAreaOutput<ScrollAreaOutput<()>> {
        let path = crate::testdata("smoke-trace.json");
        let tr = crate::parse::parse(&path).unwrap();
        let ctx = egui::Context::default();
        let shown: Vec<Shown> = (0..steps.len())
            .map(|at| Shown::Removal { at, in_run: false })
            .collect();
        let mut sort = CascadeSort::default();
        let mut prefix = 1;
        let mut opened = BTreeSet::new();
        let mut navigate = None;
        let mut last = None;
        for _ in 0..3 {
            let output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, window)),
                    ..Default::default()
                },
                |root_ui| {
                    egui::CentralPanel::default().show(root_ui, |ui| {
                        let width = ui.available_width();
                        let across = StepTable {
                            tr: &tr,
                            steps,
                            shown: &shown,
                            height,
                            sort: &mut sort,
                            prefix: &mut prefix,
                            opened: &mut opened,
                            navigate: &mut navigate,
                        }
                        .show(ui);
                        assert!(across.inner_rect.width() <= width);
                        last = Some(across);
                    });
                },
            );
            output.drop_without_applying_deltas();
        }
        assert_eq!(prefix, 1);
        assert_eq!(navigate, None);
        last.expect("the table was drawn")
    }

    #[test]
    fn narrow_table_scrolls_instead_of_wrapping_or_expanding_its_viewport() {
        let across = drawn(&[step(1, 0)], egui::vec2(360.0, 300.0), 200.0);
        assert!(across.content_size.x > across.inner_rect.width());
    }

    #[test]
    fn a_long_table_scrolls_under_its_headings_in_the_room_it_is_given() {
        let steps: Vec<_> = (1..=300).map(|index| step(index, 0)).collect();
        let table = drawn(&steps, egui::vec2(1600.0, 900.0), 240.0);
        // the headings and the rows in view are within the room that the table was given
        assert!(table.content_size.y <= 240.5, "{:?}", table.content_size);
        let rows = table.inner;
        assert!(rows.inner_rect.height() <= 240.0, "{:?}", rows.inner_rect);
        assert!(rows.inner_rect.height() >= 180.0, "{:?}", rows.inner_rect);
        // every row has its room, and the rows are far taller than what is in view of them
        assert!(
            rows.content_size.y >= 300.0 * 14.0,
            "{:?}",
            rows.content_size
        );
        assert!(rows.content_size.y > 10.0 * rows.inner_rect.height());
        // with few rows nothing scrolls, and the table is as tall as they are and no taller
        let few = drawn(&steps[..3], egui::vec2(1600.0, 900.0), 240.0);
        assert!(few.inner.content_size.y < few.inner.inner_rect.height());
        assert!(few.content_size.y < 100.0, "{:?}", few.content_size);
    }

    /// Removals that save `marginals` in turn, numbered from one.
    fn saving(marginals: &[i64]) -> Vec<sim::CascadeStep> {
        marginals
            .iter()
            .enumerate()
            .map(|(at, &marginal)| sim::CascadeStep {
                marginal_saved_us: marginal,
                ..step(at + 1, at as u32)
            })
            .collect()
    }

    /// The runs that are folded of removals that save `marginals` in turn, where a removal
    /// that saves 10 has a row of its own: each run by its first place and the place after
    /// its last.
    fn folds(marginals: &[i64]) -> Vec<(usize, usize)> {
        runs(&saving(marginals), 10)
            .into_iter()
            .map(|run| (run.start, run.end))
            .collect()
    }

    #[test]
    fn a_run_that_saves_little_is_folded_and_one_that_adds_up_is_not() {
        // steps that ran side by side: all but the last save nothing
        assert_eq!(folds(&[0, 0, 0, 0, 500, 300]), [(0, 4)]);
        // two in a row keep their rows
        assert_eq!(folds(&[0, 0, 500, 0, 0, 0]), [(3, 6)]);
        // a string of steps that each save a little: no three of them save under 10
        assert_eq!(folds(&[4; 30]), []);
        // where three do, a fold ends before it would hide 10
        assert_eq!(folds(&[3; 7]), [(0, 3), (3, 6)]);
        // a removal that saves 10 is in no fold, and parts the runs beside it
        assert_eq!(folds(&[0, 0, 10, 0, 0]), []);
        assert_eq!(folds(&[0, 0, 0, 10, 0, 0, 0]), [(0, 3), (4, 7)]);
        // a run is looked for from every removal that is in none: the first 4 here cannot
        // start one, and the three after it can
        assert_eq!(folds(&[4, 4, 3, 0]), [(1, 4)]);
        assert_eq!(fold_under(401_736_748), 4_017_367);
        assert_eq!(fold_under(5), 1, "a removal that saves nothing can fold");
    }

    #[test]
    fn no_fold_hides_what_would_have_a_row_of_its_own() {
        let mut seed = 7_u64;
        let marginals: Vec<i64> = (0..2000)
            .map(|_| {
                seed = seed
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                ((seed >> 33) % 9) as i64
            })
            .collect();
        let steps = saving(&marginals);
        let folds = runs(&steps, 10);
        assert!(folds.len() > 100, "{}", folds.len());
        for fold in &folds {
            assert!(fold.len() >= SHORTEST_RUN, "{fold:?}");
            let hidden: i64 = marginals[fold.clone()].iter().sum();
            assert!(hidden < 10, "{fold:?} hides {hidden}");
        }
        assert!(folds.windows(2).all(|pair| pair[0].end <= pair[1].start));
        // and no three removals in a row that have a row each save under 10 between them
        let in_a_fold: BTreeSet<usize> = folds.iter().flat_map(|fold| fold.clone()).collect();
        for at in 0..marginals.len() - 2 {
            let each_has_a_row = (at..at + 3).all(|place| !in_a_fold.contains(&place));
            let saved: i64 = marginals[at..at + 3].iter().sum();
            assert!(!each_has_a_row || saved >= 10, "{at}: {saved}");
        }
    }

    #[test]
    fn a_folded_run_is_one_row_and_lists_its_removals_once_opened() {
        let steps = saving(&[500, 0, 0, 0, 300]);
        let alone = |at| Shown::Removal { at, in_run: false };
        let listed = |at| Shown::Removal { at, in_run: true };
        assert_eq!(
            folded(&steps, 10, &BTreeSet::new(), false),
            [alone(0), Shown::Run(1..4), alone(4)]
        );
        // the run is known by the number of its first removal, which is 2
        let opened = BTreeSet::from([2]);
        assert_eq!(
            folded(&steps, 10, &opened, false),
            [
                alone(0),
                Shown::Run(1..4),
                listed(1),
                listed(2),
                listed(3),
                alone(4)
            ]
        );
        // last removal first: the run's row is still over its removals
        assert_eq!(
            folded(&steps, 10, &opened, true),
            [
                alone(4),
                Shown::Run(1..4),
                listed(3),
                listed(2),
                listed(1),
                alone(0)
            ]
        );
        assert_eq!(
            folded(&steps, 10, &BTreeSet::from([1]), false).len(),
            3,
            "another run's number opens nothing"
        );
    }

    #[test]
    fn rows_are_folded_in_the_order_of_the_experiment_and_only_if_asked() {
        let mut state = CascadeState {
            steps: saving(&[0, 0, 0, 500]),
            start_cp_us: Some(1000),
            ..CascadeState::default()
        };
        assert!(state.fold, "runs are folded until the box is unchecked");
        assert_eq!(state.shown(|_| "").len(), 2);
        state.sort.select(CascadeColumn::Step);
        assert!(state.sort.descending);
        assert_eq!(
            state.shown(|_| ""),
            [
                Shown::Removal {
                    at: 3,
                    in_run: false
                },
                Shown::Run(0..3)
            ]
        );
        state.sort.select(CascadeColumn::Marginal);
        assert_eq!(state.shown(|_| "").len(), 4);
        state.sort = CascadeSort::default();
        state.fold = false;
        assert_eq!(state.shown(|_| "").len(), 4);
        // nothing is folded before the experiment has said what it started from
        state.fold = true;
        state.start_cp_us = None;
        assert_eq!(state.shown(|_| "").len(), 4);
        // and what was opened is forgotten with the rows it was opened in
        state.start_cp_us = Some(1000);
        state.opened.insert(1);
        assert_eq!(state.shown(|_| "").len(), 5);
        state.invalidate();
        assert!(state.opened.is_empty());
    }

    #[test]
    fn a_folded_run_says_how_many_removals_it_holds_and_of_which_kinds() {
        assert_eq!(kind_of("lib (cxx_compile a.cpp)"), Some("cxx_compile"));
        assert_eq!(kind_of("gen (genrule)"), Some("genrule"));
        assert_eq!(kind_of("lib (rustc rlib [pic]) ~4"), Some("rustc"));
        assert_eq!(kind_of("no brackets"), None);
        assert_eq!(kind_of("empty ()"), None);
        assert_eq!(
            run_summary(["a (genrule)", "b (genrule)", "c (genrule)"].into_iter()),
            "3 removals, all genrule"
        );
        assert_eq!(
            run_summary(
                [
                    "a (cxx_compile a.cpp)",
                    "b (rustc x)",
                    "c (cxx_compile c.cpp)",
                    "d (genrule)",
                    "e"
                ]
                .into_iter()
            ),
            "5 removals: 2 cxx_compile, 1 genrule, 2 more"
        );
        assert_eq!(
            run_summary(["a (x)", "b (y)", "c (y)"].into_iter()),
            "3 removals: 2 y, 1 x"
        );
        let names: Vec<String> = (1..=NAMES_LISTED + 2)
            .map(|n| format!("action {n}"))
            .collect();
        let said = run_names(names.iter().map(String::as_str));
        assert_eq!(said.lines().count(), NAMES_LISTED + 1);
        assert!(said.starts_with("action 1\naction 2\n"), "{said}");
        assert!(
            said.ends_with("and 2 more: the row's arrow lists them all"),
            "{said}"
        );
        let few = run_names(names[..3].iter().map(String::as_str));
        assert_eq!(few, "action 1\naction 2\naction 3");
    }

    fn state_with_worker() -> (CascadeState, mpsc::Sender<Message>, Arc<AtomicBool>) {
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let state = CascadeState {
            status: Status::Running,
            worker: Some(Worker {
                rx,
                cancel: cancel.clone(),
            }),
            ..CascadeState::default()
        };
        (state, tx, cancel)
    }

    #[test]
    fn streamed_steps_follow_the_tail_without_overriding_manual_selection() {
        let (mut state, tx, _) = state_with_worker();
        for index in 1..=2 {
            tx.send(Message::Step(step(index, 0)))
                .expect("should deliver a step");
        }
        state.poll();
        assert_eq!(state.prefix, 2);
        state.prefix = 1;
        tx.send(Message::Step(step(3, 0)))
            .expect("should deliver a step");
        state.poll();
        assert_eq!(state.prefix, 1);
        state.prefix = 3;
        tx.send(Message::Step(step(4, 0)))
            .expect("should deliver a step");
        state.poll();
        assert_eq!(state.prefix, 4);
    }

    #[test]
    fn invalidation_cancels_and_rejects_queued_old_results() {
        let (mut state, tx, cancel) = state_with_worker();
        tx.send(Message::Baseline {
            measured: 20,
            start: 20,
        })
        .unwrap();
        tx.send(Message::Step(step(1, 0))).unwrap();
        state.invalidate();
        assert!(cancel.load(Ordering::Relaxed));
        assert!(
            state.is_running(),
            "cannot overlap a canceled worker's scratch"
        );
        tx.send(Message::Finished(Ok(Some(
            "reached the requested removal limit",
        ))))
        .unwrap();
        state.poll();
        assert!(!state.is_running());
        assert_eq!(state.status, Status::Invalidated);
        assert_eq!(state.start_cp_us, None);
        assert!(state.steps.is_empty());
    }

    #[test]
    fn cancellation_retains_completed_rows_and_drop_signals_worker() {
        let (mut state, tx, cancel) = state_with_worker();
        tx.send(Message::Step(step(1, 0))).unwrap();
        state.poll();
        state.cancel();
        assert_eq!(state.status, Status::Canceling);
        assert!(cancel.load(Ordering::Relaxed));
        tx.send(Message::Finished(Ok(None))).unwrap();
        state.poll();
        assert_eq!(state.status, Status::Canceled);
        assert_eq!(state.steps.len(), 1);
        let (state, _tx, cancel) = state_with_worker();
        drop(state);
        assert!(cancel.load(Ordering::Relaxed));
    }

    #[test]
    fn disconnected_worker_is_an_error_not_a_permanent_spinner() {
        let (mut state, tx, _) = state_with_worker();
        drop(tx);
        state.poll();
        assert!(matches!(state.status, Status::Failed(_)));
        assert!(!state.is_running());
    }

    #[test]
    fn prefix_preserves_manual_rows_and_replaces_existing_action_once() {
        let source = vec![
            CpOverride::FreeAdmission,
            CpOverride::Node {
                act: 5,
                w_us: 50,
                label: "at 50%".to_owned(),
            },
            CpOverride::Node {
                act: 7,
                w_us: 4,
                label: "lookup only".to_owned(),
            },
        ];
        let steps = vec![step(1, 5), step(2, 9)];
        let result = prefix_overrides(&source, &steps, 1);
        assert_eq!(result.len(), 3);
        assert_eq!(result[0], CpOverride::FreeAdmission);
        assert_eq!(result[2], source[2]);
        assert!(matches!(
            result[1],
            CpOverride::Node {
                act: 5,
                w_us: 0,
                ..
            }
        ));
        assert_eq!(prefix_overrides(&source, &steps, 2).len(), 4);
        assert_eq!(prefix_overrides(&source, &steps, 0), source);
    }

    #[test]
    fn the_window_asks_for_a_hundred_removals_and_applies_more_than_twenty() {
        assert_eq!(CascadeState::default().limit, 100);
        let steps: Vec<_> = (1..=30).map(|index| step(index, index as u32)).collect();
        assert_eq!(prefix_overrides(&[], &steps, 30).len(), 30);
    }

    #[test]
    fn streaming_keeps_no_more_rows_than_can_be_asked_for() {
        assert_eq!(sim::MAX_CASCADE_STEPS, 1000);
        let (mut state, tx, _) = state_with_worker();
        for index in 1..=sim::MAX_CASCADE_STEPS + 40 {
            tx.send(Message::Step(step(index, index as u32))).unwrap();
        }
        tx.send(Message::Finished(Ok(Some(
            "reached the requested removal limit",
        ))))
        .unwrap();
        state.poll();
        assert_eq!(state.steps.len(), sim::MAX_CASCADE_STEPS);
        assert_eq!(state.prefix, sim::MAX_CASCADE_STEPS);
        state.limit = 1;
        assert_eq!(
            state.stop_reason,
            Some("reached the requested removal limit")
        );
    }

    #[test]
    fn applying_prefix_requires_same_scenario_and_invalidates_its_source() {
        let path = crate::testdata("smoke-trace.json");
        let mut app = Ready::new(crate::parse::parse(&path).unwrap(), None);
        app.cascade.steps = vec![step(1, 0)];
        app.cascade.status = Status::Complete;
        app.cp_overrides.push(CpOverride::FreeAdmission);
        assert!(!app.apply_cp_cascade_prefix(1), "changed launch scenario");
        app.cp_overrides.clear();
        assert!(!app.apply_cp_cascade_prefix(0));
        assert!(!app.apply_cp_cascade_prefix(2));
        assert!(app.apply_cp_cascade_prefix(1));
        assert!(matches!(
            app.cp_overrides.as_slice(),
            [CpOverride::Node {
                act: 0,
                w_us: 0,
                ..
            }]
        ));
        assert!(!app.cascade.valid);
        assert!(app.cascade.steps.is_empty());
        assert!(app.panels.cp);
        assert!(!app.apply_cp_cascade_prefix(1), "cannot reapply stale rows");
    }
}
