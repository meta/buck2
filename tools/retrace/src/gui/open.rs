/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! The Open menu and the command chooser: getting a build into the window.
//!
//! A build arrives named three different ways — a trace file someone
//! handed you, a build id out of a task or a paste, or one of the builds
//! this checkout just ran — so there are three ways in. All three end at
//! the same [`Request`], which the app turns into a fresh load.
//!
//! Nothing here loads anything itself. The menu and the chooser only
//! record what was asked for; replacing the trace is the app's job, because the app is
//! what owns the `Ready` being replaced. That split is what frees the
//! previous build: assigning a new state drops the old `Ready` whole, and
//! with it the trace, the graph, the minimap texture and every cache
//! derived from them. No field has to be remembered and reset.

use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;

use super::Ready;
use super::Worker;
use super::widgets;
use crate::analyses;
use crate::command_line;
use crate::config;
use crate::humanize;
use crate::ingest;
use crate::types::Outcome;

/// How many local logs the recent-commands list offers. buck2 keeps
/// fewer than this in most checkouts; the cap is so a log directory
/// nobody has cleaned cannot produce a menu taller than the screen.
const RECENT_LIMIT: usize = 20;

/// What the list says where there is no checkout to list the commands of.
const NO_CHECKOUT: &str = "no Buck checkout here, so there are no recent commands to list \u{2014} \
                           paste a Command ID or a path above, or use Trace file\u{2026}";

/// Commands buck2 runs on its own, to tidy up after the ones somebody asked for. Nobody looks
/// for one in a list of what they ran, so the list leaves them out until the box is searching.
const HOUSEKEEPING: [&str; 1] = ["clean-stale"];

/// What the list says in place of its rows when every command it has is one of [`HOUSEKEEPING`].
const ONLY_HOUSEKEEPING: &str = "only buck2's own housekeeping so far \u{2014} search for \
                                 clean-stale to list it, or run a Buck command";

/// What the menu asked for.
pub enum Request {
    /// A trace JSON already on disk. Its graph sidecar is discovered
    /// beside it, the same way a command-line path is.
    Trace(PathBuf),
    /// A log, a build id, or the newest local log. Ingest resolves it
    /// and writes the trace/graph pair before the parse.
    ///
    /// The second field is the checkout to search for local logs. The
    /// menu resolves it and hands it over, because a window's working
    /// directory is not the checkout it is showing — see [`local_root`].
    Ingest(ingest::Source, PathBuf),
}

impl Request {
    /// What to call this load while it is running.
    pub fn label(&self) -> String {
        match self {
            Request::Trace(p) => p.display().to_string(),
            Request::Ingest(ingest::Source::Path(p), _) => p.display().to_string(),
            Request::Ingest(ingest::Source::TraceId(id), _) => id.clone(),
            Request::Ingest(ingest::Source::Last, _) => "the newest local command".to_owned(),
        }
    }
}

/// Everything the Open menu needs to remember between frames.
#[derive(Default)]
pub struct OpenState {
    /// A native file dialog running off the UI thread. The window keeps
    /// painting the current build while it is up, so cancelling costs
    /// nothing.
    pub picking: Option<mpsc::Receiver<Option<PathBuf>>>,
    /// The chooser, while its window is open over the command on screen.
    pub chooser: Option<Chooser>,
    /// Handed up to the app, which is the only thing that can act on it.
    pub req: Option<Request>,
    /// Why the last Open did not happen. Set by the app when a load
    /// fails, cleared when the window is dismissed.
    pub err: Option<String>,
    /// The Local cache popup, while it is open.
    pub cache: Option<super::cache_ui::CacheView>,
    /// The directory the Local cache popup shows, for a test that must not show this machine's.
    /// `None` is the local cache.
    pub cache_dir: Option<PathBuf>,
}

impl OpenState {
    /// Whether a file dialog is up, whichever part of the window opened it. Nothing opens a
    /// second one while it is, so no pick ever has to be dropped to make room for another.
    fn dialog_up(&self) -> bool {
        self.picking.is_some()
            || self
                .chooser
                .as_ref()
                .is_some_and(|chooser| chooser.picking.is_some())
    }

    /// Opens the chooser's popup, or leaves the one that is open as it is and gives its box the
    /// keyboard. Asking again is not asking to start over: what was typed stays, and so does a
    /// file dialog the chooser has up.
    fn open_chooser(&mut self) {
        match &mut self.chooser {
            Some(chooser) => chooser.focus = true,
            None => self.chooser = Some(Chooser::focused()),
        }
    }

    /// The file dialog that is still up, whichever part of the window opened it.
    fn into_dialog(self) -> Option<mpsc::Receiver<Option<PathBuf>>> {
        self.picking
            .or_else(|| self.chooser.and_then(|chooser| chooser.picking))
    }

    /// Takes over the file dialog that is still up on what this window's command replaces: the
    /// start screen's chooser, or the command that was open before. What is picked in it then
    /// opens over this command.
    pub(super) fn inherit_dialog(&mut self, start_screen: Chooser, replaced: Option<OpenState>) {
        self.picking = start_screen
            .picking
            .or_else(|| replaced.and_then(OpenState::into_dialog));
    }

    /// Closes the chooser's popup. A file dialog the chooser opened may still be up: it is
    /// handed on to the window, so that what is picked in it still opens.
    pub fn close_chooser(&mut self) {
        if let Some(chooser) = self.chooser.take()
            && self.picking.is_none()
        {
            self.picking = chooser.picking;
        }
    }
}

/// The checkout whose logs the local-log menus offer, or `None` if there
/// is not one to offer.
///
/// The build on screen first, then the process's working directory. A
/// window is as likely to have been opened from a desktop icon as from a
/// shell inside a checkout, so the working directory is a last resort
/// rather than the answer: it is neither chosen by nor visible to the
/// person clicking, and reaching for it silently is what turns "Newest
/// local build" into a button that can only fail.
pub fn local_root(app: &Ready) -> Option<PathBuf> {
    std::path::Path::new(&app.tr.path)
        .parent()
        .and_then(ingest::project_root)
        .or_else(|| {
            std::env::current_dir()
                .ok()
                .as_deref()
                .and_then(ingest::project_root)
        })
}

/// The menu itself. Drawn inside `Open` in the menu bar.
pub fn menu(app: &mut Ready, ui: &mut egui::Ui) {
    let root = local_root(app);
    if ui
        .button("Commands\u{2026}")
        .on_hover_text(
            "this checkout's recent commands, and a box for a Command ID, a link or a path",
        )
        .clicked()
    {
        app.open.open_chooser();
        widgets::popup_raise(ui.ctx(), CHOOSER_KEY);
        ui.close();
    }

    if ui
        .add_enabled(
            !app.open.dialog_up(),
            egui::Button::new("Trace file\u{2026}"),
        )
        .on_hover_text("a retrace `-trace.json`; the `-graph.json` beside it is picked up too")
        .on_disabled_hover_text("a file dialog is already open")
        .clicked()
    {
        start_pick(app);
        ui.close();
    }

    ui.separator();

    match &root {
        Some(root) => {
            if ui
                .button("Newest local command")
                .on_hover_text("the log buck2 wrote last, whatever it was")
                .clicked()
            {
                app.open.req = Some(Request::Ingest(ingest::Source::Last, root.clone()));
                ui.close();
            }
        }
        None => {
            // it cannot work without a checkout, so it says so instead of offering a click whose
            // only outcome is an error
            ui.add_enabled(false, egui::Button::new("Newest local command"))
                .on_disabled_hover_text(
                    "no buck project here \u{2014} this window was not opened from a checkout, \
                     and the build on screen is not inside one",
                );
        }
    }

    ui.separator();

    if ui
        .button("Reload this command")
        .on_hover_text("re-read the trace from disk")
        .clicked()
    {
        app.open.req = Some(Request::Trace(PathBuf::from(&app.tr.path)));
        ui.close();
    }

    ui.separator();

    if ui
        .button("Local cache\u{2026}")
        .on_hover_text(
            "what retrace keeps of the commands it has opened, how much room that takes, and \
             removing what is no longer wanted",
        )
        .clicked()
    {
        let dir = app
            .open
            .cache_dir
            .clone()
            .unwrap_or_else(ingest::default_out_dir);
        app.open.cache = Some(super::cache_ui::CacheView::open(dir));
        widgets::popup_raise(ui.ctx(), super::cache_ui::KEY);
        ui.close();
    }
}

