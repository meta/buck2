/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! The window that offers to run a command again with its action graph recorded.
//!
//! It is offered where a capture has no dependency graph and nothing says that one was
//! recorded, for a build or a test. The window shows the commands that run it again, to copy.
//! Where this build of retrace has a way to run them on a machine of its own, it shows what
//! would be sent, word for word, and starts nothing until its button is pressed.

use std::sync::mpsc;
use std::time::Duration;

use super::GState;
use super::Ready;
use super::Worker;
use super::command_ui::profile_run;
use super::driver;
use super::looks;
use super::widgets;
use crate::drive::Outside;
use crate::drive::Refused;
use crate::rerun;
use crate::types::CaptureState;

pub const TITLE: &str = "Run again with the graph recorded";

/// The window's size when it first opens: enough for a request and the button that sends it
/// to show whole.
const SIZE: [f32; 2] = [860.0, 840.0];

/// The most of the window that what is sent takes up. What is longer scrolls.
const REQUEST_HEIGHT: f32 = 350.0;

/// What the button that opens the window says.
pub const OFFER: &str = "Run again with the graph recorded\u{2026}";

/// What the button that copies the commands says.
pub const COPY: &str = "Copy the commands";

#[derive(Default)]
pub struct State {
    /// What it takes to run the command again, read from the capture the first time it is
    /// asked for. An error says why it is not run again.
    again: Option<Result<rerun::Again, rerun::NotAgain>>,
    /// Use an isolation directory of its own, so that everything is built again.
    fresh: bool,
    /// The way to run it on a machine of its own that a test gave.
    given: Option<rerun::Runner>,
    /// The way to run it on a machine of its own, looked for when the window first opens.
    runner: Option<Option<rerun::Runner>>,
    /// A start on a thread of its own, and whether it is of the run that builds everything
    /// again. `None` once its answer has been taken in.
    starting: Option<(bool, Worker<anyhow::Result<rerun::Started>>)>,
    /// How the last start went of each of the two runs: of the one that reuses what was built,
    /// and of the one that builds everything again. Each run has a request of its own, so what
    /// was started for one says nothing of the other.
    started: [Option<Start>; 2],
}

/// How a start went.
enum Start {
    Went(rerun::Started),
    /// Why it did not.
    Failed(String),
    /// Nothing was started: a program that drives the window pressed the button.
    Refused(Refused),
}

impl State {
    /// A window that runs the command with `runner`, in place of the way this build has.
    pub fn running_with(runner: rerun::Runner) -> Self {
        Self {
            given: Some(runner),
            ..Self::default()
        }
    }

    /// Starts a run of `again` on a thread of its own.
    fn start(&mut self, runner: rerun::Runner, again: rerun::Again) {
        let (tx, worker, unwanted) = Worker::channel();
        let fresh = self.fresh;
        let spawned = std::thread::Builder::new()
            .name("retrace-rerun".into())
            .spawn(move || {
                // the window may be gone by now, and then nobody is waiting for the answer
                drop(tx.send((runner.start)(&again, fresh, &unwanted)));
            });
        self.started[usize::from(fresh)] = spawned
            .is_err()
            .then(|| Start::Failed("no thread to start it on".to_owned()));
        self.starting = spawned.ok().map(|_| (fresh, worker));
    }

    /// Takes in how a start went, if that has come since the last frame.
    fn poll(&mut self, ctx: &egui::Context) {
        let Some((fresh, starting)) = &self.starting else {
            return;
        };
        let fresh = *fresh;
        let answer = match starting.try_recv() {
            Ok(answer) => answer,
            Err(mpsc::TryRecvError::Empty) => {
                // nothing else wakes the window when the answer comes
                ctx.request_repaint_after(Duration::from_millis(100));
                return;
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(anyhow::anyhow!("the start ended without an answer"))
            }
        };
        self.starting = None;
        self.started[usize::from(fresh)] = Some(match answer {
            Ok(started) => Start::Went(started),
            Err(why) => Start::Failed(format!("{why:#}")),
        });
    }
}

/// What it takes to run the capture's command again, or why it is not run again.
fn again(app: &mut Ready) -> &Result<rerun::Again, rerun::NotAgain> {
    if app.rerun.again.is_none() {
        let read = match profile_run(&app.tr.runs, app.run_id.as_deref()) {
            Some(run) => rerun::Again::of(run),
            None => Err(rerun::NotAgain::Unsaid),
        };
        app.rerun.again = Some(read);
    }
    app.rerun
        .again
        .as_ref()
        .expect("it was read on the lines above")
}

