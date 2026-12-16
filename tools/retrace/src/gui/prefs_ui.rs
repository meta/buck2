/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! The Preferences window: the settings a person is most likely to change, set with ordinary
//! controls and saved to the settings file. [`crate::prefs`] has what is saved and how the
//! file is written.

use std::path::PathBuf;

use super::driver;
use super::widgets;
use crate::config;
use crate::config::Scheme;
use crate::config::Settings;
use crate::drive::Outside;
use crate::prefs;
use crate::prefs::Prefs;

/// The window's title.
pub const TITLE: &str = "Preferences";

/// What the View menu calls the item that opens the window.
pub const ITEM: &str = "Preferences\u{2026}";

/// What the window calls the box for how many commands the list asks a record of commands
/// for.
pub const ASK_FOR: &str = "Ask for at most";

/// Where the window saves, and what puts the saved settings in use.
#[derive(Clone, Debug)]
pub struct Target {
    /// The settings file. `None` on a machine that has no place for one.
    pub file: Option<PathBuf>,
    /// The settings that are in use.
    pub in_use: fn() -> Settings,
    pub install: fn(Settings),
}

impl Target {
    /// This machine's settings file and this process's settings.
    fn ours() -> Self {
        Self {
            file: config::config_path(),
            in_use: || config::get().clone(),
            install: config::replace,
        }
    }
}

fn target_id() -> egui::Id {
    egui::Id::new("preferences target")
}

/// Has the window save to `target` rather than to this machine's settings file and this
/// process's settings. A test that saves does this first: the settings of a process are read
/// by every window drawn in it.
pub fn save_to(ctx: &egui::Context, target: Target) {
    ctx.data_mut(|data| data.insert_temp(target_id(), target));
}

/// What a save changed, for a window that keeps some of the settings it started with to take
/// up the new ones.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Applied {
    /// What the settings in use said just before the save. That is not always what the
    /// settings file said when the window was opened: the file may have been changed since
    /// it was put in use.
    pub before: Prefs,
    /// What the settings file says now, which is in use from now on.
    pub now: Prefs,
    /// Whether a color is another now: a scheme's, or one the file sets by its name.
    pub recolored: bool,
}

/// The window's state. It is kept in the egui context rather than with an open command: the
/// window is also on the window that has no command.
#[derive(Clone, Debug)]
struct Shown {
    target: Target,
    /// What the settings file said when the window was opened, or why it cannot be saved to.
    before: Result<Prefs, String>,
    /// What the settings file says that is not used, a line for each.
    unused: Vec<String>,
    scheme: Scheme,
    /// The numbers as they are typed.
    row_height: String,
    cache_max_gb: String,
    max_listed: String,
    in_flight_strip: bool,
    lane_gutter: bool,
    popups_inside: bool,
    /// What the last save came to, until a setting is changed again.
    saved: Option<Result<(), String>>,
}

impl Shown {
    fn read(target: Target) -> Self {
        let before = match &target.file {
            Some(file) => prefs::read(file).map_err(|not_read| not_read.says()),
            None => Err("This machine has no place for a settings file.".to_owned()),
        };
        // with no file to show, what holds without one
        let prefs = before
            .clone()
            .unwrap_or_else(|_| Prefs::of(&Settings::builtin()));
        let unused = target
            .file
            .as_deref()
            .map(prefs::unused)
            .unwrap_or_default();
        let mut shown = Self {
            target,
            before,
            unused,
            scheme: prefs.scheme,
            row_height: String::new(),
            cache_max_gb: String::new(),
            max_listed: String::new(),
            in_flight_strip: false,
            lane_gutter: false,
            popups_inside: false,
            saved: None,
        };
        shown.show(&prefs);
        shown
    }

    fn show(&mut self, prefs: &Prefs) {
        self.scheme = prefs.scheme;
        self.row_height = prefs.row_height.to_string();
        self.cache_max_gb = prefs.cache_max_gb.to_string();
        self.max_listed = prefs.max_listed.to_string();
        self.in_flight_strip = prefs.concurrency_strip;
        self.lane_gutter = prefs.lane_gutter;
        self.popups_inside = prefs.popups_inside;
    }

