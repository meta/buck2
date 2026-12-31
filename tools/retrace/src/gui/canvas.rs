/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! The timeline: culled bar painting with in-bar activity coverage, the
//! time ruler, the concurrency strip, the lane gutter, the minimap with
//! its viewport brush, scrollbars, hover/click, and keyboard
//! navigation. Bars carry the parse-time class colors; wide-enough bars
//! re-read their record lazily (budgeted per frame) to draw the
//! positioned activity coverage. Stage counters remain a composition in
//! the detail view, never invented intervals on this time axis.

use std::collections::HashMap;
use std::collections::HashSet;
use std::time::Duration;
use std::time::Instant;

use super::Ready;
use super::colors;
use super::keys::ViewAct;
use super::load_full;
use super::looks;
use super::widgets;
use super::widgets::fail_color;
use crate::activity::Stretch;
use crate::config;
use crate::detail;
use crate::humanize;
use crate::parse::cull;
use crate::types::F_CACHE_HIT;
use crate::types::F_FAILED;
use crate::types::F_NOT_RECIPE;
use crate::types::F_OWN_WORK;
use crate::types::F_STEP;
use crate::types::Trace;
use crate::types::fmt_us;

/// Marks what is selected: an action's bar, and a step of the critical path.
pub fn flash_color() -> egui::Color32 {
    config::ui_color(config::UI_FLASH)
}

fn cache_outline() -> egui::Color32 {
    config::ui_color(config::UI_CACHE_OUTLINE)
}

fn cp_outline() -> egui::Color32 {
    config::ui_color(config::UI_CRITICAL_PATH)
}

/// ancestry highlight (right-click ▸ show ancestors/descendants)
pub fn anc_color() -> egui::Color32 {
    config::ui_color(config::UI_ANCESTRY)
}

/// The unaccounted remainder of a segmented bar.
pub fn stage_tail() -> egui::Color32 {
    config::ui_color(config::UI_STAGE_TAIL)
}

/// The fill of a stretch of a bar for which buck2 held the command back: the colour of the
/// memory hold among the stages, so that a bar and its stage bar agree.
fn held_fill() -> egui::Color32 {
    config::stage_color(detail::STAGE_MEMORY_HOLD_IDX)
}

/// Wall belonging to actions that carry no stage counters. Darker than
/// [`stage_tail`] and always hatched, because it is the one span on a
/// bar that reports an absence rather than a measurement.
pub fn unmeasured_color() -> egui::Color32 {
    config::ui_color(config::UI_UNMEASURED)
}

/// Minimum bar width that gets activity coverage.
const SEG_MIN_PX: f32 = 8.0;

/// An action's name, to be drawn on its bar once the bars are painted.
struct BarLabel {
    pos: egui::Pos2,
    text: String,
    /// The row of the timeline that the bar is on.
    row: usize,
    /// Where the name is cut: at the start of the next bar of the row that has a name of
    /// its own, and nowhere where the row has none. A name runs on past the end of its own
    /// bar, and would otherwise lie over the next name.
    until: f32,
}

/// Where the usual ink of a bar's name is hard to read: the stretches of each row of the
/// timeline that are painted in a colour on which the light ink is read more easily. A name
/// starts on its own bar and runs on past the bar's end, over whatever comes after it on the
/// row, so the stretches are kept by row and not by bar.
#[derive(Default)]
struct WantLight(HashMap<usize, Vec<egui::Rangef>>);

impl WantLight {
    /// Notes that `stretch` of row `row` is painted in a colour that wants the light ink.
    fn painted(&mut self, row: usize, stretch: egui::Rangef) {
        self.0.entry(row).or_default().push(stretch);
    }

    /// Notes what `stretch` of row `row` ends up as, where several colours are painted over
    /// each other there: a name over it is in the ink that is read more easily on `colour`.
    fn painted_in(&mut self, row: usize, stretch: egui::Rangef, colour: egui::Color32) {
        if !config::is_light(colour) {
            self.painted(row, stretch);
        }
    }

    /// The runs of a name that lies across `words` of row `row`, each with whether it is to
    /// be in the light ink. Stretches that meet end to end are one run.
    fn runs(&self, row: usize, words: egui::Rangef) -> Vec<(egui::Rangef, bool)> {
        let mut runs: Vec<(egui::Rangef, bool)> = Vec::new();
        for (run, light) in label_runs(words, self.0.get(&row).map_or(&[], Vec::as_slice)) {
            match runs.last_mut() {
                Some((last, as_last)) if *as_last == light && last.max >= run.min => {
                    last.max = run.max;
                }
                _ => runs.push((run, light)),
            }
        }
        runs
    }
}

/// Splits `extent`, the words of a bar's label from left to right, into runs by whether a
/// stretch of the bar's `own` colour lies under them. Each run comes with whether one does.
fn label_runs(extent: egui::Rangef, own: &[egui::Rangef]) -> Vec<(egui::Rangef, bool)> {
    let mut own: Vec<egui::Rangef> = own
        .iter()
        .map(|range| egui::Rangef::new(range.min.max(extent.min), range.max.min(extent.max)))
        .filter(|range| range.min < range.max)
        .collect();
    own.sort_by(|a, b| a.min.total_cmp(&b.min));
    let mut runs = Vec::new();
    let mut at = extent.min;
    for range in own {
        if range.max <= at {
            continue;
        }
        let from = range.min.max(at);
        if from > at {
            runs.push((egui::Rangef::new(at, from), false));
        }
        runs.push((egui::Rangef::new(from, range.max), true));
        at = range.max;
    }
    if at < extent.max {
        runs.push((egui::Rangef::new(at, extent.max), false));
    }
    runs
}

/// Make room without evicting this frame's visible working set. The interval
/// budget is a soft cap: visible bars may exceed it, but must not reread each
/// other's records on every frame. Off-screen entries are evicted first.
fn make_activity_room(
    cache: &mut HashMap<usize, Vec<(i64, i64, Stretch)>>,
    total: &mut usize,
    state: &mut [u8],
    incoming: usize,
    cap: usize,
    on_screen: &HashSet<usize>,
) {
    while total.saturating_add(incoming) > cap {
        let Some(key) = cache.keys().copied().find(|key| !on_screen.contains(key)) else {
            break;
        };
        *total -= cache
            .remove(&key)
            .expect("should remove a key just read from the map")
            .len();
        state[key] = 0;
    }
}

/// How long a frame goes on reading the stretches of the bars in view, once it has read
/// those of one: what [`Ready::activity_read_limit`] is when a window opens.
pub const READING_IN_A_FRAME: Duration = Duration::from_millis(2);

/// What a frame has read so far of the stretches of the bars in view, and how long that
/// took. A frame reads those of some bars and leaves the rest to the frames after it, so
/// that a view of very many bars is drawn at once and filled in over the next frames.
#[derive(Default)]
struct ReadThisFrame {
    bars: usize,
    took: Duration,
}

impl ReadThisFrame {
    /// A frame reads the stretches of so many bars at most.
    const BARS: usize = 80;

    /// Whether the frame reads the stretches of one more bar, where it may go on reading
    /// for `limit`. Those of the first are read whatever the time: so every frame fills
    /// in some of the view, however long its bars take to paint, and after as many frames
    /// as there are bars at most the window has nothing left to read and comes to rest.
    fn another(&self, limit: Duration) -> bool {
        self.bars == 0 || (self.bars < Self::BARS && self.took < limit)
    }

    /// The stretches of a bar, as `read` reads them. Only the time that `read` takes is
    /// counted: what the frame does between one bar and the next, which is to paint
    /// them, is no part of it.
    fn read<T>(&mut self, read: impl FnOnce() -> T) -> T {
        let since = Instant::now();
        let stretches = read();
        self.took += since.elapsed();
        self.bars += 1;
        stretches
    }
}

fn interval_pixels(start: f64, end: f64, left: f64, upp: f64, width: f32) -> Option<(f32, f32)> {
    let x0 = ((start - left) / upp).clamp(-4.0, f64::from(width) + 4.0);
    let x1 = ((end - left) / upp).clamp(-4.0, f64::from(width) + 4.0);
    (x1 > x0).then_some((x0 as f32, x1 as f32))
}

/// The kinds of stretch that share a column of pixels by what each has of it, in the order
/// in which they are painted. No two of them have the same time of a bar. A state that was
/// cancelled is not among them: it is hatching over what else the bar has there.
const SHARING: [Stretch; 4] = [
    Stretch::Worked,
    Stretch::Waited,
    Stretch::Discarded,
    Stretch::Held,
];

/// A stretch of so many pixels or fewer is painted by what it has of each column of pixels
/// that it is in, and a longer one as a rect. The library that draws the window draws a
/// rect of two pixels or less as a line, down the middle of a pixel or between two, and so
/// not where the rect is: it is only given a rect that is wider than that or that lies on
/// whole pixels. A longer stretch is such a rect with a column taken from either end.
const BY_SHARES_UP_TO: f32 = 3.0;

/// Whether a kind that is given `opacity` in a column of pixels that is painted by shares is
/// the one that is hatched there, if it is a kind that is hatched. It is the kind that is
/// given first, where it has more of the column than what no stretch has of it: only that
/// kind is more than half opaque. So a column is hatched for what has the most of it, and
/// a log that leaves a few microseconds between its stretches is hatched as one that
/// leaves none.
fn is_hatched_at(opacity: f32) -> bool {
    opacity > 0.5
}

/// Gives `paint` what to draw of the stretches of a bar, with where each thing starts and
/// ends as `place` says, in pixels of the screen from its left edge: a column of pixels
/// here is one of the screen. `stretches` is in the order in which the kinds are painted,
/// those of one kind in the order of time, and `bar` is where the bar itself starts and
/// ends, in those pixels.
///
/// A column of pixels shows one colour, so stretches that are many to a pixel cannot lie
/// side by side in it, and one painted over another hides it. Such a column is painted by
/// shares, and so is any column in which a short stretch lies or two stretches meet. Each
/// kind that is in it is given once, over the whole column, with how opaque to paint it:
/// so opaque that it is left its share of the column once the kinds after it are painted
/// over it. The kind that has most of the column is given first, and is the one that is
/// hatched ([`is_hatched_at`]): what is painted over it leaves of its hatching what it
/// leaves of the kind. What no stretch has of the column is left to the ground of the
/// bar. So a bar zoomed out says what it says zoomed in, however many of its stretches
/// are in a pixel, and no more is painted than a few rects to the column: the bar of a
/// command that was killed and run again very many times has thousands of stretches in a
/// pixel.
///
/// A stretch of more than [`BY_SHARES_UP_TO`] pixels is given as it is, with no such
/// figure, less the columns that it shares at its ends: one that ends next to time that no
/// stretch has keeps its end. A state that was cancelled has no share of a column: its
/// stretches of less than a pixel in one column are given as one, where the first of them
/// starts. Its hatching is over the work and the waits that it lies in, so what it has of
/// a column that is painted by shares is given once more after that column; not where a
/// discarded run or a hold has a share of the column, which are painted over it.
///
/// The rect of the bar is drawn from the whole pixel nearest to its start to the one
/// nearest to its end, and its stretches are painted on those pixels and on no other. Of
/// a column that the bar has only a part of, at one of its ends, a kind has what it has
/// of that part. So the ends of a bar are as sharp as its rect, and two bars that follow
/// each other on a row meet with no pixel that both are painted on.
///
/// The last thing given is where what is painted starts before any column is taken from
/// it: the lines of hatching over a stretch are counted from there, and so are where they
/// are whether or not the stretch shares the column that it starts in.
fn each_stretch_to_paint(
    stretches: &[(i64, i64, Stretch)],
    bar: (f32, f32),
    place: impl Fn(i64, i64) -> Option<(f32, f32)>,
    mut paint: impl FnMut(f32, f32, Stretch, Option<f32>, f32),
) {
    let sharing = |stretch: Stretch| SHARING.iter().position(|kind| *kind == stretch);
    // What the stretches have of the columns that they do not have all of: the column,
    // the kind, how much of the column, and whether the stretch is a short one. Most bars
    // have a few stretches, and each has a part of two columns or of a few.
    let mut parts: Vec<(i32, usize, f32, bool)> = Vec::with_capacity(32);
    for &(start, end, stretch) in stretches {
        let (Some(kind), Some((x0, x1))) = (sharing(stretch), place(start, end)) else {
            continue;
        };
        let short = x1 - x0 <= BY_SHARES_UP_TO;
        let (first, last) = (x0.floor() as i32, x1.floor() as i32);
        let mut has = |column: i32, share: f32| {
            if share > 0.0 {
                parts.push((column, kind, share, short));
            }
        };
        if short {
            // what it has of each column that it is in
            for column in first..=last {
                let (from, to) = (column as f32, (column + 1) as f32);
                has(column, x1.min(to) - x0.max(from));
            }
        } else {
            // what it has of the two columns that it ends in
            has(first, x0.ceil() - x0);
            has(last, x1 - x1.floor());
        }
    }
    // The columns that are painted by shares, from left to right, each with what the
    // kinds have of it: one that a short stretch is in, or in which two stretches meet.
    // Any other is the end of one longer stretch, and is painted with that as a rect is.
    parts.sort_by_key(|part| part.0);
    let mut columns: Vec<(i32, [f32; SHARING.len()])> = Vec::new();
    for of_column in parts.chunk_by(|a, b| a.0 == b.0) {
        if of_column.len() > 1 || of_column[0].3 {
            let mut shares = [0.0; SHARING.len()];
            for part in of_column {
                shares[part.1] += part.2;
            }
            columns.push((of_column[0].0, shares));
        }
    }
    // whether the column that `x` is in is shared, where `x` is not at its edge
    let in_shared = |x: f32| {
        let column = x.floor() as i32;
        x != x.floor()
            && columns
                .binary_search_by_key(&column, |shared| shared.0)
                .is_ok()
    };

    // the hatching of the cancelled states as it is given: where each starts and ends
    let mut cancelled: Vec<(f32, f32)> = Vec::new();
    // the cancelled states of less than a pixel that are being joined: their column,
    // where the first starts, and how wide they are together
    let mut joined: Option<(f32, f32, f32)> = None;
    let placed = stretches
        .iter()
        .filter_map(|&(start, end, stretch)| Some((place(start, end)?, stretch)));
    // after the last stretch, what is still being joined is given
    for stretch in placed.map(Some).chain([None]) {
        if let Some(((x0, x1), Stretch::Lost)) = stretch
            && let Some((column, _, width)) = &mut joined
            && x1 - x0 < 1.0
            && *column == x0.floor()
        {
            *width += x1 - x0;
            continue;
        }
        if let Some((_, from, width)) = joined.take() {
            cancelled.push((from, from + width));
            paint(from, from + width, Stretch::Lost, None, from);
        }
        let Some(((x0, x1), stretch)) = stretch else {
            break;
        };
        match stretch {
            Stretch::Lost if x1 - x0 < 1.0 => joined = Some((x0.floor(), x0, x1 - x0)),
            Stretch::Lost => {
                cancelled.push((x0, x1));
                paint(x0, x1, stretch, None, x0);
            }
            // its columns have it
            _ if x1 - x0 <= BY_SHARES_UP_TO => {}
            _ => {
                let from = if in_shared(x0) { x0.ceil() } else { x0 };
                let to = if in_shared(x1) { x1.floor() } else { x1 };
                if from < to {
                    paint(from, to, stretch, None, x0);
                }
            }
        }
    }

    cancelled.sort_by(|a, b| a.0.total_cmp(&b.0));
    // the first of the cancelled states that does not end before the column
    let mut first_cancelled = 0;
    // the columns of pixels that the rect of the bar is drawn on
    let on = bar.0.round() as i32..bar.1.round() as i32;
    for (column, shares) in columns.iter().filter(|shared| on.contains(&shared.0)) {
        let x = *column as f32;
        // what the bar has of the column: all of it, but at an end of the bar, where it
        // is half or more
        let of_bar = (bar.1.min(x + 1.0) - bar.0.max(x)).clamp(0.5, 1.0);
        let shares = shares.map(|share| (share / of_bar).min(1.0));
        // the kinds that are in the column, the one that has most of it first
        let mut kinds: [(Stretch, f32); SHARING.len()] =
            std::array::from_fn(|kind| (SHARING[kind], shares[kind]));
        kinds.sort_by(|a, b| b.1.total_cmp(&a.1));
        // what the kinds that are painted after one have of the column
        let mut after: f32 = shares.iter().sum();
        let in_column = kinds.into_iter().filter(|(_, share)| *share > 0.0);
        for (nth, (kind, share)) in in_column.enumerate() {
            after -= share;
            let opacity = share / (1.0 - after).max(share);
            // a colour is opaque from 254.5 of 255 on
            let opacity = if opacity > 0.998 { 1.0 } else { opacity };
            // no kind but the first is more than half opaque, to the last bit
            let opacity = if nth == 0 { opacity } else { opacity.min(0.5) };
            paint(x, x + 1.0, kind, Some(opacity), x);
        }
        // What a cancelled state has of the column, over the work and the waits that were
        // just painted: a discarded run or a hold of the column is over the state instead.
        let covers = |kind: &Stretch| matches!(kind, Stretch::Discarded | Stretch::Held);
        let covered = SHARING
            .iter()
            .zip(shares)
            .any(|(kind, share)| covers(kind) && share > 0.0);
        while cancelled
            .get(first_cancelled)
            .is_some_and(|state| state.1 <= x)
        {
            first_cancelled += 1;
        }
        let in_reach = cancelled[first_cancelled..]
            .iter()
            .take_while(|state| state.0 < x + 1.0);
        for &(from, to) in in_reach.filter(|state| !covered && state.1 > x) {
            paint(from.max(x), to.min(x + 1.0), Stretch::Lost, None, from);
        }
    }
}

/// Width of the lane-number gutter to the left of the plot.
pub const GUTTER_W: f32 = 54.0;

/// Fill for the column left of the plot. The canvas and the minimap strip
/// both paint it, so that column reads as one gutter running the height of
/// the window rather than two panels that happen to agree.
pub fn gutter_fill() -> egui::Color32 {
    config::ui_color(config::UI_GUTTER)
}

/// The inks of what is written on the gutter. A settings file can make the gutter any color,
/// so each is the ink the window has for it where that can be read on the gutter, and
/// otherwise the nearest to it that can.
struct GutterInks {
    /// What the gutter numbers, and what the strip beside the overview is.
    caption: egui::Color32,
    /// The name of a group of lanes.
    group: egui::Color32,
    /// The number of a lane.
    number: egui::Color32,
}

impl GutterInks {
    fn on(gutter: egui::Color32) -> Self {
        let ink = |color| looks::ink_for(gutter, color);
        Self {
            caption: ink(colors::CAPTION),
            group: ink(colors::GROUP_NAME),
            number: ink(colors::LANE_NUMBER),
        }
    }
}

/// Width of a scrollbar; the plot stops one of these short of the right
/// edge, and the horizontal bar is one of these tall.
pub const SB_W: f32 = 12.0;
/// The plot width in the default 1500-point window: the window less the
/// gutter and the vertical scrollbar. Only a seed — every painted frame
/// overwrites `canvas_x0`/`canvas_w` with the real geometry.
pub const DEFAULT_CANVAS_W: f32 = 1500.0 - GUTTER_W - SB_W;
pub const DEFAULT_CANVAS_H: f32 = 800.0;

