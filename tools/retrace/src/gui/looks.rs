/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! The window's two looks, dark and light, with inks that can be read.
//!
//! egui's own looks write their asides, the hints in their text boxes and, in the light look,
//! their links at under 3:1 against the ground. Both looks here write everything at
//! [`READABLE`] or more. The picture tests hold the words of every scene they draw to that,
//! in both looks.
//!
//! A color that the window chose, such as the failure color, is an ink too where words are
//! written in it. [`ink`] is that color in a look: itself where it can be read there.

use eframe::egui;
use eframe::egui::Color32;

use super::colors;
use crate::config;

/// The least contrast between words and their ground, as the Web Content Accessibility
/// Guidelines measure it and ask of text.
pub const READABLE: f32 = 4.5;

/// The dark look.
pub fn dark() -> egui::Visuals {
    let mut look = egui::Visuals::dark();
    look.widgets.noninteractive.fg_stroke.color = colors::TEXT_ON_DARK;
    look.weak_text_color = Some(colors::WEAK_ON_DARK);
    look.selection.bg_fill = colors::SELECTED_ON_DARK;
    look
}

/// The light look.
pub fn light() -> egui::Visuals {
    let mut look = egui::Visuals::light();
    look.widgets.noninteractive.fg_stroke.color = colors::TEXT_ON_LIGHT;
    look.weak_text_color = Some(colors::WEAK_ON_LIGHT);
    look.hyperlink_color = colors::LINK_ON_LIGHT;
    look
}

/// Gives `ctx` both looks. Which of them is drawn is the person's choice, or their system's.
pub fn install(ctx: &egui::Context) {
    ctx.set_visuals_of(egui::Theme::Dark, dark());
    ctx.set_visuals_of(egui::Theme::Light, light());
}

/// Makes what is added to `ui` from here on readable on `ground`, a ground that the window
/// or a settings file chose and the look did not: see [`made_for`].
pub fn on(ui: &mut egui::Ui, ground: Color32) {
    *ui.visuals_mut() = made_for(ground);
}

/// The look for what lies on `ground`. A look's inks are for the look's own ground: on a
/// pale ground in the dark look they are pale too. So this is the light look where the
/// ground is light and the dark look where it is dark, with `ground` for its own ground and
/// with each of its inks brought as near to black or to white as it takes to be read there.
pub fn made_for(ground: Color32) -> egui::Visuals {
    let mut look = if config::is_light(ground) {
        light()
    } else {
        dark()
    };
    look.panel_fill = ground;
    // the lighter row of a striped table on this ground, where the look is the dark one
    let hardest = Row::Plain.ground_in(&look);
    let ink = |color: Color32| ink_for(hardest, color);
    look.widgets.noninteractive.fg_stroke.color = ink(look.text_color());
    look.weak_text_color = Some(ink(look.weak_text_color()));
    look.hyperlink_color = ink(look.hyperlink_color);
    look
}

/// The ground that words are hardest to read on, of those the look of `ui` puts under them:
/// in the dark look that is the lighter row of a striped table.
pub fn ground(ui: &egui::Ui) -> Color32 {
    Row::Plain.ground(ui)
}

/// What a row of a table is filled with. A table fills the row that the pointer is over, and
/// a row that is selected, with a color of their own, and the look's inks are not made for
/// either: an aside is hard to read on the first, and the failure color on both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Row {
    /// As the rows around it.
    Plain,
    /// The pointer is over it.
    UnderPointer,
    Selected,
}

impl Row {
    /// A row that is selected is filled as one, whether or not the pointer is over it.
    pub fn of(selected: bool, under_pointer: bool) -> Self {
        match (selected, under_pointer) {
            (true, _) => Self::Selected,
            (false, true) => Self::UnderPointer,
            (false, false) => Self::Plain,
        }
    }

    /// What the look of `ui` fills such a row with.
    pub fn ground(self, ui: &egui::Ui) -> Color32 {
        self.ground_in(ui.visuals())
    }

    fn ground_in(self, look: &egui::Visuals) -> Color32 {
        match self {
            Self::Plain if look.dark_mode => colors::lit(look.panel_fill, look.faint_bg_color),
            Self::Plain => look.panel_fill,
            Self::UnderPointer => look.widgets.hovered.bg_fill,
            Self::Selected => look.selection.bg_fill,
        }
    }