    /// What the window asks for, or what is wrong with a number in it.
    fn wanted(&self) -> Result<Prefs, String> {
        let heights = config::ROW_HEIGHT_MIN..=config::ROW_HEIGHT_MAX;
        let row_height = self
            .row_height
            .trim()
            .parse::<f32>()
            .ok()
            .filter(|height| heights.contains(height))
            .ok_or_else(|| {
                let says = format!(
                    "The row height is a number from {} to {}.",
                    config::ROW_HEIGHT_MIN,
                    config::ROW_HEIGHT_MAX
                );
                about_a_comma(says, &self.row_height)
            })?;
        let cache_max_gb = self
            .cache_max_gb
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|gb| gb.is_finite() && *gb >= 0.0)
            // "-0" is 0, and is written and shown as 0
            .map(|gb| if gb == 0.0 { 0.0 } else { gb })
            .ok_or_else(|| {
                let says = "The cache limit is a number of GiB, 0 or more.".to_owned();
                about_a_comma(says, &self.cache_max_gb)
            })?;
        let listed = config::LISTED_MIN..=config::LISTED_MAX;
        let max_listed = whole_number(&self.max_listed)
            .filter(|most| listed.contains(most))
            .ok_or_else(|| {
                format!(
                    "The most commands to ask for is a whole number from {} to {}.",
                    config::LISTED_MIN,
                    config::LISTED_MAX
                )
            })?;
        Ok(Prefs {
            scheme: self.scheme,
            row_height,
            concurrency_strip: self.in_flight_strip,
            lane_gutter: self.lane_gutter,
            popups_inside: self.popups_inside,
            cache_max_gb,
            max_listed,
        })
    }
}

/// `says`, which is what a number is to be, with a word about the comma where `typed` has one:
/// in many places a comma is written where these numbers take a point.
fn about_a_comma(says: String, typed: &str) -> String {
    if typed.contains(',') {
        format!("{says} It is written without a comma: 2.5 for two and a half.")
    } else {
        says
    }
}

/// The whole number that `typed` says, with or without a comma before each three of its last
/// digits: the list of commands writes "1,000".
fn whole_number(typed: &str) -> Option<usize> {
    let typed = typed.trim();
    let Some((first, rest)) = typed.split_once(',') else {
        return typed.parse().ok();
    };
    let digits = |group: &str| !group.is_empty() && group.bytes().all(|b| b.is_ascii_digit());
    let threes = rest
        .split(',')
        .all(|group| group.len() == 3 && digits(group));
    if !(digits(first) && first.len() <= 3 && threes) {
        return None;
    }
    typed.replace(',', "").parse().ok()
}

/// What the window says above the lines of the settings file that are not used.
pub const NOT_USED: &str = "The settings file says things that this retrace does not use:";

/// How big the window is when it opens. It is taller by the room that the lines of what is
/// not used take, and by the room for why nothing can be set, so that the buttons under them
/// are in view.
fn size(shown: &Shown) -> [f32; 2] {
    let unused = match shown.unused.len() {
        0 => 0.0,
        lines => 28.0 + 40.0 * lines as f32,
    };
    // said in three lines at most, with a space under them
    let why = if shown.before.is_err() { 60.0 } else { 0.0 };
    [470.0, 520.0 + why + unused]
}

fn shown_id() -> egui::Id {
    egui::Id::new("preferences window")
}

/// Opens the window on what the settings file says now.
pub fn open(ctx: &egui::Context) {
    let target = ctx
        .data(|data| data.get_temp(target_id()))
        .unwrap_or_else(Target::ours);
    ctx.data_mut(|data| data.insert_temp(shown_id(), Shown::read(target)));
    widgets::popup_raise(ctx, TITLE);
}

/// Closes the window. What was not saved is dropped.
pub fn close(ctx: &egui::Context) {
    ctx.data_mut(|data| data.remove::<Shown>(shown_id()));
}