/// What a worker thread has read from one of the listed logs.
enum Read {
    /// From the log's header: how its command was started.
    Started(ingest::Invoked),
    /// From the rest of the log: how its command ended.
    Ended(Outcome),
}

/// One checkout's local logs as last listed, with what has been read from each so far.
struct RecentList {
    /// Why there is no list, when there is none: the answer belongs where the list would be.
    logs: Result<Vec<ingest::RecentLog>, String>,
    /// How the command of each of `logs` was started, in the same order. `None` until its header
    /// has been read, and for good when the header cannot be read.
    invoked: Vec<Option<ingest::Invoked>>,
    /// How the command of each of `logs` ended, in the same order. `None` until its log has been
    /// read through, and for good when it cannot be.
    outcomes: Vec<Option<Outcome>>,
    /// Reads the logs off the UI thread. `None` once the last of them has been taken in.
    reading: Option<Worker<(usize, Read)>>,
    /// The checkout the logs belong to. Where a command was started is shown relative to it.
    checkout: Option<PathBuf>,
}

impl RecentList {
    /// Lists the logs of the checkout around `root` and starts reading them.
    ///
    /// The listing is a directory read plus a stat per log: too much to repeat every frame, and
    /// little enough to do here. The rest needs each log opened, so a worker thread reads it.
    fn read(root: &Path) -> Self {
        let checkout = ingest::project_root(root);
        let logs = match &checkout {
            Some(_) => ingest::recent_logs(RECENT_LIMIT, root).map_err(|e| format!("{e:#}")),
            None => Err(NO_CHECKOUT.to_owned()),
        };
        let paths: Vec<PathBuf> = logs.iter().flatten().map(|log| log.path.clone()).collect();
        Self {
            invoked: vec![None; paths.len()],
            outcomes: vec![None; paths.len()],
            reading: read_logs(paths),
            logs,
            checkout,
        }
    }

    /// The rows to draw, each with the log it opens, in the order `sort` asks for. With nothing
    /// in the box these are the listed commands, less the ones buck2 runs for its own
    /// housekeeping. With something in it, they are every command it is found in.
    fn rows(&self, filter: &str, clock: &Clock, sort: Sort) -> Vec<(PathBuf, RecentRow)> {
        let filter = filter.to_lowercase();
        let rows: Vec<(PathBuf, RecentRow)> = self
            .logs
            .iter()
            .flatten()
            .zip(self.invoked.iter().zip(&self.outcomes))
            .filter(|(log, _)| !filter.is_empty() || !HOUSEKEEPING.contains(&log.command.as_str()))
            .map(|(log, (invoked, outcome))| {
                let checkout = self.checkout.as_deref();
                let row = RecentRow::new(log, invoked.as_ref(), *outcome, checkout, clock);
                (log.path.clone(), row)
            })
            .filter(|(_, row)| row.matches(&filter))
            .collect();
        let column = sort.column as usize;
        let order = widgets::order_by(
            &rows,
            sort.descending,
            |(_, row)| row.cells[column].as_str(),
            |(_, row)| row.keys[column],
        );
        let mut rows: Vec<Option<(PathBuf, RecentRow)>> = rows.into_iter().map(Some).collect();
        order
            .into_iter()
            .filter_map(|index| rows[index].take())
            .collect()
    }

    /// The Command ID of the listed log at `path`, when it is listed and its name has one.
    fn id_of(&self, path: &Path) -> Option<String> {
        self.logs
            .iter()
            .flatten()
            .find(|log| log.path == path)
            .map(|log| log.trace_id.clone())
            .filter(|id| !id.is_empty())
    }

    /// Takes in what has been read since the last frame.
    fn poll(&mut self, ctx: &egui::Context) {
        let Some(reading) = &self.reading else {
            return;
        };
        loop {
            match reading.try_recv() {
                Ok((index, Read::Started(invoked))) => {
                    if let Some(slot) = self.invoked.get_mut(index) {
                        *slot = Some(invoked);
                    }
                }
                Ok((index, Read::Ended(outcome))) => {
                    if let Some(slot) = self.outcomes.get_mut(index) {
                        *slot = Some(outcome);
                    }
                }
                Err(mpsc::TryRecvError::Empty) => {
                    // nothing else wakes the window when the worker sends something
                    ctx.request_repaint_after(Duration::from_millis(100));
                    return;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.reading = None;
                    return;
                }
            }
        }
    }
}

/// Reads `logs` on a worker thread, sending back what it reads with the log's place in the
/// list. It reads every header first: that is quick, and fills in most of a row. Then it reads
/// each log through for how its command ended, which takes as long as the log is big. A log that
/// cannot be read sends nothing. `None` when there is nothing to read, or no thread to read it
/// on.
fn read_logs(logs: Vec<PathBuf>) -> Option<Worker<(usize, Read)>> {
    if logs.is_empty() {
        return None;
    }
    let (tx, worker, cancel) = Worker::channel();
    std::thread::Builder::new()
        .name("retrace-recent".into())
        .spawn(move || {
            for (index, log) in logs.iter().enumerate() {
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                if let Ok(invoked) = ingest::invoked(log)
                    && tx.send((index, Read::Started(invoked))).is_err()
                {
                    // the list was dropped while this was still reading
                    return;
                }
            }
            for (index, log) in logs.iter().enumerate() {
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                if let Ok(outcome) = ingest::outcome(log, &cancel)
                    && tx.send((index, Read::Ended(outcome))).is_err()
                {
                    return;
                }
            }
        })
        .ok()
        .map(|_| worker)
}

/// The columns of the recent-commands table, in the order they are drawn. A command line's
/// options have no column: they are what makes two builds of one target hard to tell apart at
/// a glance. The box above the table searches them all the same.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Col {
    Timestamp,
    Command,
    Outcome,
    CommandId,
    Mode,
    Target,
    Duration,
    Size,
    StartedIn,
}

impl Col {
    const ALL: [Col; 9] = [
        Col::Timestamp,
        Col::Command,
        Col::Outcome,
        Col::CommandId,
        Col::Mode,
        Col::Target,
        Col::Duration,
        Col::Size,
        Col::StartedIn,
    ];

    fn title(self) -> &'static str {
        match self {
            Col::Timestamp => "Timestamp",
            Col::Command => "Command",
            Col::Outcome => "Outcome",
            Col::CommandId => "Command ID",
            Col::Mode => "Mode",
            Col::Target => "Target",
            Col::Duration => "Duration",
            Col::Size => "Size",
            Col::StartedIn => "Started in",
        }
    }

    /// Numbers are set against the right edge of their column, so that they line up.
    fn right_aligned(self) -> bool {
        matches!(self, Col::Duration | Col::Size)
    }

    /// The color of the column's text in a row: stronger for what names the command, weaker
    /// for what only describes its log.
    fn text_color(self, visuals: &egui::Visuals) -> egui::Color32 {
        match self {
            Col::Command => visuals.strong_text_color(),
            Col::CommandId | Col::Size | Col::StartedIn => visuals.weak_text_color(),
            _ => visuals.text_color(),
        }
    }
}

/// Which column the table is in the order of, and which way round.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Sort {
    column: Col,
    descending: bool,
}

impl Default for Sort {
    /// The newest command first.
    fn default() -> Self {
        Self {
            column: Col::Timestamp,
            descending: true,
        }
    }
}

impl Sort {
    /// The order a click on `column`'s heading asks for: the other way round when the table is
    /// already in that column's order, and otherwise that column's, latest or largest first.
    fn clicked(self, column: Col) -> Self {
        if self.column == column {
            Self {
                descending: !self.descending,
                ..self
            }
        } else {
            Self {
                column,
                descending: true,
            }
        }
    }

    /// The mark beside the heading of the column the table is in the order of.
    fn arrow(self) -> &'static str {
        if self.descending {
            " \u{25be}"
        } else {
            " \u{25b4}"
        }
    }
}

/// The space above and below the text of a line of the table.
const LINE_PADDING: f32 = 5.0;