    /// `color` as an ink on such a row, in the look of `ui`.
    pub fn ink(self, ui: &egui::Ui, color: Color32) -> Color32 {
        self.ink_in(ui.visuals(), color)
    }

    fn ink_in(self, look: &egui::Visuals, color: Color32) -> Color32 {
        ink_on(self.ground_in(look), color, look.strong_text_color())
    }

    /// The ink of ordinary words on such a row: the look's own, but on a selected row the
    /// one the look has for what is selected.
    pub fn words(self, ui: &egui::Ui) -> Color32 {
        match self {
            Self::Selected => ui.visuals().selection.stroke.color,
            Self::Plain | Self::UnderPointer => self.ink(ui, ui.visuals().text_color()),
        }
    }

    /// The ink of an aside on such a row. On a selected row it is the ink of the other
    /// words: the look has one ink for what is selected.
    pub fn aside(self, ui: &egui::Ui) -> Color32 {
        match self {
            Self::Selected => self.words(ui),
            Self::Plain | Self::UnderPointer => self.ink(ui, ui.visuals().weak_text_color()),
        }
    }

    /// The failure color, as an ink on such a row.
    pub fn failure(self, ui: &egui::Ui) -> Color32 {
        self.ink(ui, config::ui_color(config::UI_FAILURE))
    }
}

/// Which row of a table the pointer is over, for a table of `egui_extras`. Such a table fills
/// that row with a color of its own and does not tell the row's cells: this keeps what the
/// table itself goes by, which is the row that the pointer was over when the table was last
/// drawn.
pub struct RowUnderPointer {
    kept_at: egui::Id,
    row: Option<usize>,
}

impl RowUnderPointer {
    /// For the table that `table` names, which is about to be drawn in `ui`.
    pub fn of(ui: &egui::Ui, table: egui::Id) -> Self {
        let kept_at = table.with("row under the pointer");
        let row = ui.data_mut(|data| data.remove_temp::<usize>(kept_at));
        Self { kept_at, row }
    }

    /// Whether the table fills row `row` as the one under the pointer.
    pub fn is(&self, row: usize) -> bool {
        self.row == Some(row)
    }

    /// To be told of each row once its cells are drawn: `response` is the row's own.
    pub fn drew(&self, row: usize, response: &egui::Response) {
        if response.hovered() {
            response
                .ctx
                .data_mut(|data| data.insert_temp(self.kept_at, row));
        }
    }
}

/// `color` as an ink on `ground`: itself where it can be read there, and otherwise the
/// nearest to it that can, on the way to `strongest`.
pub fn ink_on(ground: Color32, color: Color32, strongest: Color32) -> Color32 {
    const STEPS: u8 = 20;
    (0..=STEPS)
        .map(|step| colors::between(color, strongest, f32::from(step) / f32::from(STEPS)))
        .find(|ink| config::contrast(*ink, ground) >= READABLE)
        .unwrap_or(strongest)
}

/// `color` as an ink on `ground`, a ground of any color: itself where it can be read there,
/// and otherwise the nearest to it that can, on the way to black or to white.
pub fn ink_for(ground: Color32, color: Color32) -> Color32 {
    ink_on(ground, color, config::black_or_white_on(ground))
}

/// `color` as an ink in the look of `ui`, on the look's own ground.
pub fn ink(ui: &egui::Ui, color: Color32) -> Color32 {
    Row::Plain.ink(ui, color)
}

/// The failure color, as an ink in the look of `ui`.
pub fn failure(ui: &egui::Ui) -> Color32 {
    ink(ui, config::ui_color(config::UI_FAILURE))
}

