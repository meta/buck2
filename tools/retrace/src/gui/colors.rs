/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! The colors that the window's code fixes.
//!
//! A color is written out once, where it is named. One that stands for something a build
//! has is beside that thing: an action class in `analyses`, a stage in `detail`, a phase of
//! an upload in `upload`. One of the window's own that a settings file can change is in
//! [`crate::config::UI_COLORS`]. Every other is here: the timeline's ground, lines and inks,
//! and what is drawn on a bar.
//!
//! The rest of the window's code names a color and never writes one out. A test in this
//! module holds it to that, so that the look of the window is changed in one place.

use eframe::egui::Color32;

// ---- the timeline ----

/// The ground the timeline is drawn on.
pub const PLOT: Color32 = Color32::from_rgb(0xf2, 0xf1, 0xef);
/// The ground of the ruler above it.
pub const RULER: Color32 = Color32::from_rgb(0xe4, 0xe2, 0xdf);
/// The line down the timeline at each time the ruler names.
pub const RULER_LINE: Color32 = Color32::from_gray(0xd8);
/// The times on the ruler, and what the overview says of how much it shows.
pub const RULER_INK: Color32 = Color32::from_gray(0x50);
/// The ground of the overview, and of the strip of actions in flight.
pub const INSET: Color32 = Color32::from_rgb(0xea, 0xe8, 0xe5);
/// How many actions were in flight, in that strip.
pub const IN_FLIGHT: Color32 = Color32::from_rgb(0x7a, 0x9c, 0xc4);
/// A caption on those grounds: what the overview is, what the strip counts, what the gutter
/// numbers.
pub const CAPTION: Color32 = Color32::from_gray(0x30);
/// Around the stretch of the overview that the timeline shows.
pub const IN_VIEW: Color32 = Color32::from_rgb(0xe8, 0x3e, 0x8e);
/// The line between the gutter and the timeline.
pub const GUTTER_EDGE: Color32 = Color32::from_gray(0xc8);
/// The line across the timeline where a group of lanes begins.
pub const GROUP_LINE: Color32 = Color32::from_gray(0xcc);
/// The name of a group of lanes, in the gutter.
pub const GROUP_NAME: Color32 = Color32::from_gray(0x38);
/// The number of a lane, in the gutter.
pub const LANE_NUMBER: Color32 = Color32::from_gray(0x58);
/// The line under the ruler and the strip, which stay put while the lanes scroll.
pub const HEAD_LINE: Color32 = Color32::from_gray(0xc4);
/// The track of a scroll bar of the timeline.
pub const SCROLL_TRACK: Color32 = Color32::from_gray(0xe0);
/// The thumb of one.
pub const SCROLL_THUMB: Color32 = Color32::from_gray(0xa8);
/// What an image is drawn with to keep its own colors: white takes nothing from them.
pub const NO_TINT: Color32 = Color32::WHITE;

/// Over the stretches of the overview that the timeline does not show.
pub fn veil() -> Color32 {
    Color32::from_rgba_unmultiplied(0xf6, 0xf5, 0xf3, 0x90)
}

// ---- the inks of the window's two looks: see `looks` ----

/// What the dark look writes in. egui's own is at 3:1 on the ground of a piece of code.
pub const TEXT_ON_DARK: Color32 = Color32::from_gray(190);
/// What the dark look writes its asides and its hints in. egui's own is at 2.7:1.
pub const WEAK_ON_DARK: Color32 = Color32::from_gray(145);
/// What the light look writes in: darker than egui's own, so that an aside is told from it.
pub const TEXT_ON_LIGHT: Color32 = Color32::from_gray(40);
/// What the light look writes its asides and its hints in. egui's own is at 2.9:1.
pub const WEAK_ON_LIGHT: Color32 = Color32::from_gray(100);
/// What the dark look fills behind what is selected. Ordinary words are at 4:1 on egui's
/// own, which is lighter.
pub const SELECTED_ON_DARK: Color32 = Color32::from_rgb(0, 82, 115);
/// What the light look writes its links in. egui's own is at 2.8:1.
pub const LINK_ON_LIGHT: Color32 = Color32::from_rgb(0x00, 0x66, 0xcc);

// ---- on a bar of the timeline ----

/// The ink of an action's name on its bar. Black, with white in its place where white is
/// read more easily: one of the two is at 4.58:1 or more on any color.
pub const BAR_NAME: Color32 = Color32::BLACK;
/// The ink that takes its place over a stretch of a bar color it is hard to read on.
pub const BAR_NAME_LIGHT: Color32 = Color32::WHITE;

/// The bar of an action that the search leaves out: `color`, all but seen through.
pub fn left_out(color: Color32) -> Color32 {
    color.gamma_multiply(0.22)
}

/// Over the whole of the selected action's bar: `flash`, the color that marks it, as a tint.
pub fn selected_tint(flash: Color32) -> Color32 {
    flash.gamma_multiply(0.15)
}