/// Lane row height limits for ctrl-scroll / `[` / `]`. The floor is the
/// smallest row that still paints a distinguishable bar; the ceiling
/// keeps a 57k-lane trace from needing a scroll per row. The config
/// file's `row_height` is held to the same pair.
pub const ROW_H_MIN: f32 = config::ROW_HEIGHT_MIN;
pub const ROW_H_MAX: f32 = config::ROW_HEIGHT_MAX;

/// Counter allocation in `detail::STAGE_ORDER`, not chronological intervals.
/// `None` means no usable stage counters; explicitly recorded zero is retained.
pub fn stages_from_record(v: &serde_json::Value) -> Option<[i64; detail::STAGE_N]> {
    let st = detail::stages_of(v.get("args")?)?;
    Some(st)
}

/// What the strip of the actions in flight says of them: `in_flight` is how many were in
/// each of its buckets, `peak` the fullest of those in view, and `at_once` the most
/// actions that were there at one time in the whole command, which the summary line says
/// too. A bucket counts every action that is there at any time of it, so `peak` is the
/// most that can have been in flight at one time in view, and not a count of those that
/// were: it is said as a limit, and as no more than were there at one time at all. A
/// command that ran no action has neither figure.
fn in_flight_said(in_flight: &[u32], peak: u32, at_once: u32) -> String {
    if in_flight.iter().all(|&n| n == 0) {
        return "no action ran".to_owned();
    }
    format!(
        "up to {} here; {} at most at one time in the whole command",
        humanize::count(peak.min(at_once) as u64),
        humanize::count(at_once as u64)
    )
}

/// What the bar of the row called `name` is labelled. An action's name ends with a path,
/// and the bar has the last part of it. A test's name ends with its test case, which can
/// have a `/` of its own, and a step of the command can name a file: the bar has the whole
/// name.
fn bar_label(name: &str, flags: u8) -> &str {
    if flags & F_OWN_WORK != 0 {
        name
    } else {
        name.rsplit('/').next().unwrap_or("")
    }
}

/// The stretch of the timeline that the actions take: from the start of the first to the
/// end of the last. The tests of a command are on the timeline before and after its
/// actions, and are no part of how many actions were in flight.
pub fn actions_window(tr: &Trace) -> (i64, i64) {
    let actions = tr.acts.iter().filter(|a| a.flags & F_NOT_RECIPE == 0);
    let from = actions.clone().map(|a| a.ts).min();
    let to = actions.map(|a| a.ts.saturating_add(a.dur)).max();
    from.zip(to).unwrap_or((0, tr.span))
}

/// The most actions in flight at a time of the column of the strip that starts at `t` and
/// is `length` long: the largest of the buckets of [`build_concurrency`] that the column
/// covers, where the buckets `in_flight` are spread over `window`. `None` for a column
/// that no bucket is at a time of.
///
/// A column that took the bucket at its start alone would leave out the buckets after it,
/// and the peak that the strip says would move with the place of the columns.
fn in_flight_in_column(in_flight: &[u32], window: (i64, i64), t: f64, length: f64) -> Option<u32> {
    let n = in_flight.len();
    let span = (window.1 - window.0).max(1) as f64;
    let place = |t: f64| ((t - window.0 as f64) / span) * n as f64;
    // the bucket that the column starts in, and the last that it reaches into
    let (first, end) = (place(t).floor(), place(t + length.max(0.0)).ceil() - 1.0);
    let last = end.max(first);
    if last < 0.0 || first >= n as f64 {
        return None;
    }
    let (first, last) = (first.max(0.0) as usize, (last as usize).min(n - 1));
    in_flight[first..=last].iter().copied().max()
}

/// Concurrency profile: how many actions are in flight over time, at a
/// fixed bucket resolution across [`actions_window`] (viewport-sampled when
/// drawn). Difference-array build: O(acts), not O(acts x buckets).
const CONC_BUCKETS: usize = 8192;

pub fn build_concurrency(tr: &Trace) -> (Vec<u32>, u32) {
    let (from, to) = actions_window(tr);
    let span = (to - from).max(1) as f64;
    let mut diff = vec![0i32; CONC_BUCKETS + 1];
    for a in &tr.acts {
        if a.flags & F_NOT_RECIPE != 0 {
            continue; // bookkeeping rows are not real work
        }
        let (start, end) = (a.ts - from, a.ts.saturating_add(a.dur) - from);
        let b0 = ((start as f64 / span) * CONC_BUCKETS as f64) as usize;
        let b1 = ((end as f64 / span) * CONC_BUCKETS as f64).ceil() as usize;
        // clamp b0 into the last bucket BEFORE deriving b1: a bar
        // sitting exactly at the span end must not push b1 to
        // CONC_BUCKETS + 1, one past the difference array
        let b0 = b0.min(CONC_BUCKETS - 1);
        let b1 = b1.clamp(b0 + 1, CONC_BUCKETS);
        diff[b0] += 1;
        diff[b1] -= 1;
    }
    let mut out = Vec::with_capacity(CONC_BUCKETS);
    let mut run = 0i32;
    let mut max = 0u32;
    for d in diff.iter().take(CONC_BUCKETS) {
        run += *d;
        let v = run.max(0) as u32;
        max = max.max(v);
        out.push(v);
    }
    (out, max.max(1))
}

/// Where a lane sits on the overview's vertical axis, as a fraction of
/// the strip's height.
///
/// Deliberately not linear. A build's lane count is its peak
/// concurrency, and peaks are brief: one large capture opens 57,162 lanes
/// for about a second and spends the other 210 seconds under 8,000. Down
/// a linear axis that is a hairline along the top with one spike in it —
/// true, and no use for finding anything. The square root gives the range
/// a build actually lives in about a third of the height and still puts
/// the peak on the bottom edge.
///
/// Both the picture and the brush over it go through here, so they cannot
/// disagree about where a lane is.
fn lane_frac(lane: usize, n_lanes: usize) -> f64 {
    (lane as f64 / n_lanes.max(1) as f64).clamp(0.0, 1.0).sqrt()
}

/// A picture of the whole build on the timeline's own two axes: time
/// across, lane down (see `lane_frac`), one cell per `w` x `h` slice,
/// coloured by whichever work class holds the most of that cell.
///
/// `0xff` marks a cell with nothing in it. Because lanes are packed, a
/// column is filled from the top down to whatever was in flight then —
/// the concurrency curve arrives for free as the silhouette.
///
/// Costs one pass over the actions rather than one per cell: each action
/// lands in exactly one lane, so it is two writes into a difference array
/// that is then run along the time axis, the same trick
/// [`build_concurrency`] uses.
pub fn lane_time_map(tr: &Trace, w: usize, h: usize) -> Vec<u8> {
    if w == 0 || h == 0 {
        return Vec::new();
    }
    let nc = config::CLASS_N;
    let span = tr.span.max(1) as f64;
    let n_lanes = tr.lanes.len().max(1);
    let mut diff = vec![0i32; (w + 1) * h * nc];
    for a in &tr.acts {
        // bookkeeping rows are excluded from the span, so a trailing one
        // can sit at or past it — and the overview shows real work, which
        // the tests of a command and its own steps are
        if a.is_bookkeeping() {
            continue;
        }
        let c0 = (((a.ts as f64 / span) * w as f64) as usize).min(w - 1);
        let c1 = (((a.ts.saturating_add(a.dur) as f64 / span) * w as f64).ceil() as usize)
            .clamp(c0 + 1, w);
        let row = ((lane_frac(a.lane as usize, n_lanes) * h as f64) as usize).min(h - 1);
        let k = (a.color as usize).min(nc - 1);
        diff[(c0 * h + row) * nc + k] += 1;
        diff[(c1 * h + row) * nc + k] -= 1;
    }
    let mut out = vec![0xffu8; w * h];
    let mut run = vec![0i32; h * nc];
    for c in 0..w {
        for row in 0..h {
            let mut best = (0i32, 0usize);
            for k in 0..nc {
                let v = &mut run[row * nc + k];
                *v += diff[(c * h + row) * nc + k];
                if *v > best.0 {
                    best = (*v, k);
                }
            }
            if best.0 > 0 {
                out[c * h + row] = best.1 as u8;
            }
        }
    }
    out
}

