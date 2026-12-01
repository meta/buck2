/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! The Open menu and the empty window: getting a build into the window.
//!
//! A build arrives named three different ways — a trace file someone
//! handed you, a build id out of a task or a paste, or one of the builds
//! this checkout just ran — so there are three ways in. All three end at
//! the same [`Request`], which the app turns into a fresh load.
//!
//! Nothing here loads anything itself. The menu and the empty window only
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
use crate::analyses;
use crate::humanize;
use crate::ingest;

/// How many local logs the recent-commands list offers. buck2 keeps
/// fewer than this in most checkouts; the cap is so a log directory
/// nobody has cleaned cannot produce a menu taller than the screen.
const RECENT_LIMIT: usize = 20;

/// How wide the Recent commands submenu is. A menu takes its width from what is in it, and a row
/// of the table is as wide as the space it is given.
const RECENT_MENU_WIDTH: f32 = 520.0;

/// The least height the empty window gives its list, even when it is too short for the rest.
const MIN_LIST_HEIGHT: f32 = 60.0;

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

/// The build-id / path entry.
#[derive(Default)]
pub struct Prompt {
    pub text: String,
    /// Set for the one frame after opening, to put the caret in the box.
    pub focus: bool,
}

/// Everything the Open menu needs to remember between frames.
#[derive(Default)]
pub struct OpenState {
    /// A native file dialog running off the UI thread. The window keeps
    /// painting the current build while it is up, so cancelling costs
    /// nothing.
    pub picking: Option<mpsc::Receiver<Option<PathBuf>>>,
    pub prompt: Option<Prompt>,
    /// The local log listing, read once per menu open.
    recent: Option<RecentList>,
    /// Handed up to the app, which is the only thing that can act on it.
    pub req: Option<Request>,
    /// Why the last Open did not happen. Set by the app when a load
    /// fails, cleared when the window is dismissed.
    pub err: Option<String>,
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
    // the two local-log items cannot work without a checkout, so they say
    // so instead of offering a click whose only outcome is an error
    let no_root = "no buck project here \u{2014} this window was not opened from a checkout, and \
                   the build on screen is not inside one";
    if ui
        .button("Trace file\u{2026}")
        .on_hover_text("a retrace `-trace.json`; the `-graph.json` beside it is picked up too")
        .clicked()
    {
        start_pick(app);
        ui.close();
    }

    if ui
        .button("Command ID\u{2026}")
        .on_hover_text(
            "the uuid buck2 prints. Looked for in this checkout's logs \
             first, then downloaded",
        )
        .clicked()
    {
        app.open.prompt = Some(Prompt {
            focus: true,
            ..Default::default()
        });
        ui.close();
    }

    ui.separator();