/// The stretch of the build timeline from the first action's start to the last one's end:
/// `color`, half seen through.
pub fn envelope(color: Color32) -> Color32 {
    color.gamma_multiply(0.5)
}

/// Along the top of the bar of an action whose result came from a cache.
pub fn cache_hit_sheen() -> Color32 {
    Color32::from_white_alpha(160)
}

// ---- stage bars and the critical path ----

/// The edge of a piece of a stage bar.
pub const PIECE_EDGE: Color32 = Color32::from_gray(0x28);
/// The ink of a name on a piece.
pub const PIECE_NAME: Color32 = Color32::BLACK;
/// The ink that takes its place on a piece it is hard to read on.
pub const PIECE_NAME_LIGHT: Color32 = Color32::WHITE;
/// The edge of a step in the strip of the critical path's steps.
pub const STEP_EDGE: Color32 = Color32::from_gray(0x10);
/// A step whose duration came from a what-if rather than a measurement.
pub const SIMULATED: Color32 = Color32::from_rgb(0x9c, 0xb8, 0xdc);
/// The ground of the line that says a simulation is on screen.
pub const SIMULATION_GROUND: Color32 = Color32::from_rgb(0xdc, 0xe8, 0xf8);
/// The mark of the time that no stage accounts for, in the critical path's legend.
pub const UNACCOUNTED_MARK: Color32 = Color32::from_gray(0xa0);
/// The mark of a line that is no stage's, among the stages of an action.
pub const REMAINDER_MARK: Color32 = Color32::from_gray(0x9a);
/// The hatching over time that was not measured, and its mark in a legend.
pub const HATCH: Color32 = Color32::from_gray(0x70);
/// The mark of a stage that has no color of its own, in the glossary: the stage is drawn in
/// the color of its action's class.
pub const CLASS_COLORED_MARK: Color32 = Color32::from_gray(0x60);

/// `color` dimmed: the part of a stage's piece that went to waiting for a permit. It is
/// dimmed enough to read as the dead part of the stage in color and in grayscale alike.
pub fn darkened(color: Color32) -> Color32 {
    Color32::from_rgb(
        (color.r() as f32 * 0.70) as u8,
        (color.g() as f32 * 0.70) as u8,
        (color.b() as f32 * 0.70) as u8,
    )
}

/// `ground` with the faint light of `added` over it, as egui lays the lighter rows of a
/// striped table over its ground.
pub fn lit(ground: Color32, added: Color32) -> Color32 {
    Color32::from_rgb(
        ground.r().saturating_add(added.r()),
        ground.g().saturating_add(added.g()),
        ground.b().saturating_add(added.b()),
    )
}

/// The color that is `part` of the way from `from` to `to`: `from` at 0, `to` at 1.
pub fn between(from: Color32, to: Color32, part: f32) -> Color32 {
    let mixed = |from: u8, to: u8| {
        let (from, to) = (f32::from(from), f32::from(to));
        (from + (to - from) * part).round() as u8
    };
    Color32::from_rgb(
        mixed(from.r(), to.r()),
        mixed(from.g(), to.g()),
        mixed(from.b(), to.b()),
    )
}

// ---- over the window ----

/// A message that goes away by itself: its ground and its ink, `shown` of the way from gone,
/// at 0, to all there, at 1.
pub fn toast(shown: f32) -> (Color32, Color32) {
    (
        Color32::from_black_alpha((200.0 * shown) as u8),
        Color32::from_white_alpha((235.0 * shown) as u8),
    )
}

/// A note that a program left in a window that it drives: the ground of its words, and the
/// frame around what it is about. Not the color of the strip across such a window's top,
/// which is the window's own to speak in.
pub const NOTE: Color32 = Color32::from_rgb(0x1f, 0x5f, 0xbf);