/// Whether the window is open.
pub fn is_open(ctx: &egui::Context) -> bool {
    ctx.data(|data| data.get_temp::<Shown>(shown_id()).is_some())
}

/// The View menu's item that opens the window. A window that is open is brought to the front
/// as it is: reading the file again would drop what was typed in it.
pub fn menu_item(ui: &mut egui::Ui) {
    if ui.button(ITEM).clicked() {
        if is_open(ui.ctx()) {
            widgets::popup_raise(ui.ctx(), TITLE);
        } else {
            open(ui.ctx());
        }
        ui.close();
    }
}

/// What the window calls a scheme.
fn scheme_says(scheme: Scheme) -> &'static str {
    match scheme {
        Scheme::Default => "Built-in",
        Scheme::ColorVisionDeficiency => "For color vision deficiency",
    }
}

fn part(ui: &mut egui::Ui, name: &str) {
    ui.add_space(8.0);
    ui.label(egui::RichText::new(name).strong());
}

/// A row with a number to type: what it is, the box, and what goes in the box.
fn number(ui: &mut egui::Ui, name: &str, typed: &mut String, takes: &str) {
    ui.horizontal(|ui| {
        let label = ui.label(name);
        ui.add(egui::TextEdit::singleline(typed).desired_width(56.0))
            .labelled_by(label.id);
        ui.weak(takes);
    });
}

/// Draws the window, if it is open. Gives what a save changed, in the frame in which the
/// person saved.
pub fn window(ctx: &egui::Context, native: bool) -> Option<Applied> {
    let mut shown: Shown = ctx.data(|data| data.get_temp(shown_id()))?;
    let mut open = true;
    let mut applied = None;
    let size = size(&shown);
    widgets::popup(ctx, native, TITLE, TITLE, &mut open, size, |ui| {
        applied = contents(ui, &mut shown);
    });
    if open {
        ctx.data_mut(|data| data.insert_temp(shown_id(), shown));
    } else {
        close(ctx);
    }
    applied
}

