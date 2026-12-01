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
use crate::humanize;
use crate::ingest;

/// How many local logs the recent-commands list offers. buck2 keeps
/// fewer than this in most checkouts; the cap is so a log directory
/// nobody has cleaned cannot produce a menu taller than the screen.
const RECENT_LIMIT: usize = 20;

/// What the list says where there is no checkout to list the commands of.
const NO_CHECKOUT: &str = "no Buck checkout here, so there are no recent commands to list \u{2014} \
                           paste a Command ID or a path above, or use Trace file\u{2026}";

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
}

/// One checkout's local logs as last listed, with the command line of each as it is read.
struct RecentList {
    /// Why there is no list, when there is none: the answer belongs where the list would be.
    logs: Result<Vec<ingest::RecentLog>, String>,
    /// The command line each of `logs` was recorded for, in the same order. `None` until its
    /// header has been read, and for good when the header cannot be read.
    command_lines: Vec<Option<String>>,
    /// Reads the headers off the UI thread. `None` once the last one has been taken in.
    reading: Option<Worker<(usize, String)>>,
}

impl RecentList {
    /// Lists the logs of the checkout around `root` and starts reading their command lines.
    ///
    /// The listing is a directory read plus a stat per log: too much to repeat every frame, and
    /// little enough to do here. The command lines need each log opened, so a worker thread
    /// reads them.
    fn read(root: &Path) -> Self {
        let logs = match ingest::project_root(root) {
            Some(_) => ingest::recent_logs(RECENT_LIMIT, root).map_err(|e| format!("{e:#}")),
            None => Err(NO_CHECKOUT.to_owned()),
        };
        let paths: Vec<PathBuf> = logs.iter().flatten().map(|log| log.path.clone()).collect();
        Self {
            command_lines: vec![None; paths.len()],
            reading: read_command_lines(paths),
            logs,
        }
    }