/// The space between the text of an outcome and each end of the pill it is drawn in.
const PILL_PADDING: f32 = 6.0;

/// The geometry the headings and every row share, so that the columns line up.
struct TableLayout {
    /// How wide each column is: as wide as the widest thing in it, its heading included.
    widths: [f32; Col::ALL.len()],
    /// How wide a whole line is: every column, or the space the table is given if that is more.
    width: f32,
}

impl TableLayout {
    fn new(ui: &egui::Ui, rows: &[(PathBuf, RecentRow)], sort: Sort) -> Self {
        let widths = Col::ALL.map(|column| {
            // room for the mark under every heading, so that a click on one moves no column
            let heading = text_width(ui, &format!("{}{}", column.title(), sort.arrow()));
            let pill = if column == Col::Outcome {
                2.0 * PILL_PADDING
            } else {
                0.0
            };
            rows.iter()
                .map(|(_, row)| text_width(ui, &row.cells[column as usize]) + pill)
                .fold(heading, f32::max)
        });
        let needed = widths.iter().sum::<f32>()
            + Self::gap(ui) * (Col::ALL.len() - 1) as f32
            + 2.0 * ui.spacing().button_padding.x;
        Self {
            widths,
            width: needed.max(ui.available_width()),
        }
    }

    /// The space between two columns.
    fn gap(ui: &egui::Ui) -> f32 {
        3.0 * ui.spacing().item_spacing.x
    }

    /// Allocates the next line of the table.
    fn line(&self, ui: &mut egui::Ui, sense: egui::Sense) -> (egui::Rect, egui::Response) {
        let height = ui.text_style_height(&egui::TextStyle::Body) + 2.0 * LINE_PADDING;
        ui.allocate_exact_size(egui::vec2(self.width, height), sense)
    }

    /// Where each column is on the line at `line`.
    fn cells(&self, ui: &egui::Ui, line: egui::Rect) -> [egui::Rect; Col::ALL.len()] {
        let mut left = line.left() + ui.spacing().button_padding.x;
        self.widths.map(|width| {
            let cell = egui::Rect::from_min_max(
                egui::pos2(left, line.top()),
                egui::pos2(left + width, line.bottom()),
            );
            left += width + Self::gap(ui);
            cell
        })
    }
}

/// Paints `text` on one line in `cell`, against its left edge or its right one.
fn paint_cell(ui: &egui::Ui, cell: egui::Rect, right: bool, text: &str, color: egui::Color32) {
    let font = egui::TextStyle::Body.resolve(ui.style());
    let (at, align) = if right {
        (cell.right_center(), egui::Align2::RIGHT_CENTER)
    } else {
        (cell.left_center(), egui::Align2::LEFT_CENTER)
    };
    ui.painter().text(at, align, text, font, color);
}

/// Paints how a command ended as a pill at the left of `cell`: green for a success, the failure
/// color for a failure. A command with no recorded end gets none.
fn paint_outcome(ui: &egui::Ui, cell: egui::Rect, text: &str, outcome: Outcome) {
    let fill = match outcome {
        Outcome::Success => config::ui_color(config::UI_SUCCESS),
        Outcome::Failed => widgets::fail_color(),
        Outcome::Unknown => return,
    };
    let font = egui::TextStyle::Body.resolve(ui.style());
    let ink = config::black_or_white_on(fill);
    let text = ui.painter().layout_no_wrap(text.to_owned(), font, ink);
    let size = text.size() + egui::vec2(2.0 * PILL_PADDING, 2.0);
    let pill = egui::Rect::from_min_size(
        egui::pos2(cell.left(), cell.center().y - size.y / 2.0),
        size,
    );
    ui.painter().rect_filled(pill, size.y / 2.0, fill);
    ui.painter()
        .galley(pill.min + egui::vec2(PILL_PADDING, 1.0), text, ink);
}

/// What a click on the recent-commands table asks for.
enum Clicked {
    /// A row: open the command of this log.
    Row(PathBuf),
    /// A heading: put the table in this column's order.
    Heading(Col),
}

/// Draws `rows` as a table under a line of headings, and returns what was clicked. The table is
/// as wide as its widest row, and scrolls both ways inside the space it is given.
fn recent_table(ui: &mut egui::Ui, rows: &[(PathBuf, RecentRow)], sort: Sort) -> Option<Clicked> {
    let layout = TableLayout::new(ui, rows, sort);
    let mut clicked = None;
    egui::ScrollArea::both()
        .auto_shrink([false, true])
        .show(ui, |ui| {
            if let Some(column) = headings(ui, &layout, sort) {
                clicked = Some(Clicked::Heading(column));
            }
            for (log, row) in rows {
                if row.show(ui, &layout).clicked() {
                    clicked = Some(Clicked::Row(log.clone()));
                }
            }
        });
    clicked
}