fn contents(ui: &mut egui::Ui, shown: &mut Shown) -> Option<Applied> {
    let asked = shown.wanted();
    // why nothing can be set is said first: everything under it is greyed
    if let Err(why) = &shown.before {
        ui.label(why);
        ui.add_space(8.0);
    }
    ui.add_enabled_ui(shown.before.is_ok(), |ui| {
        ui.label(egui::RichText::new("Colors").strong());
        for scheme in Scheme::ALL {
            ui.radio_value(&mut shown.scheme, scheme, scheme_says(scheme));
        }
        part(ui, "Timeline");
        let heights = format!(
            "points, from {} to {}",
            config::ROW_HEIGHT_MIN,
            config::ROW_HEIGHT_MAX
        );
        number(ui, "Row height", &mut shown.row_height, &heights);
        ui.checkbox(
            &mut shown.in_flight_strip,
            "In-flight strip under the ruler",
        );
        ui.checkbox(
            &mut shown.lane_gutter,
            "Lane gutter, the numbered column at the left",
        );
        part(ui, "Popups");
        ui.checkbox(&mut shown.popups_inside, "Inside the main window");
        part(ui, "Local cache");
        number(
            ui,
            "Limit",
            &mut shown.cache_max_gb,
            "GiB, or 0 for no limit",
        );
        ui.weak(
            "Over the limit, the commands used least recently are removed when a command is \
             opened.",
        );
        part(ui, "List of commands");
        let listed = format!(
            "commands, from {} to {}",
            config::LISTED_MIN,
            config::LISTED_MAX
        );
        number(ui, ASK_FOR, &mut shown.max_listed, &listed);
        ui.weak(
            "Your newest commands of the last week, on every machine, where this retrace has \
             a record of commands to ask. A search is asked for as many.",
        );
    });
    let wanted = shown.wanted();
    if wanted != asked {
        // what the last save came to is no longer about what the window shows
        shown.saved = None;
    }

    ui.add_space(8.0);
    ui.separator();
    let file = shown.target.file.clone();
    if let Some(file) = &file {
        ui.horizontal(|ui| {
            ui.weak(if file.exists() {
                "Save writes to the settings file."
            } else {
                "Save makes the settings file."
            });
            // a long path, and a different one on every machine: said when it is asked for
            widgets::info(
                ui,
                "where the settings file is",
                &file.display().to_string(),
            );
        });
    }
    ui.weak("The file sets more than this window: Help \u{2192} Settings has the rest.");
    if !shown.unused.is_empty() {
        ui.add_space(4.0);
        ui.label(NOT_USED);
        for unused in &shown.unused {
            ui.label(unused);
        }
    }

    let unchanged = match (&shown.before, &wanted) {
        (Ok(before), Ok(wanted)) => before == wanted,
        _ => false,
    };
    let mut applied = None;
    let said_until_now = shown.saved.clone();
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        let can_save = shown.before.is_ok() && wanted.is_ok() && !unchanged;
        if ui
            .add_enabled(can_save, egui::Button::new("Save"))
            .clicked()
            && let (Some(file), Ok(before), Ok(wanted)) = (&file, &shown.before, &wanted)
        {
            // A save writes a file, and changes what this retrace does from then on: the
            // limit of the cache is one of the settings. That is a person's to ask for.
            let saved = driver::may(ui.ctx(), Outside::ChangeSettings)
                .map_err(|refused| refused.to_string())
                .and_then(|()| {
                    prefs::save(file, before, wanted).map_err(|not_saved| not_saved.says())
                });
            match saved {
                Ok(settings) => {
                    // what the file now says, which is more than was asked where the file
                    // was changed by hand meanwhile
                    let now = Prefs::of(&settings);
                    let in_use = (shown.target.in_use)();
                    applied = Some(Applied {
                        before: Prefs::of(&in_use),
                        now,
                        recolored: in_use.palette != settings.palette,
                    });
                    (shown.target.install)(settings);
                    shown.before = Ok(now);
                    shown.unused = prefs::unused(file);
                    shown.show(&now);
                    shown.saved = Some(Ok(()));
                }
                Err(why) => shown.saved = Some(Err(why)),
            }
        }
        if ui
            .add_enabled(
                shown.before.is_ok() && !unchanged,
                egui::Button::new("Undo changes"),
            )
            .on_hover_text("Shows again what the settings file says")
            .clicked()
            && let Ok(before) = shown.before.clone()
        {
            shown.show(&before);
            shown.saved = None;
        }
    });
    // under the buttons: what is in the way of a save, or what the last one came to
    let said = match (&shown.before, &wanted, &shown.saved) {
        (Err(_), _, _) => None,
        (_, Err(wrong), _) => Some(wrong.clone()),
        (_, _, Some(Err(not_saved))) => Some(not_saved.clone()),
        (_, _, Some(Ok(()))) => Some("Saved, and in use from now on.".to_owned()),
        (_, _, None) => None,
    };
    if let Some(said) = said {
        let said = ui.label(said);
        // What a save came to can be several lines, under the end of the window: it is
        // brought into view as it is first said.
        if shown.saved.is_some() && shown.saved != said_until_now {
            said.scroll_to_me(Some(egui::Align::BOTTOM));
        }
    }
    applied
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_whole_number_is_read_with_or_without_its_commas() {
        for (typed, number) in [
            ("1000", 1000),
            ("1,000", 1000),
            (" 2,500 ", 2500),
            ("10", 10),
            ("0", 0),
            ("1,234,567", 1_234_567),
        ] {
            assert_eq!(whole_number(typed), Some(number), "{typed}");
        }
        for typed in [
            "", ",", "1,00", "10,00", "1,0000", ",100", "1000,000", "1,,000", "1,000,", "1.000",
            "1 000", "-1,000", "1,0a0", "many", "2.5",
        ] {
            assert_eq!(whole_number(typed), None, "{typed}");
        }
    }
}