/// What the capture's trace says of whether the command's dependency graph was recorded.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GraphRecorded {
    /// It says that none was: the command was run without `--log-action-graph`.
    No,
    /// It says that one was.
    Yes,
    /// It does not say: it was written before traces said, or the command's end is not in it.
    Unsaid,
}

/// What the capture's trace says of whether the command's dependency graph was recorded.
pub fn graph_recorded(app: &Ready) -> GraphRecorded {
    let said =
        profile_run(&app.tr.runs, app.run_id.as_deref()).and_then(|run| run.dep_capture.as_ref());
    match said {
        Some(CaptureState::NotEnabled) => GraphRecorded::No,
        Some(CaptureState::Started(_)) => GraphRecorded::Yes,
        None => GraphRecorded::Unsaid,
    }
}

/// Whether running the command again is offered: there is no dependency graph of it, nothing
/// says that one was recorded, and the capture says enough of a build or a test to run it
/// again. A graph that was recorded has a file somewhere: one that is not beside the trace, or
/// that was not used, is not what a second run is for.
pub fn offered(app: &mut Ready) -> bool {
    matches!(app.gstate, GState::Absent)
        && app.graph_warning.is_none()
        && graph_recorded(app) != GraphRecorded::Yes
        && again(app).is_ok()
}

/// The button that opens the window. Returns whether it was pressed.
pub fn offer_button(ui: &mut egui::Ui) -> bool {
    ui.button(OFFER)
        .on_hover_text(
            "Shows the commands that run this command again at its commit with \
             --log-action-graph. Nothing is run until you say so.",
        )
        .clicked()
}

/// A line that says the capture has no graph, with the button that opens the window. It says
/// that none was recorded only where the trace says so, which is what `recorded` holds.
/// Returns whether the button was pressed.
pub fn offer(ui: &mut egui::Ui, recorded: GraphRecorded) -> bool {
    ui.separator();
    ui.horizontal_wrapped(|ui| {
        ui.label(match recorded {
            GraphRecorded::No => "This command was run without recording its action graph.",
            GraphRecorded::Yes | GraphRecorded::Unsaid => {
                "Retrace has no dependency graph of this command."
            }
        });
        offer_button(ui)
    })
    .inner
}

/// Opens the window.
pub fn open(app: &mut Ready, ctx: &egui::Context) {
    app.panels.rerun = true;
    widgets::popup_raise(ctx, TITLE);
}

/// One line of what is known of the command: a name and what it is.
fn fact(ui: &mut egui::Ui, name: &str, value: &str) {
    ui.with_layout(egui::Layout::top_down(egui::Align::RIGHT), |ui| {
        ui.add(egui::Label::new(egui::RichText::new(name).strong()).extend());
    });
    ui.add(egui::Label::new(egui::RichText::new(value).monospace().size(11.0)).wrap());
    ui.end_row();
}

/// Text to read and to select, as it would be typed.
fn typed(ui: &mut egui::Ui, text: &str) {
    egui::Frame::group(ui.style()).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.add(egui::Label::new(egui::RichText::new(text).monospace().size(11.0)).wrap());
    });
}

/// Who ran the command and where, as far as the capture says.
fn ran(again: &rerun::Again) -> String {
    match (&again.user, &again.host) {
        (Some(user), Some(host)) => format!("by {user} on {host}"),
        (Some(user), None) => format!("by {user}"),
        (None, Some(host)) => format!("on {host}"),
        (None, None) => "(the log does not say by whom)".to_owned(),
    }
}

/// Where in its checkout the command ran, as far as the capture says.
fn place(again: &rerun::Again) -> String {
    match &again.place {
        rerun::Place::Root => "the root of the checkout".to_owned(),
        rerun::Place::Within(dir) => dir.clone(),
        rerun::Place::OnItsMachine(cwd) => format!("{cwd} on its own machine"),
        rerun::Place::Unshowable => "(its name cannot be shown here)".to_owned(),
        rerun::Place::Unsaid => "(the log does not say)".to_owned(),
    }
}