/// Draws the line of headings, each a button that puts the table in its column's order. Returns
/// the column whose heading was clicked.
fn headings(ui: &mut egui::Ui, layout: &TableLayout, sort: Sort) -> Option<Col> {
    let (line, _) = layout.line(ui, egui::Sense::hover());
    let mut clicked = None;
    for (column, cell) in Col::ALL.into_iter().zip(layout.cells(ui, line)) {
        let id = ui.id().with(("recent-heading", column as usize));
        let response = ui
            .interact(cell, id, egui::Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text("click to sort");
        response.widget_info(|| {
            egui::WidgetInfo::labeled(egui::WidgetType::Button, true, column.title())
        });
        if response.clicked() {
            clicked = Some(column);
        }
        let arrow = if sort.column == column {
            sort.arrow()
        } else {
            ""
        };
        paint_cell(
            ui,
            cell,
            column.right_aligned(),
            &format!("{}{arrow}", column.title()),
            ui.visuals().strong_text_color(),
        );
    }
    ui.painter().hline(
        line.x_range(),
        line.bottom(),
        ui.visuals().widgets.noninteractive.bg_stroke,
    );
    clicked
}

/// The width `text` takes on one line of the body font.
fn text_width(ui: &egui::Ui, text: &str) -> f32 {
    let font = egui::TextStyle::Body.resolve(ui.style());
    ui.painter()
        .layout_no_wrap(text.to_owned(), font, egui::Color32::PLACEHOLDER)
        .size()
        .x
}

/// One row of the recent-commands table.
struct RecentRow {
    /// The text under each column, by [`Col`]. All but the command, its ID and the size of its
    /// log come out of the log, and are empty until a worker thread has read them.
    cells: [String; Col::ALL.len()],
    /// What a column is put in order by where its text would order wrongly: a time, a duration
    /// or a size. `NaN` where the text orders well enough, and where the row has no number.
    keys: [f64; Col::ALL.len()],
    /// How the command ended, once that has been read.
    outcome: Option<Outcome>,
    /// What the box searches, in lower case: the whole command line, options included, and the
    /// Command ID.
    searched: String,
}

impl RecentRow {
    fn new(
        log: &ingest::RecentLog,
        invoked: Option<&ingest::Invoked>,
        outcome: Option<Outcome>,
        checkout: Option<&Path>,
        clock: &Clock,
    ) -> Self {
        // the log's file name carries the subcommand, so it is there before the header is read
        let command = if log.command.is_empty() {
            log.path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default()
        } else {
            log.command.clone()
        };
        let args = invoked.map_or(&[][..], |invoked| invoked.args.as_slice());
        let command_line = invoked.map_or(command.as_str(), |invoked| &invoked.command_line);
        // a log whose header cannot be read still says when it was last written
        let recorded_start = invoked.and_then(|invoked| invoked.started);
        let started = recorded_start.or(log.modified);
        // from when the command says it started to the last thing it wrote to its log
        let took = recorded_start
            .zip(log.modified)
            .and_then(|(started, modified)| modified.duration_since(started).ok());

        let mut cells: [String; Col::ALL.len()] = Default::default();
        let mut keys = [f64::NAN; Col::ALL.len()];
        let mut set = |column: Col, text: String, key: Option<f64>| {
            cells[column as usize] = text;
            keys[column as usize] = key.unwrap_or(f64::NAN);
        };
        set(
            Col::Timestamp,
            started
                .and_then(|started| clock.day_and_time(started))
                .unwrap_or_default(),
            started
                .and_then(|started| started.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|since_epoch| since_epoch.as_secs_f64()),
        );
        set(Col::Command, command.clone(), None);
        let ended = match outcome {
            Some(Outcome::Success) => "Success",
            Some(Outcome::Failed) => "Failed",
            Some(Outcome::Unknown) | None => "",
        };
        set(Col::Outcome, ended.to_owned(), None);
        set(Col::CommandId, short_id(&log.trace_id), None);
        set(Col::Mode, command_line::mode(args), None);
        set(Col::Target, command_line::targets(args), None);
        set(
            Col::Duration,
            took.map_or_else(String::new, |took| humanize::dur(took.as_micros() as f64)),
            took.map(|took| took.as_secs_f64()),
        );
        set(
            Col::Size,
            analyses::fmt_bytes(log.bytes as i64),
            Some(log.bytes as f64),
        );
        set(
            Col::StartedIn,
            invoked.map_or_else(String::new, |invoked| {
                started_in(&invoked.working_dir, checkout)
            }),
            None,
        );

        Self {
            searched: format!("{command_line}\n{}", log.trace_id).to_lowercase(),
            cells,
            keys,
            outcome,
        }
    }

    /// What a screen reader, and a test, calls the row: its cells, without the empty ones.
    fn label(&self) -> String {
        self.cells
            .iter()
            .filter(|cell| !cell.is_empty())
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Whether `filter`, already in lower case, is found in the row's command line or Command
    /// ID. An empty filter is found in every row.
    fn matches(&self, filter: &str) -> bool {
        self.searched.contains(filter)
    }

    /// Draws the row on the next line of the table. The whole row is one click target.
    fn show(&self, ui: &mut egui::Ui, layout: &TableLayout) -> egui::Response {
        let (line, response) = layout.line(ui, egui::Sense::click());
        response.widget_info(|| {
            egui::WidgetInfo::labeled(egui::WidgetType::Button, true, self.label())
        });
        if ui.is_rect_visible(line) {
            if response.hovered() || response.has_focus() {
                let visuals = ui.style().interact(&response);
                ui.painter()
                    .rect_filled(line, visuals.corner_radius, visuals.weak_bg_fill);
            }
            for (column, cell) in Col::ALL.into_iter().zip(layout.cells(ui, line)) {
                let text = &self.cells[column as usize];
                match (column, self.outcome) {
                    (Col::Outcome, Some(outcome)) => paint_outcome(ui, cell, text, outcome),
                    _ => paint_cell(
                        ui,
                        cell,
                        column.right_aligned(),
                        text,
                        column.text_color(ui.visuals()),
                    ),
                }
            }
            ui.painter().hline(
                line.x_range(),
                line.bottom(),
                egui::Stroke::new(1.0, ui.visuals().faint_bg_color),
            );
        }
        response.on_hover_cursor(egui::CursorIcon::PointingHand)
    }
}

/// A Command ID cut down to its first group of digits, which is enough to tell the listed
/// commands apart. The box searches the whole ID.
fn short_id(id: &str) -> String {
    match id.split_once('-') {
        Some((first, _)) => format!("{first}\u{2026}"),
        None => id.to_owned(),
    }
}

/// Where a command was started, for the table: relative to `checkout` when it is inside it,
/// spelled out for the checkout's own root, and as recorded otherwise.
fn started_in(working_dir: &str, checkout: Option<&Path>) -> String {
    let inside = checkout.and_then(|checkout| Path::new(working_dir).strip_prefix(checkout).ok());
    match inside {
        Some(relative) if relative.as_os_str().is_empty() => "checkout root".to_owned(),
        Some(relative) => relative.display().to_string(),
        None => working_dir.to_owned(),
    }
}

/// What time it is, and the time zone that times of day are told in.
#[derive(Clone)]
struct Clock {
    now: SystemTime,
    zone: jiff::tz::TimeZone,
}

impl Clock {
    /// This machine's clock and time zone.
    fn system() -> Self {
        Self {
            now: SystemTime::now(),
            zone: jiff::tz::TimeZone::system(),
        }
    }

    fn zoned(&self, time: SystemTime) -> Option<jiff::ZonedDateTime> {
        let since_epoch = time.duration_since(std::time::UNIX_EPOCH).ok()?;
        let timestamp = jiff::Timestamp::from_second(since_epoch.as_secs() as i64).ok()?;
        Some(timestamp.to_zoned_datetime(self.zone.clone()))
    }

    /// `time` the way a list of recent commands tells it: `Today 5:53 PM`, `Yesterday 9:18 PM`,
    /// `Nov 3 2:10 PM` and, for another year, `Nov 3, 2025 2:10 PM`.
    fn day_and_time(&self, time: SystemTime) -> Option<String> {
        let (at, now) = (self.zoned(time)?, self.zoned(self.now)?);
        let day = if at.date() == now.date() {
            "Today".to_owned()
        } else if now.date().yesterday().ok() == Some(at.date()) {
            "Yesterday".to_owned()
        } else if at.year() == now.year() {
            jiff::fmt::strtime::format("%b %-d", &at).ok()?
        } else {
            jiff::fmt::strtime::format("%b %-d, %Y", &at).ok()?
        };
        let time_of_day = jiff::fmt::strtime::format("%-I:%M %p", &at).ok()?;
        Some(format!("{day} {time_of_day}"))
    }
}

/// Open the OS file dialog on a worker thread.
///
/// Off the UI thread on purpose: the dialog is modal to whatever thread
/// runs it, and the window has a build on screen that should keep
/// repainting — including while someone browses for two minutes and then
/// cancels.
fn start_pick(app: &mut Ready) {
    let start = Path::new(&app.tr.path).parent().map(Path::to_owned);
    app.open.picking = Some(spawn_picker(start));
}

/// Runs the file dialog on its own thread, starting in `start` if given. The receiver yields
/// the picked file, or `None` if the dialog was cancelled.
fn spawn_picker(start: Option<PathBuf>) -> mpsc::Receiver<Option<PathBuf>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut d = rfd::FileDialog::new()
            .set_title("Open a retrace trace")
            .add_filter("retrace trace", &["json"])
            .add_filter("any file", &["*"]);
        if let Some(p) = start {
            d = d.set_directory(p);
        }
        drop(tx.send(d.pick_file()));
    });
    rx
}

/// The outcome of a finished file dialog: `Some(Some(path))` for a pick, `Some(None)` for a
/// cancel, and `None` while it is still up. Clears `picking` once the dialog is done.
fn take_picked(picking: &mut Option<mpsc::Receiver<Option<PathBuf>>>) -> Option<Option<PathBuf>> {
    let rx = picking.as_ref()?;
    let outcome = match rx.try_recv() {
        Err(mpsc::TryRecvError::Empty) => return None,
        // a picker that died left no path and no explanation worth
        // showing, so it counts as a cancel
        Err(mpsc::TryRecvError::Disconnected) => None,
        Ok(picked) => picked,
    };
    *picking = None;
    Some(outcome)
}

/// Collect a finished file dialog. Called once per frame, before the menu bar.
pub fn poll(app: &mut Ready) {
    match take_picked(&mut app.open.picking) {
        None => {}
        Some(Some(p)) => app.open.req = Some(Request::Trace(p)),
        Some(None) => app.toast = Some(("open cancelled".to_owned(), Instant::now())),
    }
}

/// The window a failed Open puts its error in.
///
/// A failed load leaves the build that was on screen where it was, so
/// the error has nowhere else to go — and it is the kind of message (a
/// path, a reason, a suggestion) that has to stay on screen long enough
/// to be read and acted on.
pub fn error_window(app: &mut Ready, ctx: &egui::Context) {
    let Some(err) = app.open.err.clone() else {
        return;
    };
    let mut open = true;
    let mut dismiss = false;
    egui::Window::new("Open failed")
        .collapsible(false)
        .resizable(false)
        .open(&mut open)
        .show(ctx, |ui| {
            ui.set_max_width(560.0);
            ui.label(egui::RichText::new(err).size(11.5));
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new("The command already open is untouched.")
                    .size(10.5)
                    .weak(),
            );
            dismiss |= ui.button("Dismiss").clicked();
        });
    if dismiss || !open {
        app.open.err = None;
    }
}