/// The color of a caution, as an ink in the look of `ui`.
pub fn caution(ui: &egui::Ui) -> Color32 {
    ink(ui, config::ui_color(config::UI_CAUTION))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The grounds that each look puts under words: the window's own, a row of a striped
    /// table, a text box, the title bar of a popup and a piece of code.
    fn grounds(look: &egui::Visuals) -> Vec<Color32> {
        vec![
            look.panel_fill,
            look.window_fill,
            colors::lit(look.panel_fill, look.faint_bg_color),
            look.extreme_bg_color,
            look.widgets.open.weak_bg_fill,
            look.code_bg_color,
        ]
    }

    #[test]
    fn both_looks_write_at_a_contrast_that_can_be_read() {
        for look in [dark(), light()] {
            let which = if look.dark_mode { "dark" } else { "light" };
            for ground in grounds(&look) {
                for (ink, what) in [
                    (look.text_color(), "words"),
                    (look.strong_text_color(), "strong words"),
                ] {
                    let contrast = config::contrast(ink, ground);
                    assert!(
                        contrast >= READABLE,
                        "{which}: {what} {ink:?} on {ground:?} are at {contrast:.2}"
                    );
                }
            }
            // asides and hints are on the window's ground, in a striped table and in a text box
            for ground in &grounds(&look)[..4] {
                let contrast = config::contrast(look.weak_text_color(), *ground);
                assert!(
                    contrast >= READABLE,
                    "{which}: asides {:?} on {ground:?} are at {contrast:.2}",
                    look.weak_text_color()
                );
            }
            let contrast = config::contrast(look.hyperlink_color, look.panel_fill);
            assert!(contrast >= READABLE, "{which}: links are at {contrast:.2}");
            // What is selected has a ground and an ink of its own. Ordinary words are put on
            // that ground too, where a line of them is what is selected.
            for (ink, what) in [
                (look.selection.stroke.color, "what is selected"),
                (look.text_color(), "words on the ground of what is selected"),
                (
                    look.strong_text_color(),
                    "strong words on the ground of what is selected",
                ),
            ] {
                let contrast = config::contrast(ink, look.selection.bg_fill);
                assert!(
                    contrast >= READABLE,
                    "{which}: {what} {ink:?} on {:?} is at {contrast:.2}",
                    look.selection.bg_fill
                );
            }
            // and what is selected is still told from the ground around it
            let contrast = config::contrast(look.selection.bg_fill, look.panel_fill);
            assert!(
                contrast >= 1.5,
                "{which}: what is selected is filled much as the ground is, at {contrast:.2}"
            );
            // an aside is still told from the words around it
            assert!(
                config::contrast(look.weak_text_color(), look.text_color()) >= 1.5,
                "{which}: an aside reads as the words around it do"
            );
        }
    }

    #[test]
    fn a_color_that_can_be_read_is_its_own_ink_and_one_that_cannot_is_brought_nearer() {
        let (black, white) = (Color32::BLACK, Color32::WHITE);
        let pale = Color32::from_gray(248);
        let dim = Color32::from_gray(27);
        let orange = Color32::from_rgb(0xd0, 0x8a, 0x1e);
        // read easily on a dark ground: left as it is
        assert_eq!(ink_on(dim, orange, white), orange);
        // not on a pale one: darker, and still nearer to orange than to black
        let darker = ink_on(pale, orange, black);
        assert_ne!(darker, orange);
        assert!(config::contrast(darker, pale) >= READABLE);
        assert!(config::contrast(orange, pale) < READABLE);
        assert!(
            darker.r() > darker.g() && darker.g() > darker.b(),
            "{darker:?}"
        );
        assert!(
            config::contrast(darker, pale) < READABLE + 1.5,
            "no further from the color than it takes: {darker:?}"
        );
        // A ground that not even black is read on: the strongest ink is what there is.
        let mid = Color32::from_gray(110);
        assert!(config::contrast(black, mid) < READABLE);
        assert_eq!(ink_on(mid, Color32::from_gray(140), black), black);
    }

    /// A table fills the row under the pointer and a selected row with colors of their own.
    /// An aside and the failure color are inks there as on any other row.
    #[test]
    fn the_inks_of_a_row_are_read_on_what_the_row_is_filled_with() {
        let failure = Color32::from_rgb(0xe1, 0x57, 0x59);
        for look in [dark(), light()] {
            let which = if look.dark_mode { "dark" } else { "light" };
            for row in [Row::Plain, Row::UnderPointer, Row::Selected] {
                let ground = row.ground_in(&look);
                for (color, what) in [
                    (look.text_color(), "words"),
                    (look.weak_text_color(), "an aside"),
                    (failure, "the failure color"),
                ] {
                    let ink = row.ink_in(&look, color);
                    let contrast = config::contrast(ink, ground);
                    assert!(
                        contrast >= READABLE,
                        "{which}, {row:?}: {what} is {ink:?} on {ground:?}, at {contrast:.2}"
                    );
                }
            }
            // The look's own inks are not made for these two fills, which is why a row has
            // inks of its own.
            let under_pointer = Row::UnderPointer.ground_in(&look);
            assert!(
                config::contrast(look.weak_text_color(), under_pointer) < READABLE,
                "{which}: an aside is read on the row under the pointer as it is"
            );
            let plain = Row::Plain.ink_in(&look, failure);
            for row in [Row::UnderPointer, Row::Selected] {
                assert!(
                    config::contrast(plain, row.ground_in(&look)) < READABLE,
                    "{which}, {row:?}: the failure ink of a plain row is read here as it is"
                );
            }
            // on a plain row an ink is what it was: the look's own are read there
            assert_eq!(
                Row::Plain.ink_in(&look, look.text_color()),
                look.text_color()
            );
            assert_eq!(
                Row::Plain.ink_in(&look, look.weak_text_color()),
                look.weak_text_color()
            );
        }
        assert_eq!(Row::of(true, true), Row::Selected);
        assert_eq!(Row::of(true, false), Row::Selected);
        assert_eq!(Row::of(false, true), Row::UnderPointer);
        assert_eq!(Row::of(false, false), Row::Plain);
    }

    /// A settings file can set a ground to any color. The words on it are then in inks that
    /// are read on that color, and not only in those of the look it is nearest to.
    #[test]
    fn a_ground_of_any_color_gets_inks_that_are_read_on_it() {
        for [red, green, blue] in [
            [0xf5, 0xe1, 0x9c],
            [0x80, 0x80, 0x80],
            [0xcc, 0x33, 0x33],
            [0x30, 0x30, 0x30],
            [0x77, 0x77, 0x77],
            [0x00, 0x00, 0x00],
            [0xff, 0xff, 0xff],
            [0x00, 0x72, 0xb2],
        ] {
            let ground = Color32::from_rgb(red, green, blue);
            let look = made_for(ground);
            // on the ground itself, and on the lighter row of a striped table on it
            for under in [ground, Row::Plain.ground_in(&look)] {
                for (ink, what) in [
                    (look.text_color(), "words"),
                    (look.weak_text_color(), "an aside"),
                    (look.hyperlink_color, "a link"),
                ] {
                    let contrast = config::contrast(ink, under);
                    assert!(
                        contrast >= READABLE,
                        "{what} on {under:?} is {ink:?}, at {contrast:.2}"
                    );
                }
            }
            assert_eq!(look.panel_fill, ground);
        }
        // the inks of the two looks are not read on every such ground as they are
        let mid = Color32::from_gray(0x80);
        assert!(config::contrast(light().text_color(), mid) < READABLE);
        let red = Color32::from_rgb(0xcc, 0x33, 0x33);
        assert!(config::contrast(dark().text_color(), red) < READABLE);
        // and on a ground that they are read on, they are as the look has them
        let pale = made_for(Color32::from_rgb(0xf5, 0xe1, 0x9c));
        assert_eq!(pale.text_color(), colors::TEXT_ON_LIGHT);
        assert_eq!(pale.weak_text_color(), colors::WEAK_ON_LIGHT);
    }

    #[test]
    fn a_ground_the_window_chose_gets_the_inks_of_the_look_it_is_like() {
        let ctx = egui::Context::default();
        install(&ctx);
        let mut inks = Vec::new();
        for theme in [egui::Theme::Dark, egui::Theme::Light] {
            ctx.set_theme(theme);
            let mut drawn = ctx.run_ui(egui::RawInput::default(), |ui| {
                let own = ui.visuals().text_color();
                ui.scope(|ui| {
                    on(ui, Color32::from_rgb(0xf5, 0xe1, 0x9c));
                    inks.push((
                        theme,
                        own,
                        ui.visuals().text_color(),
                        ui.visuals().dark_mode,
                    ));
                });
                ui.scope(|ui| {
                    on(ui, Color32::from_gray(0x20));
                    assert!(ui.visuals().dark_mode);
                });
            });
            drawn.textures_delta.clear();
        }
        assert_eq!(
            inks,
            [
                (
                    egui::Theme::Dark,
                    colors::TEXT_ON_DARK,
                    colors::TEXT_ON_LIGHT,
                    false
                ),
                (
                    egui::Theme::Light,
                    colors::TEXT_ON_LIGHT,
                    colors::TEXT_ON_LIGHT,
                    false
                ),
            ]
        );
    }
}