/// The part of the window for a way to run the command on a machine of its own.
fn run_elsewhere(
    state: &mut State,
    runner: rerun::Runner,
    again: &rerun::Again,
    ui: &mut egui::Ui,
) {
    ui.separator();
    ui.label(runner.about);
    let request = match (runner.request)(again, state.fresh) {
        Ok(request) => request,
        Err(why) => {
            ui.colored_label(looks::caution(ui), why.to_string());
            return;
        }
    };
    egui::CollapsingHeader::new("What is sent, word for word")
        .default_open(true)
        .show(ui, |ui| {
            egui::ScrollArea::vertical()
                .id_salt("rerun-request")
                .max_height(REQUEST_HEIGHT)
                .show(ui, |ui| typed(ui, &request));
        });
    if state.starting.is_some() {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label("starting\u{2026}");
        });
        return;
    }
    let started = &state.started[usize::from(state.fresh)];
    let went = matches!(started, Some(Start::Went(_)));
    match started {
        Some(Start::Went(started)) => {
            ui.label(&started.says);
            if let Some(link) = &started.link {
                ui.hyperlink_to(link, link);
            }
            ui.weak(
                "It takes as long as the command does. Afterwards the command is among yours \
                 in the list of commands: Refresh the list, or open it by the Command ID that \
                 is reported.",
            );
        }
        Some(Start::Failed(why)) => {
            ui.colored_label(looks::failure(ui), format!("It did not start: {why}"));
            ui.weak("It may have started all the same: look before you try again.");
        }
        Some(Start::Refused(refused)) => {
            ui.colored_label(looks::caution(ui), refused.to_string());
        }
        None => {}
    }
    if !went && ui.button(runner.label).clicked() {
        // Starting a run is a person's to ask for.
        match driver::may(ui.ctx(), Outside::StartRun) {
            Ok(()) => state.start(runner, again.clone()),
            Err(refused) => {
                state.started[usize::from(state.fresh)] = Some(Start::Refused(refused));
            }
        }
    }
}

/// The window's contents. They say that the command was run without its graph recorded only
/// where the trace says so, which is what `recorded` holds.
fn body(
    state: &mut State,
    again: &Result<rerun::Again, rerun::NotAgain>,
    recorded: GraphRecorded,
    ui: &mut egui::Ui,
) {
    ui.label(match recorded {
        GraphRecorded::No => {
            "This command was run without --log-action-graph, so there is no dependency graph \
             to replay: no what-if replays, no cascade, no rankings. Running it again at the \
             same commit with recording on gives one."
        }
        GraphRecorded::Yes | GraphRecorded::Unsaid => {
            "Running this command again at the same commit with --log-action-graph records \
             its dependency graph. What-if replays, the cascade and rankings need one."
        }
    });
    let again = match again {
        Ok(again) => again,
        Err(why) => {
            ui.label(format!("It cannot be run again from here: {why}."));
            return;
        }
    };
    ui.add_space(4.0);
    egui::Grid::new("rerun-facts")
        .num_columns(2)
        .min_col_width(90.0)
        .show(ui, |ui| {
            fact(ui, "Command ID", &again.id);
            fact(ui, "Ran", &ran(again));
            let commit = match &again.commit {
                Some(commit) => commit.hash().to_owned(),
                None => "(the log does not say)".to_owned(),
            };
            fact(ui, "Commit", &commit);
            fact(ui, "Directory", &place(again));
        });
    if again.local_changes == Some(true) {
        ui.colored_label(
            looks::caution(ui),
            "It ran with uncommitted changes. No log holds those: running it again runs the \
             commit alone, which can build something else.",
        );
    }
    ui.add_space(4.0);
    // While a start is under way the other run cannot be asked for: the answer that comes is
    // about the run that was started, and the window shows the request of the run it is on.
    ui.add_enabled(
        state.starting.is_none(),
        egui::Checkbox::new(&mut state.fresh, "Build everything again"),
    )
    .on_hover_text(
        "Uses an isolation directory of its own, so that nothing an earlier build left is \
         reused. It takes as long as a build from nothing.",
    )
    .on_disabled_hover_text("A start is under way: this can be changed once it has answered.");
    ui.weak(
        "Without it, what was built before is looked up in the cache: the log holds every \
         action, and the times are those of looking things up.",
    );
    ui.separator();
    ui.strong("The commands");
    let script = again.script(state.fresh);
    typed(ui, &script);
    if ui.button(COPY).clicked() {
        ui.ctx().copy_text(script);
    }
    if let Some(Some(runner)) = state.runner {
        run_elsewhere(state, runner, again, ui);
    }
}

/// Shows the window while it is open.
pub fn show(app: &mut Ready, ctx: &egui::Context) {
    if !app.panels.rerun {
        return;
    }
    let again = again(app).clone();
    let recorded = graph_recorded(app);
    let native = app.native_popups;
    let state = &mut app.rerun;
    if state.runner.is_none() {
        // looked for once: finding it reads directories
        state.runner = Some(state.given.or_else(rerun::runner));
    }
    state.poll(ctx);
    let mut open = true;
    widgets::popup(ctx, native, TITLE, TITLE, &mut open, SIZE, |ui| {
        body(state, &again, recorded, ui)
    });
    app.panels.rerun = open;
}