    // the listing is read when the submenu opens and dropped when it
    // closes: too little to be worth caching past that
    let sub = match &root {
        Some(root) => {
            let sub = ui.menu_button("Recent commands", |ui| {
                ui.set_min_width(RECENT_MENU_WIDTH);
                if let Some(path) = recent_table(ui, &mut app.open.recent, root) {
                    app.open.req = Some(Request::Ingest(ingest::Source::Path(path), root.clone()));
                    ui.close();
                }
            });
            Some(sub)
        }
        None => {
            ui.add_enabled(false, egui::Button::new("Recent commands"))
                .on_disabled_hover_text(no_root);
            None
        }
    };
    if sub.is_some_and(|s| s.response.clicked_elsewhere()) {
        app.open.recent = None;
    }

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
            ui.add_enabled(false, egui::Button::new("Newest local command"))
                .on_disabled_hover_text(no_root);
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
    /// The error is kept rather than dropped: "not inside a buck project" is the answer to why
    /// the list is empty, and it belongs where the list would be.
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
        let logs = ingest::recent_logs(RECENT_LIMIT, root).map_err(|e| format!("{e:#}"));
        let paths: Vec<PathBuf> = logs.iter().flatten().map(|log| log.path.clone()).collect();
        Self {
            command_lines: vec![None; paths.len()],
            reading: read_command_lines(paths),
            logs,
        }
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

/// The local logs under `root`'s checkout as a table, newest first, or why there are none.
/// Returns the log whose row was clicked.
///
/// The listing is read into `recent` the first time and reused after that. Whoever owns `recent`
/// decides when it goes stale.
fn recent_table(
    ui: &mut egui::Ui,
    recent: &mut Option<RecentList>,
    root: &Path,
) -> Option<PathBuf> {
    let list = recent.get_or_insert_with(|| RecentList::read(root));
    list.poll(ui.ctx());
    let logs = match &list.logs {
        Ok(logs) if logs.is_empty() => {
            ui.weak("no local logs \u{2014} run a Buck command first");
            return None;
        }
        Ok(logs) => logs,
        Err(e) => {
            ui.weak(e.as_str());
            return None;
        }
    };
    let now = SystemTime::now();
    let rows: Vec<RecentRow> = logs
        .iter()
        .zip(&list.command_lines)
        .map(|(log, command_line)| RecentRow::new(log, command_line.as_deref(), now))
        .collect();
    let columns = RecentColumns {
        when: rows
            .iter()
            .map(|row| text_width(ui, &row.when))
            .fold(0.0, f32::max),
        size: rows
            .iter()
            .map(|row| text_width(ui, &row.size))
            .fold(0.0, f32::max),
    };
    let mut clicked = None;
    for (log, row) in logs.iter().zip(&rows) {
        if row.show(ui, &columns).clicked() {
            clicked = Some(log.path.clone());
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
        }
    }

    /// What a screen reader, and a test, calls the row.
    fn label(&self) -> String {
        format!("{}, {}, {}", self.command, self.when, self.size)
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

/// Collect a finished file dialog and a submitted prompt. Called once
/// per frame, before the menu bar.
pub fn poll(app: &mut Ready) {
    match take_picked(&mut app.open.picking) {
        None => {}
        Some(Some(p)) => app.open.req = Some(Request::Trace(p)),
        Some(None) => app.toast = Some(("open cancelled".to_owned(), Instant::now())),
    }
}

/// The build-id entry window.
pub fn prompt_window(app: &mut Ready, ctx: &egui::Context) {
    let Some(prompt) = &mut app.open.prompt else {
        return;
    };
    let mut open = true;
    let mut submit = false;
    let mut cancel = false;
    egui::Window::new("Open command ID")
        .collapsible(false)
        .resizable(false)
        .open(&mut open)
        .show(ctx, |ui| {
            ui.label("Command ID, event log path, or trace JSON path:");
            let te = ui.add(
                egui::TextEdit::singleline(&mut prompt.text)
                    .desired_width(460.0)
                    .hint_text("e.g. 8f1c0e2a-4b77-4a2c-9e31-2d5f0a6c1b83"),
            );
            if std::mem::take(&mut prompt.focus) {
                te.request_focus();
            }
            submit = te.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            ui.horizontal(|ui| {
                submit |= ui.button("Open").clicked();
                cancel |= ui.button("Cancel").clicked();
            });
            ui.label(
                egui::RichText::new(
                    "A Command ID is looked for in this checkout's logs first, then downloaded. \
                     Completed cached conversions are reused. Commands without actions open a command profile.",
                )
                .size(10.5)
                .weak(),
            );
        });

    let text = app.open.prompt.as_ref().map_or("", |p| p.text.trim());
    if submit && !text.is_empty() {
        app.open.req = Some(classify(text, typed_root(app)));
        app.open.prompt = None;
    } else if cancel || !open {
        app.open.prompt = None;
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

/// What the window remembers between frames while it has no command in it.
#[derive(Default)]
pub struct EmptyScreen {
    /// Read the first time the screen is drawn and again after each Open or Refresh, so coming
    /// back here after a failed Open lists the logs written since.
    recent: Option<RecentList>,
    /// The Command ID / path box.
    pub(super) text: String,
    /// The file dialog the screen has up. When a command opens, the dialog goes with the
    /// window, so that what is picked in it still opens.
    pub(super) picking: Option<mpsc::Receiver<Option<PathBuf>>>,
}

/// The whole window when there is no command in it: retrace was started with no input, or the
/// first load failed or was canceled, with `err` saying why. Offers the recent commands of the
/// checkout around `root`, a box for a Command ID or path, and the file dialog. Returns what to
/// load, if anything was chosen this frame.
pub fn empty_screen(
    screen: &mut EmptyScreen,
    err: Option<&str>,
    root: &Path,
    ui: &mut egui::Ui,
) -> Option<Request> {
    let mut req = take_picked(&mut screen.picking)
        .flatten()
        .map(Request::Trace);
    if screen.picking.is_some() {
        // nothing else wakes the window when the dialog's thread finishes
        ui.ctx().request_repaint_after(Duration::from_millis(100));
    }
    egui::CentralPanel::default().show(ui, |ui| {
        if let Some(err) = err {
            ui.label(egui::RichText::new(format!("retrace: {err}")).size(13.0));
            ui.separator();
        }
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Recent commands").size(13.0).strong());
            if ui.small_button("Refresh").clicked() {
                screen.recent = None;
            }
        });
        let list_height = (ui.available_height() - below_list_height(ui)).max(MIN_LIST_HEIGHT);
        egui::ScrollArea::vertical()
            .max_height(list_height)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                if let Some(path) = recent_table(ui, &mut screen.recent, root) {
                    req = Some(Request::Ingest(ingest::Source::Path(path), root.to_owned()));
                }
            });
        ui.separator();
        ui.label("Or open a Command ID, event log, or trace JSON:");
        ui.horizontal(|ui| {
            let input = ui.add(
                egui::TextEdit::singleline(&mut screen.text)
                    .desired_width(460.0)
                    .hint_text("e.g. 8f1c0e2a-4b77-4a2c-9e31-2d5f0a6c1b83"),
            );
            let entered = input.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let typed = screen.text.trim();
            if (ui.button("Open").clicked() || entered) && !typed.is_empty() {
                req = Some(classify(typed, root.to_owned()));
            }
            if ui
                .add_enabled(
                    screen.picking.is_none(),
                    egui::Button::new("Trace file\u{2026}"),
                )
                .on_hover_text(
                    "a retrace `-trace.json`; the `-graph.json` beside it is picked up too",
                )
                .clicked()
            {
                screen.picking = Some(spawn_picker(None));
            }
        });
    });
    if req.is_some() {
        screen.recent = None;
    }
    req
}

/// The height the empty window needs under its list for the separator, the prompt and the box, so
/// that they stay on screen however many commands are listed.
fn below_list_height(ui: &egui::Ui) -> f32 {
    let spacing = ui.spacing();
    // egui gives a separator 6 points
    6.0 + ui.text_style_height(&egui::TextStyle::Body)
        + spacing.interact_size.y
        + 4.0 * spacing.item_spacing.y
}

/// What the user typed, resolved to a way of loading it. A build id or a
/// log extension goes through ingest; anything else is taken as a trace
/// JSON already on disk, which is what the error message will say if it
/// is not one.
pub(super) fn classify(text: &str, root: PathBuf) -> Request {
    match ingest::classify_source(text) {
        Some(src) => Request::Ingest(src, root),
        None => Request::Trace(PathBuf::from(text)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root() -> PathBuf {
        PathBuf::from("/tmp/checkout")
    }

    #[test]
    fn a_build_id_is_ingested_and_a_trace_path_is_not() {
        assert!(matches!(
            classify("8f1c0e2a-4b77-4a2c-9e31-2d5f0a6c1b83", root()),
            Request::Ingest(ingest::Source::TraceId(_), _)
        ));
        assert!(matches!(
            classify("/tmp/whatever-trace.json", root()),
            Request::Trace(_)
        ));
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
        let mut screen = EmptyScreen::default();
        let mut req = None;
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            req = empty_screen(&mut screen, None, &checkout, ui);
        });
        out.textures_delta.clear();
        std::fs::remove_dir_all(&checkout).unwrap();

        assert!(req.is_none(), "drawing the window must not open anything");
        let Some(RecentList {
            logs: Ok(listed), ..
        }) = &screen.recent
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