/// The overview ribbon: [`lane_time_map`] rendered into a texture.
///
/// The first version put *normalised class mix* down the strip instead of
/// lane, which made a full-height picture out of a build that is mostly
/// idle — and then the colours under the brush disagreed with the colours
/// on screen, because the strip was averaging all 59,683 actions in flight
/// while the timeline showed the thirty lanes that fit. Plotting the same
/// lane axis the timeline plots is what makes the two agree, and it is
/// what lets the brush have a height.
pub fn build_minimap(app: &mut Ready, ctx: &egui::Context) {
    const W: usize = 1024;
    const H: usize = 128;
    let map = lane_time_map(&app.tr, W, H);
    let bg = colors::INSET;
    let mut px = vec![bg; W * H];
    for c in 0..W {
        for row in 0..H {
            let k = map[c * H + row];
            if k != 0xff {
                px[row * W + c] = config::class_color(k as usize);
            }
        }
    }
    let img = egui::ColorImage::new([W, H], px);
    app.minimap = Some(ctx.load_texture("minimap", img, egui::TextureOptions::LINEAR));
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct WheelZoom {
    time: f64,
    lanes: f64,
    handled: bool,
}

/// Raw modifiers distinguish the two axes before egui folds both into
/// `zoom_delta()`. On Windows/Linux, Ctrl also sets `command`.
fn wheel_zoom(events: &[egui::Event]) -> WheelZoom {
    let mut zoom = WheelZoom::default();
    for e in events {
        if let egui::Event::MouseWheel {
            unit,
            delta,
            modifiers,
            ..
        } = e
        {
            if !delta.is_finite() || !(modifiers.ctrl || modifiers.mac_cmd) {
                continue;
            }
            let points = (f64::from(delta.x) + f64::from(delta.y))
                * match unit {
                    egui::MouseWheelUnit::Line => 8.0,
                    egui::MouseWheelUnit::Page => 200.0,
                    egui::MouseWheelUnit::Point => 1.0,
                };
            zoom.handled = true;
            if modifiers.mac_cmd || (modifiers.ctrl && modifiers.shift) {
                zoom.time += points;
            } else {
                zoom.lanes += points;
            }
        }
    }
    zoom
}

/// `zoom_delta()` also contains smoothed wheel input. Only these genuine
/// pinch sources can supplement the raw wheel routing without replaying it.
fn pinch_zoom(input: &egui::InputState) -> f32 {
    input.multi_touch().map_or_else(
        || {
            input.events.iter().fold(1.0, |zoom, event| match event {
                egui::Event::Zoom(factor) => zoom * factor,
                _ => zoom,
            })
        },
        |touch| touch.zoom_delta,
    )
}

fn apply_zoom_input(app: &mut Ready, wheel: WheelZoom, pinch: f32, anchor: egui::Vec2) {
    if wheel.handled {
        if wheel.lanes != 0.0 {
            app.zoom_rows_at(
                (wheel.lanes / 180.0).clamp(-4.0, 4.0).exp() as f32,
                anchor.y,
            );
        }
        if wheel.time != 0.0 {
            app.zoom_at((wheel.time / 180.0).clamp(-4.0, 4.0).exp(), anchor.x);
        }
    } else if pinch.is_finite() && pinch > 0.0 && (pinch - 1.0).abs() > 1e-4 {
        app.zoom_at(f64::from(pinch), anchor.x);
    }
}

fn viewport_size(app: &Ready) -> egui::Vec2 {
    egui::vec2(
        if app.canvas_w.is_finite() && app.canvas_w > 1.0 {
            app.canvas_w
        } else {
            DEFAULT_CANVAS_W
        },
        if app.canvas_h.is_finite() && app.canvas_h > 1.0 {
            app.canvas_h
        } else {
            DEFAULT_CANVAS_H
        },
    )
}

fn reset_view(app: &mut Ready) {
    let size = viewport_size(app);
    app.fit(size.x);
    app.row_h = config::get()
        .appearance
        .row_height
        .unwrap_or(config::BUILTIN_ROW_HEIGHT)
        .clamp(ROW_H_MIN, ROW_H_MAX);
    app.scroll = 0.0;
    app.clamp_view(size.x, size.y);
}

fn overview_controls(app: &mut Ready, ui: &mut egui::Ui) {
    let size = viewport_size(app);
    let mut changed = false;
    for (label, factor) in [("Time zoom in", 1.6), ("Time zoom out", 1.0 / 1.6)] {
        if ui
            .button(label)
            .on_hover_text("Ctrl+Shift+wheel or Cmd+wheel; + / - keys. Pinch also zooms time.")
            .clicked()
        {
            app.zoom_at(factor, size.x / 2.0);
            changed = true;
        }
    }
    for (label, factor) in [("Lane zoom in", 1.3), ("Lane zoom out", 1.0 / 1.3)] {
        if ui
            .button(label)
            .on_hover_text("Ctrl+wheel or [ / ] keys change lane height.")
            .clicked()
        {
            app.zoom_rows_at(factor, size.y / 2.0);
            changed = true;
        }
    }
    ui.separator();
    if ui
        .button("Reset view")
        .on_hover_text(
            "Fit the full time range, restore the configured lane height, and scroll to the first lane. Keep filters and selection.",
        )
        .clicked()
    {
        reset_view(app);
        changed = true;
    }
    if changed {
        app.clamp_view(size.x, size.y);
        ui.close();
    }
}

/// The x range the plot paints time across, projected onto `strip` — the
/// one mapping the minimap and the horizontal scrollbar must share with
/// the canvas. Until the first canvas frame, derive the plot from this strip's
/// width and the current gutter setting.
fn plot_axis(app: &Ready, strip: egui::Rect) -> egui::Rect {
    let (x0, w) = if app.canvas_x0.is_finite() && app.canvas_w.is_finite() && app.canvas_w > 1.0 {
        (app.canvas_x0, app.canvas_w)
    } else {
        let gutter = if app.show_gutter { GUTTER_W } else { 0.0 };
        (
            strip.left() + gutter,
            (strip.width() - gutter - SB_W).max(1.0),
        )
    };
    egui::Rect::from_min_max(
        egui::pos2(x0, strip.top()),
        egui::pos2(x0 + w.max(1.0), strip.bottom()),
    )
}

/// A resized window can leave no room beyond the fixed header and gutters.
fn canvas_size(full: egui::Rect, gutter: f32, head_h: f32) -> egui::Vec2 {
    egui::vec2(
        (full.width() - SB_W - gutter).max(0.0),
        (full.height() - SB_W - head_h).max(0.0),
    )
}

fn action_label_font_size(row_h: f32) -> Option<f32> {
    let size = (row_h - 3.0).min(10.0);
    // Seven points is already the gutter's smallest text size. At denser zoom
    // the bars still carry timing, but their labels do not fit readably.
    (size >= 7.0).then_some(size)
}

/// The time window the plot is showing: the instant under its left
/// edge, and the one just past its right. Anything drawing a "you are
/// here" — the overview brush, the horizontal scrollbar thumb — has to
/// bracket exactly this. Measuring the window against the *window's*
/// width rather than the plot's is the same mistake [`plot_axis`]
/// exists to prevent, one axis over: it widens the brush by a gutter
/// and a scrollbar and the bracket stops agreeing with the ruler.
fn view_window(app: &Ready) -> (f64, f64) {
    let w = if app.canvas_w > 1.0 {
        app.canvas_w
    } else {
        DEFAULT_CANVAS_W
    };
    (app.t_left, app.t_left + app.upp * f64::from(w))
}

/// The lanes the plot is showing, as a fraction of every lane in the
/// build. Vertical zoom moves the second number and not the first, which
/// is exactly what the brush's height has to track.
fn lane_window(app: &Ready) -> (f64, f64) {
    let n = app.tr.lanes.len();
    let row_h = f64::from(app.row_h.max(0.01));
    let h = if app.canvas_h > 1.0 {
        app.canvas_h
    } else {
        DEFAULT_CANVAS_H
    };
    let l0 = f64::from(app.scroll) / row_h;
    let l1 = l0 + f64::from(h) / row_h;
    (
        lane_frac(l0.max(0.0) as usize, n),
        lane_frac(l1.max(0.0) as usize, n),
    )
}

/// A scrollbar thumb's start and length, as fractions of its track.
/// `total` is a measured extent, and a trace with no lane or no span
/// makes it zero — guarding the division here is what keeps both bars
/// from painting a NaN rect, which egui accepts and draws as garbage
/// rather than rejecting.
fn thumb(pos: f64, view: f64, total: f64, min_len: f64, min_pos: f64) -> (f32, f32) {
    let total = if total > 0.0 { total } else { 1.0 };
    (
        (pos / total).clamp(min_pos, 1.0) as f32,
        (view / total).clamp(min_len, 1.0) as f32,
    )
}

/// The overview strip with the viewport brush.
pub fn show_minimap(app: &mut Ready, root: &mut egui::Ui) {
    let mini_h = 64.0;
    egui::Panel::bottom("mini")
        .exact_size(mini_h)
        .show(root, |ui| {
            let Some(tex) = app.minimap.as_ref().map(egui::TextureHandle::id) else {
                return;
            };
            let panel = ui.available_rect_before_wrap();
            // The overview is a second view of the same time axis, so it
            // has to be drawn on that axis and not on the panel's: t=0
            // belongs under the plot's 0s tick, one lane gutter in, and
            // t=span under the plot's right edge, one scrollbar short of
            // the window. Painting it panel-wide shears both the image
            // and the brush left by the gutter, which is why the brush's
            // left edge sat against the window frame while the bars it
            // was tracking started 54 points further in.
            let rect = plot_axis(app, panel);
            let painter = ui.painter_at(panel);
            // The image only covers the time axis, which is narrower than
            // the panel by a lane gutter on the left and a scrollbar on
            // the right. Nothing else paints those two strips, so fill
            // them here; the gutter colour continues the canvas's own.
            painter.rect_filled(panel, 0.0, gutter_fill());
            painter.text(
                egui::pos2(panel.left() + 4.0, panel.center().y),
                egui::Align2::LEFT_CENTER,
                "overview\nright-click",
                egui::FontId::proportional(9.0),
                GutterInks::on(gutter_fill()).caption,
            );
            painter.image(
                tex,
                rect,
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                colors::NO_TINT,
            );
            let span = app.tr.span.max(1) as f64;
            // The two numbers the strip cannot show by shape are written in its corner, over
            // the picture of the build, which can be any color there. They get the ground
            // that their ink is for, under the veil as the picture is.
            let lanes_say = painter.layout_no_wrap(
                format!(
                    "{} \u{d7} {} lanes",
                    fmt_us(span),
                    humanize::count(app.tr.lanes.len() as u64)
                ),
                egui::FontId::proportional(9.0),
                colors::RULER_INK,
            );
            let lanes_at = egui::Align2::RIGHT_BOTTOM.anchor_size(
                egui::pos2(rect.right() - 3.0, panel.bottom() - 1.0),
                lanes_say.size(),
            );
            painter.rect_filled(
                lanes_at.expand2(egui::vec2(2.0, 0.0)),
                0.0,
                colors::INSET,
            );
            let (t0, t1) = view_window(app);
            let x0 = rect.left() + (t0 / span).clamp(0.0, 1.0) as f32 * rect.width();
            let x1 =
                (rect.left() + (t1 / span).clamp(0.0, 1.0) as f32 * rect.width()).max(x0 + 2.0);
            let (f0, f1) = lane_window(app);
            let y0 = rect.top() + f0.clamp(0.0, 1.0) as f32 * rect.height();
            let y1 = (rect.top() + f1.clamp(0.0, 1.0) as f32 * rect.height()).max(y0 + 2.0);
            // A four-second window of a 233-second build is 1.7% of the
            // strip and thirty lanes of 57,000 are two points of its
            // height: an outline that small is easy to lose. Veiling the
            // time outside the window makes it the thing that is lit
            // rather than the thing that is outlined. The veil is on time
            // only — the lanes off screen are still worth reading, and
            // that is the whole point of showing them.
            let veil = colors::veil();
            for side in [
                egui::Rect::from_min_max(rect.left_top(), egui::pos2(x0, rect.bottom())),
                egui::Rect::from_min_max(egui::pos2(x1, rect.top()), rect.right_bottom()),
            ] {
                if side.width() > 0.0 {
                    painter.rect_filled(side, 0.0, veil);
                }
            }
            painter.rect_stroke(
                egui::Rect::from_min_max(egui::pos2(x0, y0), egui::pos2(x1, y1)),
                0.0,
                egui::Stroke::new(1.5_f32, colors::IN_VIEW),
                egui::StrokeKind::Outside,
            );
            // how much wall the whole width stands for, and how many lanes the whole height
            // does
            painter.galley(lanes_at.min, lanes_say, colors::RULER_INK);
            // Clicking anywhere on the strip centres the view on that
            // point of the build — in both axes, since the strip has both.
            let resp = ui.allocate_rect(panel, egui::Sense::click_and_drag());
            resp.widget_info(|| {
                egui::WidgetInfo::labeled(
                    egui::WidgetType::Button,
                    resp.enabled(),
                    "Timeline overview",
                )
            });
            if resp.clicked() || resp.dragged_by(egui::PointerButton::Primary) {
                if let Some(p) = resp.interact_pointer_pos() {
                    let f = f64::from(((p.x - rect.left()) / rect.width()).clamp(0.0, 1.0));
                    app.t_left = f * span - (t1 - t0) / 2.0;
                    let n = app.tr.lanes.len().max(1) as f32;
                    // invert `lane_frac`
                    let g = ((p.y - rect.top()) / rect.height()).clamp(0.0, 1.0);
                    let lane = g * g * n;
                    let rows = app.canvas_h.max(1.0) / app.row_h.max(0.01);
                    app.scroll = (lane - rows / 2.0).max(0.0) * app.row_h;
                }
            }
            resp.context_menu(|ui| overview_controls(app, ui));
            resp.on_hover_text(
                "Drag to center time and lanes. Right-click for zoom controls and Reset view.\nOver the timeline: Ctrl+wheel changes lane height; Ctrl+Shift+wheel or Cmd+wheel zooms time.",
            );
        });
}

/// The main canvas: timeline + scrollbars + hover. `nav` carries a
/// navigation request produced by a panel this frame.
pub fn show_canvas(app: &mut Ready, root: &mut egui::Ui, nav: Option<usize>) {
    let ctx = &root.ctx().clone();
    egui::CentralPanel::default()
        .frame(egui::Frame::NONE.fill(colors::PLOT))
        .show(root, |ui| {
            let full = ui.available_rect_before_wrap();
            let sb = SB_W;
            let ruler_h = 22.0;
            let gutter = if app.show_gutter { GUTTER_W } else { 0.0 };
            let conc_h = if app.show_conc { 30.0 } else { 0.0 };
            let head_h = ruler_h + conc_h;
            let size = canvas_size(full, gutter, head_h);
            let (width, view_h) = (size.x, size.y);
            let plot_left = full.left() + gutter;
            app.canvas_x0 = plot_left;
            app.canvas_w = width;
            app.canvas_y0 = full.top() + head_h;
            app.canvas_h = view_h;
            if width == 0.0 || view_h == 0.0 {
                return;
            }
            let rect = egui::Rect::from_min_max(
                full.min,
                egui::pos2(full.right() - sb, full.bottom() - sb),
            );
            let resp = ui.allocate_rect(rect, egui::Sense::click_and_drag());
            let painter = ui.painter_at(full);

            if let Some(idx) = nav {
                app.navigate(idx, width, view_h);
            }

            if resp.dragged() {
                let d = resp.drag_delta();
                app.t_left -= d.x as f64 * app.upp;
                app.scroll = (app.scroll - d.y).max(0.0);
            }
            // Only the layer under the pointer gets wheel/pinch/hover:
            // egui clears `hovered()` when a window occludes this rect,
            // so scrolling a popup never pans the timeline underneath.
            let over_canvas = resp.hovered();
            let (scroll_delta, pinch, pointer_raw, wheel) = ui.input(|i| {
                (
                    i.smooth_scroll_delta,
                    pinch_zoom(i),
                    i.pointer.hover_pos(),
                    wheel_zoom(&i.events),
                )
            });
            let pointer = if over_canvas { pointer_raw } else { None };
            let scroll_delta = if over_canvas && !wheel.handled {
                scroll_delta
            } else {
                egui::Vec2::ZERO
            };
            let pinch = if over_canvas { pinch } else { 1.0 };
            let wheel = if over_canvas {
                wheel
            } else {
                WheelZoom::default()
            };
            if scroll_delta != egui::Vec2::ZERO {
                app.scroll = (app.scroll - scroll_delta.y).max(0.0);
                app.t_left -= scroll_delta.x as f64 * app.upp;
            }
            apply_zoom_input(
                app,
                wheel,
                pinch,
                egui::vec2(
                    pointer.map(|p| p.x - plot_left).unwrap_or(width / 2.0),
                    pointer
                        .map(|p| p.y - (rect.top() + head_h))
                        .unwrap_or(view_h / 2.0),
                ),
            );
            let mut jump = 0isize;
            let mut back = false;
            // what the View menu asked for since the last frame, and then what the keys ask
            let mut acts = std::mem::take(&mut app.view_acts);
            let typing = ctx.egui_wants_keyboard_input() && ctx.memory(|m| m.focused().is_some());
            ui.input(|i| {
                // Every timeline binding is a bare character, and the Find
                // overlay is an Area in this same viewport, so a keystroke
                // meant for a text field arrives here too — buck2 target
                // names are full of the hyphen that zooms out.
                if typing {
                    return;
                }
                acts.extend(ViewAct::pressed(i));
                // `key_pressed` ignores modifiers, so without the carve-out
                // the ⇧Esc that closes every popup would also drop the
                // selection the popups were opened from.
                if i.key_pressed(egui::Key::Escape) && !i.modifiers.shift {
                    app.clear_selection();
                    app.anc_set = None;
                    app.ctx_menu = None;
                }
                if i.key_pressed(egui::Key::Questionmark) || i.key_pressed(egui::Key::Slash) {
                    app.panels.help = true;
                }
                if i.key_pressed(egui::Key::ArrowLeft) {
                    app.t_left -= app.upp * width as f64 / 3.0;
                }
                if i.key_pressed(egui::Key::ArrowRight) {
                    app.t_left += app.upp * width as f64 / 3.0;
                }
                if i.key_pressed(egui::Key::ArrowUp) {
                    app.scroll = (app.scroll - app.row_h * 6.0).max(0.0);
                }
                if i.key_pressed(egui::Key::ArrowDown) {
                    app.scroll += app.row_h * 6.0;
                }
            });
            for act in acts {
                match act {
                    ViewAct::ZoomIn => app.zoom_at(1.6, width / 2.0),
                    ViewAct::ZoomOut => app.zoom_at(1.0 / 1.6, width / 2.0),
                    // the vertical pair: `+`/`-` stretch time, `]`/`[` stretch the lanes.
                    // Anchored at the middle of the lane area so the rows under the eye stay
                    // put.
                    ViewAct::TallerRows => app.zoom_rows_at(1.3, view_h / 2.0),
                    ViewAct::ShorterRows => app.zoom_rows_at(1.0 / 1.3, view_h / 2.0),
                    ViewAct::FitTime | ViewAct::FitAll => {
                        app.t_left = 0.0;
                        app.upp = app.tr.span as f64 / f64::from(width.max(100.0));
                        // fits vertically too: the row height that puts every lane on screen
                        // at once, floored so the bars stay visible on a 57k-lane trace rather
                        // than collapsing to nothing
                        if act == ViewAct::FitAll {
                            app.scroll = 0.0;
                            app.row_h = (view_h / app.tr.lanes.len().max(1) as f32)
                                .clamp(ROW_H_MIN, ROW_H_MAX);
                        }
                    }
                    ViewAct::OutlineCriticalPath => {
                        if app.cp_set.is_some() {
                            app.cp_on = !app.cp_on;
                        }
                    }
                    ViewAct::NextMatch => jump = 1,
                    ViewAct::PreviousMatch => jump = -1,
                    ViewAct::Back => back = true,
                    // the window closes its popups itself
                    ViewAct::CloseEveryPopup => {}
                }
            }
            if jump != 0 {
                app.jump_match(jump, width, view_h);
            }
            if back {
                app.go_back(width, view_h);
            }
            app.clamp_view(width, view_h);

            // ruler
            painter.rect_filled(
                egui::Rect::from_min_size(
                    egui::pos2(plot_left, rect.top()),
                    egui::vec2(width, ruler_h),
                ),
                0.0,
                colors::RULER,
            );
            let raw = app.upp * 120.0;
            let mag = 10f64.powf(raw.log10().floor());
            let step = [1.0f64, 2.0, 5.0, 10.0]
                .iter()
                .map(|m| m * mag)
                .find(|s| *s >= raw)
                .unwrap_or(mag * 10.0);
            let first_tick = (app.t_left / step).floor() * step;
            let n_ticks = ((app.upp * f64::from(width) / step).ceil() as usize)
                .saturating_add(2)
                .min(4096);
            for tick in 0..n_ticks {
                let t = first_tick + tick as f64 * step;
                let x = plot_left + ((t - app.t_left) / app.upp) as f32;
                if x >= plot_left {
                    painter.vline(
                        x,
                        egui::Rangef::new(rect.top(), rect.bottom()),
                        egui::Stroke::new(0.5_f32, colors::RULER_LINE),
                    );
                    painter.text(
                        egui::pos2(x + 3.0, rect.top() + 3.0),
                        egui::Align2::LEFT_TOP,
                        fmt_us(t),
                        egui::FontId::proportional(10.0),
                        colors::RULER_INK,
                    );
                }
            }

            // concurrency strip: actions in flight over the visible window
            if app.show_conc && !app.conc.is_empty() {
                let top = rect.top() + ruler_h;
                let strip = egui::Rect::from_min_max(
                    egui::pos2(plot_left, top),
                    egui::pos2(rect.right(), top + conc_h),
                );
                painter.rect_filled(strip, 0.0, colors::INSET);
                let step_px = 2.0f32;
                let cols = (width / step_px).ceil() as usize;
                let mut peak = 0u32;
                let column = app.upp * f64::from(step_px);
                for c in 0..cols {
                    let t = app.t_left + app.upp * (c as f32 * step_px) as f64;
                    let v = match in_flight_in_column(&app.conc, app.conc_window, t, column) {
                        Some(most) => most,
                        // none is in flight before the first action or after the last
                        None if (0.0..app.tr.span as f64).contains(&t) => 0,
                        None => continue,
                    };
                    peak = peak.max(v);
                    let h = (v as f32 / app.conc_max as f32) * (conc_h - 4.0);
                    let x = plot_left + c as f32 * step_px;
                    painter.rect_filled(
                        egui::Rect::from_min_max(
                            egui::pos2(x, strip.bottom() - h - 1.0),
                            egui::pos2(x + step_px - 0.4, strip.bottom() - 1.0),
                        ),
                        0.0,
                        colors::IN_FLIGHT,
                    );
                }
                // The lane range belongs on this line because it is the
                // answer to "why doesn't the overview match what I see":
                // a 57k-lane build puts about a dozen rows on screen, so
                // the timeline is a keyhole and the overview is the wall.
                let l0 = (app.scroll / app.row_h) as usize;
                let n_lanes = app.tr.lanes.len();
                let l1 = (l0 + (view_h / app.row_h).ceil() as usize).min(n_lanes);
                painter.text(
                    egui::pos2(plot_left + 4.0, strip.top() + 1.0),
                    egui::Align2::LEFT_TOP,
                    format!(
                        "in flight — {}   ·   lanes {}–{} of {}",
                        in_flight_said(&app.conc, peak, app.tr.at_once.all),
                        l0,
                        l1.saturating_sub(1),
                        humanize::count(n_lanes as u64),
                    ),
                    egui::FontId::proportional(9.0),
                    colors::CAPTION,
                );
            }

            // lanes
            let lane_top = (app.scroll / app.row_h) as usize;
            let rows = (view_h / app.row_h).ceil() as usize + 1;
            let plot_top = rect.top() + head_h;
            // Everything that scrolls is painted through here. The topmost
            // row only starts at `plot_top` when the scroll offset happens to
            // be a whole number of rows; the rest of the time it begins above
            // it, and unclipped it paints straight over the in-flight strip —
            // at a tall row height it hides the strip entirely. The last row
            // runs off the bottom edge onto the scrollbar for the same reason.
            let plot_painter = painter.with_clip_rect(egui::Rect::from_min_max(
                egui::pos2(rect.left(), plot_top),
                egui::pos2(rect.right(), rect.bottom()),
            ));
            let y_off = rect.top() + head_h - (app.scroll - lane_top as f32 * app.row_h);
            let matches = app.matches.as_deref();
            let selected = app.selected;
            let cp_set = if app.cp_on { app.cp_set.as_ref() } else { None };
            let anc_set = app.anc_set.as_ref();
            let row_h = app.row_h;
            let label_font_size = action_label_font_size(row_h);
            let mut labels: Vec<BarLabel> = Vec::new();
            let mut want_light = WantLight::default();
            // which colour of a bar wants the light ink: worked out once, not for every bar
            let light_class: [bool; config::CLASS_N] =
                std::array::from_fn(|class| !config::is_light(config::class_color(class)));
            let light_failed = !config::is_light(fail_color());
            let held = held_fill();
            let held_wants_light = !config::is_light(held);
            // idx, x0, x1, y, base color (the exec segment's own color), row, and whether
            // that colour wants the light ink
            let mut wide: Vec<(usize, f32, f32, f32, egui::Color32, usize, bool)> = Vec::new();
            let acts = &app.tr.acts;
            let names = &app.tr.names;
            let (painted, _merged) = cull(
                &app.tr,
                app.t_left,
                app.upp,
                lane_top,
                rows,
                width,
                |idx, x0, x1, row| {
                    let a = acts[idx];
                    let y = y_off + row as f32 * row_h;
                    let mut c = config::class_color(a.color as usize);
                    if a.flags & F_FAILED != 0 {
                        c = fail_color();
                    }
                    let dimmed = matches.map(|m| !m[idx]).unwrap_or(false);
                    if dimmed {
                        c = colors::left_out(c);
                    }
                    let r = egui::Rect::from_min_max(
                        egui::pos2(plot_left + x0, y),
                        egui::pos2(plot_left + x1.max(x0 + 0.8), y + row_h - 1.5),
                    );
                    // a step of the command itself has no stages to draw in it: all of its
                    // bar is what the log recorded, in its own colour from end to end
                    let seg_ok = !dimmed
                        && a.flags & F_STEP == 0
                        && a.dur as f64 / app.upp >= f64::from(SEG_MIN_PX);
                    plot_painter.rect_filled(r, 1.0, if seg_ok { stage_tail() } else { c });
                    if a.flags & F_CACHE_HIT != 0 && !dimmed && !seg_ok && x1 - x0 > 3.0 {
                        plot_painter.rect_filled(
                            egui::Rect::from_min_max(
                                egui::pos2(r.left(), r.top()),
                                egui::pos2(r.right(), r.top() + 2.0),
                            ),
                            0.0,
                            colors::cache_hit_sheen(),
                        );
                    }
                    if a.flags & F_CACHE_HIT != 0 && x1 - x0 > 2.0 {
                        plot_painter.rect_stroke(
                            r,
                            1.0,
                            egui::Stroke::new(1.0_f32, cache_outline()),
                            egui::StrokeKind::Outside,
                        );
                    }
                    if let Some(ansl) = anc_set {
                        if ansl.contains(&idx) {
                            plot_painter.rect_stroke(
                                r.expand(1.0),
                                1.0,
                                egui::Stroke::new(1.5_f32, anc_color()),
                                egui::StrokeKind::Outside,
                            );
                        }
                    }
                    if let Some(cps) = cp_set {
                        if cps.contains(&idx) {
                            plot_painter.rect_stroke(
                                r.expand(1.0),
                                1.0,
                                egui::Stroke::new(1.5_f32, cp_outline()),
                                egui::StrokeKind::Outside,
                            );
                        }
                    }
                    if selected == Some(idx) {
                        // tint the WHOLE extent: pale leading stage
                        // segments otherwise read as background
                        plot_painter.rect_filled(r, 1.0, colors::selected_tint(flash_color()));
                        plot_painter.rect_stroke(
                            r.expand(1.5),
                            1.0,
                            egui::Stroke::new(2.0_f32, flash_color()),
                            egui::StrokeKind::Outside,
                        );
                    }
                    // Failure is action status, not positioned activity. Keep
                    // it visible even when the interior has no observations.
                    // Inside leaves cache and selection outlines independent.
                    if a.flags & F_FAILED != 0 {
                        plot_painter.rect_stroke(
                            r,
                            1.0,
                            egui::Stroke::new(1.0_f32, c),
                            egui::StrokeKind::Inside,
                        );
                    }
                    // A dimmed bar is all but see-through: what is under a name there is the
                    // plot's own background.
                    let light = !dimmed
                        && if a.flags & F_FAILED != 0 {
                            light_failed
                        } else {
                            light_class[(a.color as usize).min(config::CLASS_N - 1)]
                        };
                    if seg_ok {
                        wide.push((idx, plot_left + x0, plot_left + x1, y, c, row, light));
                    } else if light {
                        // a bar with no stages drawn in it is its own colour from end to end
                        want_light.painted(row, r.x_range());
                    }
                    if x1 - x0 > 48.0 && label_font_size.is_some() {
                        // the bars of a row are painted from left to right
                        if let Some(before) = labels.last_mut().filter(|before| before.row == row) {
                            before.until = r.left();
                        }
                        labels.push(BarLabel {
                            pos: egui::pos2(r.left() + 3.0, r.center().y),
                            text: bar_label(&names[a.name as usize], a.flags).to_owned(),
                            row,
                            until: f32::INFINITY,
                        });
                    }
                },
            );
            // Only client-clock observations have positions. Negative cache
            // entries survive eviction so uninstrumented bars are not reread.
            {
                let mut reading = ReadThisFrame::default();
                let mut need_repaint = false;
                let on_screen: HashSet<_> = wide.iter().map(|&(idx, ..)| idx).collect();
                let pixels = ctx.pixels_per_point();
                for &(idx, bar_left, bar_right, y, base, row, light) in &wide {
                    if app.activity_state[idx] == 0 && reading.another(app.activity_read_limit) {
                        let a = app.tr.acts[idx];
                        let spans = reading.read(|| {
                            load_full(&app.tr, a.off, a.len)
                                .map(|record| {
                                    crate::activity::Activity::from_record(&record).stretches()
                                })
                                .unwrap_or_default()
                        });
                        app.activity_state[idx] = if spans.is_empty() { 1 } else { 2 };
                        if !spans.is_empty() {
                            const MAX_CACHED_INTERVALS: usize = 65_536;
                            make_activity_room(
                                &mut app.activity_cache,
                                &mut app.activity_cache_intervals,
                                &mut app.activity_state,
                                spans.len(),
                                MAX_CACHED_INTERVALS,
                                &on_screen,
                            );
                            app.activity_cache_intervals += spans.len();
                            app.activity_cache.insert(idx, spans);
                        }
                    } else if app.activity_state[idx] == 0 {
                        need_repaint = true;
                        continue;
                    }
                    let Some(spans) = app.activity_cache.get(&idx) else {
                        continue;
                    };
                    let action_start = app.tr.acts[idx].ts as f64;
                    // In pixels of the screen from its left edge, which is what is painted
                    // on: a point of the window is more than a pixel on a dense screen and
                    // in a window that is zoomed, and the plot can start within a pixel.
                    let place = |start: i64, end: i64| {
                        let (x0, x1) = interval_pixels(
                            action_start + start as f64,
                            action_start + end as f64,
                            app.t_left,
                            app.upp,
                            width,
                        )?;
                        Some(((plot_left + x0) * pixels, (plot_left + x1) * pixels))
                    };
                    let bar = (bar_left * pixels, bar_right * pixels);
                    // The rows of pixels that the stretches of the bar are painted on, whole
                    // ones: the library ends a narrow rect, which it draws as a line, on
                    // other rows than a wide one unless both are given whole pixels.
                    let on_pixels = |y: f32| (y * pixels).round() / pixels;
                    let rows = egui::Rangef::new(on_pixels(y + 1.0), on_pixels(y + row_h - 2.5));
                    // the column of pixels that is being painted by shares, and what it is so far
                    let mut column: Option<(egui::Rangef, egui::Color32)> = None;
                    let paint = |x0: f32, x1: f32, stretch, share: Option<f32>, starts: f32| {
                        let across = egui::Rangef::new(x0 / pixels, x1 / pixels);
                        let rect = egui::Rect::from_x_y_ranges(across, rows);
                        // What the stretch is in, and whether the usual ink of a name is
                        // hard to read on that. A state that was cancelled is among what
                        // was going on, so the bar's own colour is under its hatching.
                        let (fill, wants_light) = match stretch {
                            Stretch::Worked => (base, light),
                            Stretch::Lost => (base, false),
                            Stretch::Waited | Stretch::Discarded => {
                                (colors::not_at_work(base, stage_tail()), false)
                            }
                            Stretch::Held => (held, held_wants_light),
                        };
                        // What a kind has of a column of pixels is painted as faint as
                        // leaves it its share, and hatched in the lines of its bar, which
                        // go on from one column to the next.
                        let (opacity, lines_from) = match share {
                            Some(opacity) => (opacity, bar_left),
                            None => (1.0, starts / pixels),
                        };
                        if stretch != Stretch::Lost {
                            plot_painter.rect_filled(rect, 0.0, colors::of_a_share(fill, opacity));
                        }
                        let hatched =
                            matches!(stretch, Stretch::Lost | Stretch::Discarded | Stretch::Held);
                        if hatched && share.is_none_or(is_hatched_at) {
                            widgets::hatch_part(&plot_painter, rect, fill, lines_from);
                        }
                        match share {
                            None if wants_light => want_light.painted(row, across),
                            None => {}
                            // The name of the bar is in the ink for what the column ends up
                            // as: the ground of the bar with each of its kinds over it.
                            Some(opacity) => {
                                let so_far = match column.take() {
                                    Some((of, colour)) if of == across => colour,
                                    Some((of, colour)) => {
                                        want_light.painted_in(row, of, colour);
                                        stage_tail()
                                    }
                                    None => stage_tail(),
                                };
                                column =
                                    Some((across, colors::under_a_share(so_far, fill, opacity)));
                            }
                        }
                    };
                    each_stretch_to_paint(spans, bar, place, paint);
                    if let Some((of, colour)) = column {
                        want_light.painted_in(row, of, colour);
                    }
                }
                // a bar in view is not read yet: the next frame reads on
                if need_repaint {
                    ctx.request_repaint_after(Duration::from_millis(30));
                }
            }
            for label in labels {
                let font = egui::FontId::proportional(
                    label_font_size.expect("labels require readable row height"),
                );
                // The words lie over stretches of a bar's colour on which the usual ink is hard
                // to read, and over the paler stretches between them. Each run of the words is
                // drawn in the ink that suits what is under it.
                let galley =
                    plot_painter.layout_no_wrap(label.text, font, egui::Color32::PLACEHOLDER);
                let at = egui::Align2::LEFT_CENTER.anchor_size(label.pos, galley.size());
                let words = egui::Rangef::new(at.left(), at.right().min(label.until));
                let runs = want_light.runs(label.row, words);
                if words.max == at.right() && runs.iter().all(|(_, light)| !light) {
                    plot_painter.galley(at.min, galley, colors::BAR_NAME);
                    continue;
                }
                for (run, light) in runs {
                    plot_painter
                        .with_clip_rect(egui::Rect::from_x_y_ranges(run, at.y_range()))
                        .galley(
                            at.min,
                            galley.clone(),
                            if light {
                                colors::BAR_NAME_LIGHT
                            } else {
                                colors::BAR_NAME
                            },
                        );
                }
            }
            app.painted = painted;

            // lane gutter
            if app.show_gutter {
                let g = egui::Rect::from_min_max(
                    egui::pos2(rect.left(), plot_top),
                    egui::pos2(plot_left, rect.bottom()),
                );
                plot_painter.rect_filled(g, 0.0, gutter_fill());
                let inks = GutterInks::on(gutter_fill());
                painter.vline(
                    plot_left,
                    egui::Rangef::new(rect.top(), rect.bottom()),
                    egui::Stroke::new(1.0_f32, colors::GUTTER_EDGE),
                );
                let label_every = if app.row_h >= 11.0 { 1 } else { 4 };
                for row in 0..rows {
                    let li = lane_top + row;
                    if li >= app.tr.lanes.len() {
                        break;
                    }
                    let y = y_off + row as f32 * app.row_h;
                    let band = app
                        .tr
                        .bands
                        .iter()
                        .find(|b| li as u32 >= b.base && (li as u32) < b.base + b.nrows);
                    let num_pos = egui::pos2(plot_left - 5.0, y + app.row_h / 2.0 - 0.5);
                    let num_font = egui::FontId::proportional((app.row_h - 3.0).clamp(7.0, 10.0));
                    match band.filter(|b| b.base > 0 && li as u32 == b.base) {
                        // a band after the first opens with a rule across
                        // the plot and its name where the row number would
                        // go; the first band's name is the corner label
                        Some(b) => {
                            plot_painter.hline(
                                egui::Rangef::new(rect.left(), rect.right()),
                                y,
                                egui::Stroke::new(1.0_f32, colors::GROUP_LINE),
                            );
                            plot_painter.text(
                                num_pos,
                                egui::Align2::RIGHT_CENTER,
                                &b.gutter,
                                num_font,
                                inks.group,
                            );
                        }
                        None => {
                            if !li.is_multiple_of(label_every) {
                                continue;
                            }
                            plot_painter.text(
                                num_pos,
                                egui::Align2::RIGHT_CENTER,
                                format!("{li}"),
                                num_font,
                                inks.number,
                            );
                        }
                    }
                }
                // The corner above the gutter is not the gutter: it is the timeline's own
                // ground, which no settings file changes, so this caption has the usual ink.
                painter.text(
                    egui::pos2(rect.left() + 4.0, rect.top() + 4.0),
                    egui::Align2::LEFT_TOP,
                    "lane (packed)",
                    egui::FontId::proportional(9.0),
                    colors::CAPTION,
                );
            }

            // The head above this line is fixed and the plot below it is
            // clipped to it, so a row scrolled to a fraction gets cut off
            // here; the rule is what makes that read as a pane edge.
            painter.hline(
                egui::Rangef::new(rect.left(), rect.right()),
                plot_top,
                egui::Stroke::new(1.0_f32, colors::HEAD_LINE),
            );

            // scroll bars
            let total_h = app.tr.lanes.len() as f32 * app.row_h;
            let vtrack = egui::Rect::from_min_max(
                egui::pos2(full.right() - sb, full.top() + head_h),
                egui::pos2(full.right(), full.bottom() - sb),
            );
            painter.rect_filled(vtrack, 0.0, colors::SCROLL_TRACK);
            let (vpos, vfrac) = thumb(
                f64::from(app.scroll),
                f64::from(view_h),
                f64::from(total_h),
                0.02,
                0.0,
            );
            let vthumb = egui::Rect::from_min_max(
                egui::pos2(vtrack.left() + 2.0, vtrack.top() + vpos * vtrack.height()),
                egui::pos2(
                    vtrack.right() - 2.0,
                    vtrack.top() + (vpos + vfrac).min(1.0) * vtrack.height(),
                ),
            );
            let vresp = ui.allocate_rect(vtrack, egui::Sense::click_and_drag());
            if vresp.dragged() || vresp.clicked() {
                if let Some(p) = vresp.interact_pointer_pos() {
                    let f = ((p.y - vtrack.top()) / vtrack.height() - vfrac / 2.0)
                        .clamp(0.0, 1.0 - vfrac);
                    app.scroll = f * total_h;
                }
            }
            painter.rect_filled(vthumb, 3.0, colors::SCROLL_THUMB);

            let total_w_us = app.tr.span as f64;
            // Same rule as the minimap: `hpos`/`hfrac` are fractions of
            // the *plot*, so the track they are painted on has to be the
            // plot's x range. Spanning the window instead put the thumb a
            // whole gutter left of the time it claimed to point at.
            let htrack = egui::Rect::from_min_max(
                egui::pos2(plot_left, full.bottom() - sb),
                egui::pos2(rect.right(), full.bottom()),
            );
            painter.rect_filled(htrack, 0.0, colors::SCROLL_TRACK);
            let view_us = app.upp * width as f64;
            let (hpos, hfrac) = thumb(app.t_left, view_us, total_w_us, 0.005, -0.5);
            let hthumb = egui::Rect::from_min_max(
                egui::pos2(
                    htrack.left() + hpos.max(0.0) * htrack.width(),
                    htrack.top() + 2.0,
                ),
                egui::pos2(
                    htrack.left() + ((hpos + hfrac).clamp(0.0, 1.0)) * htrack.width(),
                    htrack.bottom() - 2.0,
                ),
            );
            let hresp = ui.allocate_rect(htrack, egui::Sense::click_and_drag());
            if hresp.dragged() || hresp.clicked() {
                if let Some(p) = hresp.interact_pointer_pos() {
                    // mirror the vertical bar: the thumb centre cannot
                    // pass the right edge
                    let f = ((p.x - htrack.left()) / htrack.width() - hfrac / 2.0)
                        .clamp(0.0, 1.0 - hfrac);
                    app.t_left = f as f64 * total_w_us;
                }
            }
            painter.rect_filled(hthumb, 3.0, colors::SCROLL_THUMB);

            // hover / click
            if let Some(p) = pointer {
                if rect.contains(p) && p.x > plot_left && p.y > plot_top {
                    let li = lane_top + ((p.y - y_off) / row_h).max(0.0) as usize;
                    let t_at = app.t_left + app.upp * (p.x - plot_left) as f64;
                    if li < app.tr.lanes.len() {
                        let l = &app.tr.lanes[li];
                        let slice = &app.tr.acts[l.start as usize..l.end as usize];
                        let hi = slice.partition_point(|a| a.ts as f64 <= t_at);
                        let hit = slice[..hi]
                            .last()
                            .filter(|a| a.ts.saturating_add(a.dur) as f64 >= t_at)
                            .map(|a| (hi - 1, a));
                        if let Some((k, a)) = hit {
                            let (a, hit_idx) = (*a, l.start as usize + k);
                            // the bar's name, when it started and how long it took, and
                            // then only what this bar has besides work
                            if app.bar_has.as_ref().is_none_or(|(of, _)| *of != hit_idx) {
                                let record = load_full(&app.tr, a.off, a.len);
                                let has = record.map(|record| detail::bar_has(&record["args"]));
                                app.bar_has = Some((hit_idx, has.unwrap_or_default()));
                            }
                            let origin = app.tr.run_origin_us(app.run_id.as_deref());
                            let started = a.ts.saturating_add(app.tr.t0_abs.saturating_sub(origin));
                            let from = app.tr.origin();
                            egui::Tooltip::always_open(
                                ctx.clone(),
                                ui.layer_id(),
                                egui::Id::new("tip"),
                                egui::PopupAnchor::Pointer,
                            )
                            .show(|ui: &mut egui::Ui| {
                                // room for a long name: the note is as wide as its lines
                                ui.set_max_width(460.0);
                                ui.label(
                                    egui::RichText::new(&app.tr.names[a.name as usize])
                                        .monospace()
                                        .size(11.0),
                                );
                                let said = |line: &str| egui::RichText::new(line).size(11.0);
                                ui.label(said(&detail::bar_took(started, a.dur, from)));
                                for line in app.bar_has.iter().flat_map(|(_, has)| has) {
                                    ui.label(said(line));
                                }
                            });
                            if resp.clicked() {
                                app.select(hit_idx);
                            }
                            if resp.secondary_clicked() {
                                app.ctx_menu = Some((hit_idx, widgets::MenuAt::open(ctx, p)));
                            }
                        }
                    }
                }
            }
        });
}

#[cfg(test)]
mod tests {
    #[test]
    fn unpositioned_failure_keeps_status_without_hiding_cache_or_selection() {
        for flags in [0, F_FAILED, F_FAILED | F_CACHE_HIT] {
            for selected in [false, true] {
                let mut app = one_bar_app(1_000_000);
                std::sync::Arc::get_mut(&mut app.tr).unwrap().acts[0].flags = flags;
                app.activity_state[0] = 1; // known absence of positioned intervals
                app.selected = selected.then_some(0);
                let ctx = egui::Context::default();
                let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                    show_canvas(&mut app, ui, None);
                });
                output.textures_delta.clear();
                let rects: Vec<_> = output
                    .shapes
                    .iter()
                    .filter_map(|s| match &s.shape {
                        egui::Shape::Rect(r) => Some(r),
                        _ => None,
                    })
                    .collect();
                let bar = rects
                    .iter()
                    .find(|r| r.fill == stage_tail())
                    .expect("missing activity retains a neutral interior");
                assert!(bar.rect.width() >= SEG_MIN_PX);
                let failure = rects.iter().find(|r| {
                    r.rect == bar.rect
                        && r.stroke.color == fail_color()
                        && r.stroke_kind == egui::StrokeKind::Inside
                });
                assert_eq!(failure.is_some(), flags & F_FAILED != 0);
                assert_eq!(
                    rects.iter().any(|r| {
                        r.rect == bar.rect
                            && r.stroke.color == cache_outline()
                            && r.stroke_kind == egui::StrokeKind::Outside
                    }),
                    flags & F_CACHE_HIT != 0,
                );
                assert_eq!(
                    rects.iter().any(|r| {
                        r.rect == bar.rect.expand(1.5)
                            && r.stroke.color == flash_color()
                            && r.stroke_kind == egui::StrokeKind::Outside
                    }),
                    selected,
                );
            }
        }
    }

    /// A bar is in its own colour where its command was at work. For as long as the command
    /// waited for a slot on the build machine it is in a paler tint of that colour, with no
    /// hatch: a hatch is for what was held, discarded or cancelled.
    #[test]
    fn a_bar_is_pale_and_not_hatched_while_its_command_waits_for_a_local_slot() {
        // an action of ten seconds: in the queue for six of them, and then its run
        let row = serde_json::json!({
            "ph": "X", "cat": "recipe", "name": "a.cpp", "ts": 0, "dur": 10_000_000,
            "args": {"activity": {"version": 1, "spans": [
                ["Local.Queued", 0, 6_000_000, false],
                ["Local.Execute", 6_000_000, 4_000_000, false],
            ]}},
        });
        // the file of the row is read again as the bar is drawn
        let (path, _scratch) = crate::scratch_path("waited.json");
        std::fs::write(&path, format!("[\n{row},\n")).unwrap();
        let mut app = Ready::new(parse::parse(path.to_str().unwrap()).unwrap(), None);
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            show_canvas(&mut app, ui, None);
        });
        output.textures_delta.clear();
        let rects: Vec<_> = output
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::Shape::Rect(r) => Some(r),
                _ => None,
            })
            .collect();
        let bar = rects
            .iter()
            .find(|r| r.fill == stage_tail())
            .expect("a bar that is wide enough has a pale ground")
            .rect;
        let within = |fill: egui::Color32| -> Vec<egui::Rect> {
            let filled = rects.iter().filter(|r| r.fill == fill);
            let inside = filled.filter(|r| bar.expand(0.5).contains_rect(r.rect));
            inside.map(|r| r.rect).collect()
        };
        let class = config::class_color(app.tr.acts[0].color as usize);
        let tint = colors::not_at_work(class, stage_tail());
        // The wait is the first six tenths of the bar, and the run is the rest. Each has
        // the columns of pixels that are all its own as one rect, and the two share the
        // column in which they meet.
        let waited = within(tint);
        let worked: Vec<egui::Rect> = within(class);
        let worked: Vec<_> = worked.into_iter().filter(|r| r.width() > 1.0).collect();
        assert_eq!((waited.len(), worked.len()), (1, 1));
        let met = bar.left() + 0.6 * bar.width();
        let near = |a: f32, b: f32| (a - b).abs() < 0.5;
        assert!(
            near(waited[0].left(), bar.left())
                && waited[0].right() == met.floor()
                && worked[0].left() == met.ceil()
                && near(worked[0].right(), bar.right()),
            "{waited:?} and {worked:?} in {bar:?}"
        );
        // That column is painted for the one that has more of it, and then for the other,
        // as opaque as its share of the column: the first is left the rest.
        let shared: Vec<_> = rects
            .iter()
            .filter(|r| r.rect.left() == met.floor() && r.rect.width() == 1.0)
            .collect();
        assert_eq!(shared.len(), 2, "{shared:?}");
        let wait = met - met.floor();
        assert!(
            0.05 < wait && wait < 0.95,
            "the two meet within a column: {met}"
        );
        let fills = if wait > 0.5 {
            [tint, colors::of_a_share(class, 1.0 - wait)]
        } else {
            [class, colors::of_a_share(tint, wait)]
        };
        assert_eq!([shared[0].fill, shared[1].fill], fills);
        // no line is in the stroke of hatching over anything that the bar is filled with
        let strokes = [class, tint, stage_tail()].map(colors::hatch_on);
        let hatch = |s: &egui::epaint::ClippedShape| match &s.shape {
            egui::Shape::LineSegment { stroke, .. } => strokes.contains(&stroke.color),
            _ => false,
        };
        assert!(!output.shapes.iter().any(hatch));
    }

    #[test]
    fn positioned_geometry_clips_edges_without_rescaling_the_interval() {
        assert_eq!(
            super::interval_pixels(20.0, 50.0, 30.0, 1.0, 100.0),
            Some((-4.0, 20.0))
        );
        assert_eq!(
            super::interval_pixels(1.0e15 + 50.0, 1.0e15 + 75.0, 1.0e15, 1.0, 100.0),
            Some((50.0, 75.0))
        );
        assert_eq!(super::interval_pixels(200.0, 250.0, 0.0, 1.0, 100.0), None);
    }

    #[test]
    fn measured_zero_stage_array_is_not_missing() {
        assert_eq!(
            super::stages_from_record(&serde_json::json!({"args":{"stages":{"execute_us":0}}})),
            Some([0; crate::detail::STAGE_N])
        );
        assert_eq!(
            super::stages_from_record(&serde_json::json!({"args":{}})),
            None
        );
    }

    use std::collections::BTreeSet;

    use super::*;
    use crate::gui::tests::one_bar_app;
    use crate::parse;

    /// A name runs on past the end of its bar. What it is to be read on is kept by row, so
    /// that the part of it over a later bar of the row is in the ink for that bar.
    #[test]
    fn a_name_is_light_over_any_bar_of_its_row_that_wants_the_light_ink() {
        let r = egui::Rangef::new;
        let blue = egui::Color32::from_rgb(0x00, 0x72, 0xb2);
        let pale = egui::Color32::from_rgb(0xcc, 0x79, 0xa7);
        assert!(!config::is_light(blue));
        assert!(config::is_light(pale));
        assert!(config::is_light(colors::PLOT));
        let mut want_light = WantLight::default();
        // row 3: a pale bar from 100 to 160, which is not noted, and then two blue bars end
        // to end
        want_light.painted(3, r(160.0, 200.0));
        want_light.painted(3, r(200.0, 240.0));
        assert_eq!(
            want_light.runs(3, r(103.0, 300.0)),
            [
                (r(103.0, 160.0), false),
                (r(160.0, 240.0), true),
                (r(240.0, 300.0), false),
            ],
            "the name of the pale bar is light over the blue bars after it, in one run"
        );
        assert_eq!(
            want_light.runs(4, r(103.0, 300.0)),
            [(r(103.0, 300.0), false)],
            "another row has nothing that wants the light ink"
        );
    }

    /// A settings file can make the gutter any colour. What is written on it is read there.
    #[test]
    fn what_is_written_on_the_gutter_is_read_on_a_gutter_of_any_colour() {
        let [red, green, blue] = config::UI_COLORS[config::UI_GUTTER].1;
        let built_in = GutterInks::on(egui::Color32::from_rgb(red, green, blue));
        assert_eq!(
            [built_in.caption, built_in.group, built_in.number],
            [colors::CAPTION, colors::GROUP_NAME, colors::LANE_NUMBER],
            "on the built-in gutter each ink is the one the window has for it"
        );
        for gutter in [
            egui::Color32::from_gray(0x30),
            egui::Color32::from_gray(0x80),
            egui::Color32::BLACK,
            egui::Color32::WHITE,
            egui::Color32::from_rgb(0xcc, 0x33, 0x33),
        ] {
            let inks = GutterInks::on(gutter);
            for (ink, what) in [
                (inks.caption, "a caption"),
                (inks.group, "the name of a group"),
                (inks.number, "the number of a lane"),
            ] {
                let contrast = config::contrast(ink, gutter);
                assert!(
                    contrast >= looks::READABLE,
                    "{what} on a gutter of {gutter:?} is {ink:?}, at {contrast:.2}"
                );
            }
        }
        // the window's own ink for a caption is the very colour of a gutter that dark
        assert_eq!(colors::CAPTION, egui::Color32::from_gray(0x30));
    }

    #[test]
    fn a_label_is_split_where_the_bars_own_colour_starts_and_ends() {
        let r = egui::Rangef::new;
        assert_eq!(label_runs(r(10.0, 100.0), &[]), [(r(10.0, 100.0), false)]);
        assert_eq!(
            label_runs(
                r(10.0, 100.0),
                &[r(50.0, 70.0), r(0.0, 30.0), r(200.0, 300.0)]
            ),
            [
                (r(10.0, 30.0), true),
                (r(30.0, 50.0), false),
                (r(50.0, 70.0), true),
                (r(70.0, 100.0), false),
            ],
            "stretches are taken from left to right, and only where the words are"
        );
        assert_eq!(
            label_runs(r(10.0, 100.0), &[r(20.0, 60.0), r(40.0, 80.0)]),
            [
                (r(10.0, 20.0), false),
                (r(20.0, 60.0), true),
                (r(60.0, 80.0), true),
                (r(80.0, 100.0), false),
            ],
            "stretches that overlap leave no run counted twice"
        );
        assert_eq!(
            label_runs(r(10.0, 100.0), &[r(0.0, 500.0)]),
            [(r(10.0, 100.0), true)]
        );
    }

    #[test]
    fn a_bars_label_is_readable_on_every_class_colour() {
        for (scheme, palette) in [
            ("default", config::Palette::builtin()),
            (
                "color-vision-deficiency",
                config::Palette::color_vision_deficiency(),
            ),
        ] {
            for (class, [r, g, b]) in palette.class.into_iter().enumerate() {
                let colour = egui::Color32::from_rgb(r, g, b);
                let ink = config::readable_on(colour, colors::BAR_NAME, colors::BAR_NAME_LIGHT);
                assert!(
                    config::contrast(ink, colour) >= 4.0,
                    "{scheme}: a label on class {class} is {:.1} to 1",
                    config::contrast(ink, colour)
                );
            }
        }
    }

    #[test]
    fn activity_cache_evicts_only_off_screen_entries() {
        let mut cache: HashMap<_, _> = (0..10)
            .map(|i| (i, vec![(0, 1, Stretch::Worked); 10]))
            .collect();
        let mut total = 100;
        let mut state = vec![2; 10];
        let on_screen = (0..5).collect();
        make_activity_room(&mut cache, &mut total, &mut state, 30, 100, &on_screen);
        assert_eq!(total, 70);
        for (i, &status) in state.iter().enumerate() {
            if i < 5 {
                assert!(cache.contains_key(&i));
            }
            assert_eq!(status, if cache.contains_key(&i) { 2 } else { 0 });
        }
    }

    #[test]
    fn visible_activity_working_set_can_exceed_the_soft_cap() {
        let mut cache: HashMap<_, _> = (0..10)
            .map(|i| (i, vec![(0, 1, Stretch::Worked); 10]))
            .collect();
        let mut total = 100;
        let mut state = vec![2; 10];
        let on_screen = (0..10).collect();
        make_activity_room(&mut cache, &mut total, &mut state, 30, 100, &on_screen);
        assert_eq!(cache.len(), 10);
        assert_eq!(total, 100);
        assert_eq!(state, vec![2; 10]);
    }

    /// A frame reads the stretches of one bar whatever the time, so that a view is filled
    /// in however long its frames are, and then reads on for as long as its limit says.
    /// The limit is on the time of reading alone: what a frame does between two bars,
    /// which is to paint them, takes none of it.
    #[test]
    fn a_frame_reads_one_bar_whatever_the_time_and_counts_the_time_of_reading_alone() {
        // the first bar with no time at all for reading, and no other
        let mut frame = ReadThisFrame::default();
        assert!(frame.another(Duration::ZERO));
        assert_eq!(frame.read(|| 7), 7);
        assert!(!frame.another(Duration::ZERO));

        // a frame that is longer than the limit by what is not reading reads on
        let limit = Duration::from_millis(50);
        let mut frame = ReadThisFrame::default();
        frame.read(|| ());
        std::thread::sleep(2 * limit);
        assert!(frame.another(limit), "reading took {:?}", frame.took);
        // and one whose reading is longer than the limit does not
        frame.read(|| std::thread::sleep(2 * limit));
        assert!(!frame.another(limit), "reading took {:?}", frame.took);

        // so many bars to a frame at most, however little time they take
        let mut frame = ReadThisFrame::default();
        for _ in 0..ReadThisFrame::BARS {
            assert!(frame.another(Duration::MAX));
            frame.read(|| ());
        }
        assert!(!frame.another(Duration::MAX));
    }

    #[test]
    fn zero_sized_minimap_is_empty() {
        let app = one_bar_app(100);
        assert!(lane_time_map(&app.tr, 0, 10).is_empty());
        assert!(lane_time_map(&app.tr, 10, 0).is_empty());
    }

    #[test]
    fn canvas_navigation_updates_detail_and_records_one_history_entry() {
        let path = crate::testdata("smoke-trace.json");
        let tr = parse::parse(&path).expect("should parse the smoke fixture");
        let mut app = Ready::new(tr, None);
        app.select(0);
        let ctx = egui::Context::default();
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            show_canvas(&mut app, ui, Some(1));
        });
        output.drop_without_applying_deltas();
        assert_eq!(app.selected, Some(1));
        assert_eq!(
            app.detail
                .as_ref()
                .expect("should open navigated detail")
                .idx,
            1
        );
        assert_eq!(app.hist, vec![0]);
    }

    fn wheel_event(
        modifiers: egui::Modifiers,
        unit: egui::MouseWheelUnit,
        delta: egui::Vec2,
    ) -> egui::Event {
        egui::Event::MouseWheel {
            phase: egui::TouchPhase::Move,
            unit,
            delta,
            modifiers,
        }
    }

    #[test]
    fn wheel_zoom_distinguishes_windows_control_shift_and_mac_command() {
        let ctrl = egui::Modifiers {
            ctrl: true,
            command: true,
            ..Default::default()
        };
        for (modifiers, time, lanes) in [
            (ctrl, 0.0, 24.0),
            (
                egui::Modifiers {
                    shift: true,
                    ..ctrl
                },
                24.0,
                0.0,
            ),
            (
                egui::Modifiers {
                    mac_cmd: true,
                    command: true,
                    ..Default::default()
                },
                24.0,
                0.0,
            ),
            (
                egui::Modifiers {
                    ctrl: true,
                    ..Default::default()
                },
                0.0,
                24.0,
            ),
        ] {
            assert_eq!(
                wheel_zoom(&[wheel_event(
                    modifiers,
                    egui::MouseWheelUnit::Line,
                    egui::vec2(0.0, 3.0),
                )]),
                WheelZoom {
                    time,
                    lanes,
                    handled: true
                },
            );
        }
    }

    #[test]
    fn wheel_zoom_preserves_plain_scroll_and_handles_units_and_invalid_deltas() {
        for modifiers in [
            egui::Modifiers::default(),
            egui::Modifiers {
                shift: true,
                ..Default::default()
            },
        ] {
            assert_eq!(
                wheel_zoom(&[wheel_event(
                    modifiers,
                    egui::MouseWheelUnit::Line,
                    egui::vec2(0.0, 3.0),
                )]),
                WheelZoom::default(),
                "plain and Shift scrolling remain pans",
            );
        }
        let ctrl_shift = egui::Modifiers {
            ctrl: true,
            shift: true,
            command: true,
            ..Default::default()
        };
        for (unit, expected) in [
            (egui::MouseWheelUnit::Point, 2.0),
            (egui::MouseWheelUnit::Line, 16.0),
            (egui::MouseWheelUnit::Page, 400.0),
        ] {
            assert_eq!(
                wheel_zoom(&[wheel_event(ctrl_shift, unit, egui::vec2(2.0, 0.0))]).time,
                expected,
                "Shift wheel backends may put the delta on x",
            );
        }
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert_eq!(
                wheel_zoom(&[wheel_event(
                    ctrl_shift,
                    egui::MouseWheelUnit::Point,
                    egui::vec2(bad, 1.0),
                )]),
                WheelZoom::default(),
            );
        }
        assert_eq!(wheel_zoom(&[egui::Event::Zoom(1.2)]), WheelZoom::default());
    }

    #[test]
    fn wheel_and_pinch_zoom_anchor_only_the_requested_axes() {
        let mut app = one_bar_app(10_000_000);
        app.upp = 1000.0;
        app.t_left = 2_000_000.0;
        app.row_h = 11.0;
        app.scroll = 132.0;
        let anchor = egui::vec2(200.0, 120.0);
        let time_at = app.t_left + app.upp * f64::from(anchor.x);
        let lanes = (app.row_h, app.scroll);
        apply_zoom_input(
            &mut app,
            WheelZoom {
                time: 90.0,
                handled: true,
                ..Default::default()
            },
            1.0,
            anchor,
        );
        assert!((app.upp - 1000.0 / 0.5f64.exp()).abs() < 1e-8);
        assert!((app.t_left + app.upp * f64::from(anchor.x) - time_at).abs() < 1e-8);
        assert_eq!((app.row_h, app.scroll), lanes);
        let time_view = (app.t_left, app.upp);
        let lane_at = (app.scroll + anchor.y) / app.row_h;
        apply_zoom_input(
            &mut app,
            WheelZoom {
                lanes: 90.0,
                handled: true,
                ..Default::default()
            },
            1.0,
            anchor,
        );
        assert!(((app.scroll + anchor.y) / app.row_h - lane_at).abs() < 1e-5);
        assert!(app.row_h > lanes.0);
        assert_eq!(
            (app.t_left, app.upp),
            time_view,
            "lane zoom cannot move time"
        );
        let lanes = (app.row_h, app.scroll);
        apply_zoom_input(&mut app, WheelZoom::default(), 1.2, anchor);
        assert!((app.upp - time_view.1 / f64::from(1.2f32)).abs() < 1e-8);
        assert_eq!((app.row_h, app.scroll), lanes, "pinch remains time-only");

        let valid = (app.t_left, app.upp, app.row_h, app.scroll);
        for invalid in [f32::NAN, f32::INFINITY, 0.0, -1.0] {
            apply_zoom_input(&mut app, WheelZoom::default(), invalid, anchor);
            assert_eq!((app.t_left, app.upp, app.row_h, app.scroll), valid);
        }
    }

    fn input_frame(
        input: egui::InputState,
        time: f64,
        events: Vec<egui::Event>,
    ) -> egui::InputState {
        input.begin_pass(
            egui::RawInput {
                time: Some(time),
                predicted_dt: 1.0 / 60.0,
                events,
                ..Default::default()
            },
            true,
            1.0,
            egui::InputOptions::default(),
        )
    }

    #[test]
    fn slow_input_frames_never_replay_a_large_wheel_as_pinch() {
        let ctrl = egui::Modifiers {
            ctrl: true,
            command: true,
            ..Default::default()
        };
        for modifiers in [
            ctrl,
            egui::Modifiers {
                shift: true,
                ..ctrl
            },
            egui::Modifiers {
                mac_cmd: true,
                command: true,
                ..Default::default()
            },
        ] {
            let mut app = one_bar_app(10_000_000);
            app.upp = 1000.0;
            app.t_left = 2_000_000.0;
            let anchor = egui::vec2(200.0, 120.0);
            let first_time = 1.0 / 60.0;
            let input = input_frame(
                egui::InputState::default(),
                first_time,
                vec![wheel_event(
                    modifiers,
                    egui::MouseWheelUnit::Line,
                    egui::vec2(0.0, 25.0),
                )],
            );
            assert!(input.zoom_delta() > 1.0);
            assert_eq!(pinch_zoom(&input), 1.0);
            apply_zoom_input(
                &mut app,
                wheel_zoom(&input.events),
                pinch_zoom(&input),
                anchor,
            );
            let after_wheel = (app.t_left, app.upp, app.row_h, app.scroll);

            // The real egui smoother still reports wheel zoom after the old
            // 200ms deadline when a frame is delayed. It is not a pinch.
            let input = input_frame(input, first_time + 0.25, vec![]);
            assert!(input.zoom_delta() > 1.05);
            assert!(input.is_scrolling());
            assert_eq!(pinch_zoom(&input), 1.0);
            apply_zoom_input(
                &mut app,
                wheel_zoom(&input.events),
                pinch_zoom(&input),
                anchor,
            );
            assert_eq!((app.t_left, app.upp, app.row_h, app.scroll), after_wheel);

            // A genuine backend pinch is independent even while the wheel
            // tail remains. Do not multiply by the mixed zoom_delta().
            let input = input_frame(
                input,
                first_time + 0.5,
                vec![egui::Event::Zoom(1.2), egui::Event::Zoom(1.25)],
            );
            let pinch = pinch_zoom(&input);
            assert_eq!(pinch, 1.5);
            assert!(input.zoom_delta() > pinch);
            apply_zoom_input(&mut app, wheel_zoom(&input.events), pinch, anchor);
            assert!((app.upp - after_wheel.1 / f64::from(pinch)).abs() < 1e-8);
            assert_eq!((app.row_h, app.scroll), (after_wheel.2, after_wheel.3));
        }
    }

    #[test]
    fn multitouch_pinch_uses_egui_priority_without_double_counting_raw_zoom() {
        let touch = |id, phase, x| egui::Event::Touch {
            device_id: egui::TouchDeviceId(0),
            id: egui::TouchId(id),
            phase,
            pos: egui::pos2(x, 50.0),
            force: None,
        };
        let input = input_frame(
            egui::InputState::default(),
            0.0,
            vec![egui::Event::PointerMoved(egui::pos2(50.0, 50.0))],
        );
        let input = input_frame(
            input,
            0.02,
            vec![
                touch(0, egui::TouchPhase::Start, 40.0),
                touch(1, egui::TouchPhase::Start, 60.0),
            ],
        );
        assert!(input.multi_touch().is_some());
        let input = input_frame(
            input,
            0.04,
            vec![
                touch(0, egui::TouchPhase::Move, 30.0),
                touch(1, egui::TouchPhase::Move, 70.0),
                egui::Event::Zoom(3.0),
            ],
        );
        assert_eq!(input.multi_touch().unwrap().zoom_delta, 2.0);
        assert_eq!(pinch_zoom(&input), 2.0);
    }

    #[test]
    fn reset_view_restores_both_axes_and_preserves_inspection_state() {
        let mut app = one_bar_app(10_000_000);
        app.canvas_w = 1000.0;
        app.canvas_h = 400.0;
        app.upp = 100.0;
        app.t_left = 3_000_000.0;
        app.row_h = ROW_H_MAX;
        app.scroll = 500.0;
        app.selected = Some(0);
        app.hist = vec![0];
        app.filter = "a".to_owned();
        app.matches = Some(vec![true]);
        app.cp_on = true;
        app.anc_set = Some([0].into_iter().collect());
        reset_view(&mut app);
        assert_eq!(view_window(&app), (0.0, 10_000_000.0));
        assert_eq!(app.scroll, 0.0);
        assert_eq!(
            app.row_h,
            config::get()
                .appearance
                .row_height
                .unwrap_or(config::BUILTIN_ROW_HEIGHT)
        );
        assert_eq!(app.selected, Some(0));
        assert_eq!(app.hist, [0]);
        assert_eq!(app.filter, "a");
        assert_eq!(app.matches, Some(vec![true]));
        assert!(app.cp_on);
        assert_eq!(app.anc_set, Some([0].into_iter().collect()));
        let reset = (app.t_left, app.upp, app.row_h, app.scroll);
        apply_zoom_input(&mut app, WheelZoom::default(), 1.2, egui::Vec2::ZERO);
        assert!((app.upp - reset.1 / f64::from(1.2f32)).abs() < 1e-8);
        assert_eq!(
            (app.t_left, app.row_h, app.scroll),
            (reset.0, reset.2, reset.3)
        );
    }

    #[test]
    fn reset_view_and_large_wheel_events_keep_degenerate_views_finite() {
        let mut app = one_bar_app(0);
        app.canvas_w = f32::NAN;
        app.canvas_h = 0.0;
        reset_view(&mut app);
        assert!(app.upp.is_finite() && app.upp > 0.0);
        assert_eq!(app.t_left, 0.0);
        assert_eq!(app.scroll, 0.0);
        let wheel = wheel_zoom(&[wheel_event(
            egui::Modifiers {
                ctrl: true,
                command: true,
                ..Default::default()
            },
            egui::MouseWheelUnit::Page,
            egui::vec2(f32::MAX, f32::MAX),
        )]);
        apply_zoom_input(&mut app, wheel, 1.0, egui::vec2(20.0, 20.0));
        assert!(app.upp.is_finite() && app.t_left.is_finite() && app.scroll.is_finite());
        assert_eq!(app.row_h, ROW_H_MAX);
    }

    /// The minimap and the horizontal scrollbar are painted outside the
    /// central panel, so they only line up with the bars if they are
    /// told where the plot is. Drawing them on the panel's own rect —
    /// what they used to do — sheared them a whole lane gutter left, so
    /// the viewport brush hugged the window frame while the view it
    /// tracked started 54 points further in.
    #[test]
    fn the_minimap_axis_is_the_plots_axis_not_the_windows() {
        let mut app = one_bar_app(1_000_000);
        // Derive the plot geometry the way `show_canvas` does rather
        // than restating the answer, so that moving the gutter or the
        // scrollbar in one place and not the other fails here instead
        // of shipping a brush that points at the wrong time.
        let full = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1500.0, 950.0));
        let plot_left = full.left() + GUTTER_W;
        let plot_right = full.right() - SB_W;
        app.canvas_x0 = plot_left;
        app.canvas_w = plot_right - plot_left;

        let strip =
            egui::Rect::from_min_max(egui::pos2(full.left(), 0.0), egui::pos2(full.right(), 46.0));
        let axis = super::plot_axis(&app, strip);
        assert_eq!(axis.left(), plot_left, "t=0 sits under the plot's 0s tick");
        assert_eq!(
            axis.right(),
            plot_right,
            "t=span sits under the plot's edge"
        );
        assert!(
            axis.left() > strip.left(),
            "the old bug: the axis started at the window edge, a whole \
             gutter left of the bars it was tracking"
        );
        assert_eq!(axis.top(), strip.top(), "the strip keeps its own height");
        assert_eq!(axis.bottom(), strip.bottom());
    }

    /// Before the first painted frame there is no measured geometry, and
    /// the fallback still must not put the axis on the window edge.
    #[test]
    fn the_minimap_axis_falls_back_to_the_default_plot_not_the_strip() {
        let mut app = one_bar_app(1_000_000);
        app.canvas_w = 0.0;
        let strip = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1500.0, 46.0));
        let axis = super::plot_axis(&app, strip);
        assert_eq!(axis.left(), GUTTER_W);
        assert_eq!(axis.width(), DEFAULT_CANVAS_W);
    }

    #[test]
    fn a_hidden_gutter_and_invalid_previous_geometry_use_the_current_strip() {
        let mut app = one_bar_app(1_000_000);
        app.show_gutter = false;
        app.canvas_w = 0.0;
        let strip = egui::Rect::from_min_size(egui::pos2(20.0, 0.0), egui::vec2(800.0, 46.0));
        for (x0, width) in [(0.0, 0.0), (f32::NAN, 100.0), (10.0, f32::INFINITY)] {
            app.canvas_x0 = x0;
            app.canvas_w = width;
            let axis = plot_axis(&app, strip);
            assert_eq!(axis.left(), strip.left());
            assert_eq!(axis.right(), strip.right() - SB_W);
        }
    }

    #[test]
    fn small_windows_do_not_create_negative_plot_extents() {
        for size in [egui::vec2(0.0, 0.0), egui::vec2(30.0, 40.0)] {
            let full = egui::Rect::from_min_size(egui::Pos2::ZERO, size);
            assert_eq!(canvas_size(full, GUTTER_W, 52.0), egui::Vec2::ZERO);
        }
        let full = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1500.0, 950.0));
        assert_eq!(
            canvas_size(full, GUTTER_W, 52.0),
            egui::vec2(DEFAULT_CANVAS_W, 886.0)
        );
        assert_eq!(action_label_font_size(ROW_H_MIN), None);
        assert_eq!(action_label_font_size(9.0), None);
        assert_eq!(action_label_font_size(11.0), Some(8.0));
        assert_eq!(action_label_font_size(ROW_H_MAX), Some(10.0));
    }

    /// Aaron read the brush as misplaced, and the arithmetic is the
    /// place that would go wrong: the window it brackets has to be
    /// measured with the plot's width, the same number the ruler ticks
    /// are spaced by. Take it from the panel or the OS window instead
    /// and the brush is a gutter plus a scrollbar too wide — visibly so
    /// once the view is zoomed in far enough that the whole window is a
    /// few seconds.
    #[test]
    fn the_brush_brackets_exactly_the_time_the_ruler_shows() {
        let mut app = one_bar_app(10_000_000);
        app.canvas_x0 = GUTTER_W;
        app.canvas_w = 1000.0;
        app.upp = 2_000.0; // 2ms per point: a 2s window of a 10s build
        app.t_left = 3_000_000.0;
        let (t0, t1) = super::view_window(&app);
        assert_eq!(t0, 3_000_000.0);
        assert_eq!(t1 - t0, 2_000_000.0, "1000 points at 2ms each");

        // The tick the ruler puts at the right edge of the plot is
        // t_left + upp * canvas_w, so that is where the brush must end.
        let strip = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1500.0, 46.0));
        let axis = super::plot_axis(&app, strip);
        let t_at_right = app.t_left + app.upp * f64::from(axis.width());
        assert_eq!(t1, t_at_right);

        // The window is wider than the plot by the gutter and the
        // scrollbar; measuring against it would overstate the window.
        assert!(t_left_at(&app, strip.width()) > t1);
    }

    fn t_left_at(app: &Ready, w: f32) -> f64 {
        app.t_left + app.upp * f64::from(w)
    }

    fn app_from(events: &str, tag: &str) -> Trace {
        let (p, _scratch) = crate::scratch_path(&format!("mini-{tag}.json"));
        std::fs::write(&p, format!("[\n{events}")).unwrap();
        parse::parse(p.to_str().unwrap()).unwrap()
    }

    /// Aaron's complaint, as a test: the timeline showed thirty lanes of
    /// `generate_hmap` and the overview under it showed a blue-and-yellow
    /// mix, because the strip was averaging every action in flight while
    /// the screen showed the handful that fit. On the shared lane axis a
    /// band of lanes has to carry the class those lanes were running.
    #[test]
    fn a_band_of_lanes_keeps_its_own_colour_in_the_strip() {
        // Two classes, 200 lanes each, running at the same time. Lanes
        // are handed out lowest-free-first in start order, so the .cpp
        // actions take the low band and the .a actions the high one.
        let mut ev = String::new();
        for i in 0..200 {
            ev.push_str(&format!(
                "{{\"ph\":\"X\",\"cat\":\"recipe\",\"name\":\"a{i}.cpp\",\
                 \"ts\":0,\"dur\":10000000}},\n"
            ));
        }
        for i in 0..200 {
            ev.push_str(&format!(
                "{{\"ph\":\"X\",\"cat\":\"recipe\",\"name\":\"lib{i}.a\",\
                 \"ts\":1000000,\"dur\":9000000}},\n"
            ));
        }
        let tr = app_from(&ev, "bands");
        let n = tr.lanes.len();
        let low = tr.acts.iter().find(|a| a.ts == 0).expect("a .cpp survived");
        let high = tr
            .acts
            .iter()
            .max_by_key(|a| a.lane)
            .expect("a .a survived");
        assert_ne!(low.color, high.color, "the two classes differ");
        assert!(high.lane >= 200, "the second class took the high band");
        assert_eq!(low.lane, 0, "the first class started at the bottom lane");

        let (w, h) = (64usize, 128usize);
        let map = super::lane_time_map(&tr, w, h);
        let cell = |t_us: f64, lane: u32| {
            let c = (((t_us / tr.span as f64) * w as f64) as usize).min(w - 1);
            let row = ((super::lane_frac(lane as usize, n) * h as f64) as usize).min(h - 1);
            map[c * h + row]
        };
        assert_eq!(cell(5_000_000.0, low.lane), low.color);
        assert_eq!(cell(5_000_000.0, high.lane), high.color);
        // ...and the high band is empty before its class started.
        assert_eq!(cell(500_000.0, high.lane), 0xff);
    }

    #[test]
    fn the_strip_shows_the_tests_of_a_command_and_no_bookkeeping_row() {
        // an action, a cache row that lasts ten times as long, and a test that starts while
        // the action runs, so that it is in a lane of its own
        let ev = "{\"ph\":\"X\",\"cat\":\"recipe\",\"name\":\"a.cpp\",\"ts\":0,\"dur\":1000000},\n\
                  {\"ph\":\"X\",\"cat\":\"cache\",\"name\":\"a\",\"ts\":0,\"dur\":10000000},\n\
                  {\"ph\":\"X\",\"cat\":\"test\",\"name\":\"t (test: x)\",\"ts\":500000,\
                  \"dur\":8000000},\n";
        let tr = app_from(ev, "tests");
        let n = tr.lanes.len();
        assert_eq!(n, 3);
        let named = |name: &str| {
            let at = tr.names.iter().position(|n| n == name).unwrap();
            tr.acts.iter().find(|a| a.name as usize == at).unwrap()
        };
        let (action, cached, test) = (named("a.cpp"), named("a"), named("t (test: x)"));

        let (w, h) = (64usize, 128usize);
        let map = super::lane_time_map(&tr, w, h);
        let cell = |t_us: f64, lane: u32| {
            let c = (((t_us / tr.span as f64) * w as f64) as usize).min(w - 1);
            let row = ((super::lane_frac(lane as usize, n) * h as f64) as usize).min(h - 1);
            map[c * h + row]
        };
        assert_eq!(test.color, crate::types::CLASS_TEST);
        assert_eq!(cell(5_000_000.0, test.lane), test.color);
        assert_eq!(cell(250_000.0, action.lane), action.color);
        // the test had not started, and the cache row is never drawn
        assert_eq!(cell(250_000.0, test.lane), 0xff);
        assert_eq!(cell(5_000_000.0, cached.lane), 0xff);
    }

    #[test]
    fn the_strip_shows_the_steps_of_a_command() {
        // A wait of eight seconds, an action that starts before it is over, so that the
        // two are in lanes of their own, and a cache row that outlasts both.
        let ev = "{\"ph\":\"X\",\"cat\":\"command\",\"name\":\"waited for another command\",\
                  \"ts\":0,\"dur\":8000000},\n\
                  {\"ph\":\"X\",\"cat\":\"recipe\",\"name\":\"a.cpp\",\"ts\":6000000,\
                  \"dur\":4000000},\n\
                  {\"ph\":\"X\",\"cat\":\"cache\",\"name\":\"a\",\"ts\":0,\"dur\":20000000},\n";
        let tr = app_from(ev, "steps");
        let n = tr.lanes.len();
        assert_eq!((n, tr.span), (3, 10_000_000));
        let named = |name: &str| {
            let at = tr.names.iter().position(|n| n == name).unwrap();
            tr.acts.iter().find(|a| a.name as usize == at).unwrap()
        };
        let (wait, action, cached) = (
            named("waited for another command"),
            named("a.cpp"),
            named("a"),
        );

        let (w, h) = (64usize, 128usize);
        let map = super::lane_time_map(&tr, w, h);
        let cell = |t_us: f64, lane: u32| {
            let c = (((t_us / tr.span as f64) * w as f64) as usize).min(w - 1);
            let row = ((super::lane_frac(lane as usize, n) * h as f64) as usize).min(h - 1);
            map[c * h + row]
        };
        assert_eq!(wait.color, crate::types::CLASS_COMMAND);
        assert_eq!(cell(4_000_000.0, wait.lane), wait.color);
        assert_eq!(cell(9_000_000.0, action.lane), action.color);
        // the wait was over, and the cache row is never drawn
        assert_eq!(cell(9_000_000.0, wait.lane), 0xff);
        assert_eq!(cell(4_000_000.0, cached.lane), 0xff);
    }

    /// Lanes are packed, so a column is filled from the top down to
    /// whatever was in flight — which is what lets the strip say how busy
    /// the build was without a separate curve drawn over it. The axis is
    /// squashed, so the test pins the ordering rather than the scale: a
    /// busier moment must never draw shorter than a quieter one.
    #[test]
    fn the_silhouette_never_disagrees_with_the_concurrency_profile() {
        let mut ev = String::new();
        for i in 0..40 {
            ev.push_str(&format!(
                "{{\"ph\":\"X\",\"cat\":\"recipe\",\"name\":\"a{i}.cpp\",\
                 \"ts\":{},\"dur\":{}}},\n",
                i * 1_000_000,
                (i % 7 + 1) * 3_000_000
            ));
        }
        let tr = app_from(&ev, "silhouette");
        let (conc, _) = build_concurrency(&tr);
        let h = 64usize;
        let map = super::lane_time_map(&tr, conc.len(), h);
        let filled: Vec<usize> = (0..conc.len())
            .map(|c| {
                map[c * h..(c + 1) * h]
                    .iter()
                    .filter(|&&k| k != 0xff)
                    .count()
            })
            .collect();
        for (c, &want) in conc.iter().enumerate() {
            assert_eq!(
                filled[c] == 0,
                want == 0,
                "bucket {c}: {} rows lit, {want} running",
                filled[c]
            );
            for (d, &other) in conc.iter().enumerate() {
                if want < other {
                    assert!(
                        filled[c] <= filled[d],
                        "bucket {c} ({want} running) drew {} rows, \
                         taller than bucket {d} ({other} running) at {}",
                        filled[c],
                        filled[d]
                    );
                }
            }
        }
    }

    /// The brush's height is the answer to "which of these lanes am I
    /// looking at", so it has to come off the same axis the picture is
    /// drawn on. Reading it as a plain fraction of the lane count — the
    /// obvious thing to write — puts a box a quarter of the way down when
    /// the picture has those lanes half way down.
    #[test]
    fn the_brush_height_is_read_off_the_same_lane_axis_as_the_picture() {
        let mut ev = String::new();
        for i in 0..400 {
            ev.push_str(&format!(
                "{{\"ph\":\"X\",\"cat\":\"recipe\",\"name\":\"a{i}.cpp\",\
                 \"ts\":0,\"dur\":10000000}},\n"
            ));
        }
        let mut app = Ready::new(app_from(&ev, "brush"), None);
        app.canvas_h = 600.0;
        app.row_h = 12.0;
        app.scroll = 0.0;
        let n = app.tr.lanes.len();
        let (f0, f1) = super::lane_window(&app);
        assert_eq!(f0, 0.0, "scrolled to the top");
        assert_eq!(f1, super::lane_frac(50, n), "600 points of 12 is 50 lanes");

        // Halving the row height doubles the lanes on screen, and the
        // brush has to grow to say so.
        app.row_h = 6.0;
        let (_, taller) = super::lane_window(&app);
        assert!(taller > f1, "{taller} should exceed {f1}");
    }

    #[test]
    fn concurrency_buckets_survive_a_bar_that_rounds_onto_the_span_end() {
        // ts/span rounds to exactly 1.0 in f64 once the span outgrows
        // 2^53 us, putting the raw start bucket one past the difference
        // array; the clamp must keep it in range instead of panicking
        let (p, _scratch) = crate::scratch_path("conc.json");
        std::fs::write(
            &p,
            concat!(
                "[\n",
                r#"{"ph":"X","cat":"recipe","name":"a","ts":0,"dur":1},"#,
                "\n",
                r#"{"ph":"X","cat":"recipe","name":"b","ts":9223372036854775000,"dur":9},"#,
                "\n",
            ),
        )
        .unwrap();
        let tr = parse::parse(p.to_str().unwrap()).unwrap();
        let (out, max) = build_concurrency(&tr);
        assert_eq!(out.len(), 8192);
        assert!(max >= 1, "both bars counted somewhere in range");
    }

    #[test]
    fn the_strip_of_the_actions_in_flight_says_so_where_no_action_ran() {
        assert_eq!(
            in_flight_said(&[0, 7_264, 12], 5_471, 7_055),
            "up to 5,471 here; 7,055 at most at one time in the whole command"
        );
        // The fullest bucket in view counts every action that is there at any time of it,
        // which can be more than were ever there at one time: no more than that is said.
        assert_eq!(
            in_flight_said(&[0, 7_264, 12], 7_264, 7_055),
            "up to 7,055 here; 7,055 at most at one time in the whole command"
        );
        // the strip of no action is scaled to one, and is not said to have held one
        assert_eq!(in_flight_said(&[0, 0, 0], 0, 1), "no action ran");
        assert_eq!(in_flight_said(&[], 0, 1), "no action ran");
    }

    #[test]
    fn a_bar_has_the_end_of_an_actions_name_and_the_whole_of_a_tests() {
        assert_eq!(bar_label("lib/a/b.cpp", 0), "b.cpp");
        assert_eq!(bar_label("t1 (cxx_compile x/y.cpp)", F_CACHE_HIT), "y.cpp)");
        assert_eq!(bar_label("no-path", 0), "no-path");
        // a test case that is one of many of a kind is named with a `/` of its own
        let test = "view_test (test: Sweep/Rates.holds/15)";
        assert_eq!(bar_label(test, F_NOT_RECIPE | crate::types::F_TEST), test);
        // and so is a file that a step of the command sent
        let step = "install: send apps/demo/app.apk";
        assert_eq!(bar_label(step, F_NOT_RECIPE | crate::types::F_STEP), step);
    }

    /// The tests of a command lengthen its timeline, and are no part of how many actions
    /// were in flight: the strip's buckets are as fine, and hold as many actions, as with
    /// no test.
    #[test]
    fn the_in_flight_strip_of_the_actions_is_the_same_with_tests_around_them() {
        // 2,000 actions of 1 ms each, one starting every half millisecond: two at any time
        let actions = |from: i64| -> String {
            (0..2000)
                .map(|i| {
                    let ts = from + i * 500;
                    format!(
                        r#"{{"ph":"X","cat":"recipe","name":"a{i}.cpp","ts":{ts},"dur":1000}},"#
                    ) + "\n"
                })
                .collect()
        };
        let alone = app_from(&actions(0), "in-flight-alone");
        assert_eq!(alone.span, 1_000_500);
        assert_eq!(actions_window(&alone), (0, alone.span));
        // the same actions 10 s into a command whose one test lasts from its start to 300 s
        let test = r#"{"ph":"X","cat":"test","name":"t (test: x)","ts":0,"dur":300000000},"#;
        let among = app_from(
            &format!("{}{test}\n", actions(10_000_000)),
            "in-flight-among",
        );
        assert_eq!(among.span, 300_000_000);
        assert_eq!(actions_window(&among), (10_000_000, 11_000_500));
        let (buckets, most) = build_concurrency(&alone);
        assert_eq!(
            most, 3,
            "two actions, and a third where one ends as another starts"
        );
        assert_eq!(build_concurrency(&among), (buckets, most));

        // The strip is read through the same window: the bucket of a time on the timeline,
        // which is what a column of no length has. Each bucket here holds its own place.
        let n = CONC_BUCKETS;
        let places: Vec<u32> = (0..n as u32).collect();
        let bucket = |t: f64, window: (i64, i64)| {
            in_flight_in_column(&places, window, t, 0.0).map(|place| place as usize)
        };
        assert_eq!(bucket(0.0, (0, 1_000_500)), Some(0));
        assert_eq!(bucket(500_250.0, (0, 1_000_500)), Some(n / 2));
        let window = actions_window(&among);
        assert_eq!(bucket(10_000_000.0, window), Some(0));
        assert_eq!(bucket(10_500_250.0, window), Some(n / 2));
        assert_eq!(bucket(11_000_499.0, window), Some(n - 1));
        // before the first action and after the last, no action is in flight
        assert_eq!(bucket(5_000_000.0, window), None);
        assert_eq!(bucket(11_000_500.0, window), None);
        assert_eq!(bucket(200_000_000.0, window), None);

        // a command with no action has its whole timeline for a window, and nothing in it
        let tests_only = app_from(&format!("{test}\n"), "in-flight-tests-only");
        assert_eq!(actions_window(&tests_only), (0, 300_000_000));
        assert_eq!(build_concurrency(&tests_only), (vec![0; n], 1));
    }

    /// A column of pixels in which a stretch of three pixels or fewer lies, or in which
    /// two longer ones meet, is painted by shares: each kind once, over the whole column,
    /// the one with most of it first, as opaque as leaves it its share once the kinds
    /// after it are painted over it. Any other stretch is as it is.
    #[test]
    fn a_column_that_stretches_share_is_painted_by_their_shares() {
        // a hundred microseconds to the pixel
        let px = |us: i64| us * 10;
        let place =
            |start: i64, end: i64| interval_pixels(start as f64, end as f64, 0.0, 100.0, 5_000.0);
        // what is painted of a bar that starts and ends at `bar`, to the thousandth of a
        // pixel, and how opaque, in thousandths
        let painted_of = |bar: (f32, f32), stretches: &[(i64, i64, Stretch)]| {
            let mut painted = Vec::new();
            each_stretch_to_paint(stretches, bar, place, |x0, x1, stretch, share, _| {
                let thousandths = |x: f32| (x * 1_000.0).round() as i64;
                painted.push((
                    thousandths(x0),
                    thousandths(x1),
                    stretch,
                    share.map(thousandths),
                ));
            });
            painted
        };
        // of a bar that is on whole pixels, and longer than any of these stretches
        let painted = |stretches: &[(i64, i64, Stretch)]| painted_of((0.0, 1_000.0), stretches);
        // Ten thousand runs of 8 us, 2 us apart: ten to the pixel. The runs have eight
        // tenths of each column of pixels, and each column is painted once.
        let runs: Vec<_> = (0..10_000)
            .map(|n| (n * 10, n * 10 + 8, Stretch::Discarded))
            .collect();
        let columns = painted(&runs);
        assert_eq!(columns.len(), 1_000);
        assert_eq!(columns[0], (px(0), px(100), Stretch::Discarded, Some(800)));
        let last = (px(99_900), px(100_000), Stretch::Discarded, Some(800));
        assert_eq!(columns[999], last);

        // a stretch of more than three pixels whose ends are in columns of their own is
        // as it is
        let alone = [(30, 570, Stretch::Worked)];
        assert_eq!(painted(&alone), [(px(30), px(570), Stretch::Worked, None)]);
        let just_over = [(30, 331, Stretch::Held)];
        assert_eq!(
            painted(&just_over),
            [(px(30), px(331), Stretch::Held, None)]
        );
        // One of three pixels or fewer is not given as a rect, which the library would
        // draw as a line in another place: each column that it is in has its share.
        let short = [(520, 750, Stretch::Worked)];
        assert_eq!(
            painted(&short),
            [
                (px(500), px(600), Stretch::Worked, Some(800)),
                (px(600), px(700), Stretch::Worked, Some(1_000)),
                (px(700), px(800), Stretch::Worked, Some(500)),
            ]
        );
        let nearly_three = [(510, 800, Stretch::Held)];
        assert_eq!(
            painted(&nearly_three),
            [
                (px(500), px(600), Stretch::Held, Some(900)),
                (px(600), px(700), Stretch::Held, Some(1_000)),
                (px(700), px(800), Stretch::Held, Some(1_000)),
            ]
        );
        // Two longer ones of one kind that meet within a column, a hundredth of a pixel
        // apart: the column is painted once, for what both have of it, and not left bare
        // by two rects that each end at the nearest whole pixel.
        let one_kind = [(0, 560, Stretch::Worked), (561, 1_000, Stretch::Worked)];
        assert_eq!(
            painted(&one_kind),
            [
                (px(0), px(500), Stretch::Worked, None),
                (px(600), px(1_000), Stretch::Worked, None),
                (px(500), px(600), Stretch::Worked, Some(990)),
            ]
        );
        // Two kinds that meet within a column: each is given as far as that column, and
        // the column to both. The one that is painted last is as opaque as its share, four
        // tenths, and the one before it fills the column, of which that leaves it six.
        let met = [(0, 560, Stretch::Worked), (560, 900, Stretch::Held)];
        assert_eq!(
            painted(&met),
            [
                (px(0), px(500), Stretch::Worked, None),
                (px(600), px(900), Stretch::Held, None),
                (px(500), px(600), Stretch::Worked, Some(1_000)),
                (px(500), px(600), Stretch::Held, Some(400)),
            ]
        );
        // Three narrow ones of three kinds in a column, a tenth of it each, with time
        // between them that no stretch has: seven tenths of the column are left bare.
        let apart = [
            (540, 550, Stretch::Worked),
            (510, 520, Stretch::Discarded),
            (580, 590, Stretch::Held),
        ];
        assert_eq!(
            painted(&apart),
            [
                // a tenth of the eight that the two after it leave
                (px(500), px(600), Stretch::Worked, Some(125)),
                // a tenth of the nine that the one after it leaves
                (px(500), px(600), Stretch::Discarded, Some(111)),
                (px(500), px(600), Stretch::Held, Some(100)),
            ]
        );
        // a short one that reaches into the next column has a share of both
        let across = [(580, 630, Stretch::Waited)];
        assert_eq!(
            painted(&across),
            [
                (px(500), px(600), Stretch::Waited, Some(200)),
                (px(600), px(700), Stretch::Waited, Some(300)),
            ]
        );
        // The kind that has most of a column is first, whichever is painted first as a
        // stretch: here the hold, which has seven tenths, and is opaque.
        let mostly_held = [(500, 530, Stretch::Worked), (530, 600, Stretch::Held)];
        assert_eq!(
            painted(&mostly_held),
            [
                (px(500), px(600), Stretch::Held, Some(1_000)),
                (px(500), px(600), Stretch::Worked, Some(300)),
            ]
        );
        // Short and long of one kind: the long one ends where the column of the short
        // one starts, and that column has what both have of it.
        let both = [(0, 530, Stretch::Worked), (550, 580, Stretch::Worked)];
        assert_eq!(
            painted(&both),
            [
                (px(0), px(500), Stretch::Worked, None),
                (px(500), px(600), Stretch::Worked, Some(600)),
            ]
        );
        // A cancelled state is hatching over what the bar has there, and has no share of
        // a column: its stretches of less than a pixel in a column are joined where the
        // first of them starts, a longer one is as it is, and neither changes what else
        // is painted.
        let cancelled = [
            (0, 500, Stretch::Worked),
            (100, 110, Stretch::Lost),
            (140, 160, Stretch::Lost),
            (300, 500, Stretch::Lost),
        ];
        assert_eq!(
            painted(&cancelled),
            [
                (px(0), px(500), Stretch::Worked, None),
                (px(100), px(130), Stretch::Lost, None),
                (px(300), px(500), Stretch::Lost, None),
            ]
        );
        // Where the work that a cancelled state lies in is painted by shares, the
        // hatching of the state is given once more after each of its columns, for what
        // the state has of the column: the work of the column is painted over what was
        // given before it. Here the state is all of a stretch of work of two pixels.
        let all_of_short_work = [
            (1_020, 1_220, Stretch::Worked),
            (1_020, 1_220, Stretch::Lost),
        ];
        assert_eq!(
            painted(&all_of_short_work),
            [
                (px(1_020), px(1_220), Stretch::Lost, None),
                (px(1_000), px(1_100), Stretch::Worked, Some(800)),
                (px(1_020), px(1_100), Stretch::Lost, None),
                (px(1_100), px(1_200), Stretch::Worked, Some(1_000)),
                (px(1_100), px(1_200), Stretch::Lost, None),
                (px(1_200), px(1_300), Stretch::Worked, Some(200)),
                (px(1_200), px(1_220), Stretch::Lost, None),
            ]
        );
        // each time the state is given, its lines are counted from where the state starts:
        // they go on from one of its columns to the next
        let mut counted_from = Vec::new();
        let bar = (0.0, 1_000.0);
        each_stretch_to_paint(
            &all_of_short_work,
            bar,
            place,
            |_, _, stretch, _, starts| {
                if stretch == Stretch::Lost {
                    counted_from.push(starts);
                }
            },
        );
        assert_eq!(counted_from, [10.2; 4]);
        // a state of two pixels in work of two and a half
        let in_short_work = [
            (1_000, 1_250, Stretch::Worked),
            (1_020, 1_220, Stretch::Lost),
        ];
        assert_eq!(
            painted(&in_short_work),
            [
                (px(1_020), px(1_220), Stretch::Lost, None),
                (px(1_000), px(1_100), Stretch::Worked, Some(1_000)),
                (px(1_020), px(1_100), Stretch::Lost, None),
                (px(1_100), px(1_200), Stretch::Worked, Some(1_000)),
                (px(1_100), px(1_200), Stretch::Lost, None),
                (px(1_200), px(1_300), Stretch::Worked, Some(500)),
                (px(1_200), px(1_220), Stretch::Lost, None),
            ]
        );
        // one of half a pixel: it is given again after the one column that it is in
        let brief = [
            (1_000, 1_250, Stretch::Worked),
            (1_120, 1_170, Stretch::Lost),
        ];
        assert_eq!(
            painted(&brief),
            [
                (px(1_120), px(1_170), Stretch::Lost, None),
                (px(1_000), px(1_100), Stretch::Worked, Some(1_000)),
                (px(1_100), px(1_200), Stretch::Worked, Some(1_000)),
                (px(1_120), px(1_170), Stretch::Lost, None),
                (px(1_200), px(1_300), Stretch::Worked, Some(500)),
            ]
        );
        // two brief ones that the log has in another order than that of time: each is
        // given again after its own column
        let not_in_order = [
            (1_000, 1_300, Stretch::Worked),
            (1_210, 1_260, Stretch::Lost),
            (1_020, 1_090, Stretch::Lost),
        ];
        assert_eq!(
            painted(&not_in_order),
            [
                (px(1_210), px(1_260), Stretch::Lost, None),
                (px(1_020), px(1_090), Stretch::Lost, None),
                (px(1_000), px(1_100), Stretch::Worked, Some(1_000)),
                (px(1_020), px(1_090), Stretch::Lost, None),
                (px(1_100), px(1_200), Stretch::Worked, Some(1_000)),
                (px(1_200), px(1_300), Stretch::Worked, Some(1_000)),
                (px(1_210), px(1_260), Stretch::Lost, None),
            ]
        );
        // A long one over the column in which two long stretches of work meet: the
        // column is painted after the state, and the state again after the column.
        let over_a_seam = [
            (0, 560, Stretch::Worked),
            (561, 1_000, Stretch::Worked),
            (300, 800, Stretch::Lost),
        ];
        assert_eq!(
            painted(&over_a_seam),
            [
                (px(0), px(500), Stretch::Worked, None),
                (px(600), px(1_000), Stretch::Worked, None),
                (px(300), px(800), Stretch::Lost, None),
                (px(500), px(600), Stretch::Worked, Some(990)),
                (px(500), px(600), Stretch::Lost, None),
            ]
        );
        // One at the start of work that follows a wait: the column in which the two
        // meet has the hatching over both.
        let after_a_wait = [
            (1_020, 4_000, Stretch::Worked),
            (500, 1_020, Stretch::Waited),
            (1_020, 1_270, Stretch::Lost),
        ];
        assert_eq!(
            painted(&after_a_wait),
            [
                (px(1_100), px(4_000), Stretch::Worked, None),
                (px(500), px(1_000), Stretch::Waited, None),
                (px(1_020), px(1_270), Stretch::Lost, None),
                (px(1_000), px(1_100), Stretch::Worked, Some(1_000)),
                (px(1_000), px(1_100), Stretch::Waited, Some(200)),
                (px(1_020), px(1_100), Stretch::Lost, None),
            ]
        );
        // A hold has a share of two of the state's columns: it is painted over the state
        // there, as a long hold is, and the state is not given again. Of two kinds that
        // have as much of a column, the second is half opaque, and no more.
        let under_a_hold = [
            (1_000, 1_150, Stretch::Worked),
            (1_020, 1_220, Stretch::Lost),
            (1_150, 1_250, Stretch::Held),
        ];
        assert_eq!(
            painted(&under_a_hold),
            [
                (px(1_020), px(1_220), Stretch::Lost, None),
                (px(1_000), px(1_100), Stretch::Worked, Some(1_000)),
                (px(1_020), px(1_100), Stretch::Lost, None),
                (px(1_100), px(1_200), Stretch::Worked, Some(1_000)),
                (px(1_100), px(1_200), Stretch::Held, Some(500)),
                (px(1_200), px(1_300), Stretch::Held, Some(500)),
            ]
        );
        // Whatever a log has, one kind at most is more than half opaque in a column, and
        // so hatched: here a run and a hold that have the same time, which no log of
        // buck2 gives.
        let at_one_time = [
            (1_000, 1_090, Stretch::Discarded),
            (1_010, 1_090, Stretch::Held),
        ];
        assert_eq!(
            painted(&at_one_time),
            [
                (px(1_000), px(1_100), Stretch::Discarded, Some(1_000)),
                (px(1_000), px(1_100), Stretch::Held, Some(500)),
            ]
        );
        // Two states of an action follow each other a few microseconds apart, which is a
        // thousandth of a pixel here: the kind has all but that of the column in which
        // they meet, and is opaque there. It is what is hatched, and no seam shows.
        let ten_thousand_to_the_pixel = |start: i64, end: i64| {
            interval_pixels(start as f64, end as f64, 0.0, 10_000.0, 5_000.0)
        };
        let mut seam = Vec::new();
        let states = [(0, 56_000, Stretch::Held), (56_010, 100_000, Stretch::Held)];
        let paint = |x0, x1, _, share, _| seam.push((x0, x1, share));
        each_stretch_to_paint(&states, (0.0, 10.0), ten_thousand_to_the_pixel, paint);
        assert_eq!(
            seam,
            [(0.0, 5.0, None), (6.0, 10.0, None), (5.0, 6.0, Some(1.0))]
        );
        // A bar that starts and ends within a pixel is drawn from the whole pixel nearest
        // to its start to the one nearest to its end, and so are its stretches. This one
        // has seven tenths of its first column and of its last: a run that has three
        // tenths of the first has three sevenths of what the bar has of it, and a hold that
        // has all that the bar has of the last is opaque there.
        let ends = [
            (530, 560, Stretch::Discarded),
            (2_000, 2_070, Stretch::Held),
        ];
        assert_eq!(
            painted_of((5.3, 20.7), &ends),
            [
                (px(500), px(600), Stretch::Discarded, Some(429)),
                (px(2_000), px(2_100), Stretch::Held, Some(1_000)),
            ]
        );
        // One that has less than half of the column that it starts in, and of the one that
        // it ends in, is not drawn on them, and neither is anything of it: the pixel is
        // the next bar's, or no bar's.
        let off = [
            (560, 590, Stretch::Discarded),
            (700, 720, Stretch::Worked),
            (2_000, 2_040, Stretch::Held),
        ];
        assert_eq!(
            painted_of((5.6, 20.4), &off),
            [(px(700), px(800), Stretch::Worked, Some(200))]
        );
        // a stretch of no width is not painted, and neither is nothing
        assert_eq!(painted(&[(2_000, 2_000, Stretch::Held)]), []);
        assert_eq!(painted(&[]), []);
    }

    /// What is left to see of each of `kinds`, in pixels, once the rects `painted` are
    /// laid on a line in their order, the later over the earlier, each as opaque as it is
    /// given, and how much of the line from 0 to `width` is left bare.
    fn left_to_see(
        painted: &[(f32, f32, Stretch, Option<f32>)],
        kinds: &[Stretch],
        width: f64,
    ) -> (Vec<f64>, f64) {
        let on_the_line = |x: f32| f64::from(x).clamp(0.0, width);
        let edges = painted.iter().flat_map(|&(x0, x1, ..)| [x0, x1]);
        let mut edges: Vec<f64> = edges.map(on_the_line).chain([0.0, width]).collect();
        edges.sort_by(f64::total_cmp);
        edges.dedup();
        let mut seen = vec![0.0; kinds.len()];
        let mut bare = 0.0;
        for edge in edges.windows(2) {
            let (from, to) = (edge[0], edge[1]);
            // what each kind has of this part of the line, and what is under them all
            let mut has = vec![0.0; kinds.len()];
            let mut under = 1.0;
            for &(x0, x1, kind, share) in painted {
                if on_the_line(x0) <= from && to <= on_the_line(x1) {
                    let opacity = f64::from(share.unwrap_or(1.0));
                    for has in &mut has {
                        *has *= 1.0 - opacity;
                    }
                    under *= 1.0 - opacity;
                    let kind = kinds.iter().position(|k| *k == kind);
                    has[kind.expect("a kind that is asked for")] += opacity;
                }
            }
            for (seen, has) in seen.iter_mut().zip(has) {
                *seen += has * (to - from);
            }
            bare += under * (to - from);
        }
        (seen, bare)
    }

    /// How near its share of a bar what is left to see of a kind of stretch is, in pixels.
    const LEFT_TO_SEE_WITHIN: f64 = 0.1;

    /// Zoomed out, a bar says what it says zoomed in: what is left to see of each kind of
    /// stretch, once all of them are painted, is its share of the bar, however many of its
    /// stretches are in a pixel, and no part of the bar that the log accounts for is bare.
    /// A process that was frozen for a fifth of its time is not painted as held for most
    /// of it, and the runs of one that was killed 600 times are not painted over.
    #[test]
    fn what_is_left_to_see_of_each_kind_of_stretch_is_its_share_of_the_bar_at_any_zoom() {
        use serde_json::json;
        const BAR: i64 = 8_000_000;
        const EACH: i64 = 12_500;
        // a process that ran for 8 s and was frozen 600 times for 2.5 ms
        let frozen: Vec<_> = (0..600)
            .map(|n| json!(["frozen", n * EACH + 5_000, 2_500]))
            .collect();
        let freezes = json!({"ph": "X", "cat": "test", "name": "freezes", "ts": 0, "dur": BAR, "args": {
            "activity": {"version": 1, "spans": [["Local.Execute", 0, BAR, false]]},
            "guard": {"version": 1, "holds": frozen}}});
        // one that was killed 600 times after a run of 7.5 ms and held for 5 ms after each
        let mut runs: Vec<_> = (0..600)
            .map(|n| json!(["Local.Execute", n * EACH, 7_500, false]))
            .collect();
        runs.push(json!([
            "Local.Execute",
            600 * EACH,
            BAR - 600 * EACH,
            false
        ]));
        let killed: Vec<_> = (0..600)
            .map(|n| json!(["killed", n * EACH + 7_500, 5_000]))
            .collect();
        let discarded: Vec<_> = (0..600).map(|n| json!([n * EACH, 7_500])).collect();
        let kills = json!({"ph": "X", "cat": "test", "name": "kills", "ts": 0, "dur": BAR, "args": {
            "activity": {"version": 1, "spans": runs},
            "guard": {"version": 1, "holds": killed, "discarded": discarded}}});

        const KINDS: [Stretch; 3] = [Stretch::Worked, Stretch::Discarded, Stretch::Held];
        let of = |kind: Stretch| KINDS.iter().position(|k| *k == kind).unwrap();
        for (record, times) in [
            // at work for 6.5 s and held for 1.5 s: a fifth of its time
            (&freezes, [6_500_000, 0, 1_500_000]),
            // 0.5 s of the run that counted, 4.5 s of runs that did not, held for 3 s
            (&kills, [500_000, 4_500_000, 3_000_000]),
        ] {
            let stretches = crate::activity::Activity::from_record(record).stretches();
            let mut time = [0i64; 3];
            for (start, end, kind) in &stretches {
                time[of(*kind)] += end - start;
            }
            assert_eq!(time, times);
            // the log accounts for all of the bar
            assert_eq!(time.iter().sum::<i64>(), BAR);
            // From the first view, where the bar is 115 pixels, to where every stretch is
            // wide: among them where the runs are wider than a pixel and the holds are not.
            for us_to_the_pixel in [69_541.0, 20_000.0, 7_500.0, 5_563.0, 3_000.0, 1_000.0] {
                let place = |start: i64, end: i64| {
                    interval_pixels(start as f64, end as f64, 0.0, us_to_the_pixel, 200_000.0)
                };
                let mut painted = Vec::new();
                let bar = (0.0, (BAR as f64 / us_to_the_pixel) as f32);
                each_stretch_to_paint(&stretches, bar, place, |x0, x1, kind, share, _| {
                    painted.push((x0, x1, kind, share));
                });
                // Over the columns of pixels that the bar has all of. What it has of the
                // one after them, which it ends in, is time at work in both.
                let width = (BAR as f64 / us_to_the_pixel).floor();
                let past_them = BAR as f64 / us_to_the_pixel - width;
                let (seen, bare) = left_to_see(&painted, &KINDS, width);
                for kind in KINDS {
                    let mut share = time[of(kind)] as f64 / us_to_the_pixel;
                    if kind == Stretch::Worked {
                        share -= past_them;
                    }
                    let seen = seen[of(kind)];
                    assert!(
                        (seen - share).abs() < LEFT_TO_SEE_WITHIN,
                        "{kind:?} at {us_to_the_pixel} us to the pixel: {seen} px are left to \
                         see of {share}"
                    );
                }
                // nothing of them is bare
                assert!(
                    bare < LEFT_TO_SEE_WITHIN,
                    "{bare} px of {width} are bare at {us_to_the_pixel} us to the pixel"
                );
                // The log accounts for all of every column, so each column that is
                // painted by shares has a kind that is painted first and is opaque, to the
                // last bit: it is what is hatched, and what the name of the bar is read on.
                let by_shares = painted.iter().filter(|rect| rect.3.is_some());
                let mut columns = 0;
                let mut last = None;
                for &(x0, _, _, share) in by_shares.clone() {
                    if last != Some(x0) && f64::from(x0) < width {
                        assert_eq!(share, Some(1.0), "the column at {x0}");
                    }
                    columns += usize::from(last != Some(x0));
                    last = Some(x0);
                }
                // no more rects than the three kinds of each column, and a rect to a stretch
                assert!(columns <= width as usize + 1 && by_shares.count() <= 3 * columns);
                assert!(painted.iter().filter(|rect| rect.3.is_none()).count() <= stretches.len());
            }
        }
    }

    /// What each of [`SHARING`] has of each of the first `columns` columns of pixels, as
    /// `place` puts `stretches`: what the painting of a column is held to.
    fn shares_of_columns(
        stretches: &[(i64, i64, Stretch)],
        place: impl Fn(i64, i64) -> Option<(f32, f32)>,
        columns: usize,
    ) -> Vec<[f64; SHARING.len()]> {
        let mut shares = vec![[0.0; SHARING.len()]; columns];
        for &(start, end, stretch) in stretches {
            let kind = SHARING.iter().position(|kind| *kind == stretch);
            let (Some(kind), Some((x0, x1))) = (kind, place(start, end)) else {
                continue;
            };
            let (x0, x1) = (f64::from(x0), f64::from(x1));
            let (first, last) = (x0.floor() as usize, x1.floor() as usize);
            for (column, has) in shares.iter_mut().enumerate().take(last + 1).skip(first) {
                let (from, to) = (column as f64, column as f64 + 1.0);
                has[kind] += (x1.min(to) - x0.max(from)).max(0.0);
            }
        }
        shares
    }

    /// The columns of pixels that are hatched for a discarded run or a hold, as `painted`
    /// has them. A stretch that is given as it is has those from the whole pixel nearest
    /// to its start to the one nearest to its end, which is what a painter that keeps to
    /// whole pixels makes of it. A column that is painted by shares is one of them where
    /// the kind that is hatched there is one of the two.
    fn hatched_columns(painted: &[(f32, f32, Stretch, Option<f32>)]) -> BTreeSet<i32> {
        let mut hatched = BTreeSet::new();
        for &(x0, x1, kind, share) in painted {
            if !matches!(kind, Stretch::Discarded | Stretch::Held) {
                continue;
            }
            match share {
                None => hatched.extend(x0.round() as i32..x1.round() as i32),
                Some(opacity) if is_hatched_at(opacity) => {
                    hatched.insert(x0 as i32);
                }
                Some(_) => {}
            }
        }
        hatched
    }

    /// A column of pixels is hatched for a discarded run or a hold where one of them has
    /// the most of it: more than any other kind, and more than what no stretch has. A log
    /// leaves some microseconds between one stretch and the next, as the real ones do,
    /// and the bar of a command that was killed and held 640 times is hatched from end to
    /// end all the same, at the first view and zoomed in. So is one that was frozen for
    /// four fifths of its time.
    #[test]
    fn a_column_is_hatched_for_what_has_the_most_of_it_whatever_a_log_leaves_between_stretches() {
        use serde_json::json;
        const BAR: i64 = 8_000_000;
        const EACH: i64 = 12_500;
        let turns = |of: &dyn Fn(i64) -> serde_json::Value| -> Vec<serde_json::Value> {
            (0..BAR / EACH).map(of).collect()
        };
        // Killed 640 times after a run of 7.5 ms, and held after each for the rest of the
        // turn but for `gap` microseconds, of which the log says nothing.
        let kills = |gap: i64| {
            json!({"ph": "X", "cat": "test", "name": "kills", "ts": 0, "dur": BAR, "args": {
                "activity": {"version": 1,
                    "spans": turns(&|n| json!(["Local.Execute", n * EACH, 7_500, false]))},
                "guard": {"version": 1,
                    "holds": turns(&|n| json!(["killed", n * EACH + 7_500, 5_000 - gap])),
                    "discarded": turns(&|n| json!([n * EACH, 7_500]))}}})
        };
        // At work at the start of each turn, and frozen for 10 ms from 2.5 ms on: the work
        // stops `gap` microseconds before that.
        let freezes = |gap: i64| {
            json!({"ph": "X", "cat": "test", "name": "freezes", "ts": 0, "dur": BAR, "args": {
                "activity": {"version": 1,
                    "spans": turns(&|n| json!(["Local.Execute", n * EACH, 2_500 - gap, false]))},
                "guard": {"version": 1,
                    "holds": turns(&|n| json!(["frozen", n * EACH + 2_500, 10_000]))}}})
        };
        let bars = [
            kills(0),
            kills(20),
            kills(30),
            kills(100),
            kills(250),
            freezes(100),
            freezes(250),
        ];
        for record in &bars {
            let stretches = crate::activity::Activity::from_record(record).stretches();
            // The first view of a command of a minute, where a column has three turns,
            // then one with a turn to a column and a half, then one in which every
            // stretch is longer than three pixels.
            for us_to_the_pixel in [41_841.0, 8_368.2, 697.4] {
                let place = |start: i64, end: i64| {
                    interval_pixels(start as f64, end as f64, 0.0, us_to_the_pixel, 200_000.0)
                };
                let width = BAR as f64 / us_to_the_pixel;
                let mut painted = Vec::new();
                let bar = (0.0, width as f32);
                each_stretch_to_paint(&stretches, bar, place, |x0, x1, kind, share, _| {
                    painted.push((x0, x1, kind, share));
                });
                let hatched = hatched_columns(&painted);
                // the columns that the bar has all of
                let columns = width.floor() as usize;
                let mut most_is_hatched = 0;
                let shares = shares_of_columns(&stretches, place, columns);
                for (column, has) in shares.iter().enumerate() {
                    // what the kinds have of the column, and what no stretch has, the
                    // most first: each with whether it is a kind that is hatched
                    let is_hatched =
                        |kind: &Stretch| matches!(kind, Stretch::Discarded | Stretch::Held);
                    let mut parts: Vec<(f64, bool)> = SHARING
                        .iter()
                        .zip(has)
                        .map(|(kind, share)| (*share, is_hatched(kind)))
                        .collect();
                    parts.push((1.0 - has.iter().sum::<f64>(), false));
                    parts.sort_by(|a, b| b.0.total_cmp(&a.0));
                    // a column that two have all but the same of is either's
                    if parts[0].0 - parts[1].0 < 0.02 {
                        continue;
                    }
                    most_is_hatched += usize::from(parts[0].1);
                    assert_eq!(
                        hatched.contains(&(column as i32)),
                        parts[0].1,
                        "column {column} at {us_to_the_pixel} us to the pixel has {has:?}"
                    );
                }
                // what is hatched has four fifths of the time of each of these bars, or more
                assert!(
                    most_is_hatched * 10 >= columns * 7,
                    "{most_is_hatched} of {columns} columns at {us_to_the_pixel} us to the pixel"
                );
            }
        }
    }

    /// Whatever the stretches of a bar are, narrow and wide together, with time between
    /// them that no stretch has: what is left to see of each kind is what it has of the
    /// bar, and what is left bare is what no stretch has.
    #[test]
    fn what_is_left_to_see_of_stretches_of_any_widths_and_kinds_is_what_they_have() {
        // numbers that are the same at every run
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut below = |n: i64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as i64
        };
        for round in 0..300 {
            // A bar in pieces, one after the other: most of them far narrower than a
            // pixel, some as wide as many. Each is of a kind, or is time that the log
            // says nothing of.
            let mut at = 0;
            let mut pieces = Vec::new();
            for _ in 0..20 + below(180) {
                let longest = if below(4) == 0 { 2_000 } else { 60 };
                let lasts = 1 + below(longest);
                let kind = SHARING.get(below(5) as usize).copied();
                pieces.push((at, at + lasts, kind));
                at += lasts;
            }
            // in the order in which they are painted: kind by kind, each in time order
            let stretches: Vec<(i64, i64, Stretch)> = SHARING
                .iter()
                .flat_map(|kind| {
                    let of_kind = pieces.iter().filter(move |piece| piece.2 == Some(*kind));
                    of_kind.map(move |piece| (piece.0, piece.1, *kind))
                })
                .collect();
            let us_to_the_pixel = [100.0, 170.0, 450.0, 2_000.0][round % 4];
            let place = |start: i64, end: i64| {
                interval_pixels(start as f64, end as f64, 0.0, us_to_the_pixel, 1.0e6)
            };
            let mut painted = Vec::new();
            let bar = (0.0, (at as f64 / us_to_the_pixel) as f32);
            each_stretch_to_paint(&stretches, bar, place, |x0, x1, kind, share, _| {
                painted.push((x0, x1, kind, share));
            });
            // over the columns of pixels that the bar has all of, and the time that is in them
            let width = (at as f64 / us_to_the_pixel).floor();
            let in_them = |us: i64| (us as f64).min(width * us_to_the_pixel);
            let (seen, bare) = left_to_see(&painted, &SHARING, width);
            let mut accounted = 0.0;
            for (kind, seen) in SHARING.iter().zip(seen) {
                let of_kind = stretches.iter().filter(|stretch| stretch.2 == *kind);
                let time: f64 = of_kind
                    .map(|stretch| in_them(stretch.1) - in_them(stretch.0))
                    .sum();
                accounted += time;
                let has = time / us_to_the_pixel;
                assert!(
                    (seen - has).abs() < LEFT_TO_SEE_WITHIN,
                    "round {round}: {seen} px are left to see of the {has} of {kind:?}"
                );
            }
            let unaccounted = width - accounted / us_to_the_pixel;
            assert!(
                (bare - unaccounted).abs() < LEFT_TO_SEE_WITHIN,
                "round {round}: {bare} px are bare, and no stretch has {unaccounted}"
            );
            // Of the kinds of a column that is painted by shares, the first alone can be
            // more than half opaque, and it is where it has more of the column than what
            // no stretch has: it is the one that is hatched.
            let shares = shares_of_columns(&stretches, place, width as usize);
            let by_shares: Vec<_> = painted.iter().filter(|rect| rect.3.is_some()).collect();
            for of_column in by_shares.chunk_by(|a, b| a.0 == b.0) {
                let column = of_column[0].0 as usize;
                // but for the column in which the bar ends
                let Some(has) = shares.get(column) else {
                    continue;
                };
                let most = has.iter().copied().fold(0.0, f64::max);
                let bare = 1.0 - has.iter().sum::<f64>();
                if (most - bare).abs() > 0.001 {
                    assert_eq!(
                        of_column[0].3.is_some_and(is_hatched_at),
                        most > bare,
                        "round {round}, column {column}: {has:?}"
                    );
                }
                let after_it = of_column[1..].iter();
                assert!(
                    after_it
                        .clone()
                        .all(|rect| !rect.3.is_some_and(is_hatched_at))
                );
            }
            // every rect is on the bar, and a share of a column is on a whole column
            for &(x0, x1, _, share) in &painted {
                assert!(0.0 <= x0 && x0 < x1 && f64::from(x1) <= width + 1.0);
                if let Some(opacity) = share {
                    assert_eq!((x0.fract(), x1 - x0), (0.0, 1.0));
                    assert!(0.0 < opacity && opacity <= 1.0);
                }
            }
        }
    }

    /// A column of the strip of the actions in flight has the most that were in flight at
    /// any time of it: the largest of the buckets that it covers. So the peak that the
    /// strip says is the same however wide its columns are and wherever they start, and
    /// with all of the actions in view it is the peak of the whole command.
    #[test]
    fn a_column_of_the_in_flight_strip_has_the_largest_of_the_buckets_that_it_covers() {
        // eight buckets of 100 each
        let in_flight = [1, 5, 2, 9, 3, 0, 7, 4];
        let window = (0, 800);
        let column = |t: f64, length: f64| in_flight_in_column(&in_flight, window, t, length);
        // one bucket, and no part of the next
        assert_eq!(column(0.0, 100.0), Some(1));
        assert_eq!(column(300.0, 100.0), Some(9));
        assert_eq!(column(310.0, 20.0), Some(9));
        // more than one: the largest of them, wherever in the column it is
        assert_eq!(column(0.0, 200.0), Some(5));
        assert_eq!(column(150.0, 100.0), Some(5));
        assert_eq!(column(250.0, 400.0), Some(9));
        assert_eq!(column(400.0, 300.0), Some(7));
        // a column that reaches into the buckets from before them, or past their end
        assert_eq!(column(-100.0, 150.0), Some(1));
        assert_eq!(column(750.0, 150.0), Some(4));
        assert_eq!(column(-1_000.0, 5_000.0), Some(9));
        // and one that is at no time of theirs
        assert_eq!(column(-200.0, 100.0), None);
        assert_eq!(column(-100.0, 100.0), None);
        assert_eq!(column(800.0, 100.0), None);
        assert_eq!(in_flight_in_column(&[], window, 0.0, 100.0), None);

        // Columns of any width, laid from any start: the largest of them is the largest
        // bucket. A column that had the bucket at its start alone would miss it.
        for width in [1.0, 7.0, 33.0, 100.0, 250.0, 333.0, 800.0] {
            for start in [0.0, -50.0, -249.0] {
                let columns = (0..2_000).map(|c| start + f64::from(c) * width);
                let peak = columns.filter_map(|t| column(t, width)).max();
                assert_eq!(peak, Some(9), "columns of {width} from {start}");
            }
        }
    }

    /// A trace whose every action is instantaneous has a span of zero, and
    /// one with no action at all has no lane, so both scrollbars divide by
    /// zero. egui accepts a NaN rect and paints it, so nothing downstream
    /// reports the mistake.
    #[test]
    fn a_thumb_stays_finite_when_there_is_nothing_to_scroll() {
        for (pos, view, min_len, min_pos) in [(0.0, 0.0, 0.005, -0.5), (0.0, 640.0, 0.02, 0.0)] {
            let (p, len) = super::thumb(pos, view, 0.0, min_len, min_pos);
            assert!(p.is_finite() && len.is_finite(), "pos {p}, len {len}");
            assert!((min_pos as f32..=1.0).contains(&p), "pos {p}");
            assert!((min_len as f32..=1.0).contains(&len), "len {len}");
        }

        let (p, len) = super::thumb(250.0, 500.0, 1000.0, 0.02, 0.0);
        assert_eq!((p, len), (0.25, 0.5), "a real total is still divided by");
    }
}