/// Where a typed build id looks for a local log before downloading it.
///
/// Unlike the local-log menus this has an answer even with no checkout
/// to search — the id is fetched from the log store instead — so it
/// takes the trace's own directory as a last resort rather than
/// disabling itself.
fn typed_root(app: &Ready) -> PathBuf {
    local_root(app).unwrap_or_else(|| {
        std::path::Path::new(&app.tr.path)
            .parent()
            .map_or_else(PathBuf::new, std::path::Path::to_owned)
    })
}

/// Why the window has no command on screen, when there is something to say about it.
pub enum Notice {
    /// The first load failed or was canceled.
    Failed(String),
    /// `--last` found a command that ran no actions, so there is no timeline to open on.
    NothingToShow {
        /// That command's Command ID, when its trace has one.
        command_id: Option<String>,
    },
}

/// The command chooser: the commands this checkout has logs for, and a box that narrows them or
/// names a command that is not listed. It fills the window when no command is on screen, and sits
/// in a window over the command when one is.
#[derive(Default)]
pub struct Chooser {
    /// Read the first time the chooser is drawn and again after each Open or Refresh, so that
    /// coming back to it lists the logs written since.
    recent: Option<RecentList>,
    /// What is typed in the box.
    pub(super) text: String,
    /// The file dialog the chooser has up. When a command opens, the dialog goes with the
    /// window, so that what is picked in it still opens.
    pub(super) picking: Option<mpsc::Receiver<Option<PathBuf>>>,
    /// Puts the caret in the box on the next frame.
    focus: bool,
    /// The order the table is in.
    sort: Sort,
    /// The time and time zone to go by, for a chooser that has to draw the same thing whenever
    /// and wherever it is drawn. `None` goes by this machine's.
    clock: Option<Clock>,
}

impl Chooser {
    /// A chooser about to open over a command, ready to be typed into.
    pub(super) fn focused() -> Self {
        Self {
            focus: true,
            ..Default::default()
        }
    }

    /// A chooser that takes the time to be `now`, and tells times of day in UTC. For a test
    /// that compares what it draws with a picture: the table names days and tells times of day.
    pub fn at_utc(now: SystemTime) -> Self {
        Self {
            clock: Some(Clock {
                now,
                zone: jiff::tz::TimeZone::UTC,
            }),
            ..Default::default()
        }
    }
}

/// The whole window when there is no command in it: retrace was started with no input, or the
/// first load left nothing to show, with `notice` saying why. Returns what to load, if anything
/// was chosen this frame.
pub fn empty_screen(
    chooser: &mut Chooser,
    notice: Option<&Notice>,
    root: &Path,
    ui: &mut egui::Ui,
) -> Option<Request> {
    let mut req = None;
    let ctx = ui.ctx().clone();
    // ⇧Esc closes every popup, and the Help window is the one this window can have.
    super::help_menu::close_on_shift_escape(&ctx);
    egui::Panel::top("bar").show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.menu_button("Help", |ui| super::help_menu::menu(ui, None));
        });
    });
    egui::CentralPanel::default().show(ui, |ui| {
        let said = match notice {
            Some(Notice::Failed(err)) => Some(format!("retrace: {err}")),
            // The command is named, not pointed at: by the time the list is read, a command
            // run since may be above it.
            Some(Notice::NothingToShow {
                command_id: Some(id),
            }) => Some(format!(
                "The newest command, {id}, ran no actions, so it has no timeline to open on. \
                 Choose another command below, or paste that Command ID in the box to see its \
                 command profile."
            )),
            Some(Notice::NothingToShow { command_id: None }) => Some(
                "The newest command ran no actions, so it has no timeline to open on. Choose \
                 another command below."
                    .to_owned(),
            ),
            None => None,
        };
        if let Some(said) = said {
            ui.label(egui::RichText::new(said).size(13.0));
            ui.separator();
        }
        // nothing else in a window with no command opens a file dialog
        req = show_chooser(chooser, root, true, ui);
    });
    super::help_menu::window(&ctx, config::native_popups());
    req
}

/// How wide the chooser's box is.
const BOX_WIDTH: f32 = 520.0;

/// What the chooser's popup over a command is called, in its title bar and among the popups.
const CHOOSER_KEY: &str = "Commands";

/// How big the chooser's popup over a command starts out.
const CHOOSER_SIZE: [f32; 2] = [1000.0, 520.0];

/// What the list says about a Command ID that is not in it, given whether this build can fetch a
/// log this machine does not have. Only a Meta build can.
fn unlisted_id(downloads: bool) -> &'static str {
    if downloads {
        "not in this list \u{2014} Open looks in this checkout's logs, then downloads it"
    } else {
        "not in this list \u{2014} Open looks in this checkout's logs"
    }
}

/// What the chooser makes of the text in its box.
struct Found {
    /// The commands the text leaves in the list.
    rows: Vec<(PathBuf, RecentRow)>,
    /// What Enter and Open take: what the text names outright, or failing that the one listed
    /// command the text narrows the list to.
    opens: Option<Request>,
    /// What the list says in place of its rows when the text leaves none.
    no_match: &'static str,
}

/// Works out what `typed`, the text in the box, finds in `list` and opens. The rows come in the
/// order `sort` asks for, with their times told by `clock`.
fn find(list: &RecentList, typed: &str, root: &Path, clock: &Clock, sort: Sort) -> Found {
    let named = typed_request(typed, root);
    // A link or a log's path names a command in more words than the list is searched by. When
    // the command is a listed one, its Command ID narrows the list to it, so that the list does
    // not say of a command it holds that it is not in it.
    let filter = match &named {
        Some(Request::Ingest(ingest::Source::TraceId(id), _)) => id.clone(),
        Some(Request::Ingest(ingest::Source::Path(log), _)) => {
            list.id_of(log).unwrap_or_else(|| typed.to_owned())
        }
        _ => typed.to_owned(),
    };
    let rows = list.rows(&filter, clock, sort);
    // Someone who types `test` beside a file called `test` is looking for their test command.
    let named = named.or_else(|| {
        let dir = std::env::current_dir().ok()?;
        bare_file(typed, &dir).filter(|_| rows.is_empty())
    });
    let no_match = match &named {
        Some(Request::Ingest(ingest::Source::TraceId(_), _)) => unlisted_id(cfg!(fbcode_build)),
        Some(_) => "not in this list \u{2014} Open loads this file",
        None => "no listed command matches",
    };
    let only = match rows.as_slice() {
        [(log, _)] if !typed.is_empty() => Some(log.clone()),
        _ => None,
    };
    let opens = named
        .or_else(|| only.map(|log| Request::Ingest(ingest::Source::Path(log), root.to_owned())));
    Found {
        rows,
        opens,
        no_match,
    }
}