/// A color that is kept as three bytes beside what it stands for.
pub fn rgb([red, green, blue]: [u8; 3]) -> Color32 {
    Color32::from_rgb(red, green, blue)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gui::scanned;

    /// What may follow `Color32::` anywhere in the window: no color at all, and what a text
    /// is laid out in before each stretch of it is given its ink.
    const NOT_A_COLOR: [&str; 2] = ["TRANSPARENT", "PLACEHOLDER"];

    /// The other ways to write a color out, or to work one out in place from another: by a
    /// second name for the type, by its makers without the type's name, by another type of
    /// color, and by dimming.
    const ALSO_WRITES_A_COLOR: [&str; 17] = [
        "Color32 as ",
        "from_rgb(",
        "from_rgb_additive(",
        "from_rgba",
        "from_gray(",
        "from_black_alpha(",
        "from_white_alpha(",
        "from_additive_luminance(",
        "hex_color!",
        "Rgba::",
        "Hsva::",
        "HsvaGamma::",
        "gamma_multiply(",
        "gamma_multiply_u8(",
        "linear_multiply(",
        "lerp_to_gamma(",
        ".blend(",
    ];

    /// What a line of the window's code writes a color out with, if it does.
    fn writes_a_color_out(line: &str) -> Option<&'static str> {
        for (at, constructor) in line.match_indices("Color32::") {
            let named: String = line[at + constructor.len()..]
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            if !NOT_A_COLOR.contains(&named.as_str()) {
                return Some("Color32::");
            }
        }
        if let Some(also) = ALSO_WRITES_A_COLOR
            .into_iter()
            .find(|also| line.contains(also))
        {
            return Some(also);
        }
        // three bytes written out for `rgb`, which is for bytes that are kept by a name
        line.match_indices("rgb([")
            .any(|(at, open)| {
                line[at + open.len()..]
                    .trim_start()
                    .starts_with(|c: char| c.is_ascii_digit())
            })
            .then_some("rgb([")
    }

    #[test]
    fn the_window_names_its_colors_and_writes_none_out() {
        let mut written_out = Vec::new();
        for (file, source) in scanned::WINDOW {
            if *file == "gui/colors.rs" {
                continue;
            }
            for line in scanned::code(source) {
                if let Some(with) = writes_a_color_out(line) {
                    written_out.push(format!("{file}: `{with}` in: {}", line.trim()));
                }
            }
        }
        assert!(
            written_out.is_empty(),
            "The window's code writes a color out here, or works one out in place. A color is \
             named once and used by its name: one that a settings file can change in \
             `config::UI_COLORS`, any other in `gui/colors.rs`, each with what it is for.\n{}",
            written_out.join("\n")
        );
    }

    /// The scan that holds the window's code to that sees each way to write a color out.
    #[test]
    fn every_way_to_write_a_color_out_is_seen() {
        for line in [
            "let ink = egui::Color32::from_rgb(1, 2, 3);",
            "let ink = Color32::BLACK;",
            "use eframe::egui::Color32 as Ink;",
            "let ink = Ink::from_rgb(1, 2, 3);",
            "let ink = Ink::from_gray(40);",
            "let ink = Ink::from_rgba_unmultiplied(1, 2, 3, 4);",
            "let veil = Ink::from_black_alpha(90);",
            "let sheen = Ink::from_white_alpha(90);",
            "let ink = egui::hex_color!(\"#102030\");",
            "let ink: Ink = egui::Rgba::from_rgb(0.1, 0.2, 0.3).into();",
            "let ink: Ink = egui::ecolor::Hsva::new(0.1, 0.2, 0.3, 1.0).into();",
            "let ink = colors::rgb([0x12, 0x34, 0x56]);",
            "let ink = colors::rgb([ 18, 52, 86]);",
            "let dim = config::class_color(0).gamma_multiply(0.5);",
            "let dim = config::class_color(0).linear_multiply(0.5);",
            "let mixed = one.lerp_to_gamma(other, 0.5);",
        ] {
            assert!(
                writes_a_color_out(line).is_some(),
                "this writes a color out, and the scan does not see it: {line}"
            );
        }
        // what names a color, and what only looks like one of the ways
        for line in [
            "let ink = colors::CAPTION;",
            "let ink = colors::rgb([red, green, blue]);",
            "let ink = colors::rgb(entry.rgb);",
            "let none = egui::Color32::TRANSPARENT;",
            "let laid_out = egui::Color32::PLACEHOLDER;",
            "painter.multiply_opacity(visuals.disabled_alpha());",
            "let ink = config::ui_color(config::UI_FAILURE);",
            "let dim = colors::left_out(color);",
        ] {
            assert_eq!(writes_a_color_out(line), None, "{line}");
        }
    }

    #[test]
    fn a_darkened_color_keeps_seven_tenths_of_each_part() {
        assert_eq!(
            darkened(Color32::from_rgb(200, 100, 10)),
            Color32::from_rgb(140, 70, 7)
        );
        assert_eq!(darkened(Color32::BLACK), Color32::BLACK);
    }

    #[test]
    fn a_toast_fades_its_ground_and_its_ink_together() {
        let (ground, ink) = toast(1.0);
        assert_eq!(ground, Color32::from_black_alpha(200));
        assert_eq!(ink, Color32::from_white_alpha(235));
        let (ground, ink) = toast(0.5);
        assert_eq!(ground, Color32::from_black_alpha(100));
        assert_eq!(ink, Color32::from_white_alpha(117));
        assert_eq!(toast(0.0), (Color32::TRANSPARENT, Color32::TRANSPARENT));
    }

    #[test]
    fn three_bytes_are_a_color_with_nothing_seen_through() {
        assert_eq!(rgb([0x12, 0x34, 0x56]), Color32::from_rgb(0x12, 0x34, 0x56));
        assert_eq!(rgb([0, 0, 0]).a(), 255);
    }
}