    /// The rows to draw, each with the log it opens: every listed command when `filter` is
    /// empty, otherwise the ones it is found in.
    fn rows(&self, filter: &str, now: SystemTime) -> Vec<(PathBuf, RecentRow)> {
        let filter = filter.to_lowercase();
        self.logs
            .iter()
            .flatten()
            .zip(&self.command_lines)
            .map(|(log, command_line)| {
                let row = RecentRow::new(log, command_line.as_deref(), now);
                (log.path.clone(), row)
            })
            .filter(|(_, row)| row.matches(&filter))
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

    /// Takes in the command lines read since the last frame.
    fn poll(&mut self, ctx: &egui::Context) {
        let Some(reading) = &self.reading else {
            return;
        };
        loop {
            match reading.try_recv() {
                Ok((index, line)) => {
                    if let Some(slot) = self.command_lines.get_mut(index) {
                        *slot = Some(line);
                    }
                }
                Err(mpsc::TryRecvError::Empty) => {
                    // nothing else wakes the window when the worker sends a line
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

/// Reads the command line of each of `logs` on a worker thread, sending each back with its place
/// in the list. A log whose header cannot be read sends nothing. `None` when there is nothing to
/// read, or no thread to read it on.
fn read_command_lines(logs: Vec<PathBuf>) -> Option<Worker<(usize, String)>> {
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
                if let Ok(line) = ingest::command_line(log)
                    && tx.send((index, line)).is_err()
                {
                    // the list was dropped while this was still reading
                    return;
                }
            }
        })
        .ok()
        .map(|_| worker)
}

/// Draws `rows` as a table and returns the log whose row was clicked.
fn recent_table(ui: &mut egui::Ui, rows: &[(PathBuf, RecentRow)]) -> Option<PathBuf> {
    let columns = RecentColumns {
        when: rows
            .iter()
            .map(|(_, row)| text_width(ui, &row.when))
            .fold(0.0, f32::max),
        size: rows
            .iter()
            .map(|(_, row)| text_width(ui, &row.size))
            .fold(0.0, f32::max),
    };
    let mut clicked = None;
    for (log, row) in rows {
        if row.show(ui, &columns).clicked() {
            clicked = Some(log.clone());
        }
    }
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

/// How wide the two fixed columns of the recent-commands table are, so that every row lines up.
struct RecentColumns {
    when: f32,
    size: f32,
}

/// One row of the recent-commands table. The command line and the time are what tell two builds
/// apart; the size is what warns that this one will take a while.
struct RecentRow {
    /// How long ago the log was last written: `5 min ago`.
    when: String,
    /// The command line or, until it has been read, the subcommand the log's file name carries.
    command: String,
    size: String,
    /// In lower case, for the box to search. Empty when the log's file name carries none.
    command_id: String,
}

impl RecentRow {
    fn new(log: &ingest::RecentLog, command_line: Option<&str>, now: SystemTime) -> Self {
        let when = log.modified.map_or_else(
            || "?".to_owned(),
            // a write time ahead of this machine's clock reads as just now
            |modified| humanize::ago(now.duration_since(modified).unwrap_or_default()),
        );
        let command = match command_line {
            Some(line) if !line.is_empty() => line.to_owned(),
            _ if log.command.is_empty() => log
                .path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
            _ => log.command.clone(),
        };
        Self {
            when,
            command,
            size: analyses::fmt_bytes(log.bytes as i64),
            command_id: log.trace_id.to_lowercase(),
        }
    }

    /// What a screen reader, and a test, calls the row.
    fn label(&self) -> String {
        format!("{}, {}, {}", self.command, self.when, self.size)
    }

    /// Whether `filter`, already in lower case, is found in the row's command line or Command
    /// ID. An empty filter is found in every row.
    fn matches(&self, filter: &str) -> bool {
        self.command.to_lowercase().contains(filter) || self.command_id.contains(filter)
    }

    /// Draws the row across the available width. The whole row is one click target.
    fn show(&self, ui: &mut egui::Ui, columns: &RecentColumns) -> egui::Response {
        let padding = ui.spacing().button_padding;
        let gap = 2.0 * ui.spacing().item_spacing.x;
        let font = egui::TextStyle::Body.resolve(ui.style());
        let height = ui.text_style_height(&egui::TextStyle::Body) + 2.0 * padding.y;
        let (rect, response) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), height),
            egui::Sense::click(),
        );
        response.widget_info(|| {
            egui::WidgetInfo::labeled(egui::WidgetType::Button, true, self.label())
        });
        if ui.is_rect_visible(rect) {
            let visuals = ui.style().interact(&response);
            if response.hovered() || response.has_focus() {
                ui.painter()
                    .rect_filled(rect, visuals.corner_radius, visuals.weak_bg_fill);
            }
            let weak = ui.visuals().weak_text_color();
            let inner = rect.shrink2(padding);
            let middle = inner.center().y;
            // right-aligned, so `5 min ago` and `12 min ago` end at the same place
            let when_right = inner.left() + columns.when;
            ui.painter().text(
                egui::pos2(when_right, middle),
                egui::Align2::RIGHT_CENTER,
                &self.when,
                font.clone(),
                weak,
            );
            ui.painter().text(
                egui::pos2(inner.right(), middle),
                egui::Align2::RIGHT_CENTER,
                &self.size,
                font.clone(),
                weak,
            );
            let command_left = when_right + gap;
            let command_width = (inner.right() - columns.size - gap - command_left).max(0.0);
            let mut job = egui::text::LayoutJob::simple_singleline(
                self.command.clone(),
                font,
                visuals.text_color(),
            );
            job.wrap = egui::text::TextWrapping::truncate_at_width(command_width);
            let command = ui.painter().layout_job(job);
            ui.painter().galley(
                egui::pos2(command_left, middle - command.size().y / 2.0),
                command,
                visuals.text_color(),
            );
        }
        response.on_hover_cursor(egui::CursorIcon::PointingHand)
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
}

impl Chooser {
    /// A chooser about to open over a command, ready to be typed into.
    pub(super) fn focused() -> Self {
        Self {
            focus: true,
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

/// Works out what `typed`, the text in the box, finds in `list` and opens.
fn find(list: &RecentList, typed: &str, root: &Path) -> Found {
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
    let rows = list.rows(&filter, SystemTime::now());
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
    let unlisted = match &list.logs {
        Ok(logs) if logs.is_empty() => {
            Some("no local logs \u{2014} run a Buck command first".to_owned())
        }
        Ok(_) => None,
        Err(e) => Some(e.clone()),
    };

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
            let mut found = find(list, chooser.text.trim(), root);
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

    let mut refresh = false;
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("Recent commands").size(13.0).strong());
        refresh = ui.small_button("Refresh").clicked();
    });
    match unlisted {
        Some(why) => {
            ui.weak(why);
        }
        None if found.rows.is_empty() => {
            ui.weak(found.no_match);
        }
        None => {
            egui::ScrollArea::vertical()
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    if let Some(log) = recent_table(ui, &found.rows) {
                        req = Some(Request::Ingest(ingest::Source::Path(log), root.to_owned()));
                    }
                });
        }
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

    #[test]
    fn typing_narrows_the_list_by_command_line_or_command_id() {
        let log = |name: &str, command: &str, trace_id: &str| ingest::RecentLog {
            path: PathBuf::from(format!("/tmp/{name}")),
            trace_id: trace_id.to_owned(),
            command: command.to_owned(),
            modified: None,
            bytes: 0,
        };
        let list = RecentList {
            logs: Ok(vec![
                log("a.pb.zst", "build", "8f1c0e2a-4b77-4a2c-9e31-2d5f0a6c1b83"),
                log("b.pb.zst", "test", "9a2d1f3b-5c88-4b3d-8f42-3e6a1b7d2c94"),
            ]),
            command_lines: vec![
                Some("build fbcode//demo:lib --show-output".to_owned()),
                None,
            ],
            reading: None,
        };
        let shown = |filter: &str| -> Vec<String> {
            list.rows(filter, SystemTime::now())
                .into_iter()
                .map(|(_, row)| row.command)
                .collect()
        };
        assert_eq!(shown(""), ["build fbcode//demo:lib --show-output", "test"]);
        assert_eq!(
            shown("DEMO:lib"),
            ["build fbcode//demo:lib --show-output"],
            "the case of what is typed does not matter"
        );
        assert_eq!(
            shown("9A2D1F3B"),
            ["test"],
            "a Command ID finds its command"
        );
        assert!(shown("no such thing").is_empty());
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
        let now = std::time::UNIX_EPOCH + Duration::from_secs(1_757_000_000);
        let bare = ingest::RecentLog {
            path: PathBuf::from("/tmp/odd-name.pb.zst"),
            trace_id: String::new(),
            command: String::new(),
            modified: None,
            bytes: 0,
        };
        assert_eq!(
            RecentRow::new(&bare, None, now).label(),
            "odd-name.pb.zst, ?, 0 B"
        );

        let full = ingest::RecentLog {
            command: "build".to_owned(),
            trace_id: "8f1c0e2a-4b77-4a2c-9e31-2d5f0a6c1b83".to_owned(),
            modified: Some(now - Duration::from_secs(5 * 60 + 30)),
            bytes: 5 << 20,
            ..bare
        };
        let row = RecentRow::new(&full, None, now);
        assert_eq!(row.label(), "build, 5 min ago, 5.0 MiB");

        let row = RecentRow::new(&full, Some("build fbcode//demo:lib"), now);
        assert_eq!(row.label(), "build fbcode//demo:lib, 5 min ago, 5.0 MiB");

        let ahead = ingest::RecentLog {
            modified: Some(now + Duration::from_secs(90)),
            ..full
        };
        assert_eq!(
            RecentRow::new(&ahead, None, now).when,
            "just now",
            "a log written after this machine's idea of now is not from the future"
        );
    }

    #[test]
    fn a_recent_command_shows_its_command_line_once_its_header_is_read() {
        let checkout = crate::temp_path("recent-command-lines");
        let logs = checkout.join("buck-out/v2/log");
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::write(checkout.join(".buckconfig"), b"").unwrap();
        ingest::testlog::invocation_only_log(
            &logs.join("20261120-090000_build_8f1c0e2a-4b77-4a2c-9e31-2d5f0a6c1b83_events.pb"),
            "8f1c0e2a-4b77-4a2c-9e31-2d5f0a6c1b83",
            &["buck2", "build", "fbcode//demo:lib", "--show-output"],
        );
        // too short to hold a header, so it keeps the name its file gives it
        std::fs::write(
            logs.join("20261120-100000_test_9a2d1f3b-5c88-4b3d-8f42-3e6a1b7d2c94_events.pb"),
            b"",
        )
        .unwrap();

        let mut list = RecentList::read(&checkout);
        let ctx = egui::Context::default();
        let deadline = Instant::now() + Duration::from_secs(60);
        while list.reading.is_some() {
            assert!(
                Instant::now() < deadline,
                "the command lines were never read"
            );
            list.poll(&ctx);
            std::thread::yield_now();
        }
        std::fs::remove_dir_all(&checkout).unwrap();

        let listed = list.logs.as_ref().expect("should list the checkout's logs");
        let commands: Vec<String> = listed
            .iter()
            .zip(&list.command_lines)
            .map(|(log, line)| RecentRow::new(log, line.as_deref(), SystemTime::now()).command)
            .collect();
        assert_eq!(commands, ["test", "build fbcode//demo:lib --show-output"]);
    }
}