/// Draws the chooser into `ui`: the box, then the commands of the checkout around `root`.
/// `can_pick` is whether the chooser may open a file dialog: not while the window around it
/// has one up. Returns what to load, if anything was chosen this frame.
fn show_chooser(
    chooser: &mut Chooser,
    root: &Path,
    can_pick: bool,
    ui: &mut egui::Ui,
) -> Option<Request> {
    let mut req = take_picked(&mut chooser.picking)
        .flatten()
        .map(Request::Trace);
    if chooser.picking.is_some() {
        // nothing else wakes the window when the dialog's thread finishes
        ui.ctx().request_repaint_after(Duration::from_millis(100));
    }
    let list = chooser.recent.get_or_insert_with(|| RecentList::read(root));
    list.poll(ui.ctx());
    let clock = chooser.clock.clone().unwrap_or_else(Clock::system);
    let sort = chooser.sort;

    let found = ui
        .horizontal(|ui| {
            let input = ui.add(
                egui::TextEdit::singleline(&mut chooser.text)
                    .desired_width(BOX_WIDTH)
                    .hint_text("search these commands, or paste a Command ID, a link or a path"),
            );
            if std::mem::take(&mut chooser.focus) {
                input.request_focus();
            }
            let entered = input.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            // Only now, with this frame's keys in the text: a paste and the Enter after it can
            // arrive together, and the Enter is for what was pasted.
            let mut found = find(list, chooser.text.trim(), root, &clock, sort);
            let open = ui
                .add_enabled(found.opens.is_some(), egui::Button::new("Open"))
                .on_disabled_hover_text(
                    "type a Command ID, a link to one, a log or trace path, or enough to leave \
                     one command listed",
                )
                .clicked();
            if (open || entered)
                && let Some(request) = found.opens.take()
            {
                req = Some(request);
            }
            if ui
                .add_enabled(
                    can_pick && chooser.picking.is_none(),
                    egui::Button::new("Trace file\u{2026}"),
                )
                .on_hover_text(
                    "a retrace `-trace.json`; the `-graph.json` beside it is picked up too",
                )
                .clicked()
            {
                chooser.picking = Some(spawn_picker(None));
            }
            found
        })
        .inner;
    let nothing_listed = match &list.logs {
        Err(why) => Some(why.clone()),
        Ok(logs) if logs.is_empty() => {
            Some("no local logs \u{2014} run a Buck command first".to_owned())
        }
        // there are logs, and every one is of a command the list leaves out until it is asked
        Ok(_) if found.rows.is_empty() && chooser.text.trim().is_empty() => {
            Some(ONLY_HOUSEKEEPING.to_owned())
        }
        Ok(_) => None,
    };

    let mut refresh = false;
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("Recent commands").size(13.0).strong());
        refresh = ui.small_button("Refresh").clicked();
    });
    match nothing_listed {
        Some(why) => {
            ui.weak(why);
        }
        None if found.rows.is_empty() => {
            ui.weak(found.no_match);
        }
        None => match recent_table(ui, &found.rows, chooser.sort) {
            Some(Clicked::Row(log)) => {
                req = Some(Request::Ingest(ingest::Source::Path(log), root.to_owned()));
            }
            Some(Clicked::Heading(column)) => chooser.sort = chooser.sort.clicked(column),
            None => {}
        },
    }
    if refresh || req.is_some() {
        chooser.recent = None;
    }
    req
}

/// The chooser as a popup over the command on screen, while it is open: a window of its own, or
/// one inside the main window, as the other popups are. Choosing something, closing the popup
/// and Escape all close it.
pub fn chooser_window(app: &mut Ready, ctx: &egui::Context) {
    let root = typed_root(app);
    let native = app.native_popups;
    let can_pick = !app.open.dialog_up();
    let Some(chooser) = &mut app.open.chooser else {
        return;
    };
    let mut open = true;
    let mut req = None;
    let mut escaped = false;
    widgets::popup(
        ctx,
        native,
        CHOOSER_KEY,
        CHOOSER_KEY,
        &mut open,
        CHOOSER_SIZE,
        |ui| {
            req = show_chooser(chooser, &root, can_pick, ui);
            // read here, because a popup in a window of its own has the keyboard to itself: the
            // main window never sees a key pressed in it
            escaped = ui.input(|i| i.key_pressed(egui::Key::Escape) && !i.modifiers.shift);
        },
    );
    if req.is_some() || !open || escaped {
        app.open.close_chooser();
    }
    if req.is_some() {
        app.open.req = req;
    }
}

/// What the text in the box names outright, if anything: a Command ID or a link to one, an event
/// log, or the path of a file to load as a trace. Text that names none of these only narrows the
/// list. A file's bare name is not a path: see [`bare_file`].
fn typed_request(text: &str, root: &Path) -> Option<Request> {
    if let Some(source) = ingest::classify_source(text) {
        return Some(Request::Ingest(source, root.to_owned()));
    }
    (text.contains(std::path::is_separator) && Path::new(text).is_file())
        .then(|| Request::Trace(PathBuf::from(text)))
}

/// The file in `dir` that `text` is the bare name of, as a trace to load. A bare name may as
/// well be a word to search the list for, so the chooser takes it for the file only when it
/// finds no listed command.
fn bare_file(text: &str, dir: &Path) -> Option<Request> {
    let bare = !text.is_empty() && !text.contains(std::path::is_separator);
    let file = dir.join(text);
    (bare && file.is_file()).then_some(Request::Trace(file))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root() -> PathBuf {
        PathBuf::from("/tmp/checkout")
    }

    #[test]
    fn a_file_dialog_outlives_the_popup_that_opened_it() {
        let (dialog, picking) = mpsc::channel();
        let mut open = OpenState {
            chooser: Some(Chooser {
                picking: Some(picking),
                ..Default::default()
            }),
            ..Default::default()
        };
        open.close_chooser();
        assert!(open.chooser.is_none());

        let picked = PathBuf::from("/tmp/picked-trace.json");
        dialog.send(Some(picked.clone())).unwrap();
        assert_eq!(
            take_picked(&mut open.picking),
            Some(Some(picked)),
            "a file picked after the popup closed should still reach the window"
        );
    }

    #[test]
    fn asking_for_the_chooser_again_keeps_the_one_that_is_open() {
        let (dialog, picking) = mpsc::channel();
        let mut open = OpenState::default();
        open.open_chooser();
        let chooser = open.chooser.as_mut().expect("should open the chooser");
        assert!(chooser.focus, "a new chooser should take the keyboard");
        chooser.focus = false;
        chooser.text = "half a Command ID".to_owned();
        chooser.picking = Some(picking);

        open.open_chooser();
        let chooser = open.chooser.as_mut().expect("should still be open");
        assert_eq!(chooser.text, "half a Command ID");
        assert!(chooser.focus, "the box should take the keyboard again");
        let picked = PathBuf::from("/tmp/picked-trace.json");
        dialog.send(Some(picked.clone())).unwrap();
        assert_eq!(
            take_picked(&mut chooser.picking),
            Some(Some(picked)),
            "the file dialog the chooser had up should still be heard"
        );
    }

    #[test]
    fn a_file_dialog_outlives_the_screen_it_was_opened_from() {
        let picked = PathBuf::from("/tmp/picked-trace.json");
        let dialog_on =
            |opened: fn(mpsc::Receiver<Option<PathBuf>>) -> (Chooser, Option<OpenState>)| {
                let (dialog, picking) = mpsc::channel();
                let (start_screen, replaced) = opened(picking);
                let mut open = OpenState::default();
                open.inherit_dialog(start_screen, replaced);
                dialog
                    .send(Some(PathBuf::from("/tmp/picked-trace.json")))
                    .unwrap();
                take_picked(&mut open.picking)
            };

        let from_the_start_screen = dialog_on(|picking| {
            let start_screen = Chooser {
                picking: Some(picking),
                ..Default::default()
            };
            (start_screen, None)
        });
        assert_eq!(from_the_start_screen, Some(Some(picked.clone())));

        let from_the_menu_of_the_command_before = dialog_on(|picking| {
            let replaced = OpenState {
                picking: Some(picking),
                ..Default::default()
            };
            (Chooser::default(), Some(replaced))
        });
        assert_eq!(
            from_the_menu_of_the_command_before,
            Some(Some(picked.clone()))
        );

        let from_the_popup_over_the_command_before = dialog_on(|picking| {
            let replaced = OpenState {
                chooser: Some(Chooser {
                    picking: Some(picking),
                    ..Default::default()
                }),
                ..Default::default()
            };
            (Chooser::default(), Some(replaced))
        });
        assert_eq!(from_the_popup_over_the_command_before, Some(Some(picked)));

        let mut open = OpenState::default();
        open.inherit_dialog(Chooser::default(), None);
        assert!(
            open.picking.is_none(),
            "with no dialog up there is none to take over"
        );
    }

    #[test]
    fn a_file_dialog_is_up_whichever_part_of_the_window_opened_it() {
        let (_window_dialog, window) = mpsc::channel();
        let (_chooser_dialog, chooser) = mpsc::channel();
        assert!(!OpenState::default().dialog_up());
        let from_the_menu = OpenState {
            picking: Some(window),
            ..Default::default()
        };
        assert!(from_the_menu.dialog_up());
        let from_the_chooser = OpenState {
            chooser: Some(Chooser {
                picking: Some(chooser),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(from_the_chooser.dialog_up());
    }

    #[test]
    fn the_box_opens_what_its_text_names_and_otherwise_only_narrows_the_list() {
        let id = "8f1c0e2a-4b77-4a2c-9e31-2d5f0a6c1b83";
        assert!(matches!(
            typed_request(id, &root()),
            Some(Request::Ingest(ingest::Source::TraceId(_), _))
        ));
        assert!(matches!(
            typed_request(&format!("https://example.com/commands/{id}?tab=timeline"), &root()),
            Some(Request::Ingest(ingest::Source::TraceId(linked), _)) if linked == id
        ));
        assert!(matches!(
            typed_request("/tmp/some-log.pb.zst", &root()),
            Some(Request::Ingest(ingest::Source::Path(_), _))
        ));

        let trace = crate::temp_path("typed-trace.json");
        std::fs::write(&trace, b"{}").unwrap();
        let typed = typed_request(&trace.to_string_lossy(), &root());
        std::fs::remove_file(&trace).unwrap();
        assert!(matches!(typed, Some(Request::Trace(path)) if path == trace));

        assert!(
            typed_request("fbcode//demo:lib", &root()).is_none(),
            "a target is not a file, even though it has slashes in it"
        );
        assert!(typed_request("", &root()).is_none());
    }

    #[test]
    fn a_files_bare_name_is_a_word_to_search_for_before_it_is_a_file() {
        let dir = crate::temp_path("bare-file-dir");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("test");
        std::fs::write(&file, b"{}").unwrap();
        let by_path = typed_request(&file.to_string_lossy(), &root());
        let by_name = bare_file("test", &dir);
        let no_such_file = bare_file("build", &dir);
        let path_as_name = bare_file(&file.to_string_lossy(), &dir);
        std::fs::remove_dir_all(&dir).unwrap();

        assert!(
            matches!(by_path, Some(Request::Trace(path)) if path == file),
            "a path names its file outright"
        );
        assert!(
            typed_request("test", &root()).is_none(),
            "a bare name names nothing outright, whatever the working directory holds"
        );
        assert!(
            matches!(by_name, Some(Request::Trace(path)) if path == file),
            "a bare name is its file once the chooser has found no command by it"
        );
        assert!(no_such_file.is_none());
        assert!(path_as_name.is_none(), "a path is not a bare name");
        assert!(bare_file("", &dir).is_none());
    }

    /// Noon on 2025-09-04, on a clock that tells the time in UTC.
    fn noon() -> Clock {
        Clock {
            now: std::time::UNIX_EPOCH + Duration::from_secs(1_756_987_200),
            zone: jiff::tz::TimeZone::UTC,
        }
    }

    fn log(command: &str, trace_id: &str) -> ingest::RecentLog {
        ingest::RecentLog {
            path: PathBuf::from(format!("/tmp/{command}.pb.zst")),
            trace_id: trace_id.to_owned(),
            command: command.to_owned(),
            modified: None,
            bytes: 0,
        }
    }

    /// A list of `logs` with nothing read from any of them yet.
    fn unread(logs: Vec<ingest::RecentLog>) -> RecentList {
        RecentList {
            invoked: vec![None; logs.len()],
            outcomes: vec![None; logs.len()],
            logs: Ok(logs),
            reading: None,
            checkout: None,
        }
    }

    /// What `list` shows for `filter` in the order `sort` asks for, each row by its name.
    fn shown(list: &RecentList, filter: &str, sort: Sort) -> Vec<String> {
        list.rows(filter, &noon(), sort)
            .into_iter()
            .map(|(_, row)| row.label())
            .collect()
    }

    #[test]
    fn typing_narrows_the_list_by_command_line_or_command_id() {
        let mut list = unread(vec![
            log("build", "8f1c0e2a-4b77-4a2c-9e31-2d5f0a6c1b83"),
            log("test", "9a2d1f3b-5c88-4b3d-8f42-3e6a1b7d2c94"),
        ]);
        list.invoked[0] = Some(ingest::Invoked {
            args: ["build", "fbcode//demo:lib", "--show-output"]
                .map(str::to_owned)
                .to_vec(),
            command_line: "build fbcode//demo:lib --show-output".to_owned(),
            working_dir: "/repo".to_owned(),
            started: None,
        });
        let shown = |filter: &str| shown(&list, filter, Sort::default());
        let build = "build, 8f1c0e2a\u{2026}, fbcode//demo:lib, 0 B, /repo";
        let test = "test, 9a2d1f3b\u{2026}, 0 B";
        assert_eq!(shown(""), [build, test]);
        assert_eq!(
            shown("DEMO:lib"),
            [build],
            "the case of what is typed does not matter"
        );
        assert_eq!(
            shown("show-output"),
            [build],
            "an option is searched though the table does not show it"
        );
        assert_eq!(
            shown("9A2D1F3B-5c88"),
            [test],
            "a Command ID finds its command, by more of it than the table shows"
        );
        assert!(shown("no such thing").is_empty());
    }

    #[test]
    fn buck2s_own_housekeeping_is_listed_only_when_the_box_asks_for_it() {
        let list = unread(vec![
            log("build", "8f1c0e2a-4b77-4a2c-9e31-2d5f0a6c1b83"),
            log("clean-stale", "9a2d1f3b-5c88-4b3d-8f42-3e6a1b7d2c94"),
        ]);
        let shown = |filter: &str| shown(&list, filter, Sort::default());
        assert_eq!(shown(""), ["build, 8f1c0e2a\u{2026}, 0 B"]);
        assert_eq!(shown("clean"), ["clean-stale, 9a2d1f3b\u{2026}, 0 B"]);
        assert!(
            HOUSEKEEPING
                .iter()
                .all(|command| ONLY_HOUSEKEEPING.contains(command)),
            "the line shown when nothing else is listed should say what to search for"
        );
    }

    #[test]
    fn a_heading_puts_the_table_in_its_columns_order() {
        let now = noon().now;
        let list = unread(vec![
            ingest::RecentLog {
                modified: Some(now - Duration::from_secs(3600)),
                bytes: 5 << 20,
                ..log("build", "")
            },
            ingest::RecentLog {
                modified: Some(now - Duration::from_secs(300)),
                bytes: 300 << 10,
                ..log("test", "")
            },
            log("query", ""),
        ]);
        let commands = |sort: Sort| -> Vec<String> {
            list.rows("", &noon(), sort)
                .into_iter()
                .map(|(_, row)| row.cells[Col::Command as usize].clone())
                .collect()
        };
        let newest_first = Sort::default();
        assert_eq!(commands(newest_first), ["test", "build", "query"]);
        let oldest_first = newest_first.clicked(Col::Timestamp);
        assert_eq!(
            commands(oldest_first),
            ["build", "test", "query"],
            "a command with no time to go by is last either way"
        );
        let largest_first = newest_first.clicked(Col::Size);
        assert_eq!(commands(largest_first), ["build", "test", "query"]);
        assert_eq!(
            commands(largest_first.clicked(Col::Size)),
            ["query", "test", "build"],
            "a second click turns the order round"
        );
        assert_eq!(
            commands(largest_first.clicked(Col::Command)),
            ["test", "query", "build"],
            "a column with no number is in the order of its text"
        );
    }

    #[test]
    fn a_time_is_told_by_its_day_and_its_time_of_day() {
        let clock = noon();
        let ago = |secs: u64| clock.day_and_time(clock.now - Duration::from_secs(secs));
        assert_eq!(ago(5 * 60).as_deref(), Some("Today 11:55 AM"));
        assert_eq!(
            ago(12 * 3600).as_deref(),
            Some("Today 12:00 AM"),
            "midnight belongs to the day it starts"
        );
        assert_eq!(ago(12 * 3600 + 1).as_deref(), Some("Yesterday 11:59 PM"));
        assert_eq!(ago(36 * 3600 + 60).as_deref(), Some("Sep 2 11:59 PM"));
        assert_eq!(
            ago(300 * 86_400).as_deref(),
            Some("Nov 8, 2024 12:00 PM"),
            "a day in another year is told with its year"
        );

        // the same instant is another time of day, and can be another day, in another zone
        let west = Clock {
            zone: jiff::tz::TimeZone::fixed(jiff::tz::offset(-8)),
            ..clock
        };
        assert_eq!(
            west.day_and_time(west.now).as_deref(),
            Some("Today 4:00 AM")
        );
        assert_eq!(
            west.day_and_time(west.now - Duration::from_secs(5 * 3600))
                .as_deref(),
            Some("Yesterday 11:00 PM")
        );
    }

    #[test]
    fn outside_a_checkout_the_list_says_what_to_do_instead() {
        let nowhere = crate::temp_path("not-a-checkout");
        std::fs::create_dir_all(&nowhere).unwrap();
        let list = RecentList::read(&nowhere);
        std::fs::remove_dir_all(&nowhere).unwrap();
        assert_eq!(list.logs.err().as_deref(), Some(NO_CHECKOUT));
    }

    #[test]
    fn only_a_build_that_can_download_a_log_says_it_will() {
        assert!(unlisted_id(true).contains("downloads"));
        assert!(!unlisted_id(false).contains("download"));
    }

    #[test]
    fn every_request_can_name_itself_while_it_loads() {
        // the spinner shows this string, so an empty one is a blank
        // screen with no clue what is happening
        for r in [
            Request::Trace(PathBuf::from("/tmp/x-trace.json")),
            Request::Ingest(ingest::Source::Last, root()),
            Request::Ingest(ingest::Source::TraceId("abc".to_owned()), root()),
            Request::Ingest(ingest::Source::Path(PathBuf::from("/tmp/l.pb.zst")), root()),
        ] {
            assert!(!r.label().is_empty());
        }
    }

    #[test]
    fn the_empty_window_lists_the_checkouts_logs_and_opens_nothing_unasked() {
        let checkout = crate::temp_path("empty-window-checkout");
        let logs = checkout.join("buck-out/v2/log");
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::write(checkout.join(".buckconfig"), b"").unwrap();
        for name in [
            "20261120-090000_build_8f1c0e2a-4b77-4a2c-9e31-2d5f0a6c1b83_events.pb.zst",
            "20261120-100000_test_9a2d1f3b-5c88-4b3d-8f42-3e6a1b7d2c94_events.pb.zst",
        ] {
            std::fs::write(logs.join(name), b"").unwrap();
        }

        let ctx = egui::Context::default();
        let mut chooser = Chooser::default();
        let mut req = None;
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            req = empty_screen(&mut chooser, None, &checkout, ui);
        });
        out.textures_delta.clear();
        std::fs::remove_dir_all(&checkout).unwrap();

        assert!(req.is_none(), "drawing the window must not open anything");
        let Some(RecentList {
            logs: Ok(listed), ..
        }) = &chooser.recent
        else {
            panic!("the checkout's logs were not listed")
        };
        let commands: Vec<&str> = listed.iter().map(|l| l.command.as_str()).collect();
        assert_eq!(commands, ["test", "build"], "newest first");
    }

    #[test]
    fn a_recent_row_names_itself_even_with_nothing_to_go_on() {
        let clock = noon();
        let bare = ingest::RecentLog {
            path: PathBuf::from("/tmp/odd-name.pb.zst"),
            trace_id: String::new(),
            command: String::new(),
            modified: None,
            bytes: 0,
        };
        assert_eq!(
            RecentRow::new(&bare, None, None, None, &clock).label(),
            "odd-name.pb.zst, 0 B"
        );

        let full = ingest::RecentLog {
            command: "build".to_owned(),
            trace_id: "8f1c0e2a-4b77-4a2c-9e31-2d5f0a6c1b83".to_owned(),
            modified: Some(clock.now - Duration::from_secs(5 * 60 + 30)),
            bytes: 5 << 20,
            ..bare
        };
        let row = RecentRow::new(&full, None, None, None, &clock);
        assert_eq!(
            row.label(),
            "Today 11:54 AM, build, 8f1c0e2a\u{2026}, 5.0 MiB",
            "before anything is read from it, a log still has what its name and file say, and \
             the time it was last written stands in for the time its command started"
        );
    }

    #[test]
    fn a_row_shows_what_its_log_says_of_the_command_but_none_of_its_options() {
        let clock = noon();
        let log = ingest::RecentLog {
            path: PathBuf::from("/repo/buck-out/v2/log/demo_events.pb.zst"),
            trace_id: "8f1c0e2a-4b77-4a2c-9e31-2d5f0a6c1b83".to_owned(),
            command: "build".to_owned(),
            modified: Some(clock.now - Duration::from_secs(2 * 3600)),
            bytes: 5 << 20,
        };
        let invoked = ingest::Invoked {
            args: [
                "build",
                "--show-output",
                "@fbcode//mode/opt",
                "fbcode//demo:lib",
            ]
            .map(str::to_owned)
            .to_vec(),
            command_line: "build --show-output @fbcode//mode/opt fbcode//demo:lib".to_owned(),
            working_dir: "/repo/fbcode".to_owned(),
            started: Some(clock.now - Duration::from_secs(2 * 3600 + 90)),
        };
        let checkout = Some(Path::new("/repo"));
        let row = RecentRow::new(
            &log,
            Some(&invoked),
            Some(Outcome::Failed),
            checkout,
            &clock,
        );
        assert_eq!(
            row.label(),
            "Today 9:58 AM, build, Failed, 8f1c0e2a\u{2026}, opt, fbcode//demo:lib, 1.5 minutes, \
             5.0 MiB, fbcode",
            "it started at 9:58:30 and wrote the last of its log 90 seconds later"
        );

        let ended = |outcome| {
            RecentRow::new(&log, Some(&invoked), outcome, checkout, &clock).cells
                [Col::Outcome as usize]
                .clone()
        };
        assert_eq!(ended(Some(Outcome::Success)), "Success");
        assert_eq!(
            [ended(Some(Outcome::Unknown)), ended(None)],
            ["", ""],
            "a command with no recorded end, and one whose log is not read yet, say nothing"
        );
    }

    #[test]
    fn where_a_command_started_is_shown_relative_to_the_checkout() {
        let checkout = Some(Path::new("/repo"));
        assert_eq!(started_in("/repo/fbcode/demo", checkout), "fbcode/demo");
        assert_eq!(started_in("/repo", checkout), "checkout root");
        assert_eq!(
            started_in("/elsewhere/dir", checkout),
            "/elsewhere/dir",
            "a directory outside the checkout is shown as recorded"
        );
        assert_eq!(started_in("/repo/fbcode", None), "/repo/fbcode");
    }

    #[test]
    fn a_row_fills_in_as_its_log_is_read() {
        let checkout = crate::temp_path("recent-logs-read");
        let logs = checkout.join("buck-out/v2/log");
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::write(checkout.join(".buckconfig"), b"").unwrap();
        ingest::testlog::finished_log(
            &logs.join("20261120-090000_build_8f1c0e2a-4b77-4a2c-9e31-2d5f0a6c1b83_events.pb"),
            "8f1c0e2a-4b77-4a2c-9e31-2d5f0a6c1b83",
            &ingest::testlog::Start {
                args: &["buck2", "build", "fbcode//demo:lib", "--show-output"],
                working_dir: &checkout.join("fbcode").to_string_lossy(),
                at: SystemTime::now(),
            },
            &ingest::testlog::End {
                succeeded: true,
                bytes: 4096,
            },
        );
        // too short to hold a header, so it keeps only what its file gives it
        std::fs::write(
            logs.join("20261120-100000_test_9a2d1f3b-5c88-4b3d-8f42-3e6a1b7d2c94_events.pb"),
            b"",
        )
        .unwrap();

        let mut list = RecentList::read(&checkout);
        let ctx = egui::Context::default();
        let deadline = Instant::now() + Duration::from_secs(60);
        while list.reading.is_some() {
            assert!(Instant::now() < deadline, "the logs were never read");
            list.poll(&ctx);
            std::thread::yield_now();
        }
        std::fs::remove_dir_all(&checkout).unwrap();

        let rows = list.rows("", &Clock::system(), Sort::default());
        let read = |command: &str| -> [String; 3] {
            let (_, row) = rows
                .iter()
                .find(|(_, row)| row.cells[Col::Command as usize] == command)
                .expect("should list the command");
            [Col::Outcome, Col::Target, Col::StartedIn]
                .map(|column| row.cells[column as usize].clone())
        };
        assert_eq!(read("build"), ["Success", "fbcode//demo:lib", "fbcode"]);
        assert_eq!(read("test"), ["", "", ""]);
    }
}
