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

/// A stretch of a bar in which the command was not at work: `color`, the bar's own, as it
/// shows through `ground`, the pale ground of a bar. The stretch is plainly part of the bar,
/// and plainly not one in which the command was at work. A wait for a slot on the build
/// machine is drawn so, and so is a run that buck2 killed and discarded, with a hatch
/// over it.
pub fn not_at_work(color: Color32, ground: Color32) -> Color32 {
    ground.lerp_to_gamma(color, 0.4)
}

/// `color` for what has a share of a column of pixels of a bar: as faint as `opacity`
/// says, so that what is painted in it is left that share once the rest of the column is
/// painted over it.
pub fn of_a_share(color: Color32, opacity: f32) -> Color32 {
    if opacity < 1.0 {
        color.gamma_multiply(opacity)
    } else {
        color
    }
}

/// What is seen where `color` is painted over `under` as faint as `opacity` says, as
/// [`of_a_share`] makes it: what a column of pixels of a bar ends up as, kind by kind.
pub fn under_a_share(under: Color32, color: Color32, opacity: f32) -> Color32 {
    under.lerp_to_gamma(color, opacity)
}

/// Along the top of the bar of an action whose result came from a cache.
pub fn cache_hit_sheen() -> Color32 {
    Color32::from_white_alpha(160)
}

// ---- stage bars and the critical path ----

/// The edge of a piece of a stage bar.
pub const PIECE_EDGE: Color32 = Color32::from_gray(0x28);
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
/// The mark of time that was not measured, in a legend. Hatching itself is drawn in
/// [`hatch_on`] what is under it.
pub const HATCH: Color32 = Color32::from_gray(0x70);

/// How far the stroke of hatching is from what it is drawn over, as a WCAG contrast ratio,
/// where a grey can be that far: as far as [`HATCH`] is from the built-in ground of a bar.
const HATCH_CONTRAST: f32 = 3.86;
/// The least that hatching on the side of the words is from what it is drawn over, and the
/// least that it is from the words where a grey can be both.
const HATCH_LEAST_CONTRAST: f32 = 3.0;
/// The least that white or black is from a color for the hatching over that color to be on
/// the far side of it from the words.
const HATCH_FAR_SIDE_CONTRAST: f32 = 2.5;
/// The grey nearest to black that is [`HATCH_LEAST_CONTRAST`] from it: from black words.
const HATCH_FROM_BLACK_WORDS: u8 = 0x5a;
/// The grey nearest to white that is [`HATCH_LEAST_CONTRAST`] from it: from white words.
const HATCH_FROM_WHITE_WORDS: u8 = 0x94;

/// The stroke of hatching that is drawn over `fill`: a grey that is easy to tell on it, so
/// that hatching shows on a dark color as it does on a light one.
///
/// Words are written over hatching: the name of an action on its bar, the name of a state
/// in a chronology. They are black on a color that black is read on more easily, and white
/// on any other, and the grey is chosen for them to be read through the hatching:
///
/// - Where white or black on the far side of `fill` from the words is
///   [`HATCH_FAR_SIDE_CONTRAST`] from `fill`, the grey is on that side: light lines under
///   black words. It is [`HATCH_CONTRAST`] from `fill`, or white or black where no grey is.
/// - Over any other color the grey is on the side of the words. It is [`HATCH_CONTRAST`]
///   from `fill`, or nearer to `fill` than that for it to be [`HATCH_LEAST_CONTRAST`] from
///   the words, and never nearer to `fill` than [`HATCH_LEAST_CONTRAST`].
pub fn hatch_on(fill: Color32) -> Color32 {
    use crate::config::contrast;
    let level_of = |luminance: f32| {
        let luminance = luminance.clamp(0.0, 1.0);
        let level = if luminance <= 0.003_130_8 {
            12.92 * luminance
        } else {
            1.055 * luminance.powf(1.0 / 2.4) - 0.055
        };
        (level * 255.0).round() as u8
    };
    let ground = crate::config::luminance(fill) + 0.05;
    // the greys that are `ratio` from the fill, on its lighter side and on its darker one
    let lighter = |ratio: f32| level_of(ratio * ground - 0.05);
    let darker = |ratio: f32| level_of(ground / ratio - 0.05);
    let far_enough = |level: u8| contrast(Color32::from_gray(level), fill) >= HATCH_LEAST_CONTRAST;

    let level = if crate::config::black_or_white_on(fill) == Color32::BLACK {
        if contrast(Color32::WHITE, fill) >= HATCH_FAR_SIDE_CONTRAST {
            lighter(HATCH_CONTRAST)
        } else {
            // the grey nearest to the fill that is far enough from it
            let mut nearest = darker(HATCH_LEAST_CONTRAST);
            while nearest > 0 && !far_enough(nearest) {
                nearest -= 1;
            }
            darker(HATCH_CONTRAST)
                .max(HATCH_FROM_BLACK_WORDS)
                .min(nearest)
        }
    } else if contrast(Color32::BLACK, fill) >= HATCH_FAR_SIDE_CONTRAST {
        darker(HATCH_CONTRAST)
    } else {
        let mut nearest = lighter(HATCH_LEAST_CONTRAST);
        while nearest < u8::MAX && !far_enough(nearest) {
            nearest += 1;
        }
        lighter(HATCH_CONTRAST)
            .min(HATCH_FROM_WHITE_WORDS)
            .max(nearest)
    };
    Color32::from_gray(level)
}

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
    ground + added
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
    use crate::config;
    use crate::gui::scanned;

    /// Every color that hatching is drawn over, in the two schemes: the color of a bar (a
    /// class's, or that of a failure), the pale tint of a run that was discarded, which is
    /// also the tint of a wait for a local slot, a stage's color (a hold's, execution's
    /// green and that of a wait for a local slot among them), the ground of a bar and the
    /// color of what was not measured.
    fn hatched_fills() -> Vec<(&'static str, Color32)> {
        let schemes = [
            ("default", config::Palette::builtin()),
            (
                "color-vision-deficiency",
                config::Palette::color_vision_deficiency(),
            ),
        ];
        let mut fills = Vec::new();
        for (scheme, palette) in schemes {
            let ground = rgb(palette.ui[config::UI_STAGE_TAIL]);
            let bars: Vec<Color32> = palette
                .class
                .into_iter()
                .chain([palette.ui[config::UI_FAILURE]])
                .map(rgb)
                .collect();
            let execution = palette.ui[config::UI_EXECUTION_TOTAL];
            let stages = palette.stage.map(|stage| rgb(stage.unwrap_or(execution)));
            let of_scheme = bars
                .iter()
                .copied()
                .chain(bars.iter().map(|bar| not_at_work(*bar, ground)))
                .chain(stages)
                .chain([ground, rgb(palette.ui[config::UI_UNMEASURED])]);
            fills.extend(of_scheme.map(|fill| (scheme, fill)));
        }
        fills
    }

    /// Whether `stroke` is on the side of `fill` that the words over `fill` are on: darker
    /// than `fill` under black words, lighter under white ones.
    fn on_the_side_of_the_words(stroke: Color32, fill: Color32) -> bool {
        let lighter = config::luminance(stroke) > config::luminance(fill);
        lighter == (config::black_or_white_on(fill) == Color32::WHITE)
    }

    /// Whether some grey is 3:1 or more from `fill` and from the words over it.
    fn a_grey_is_far_from_both(fill: Color32) -> bool {
        let words = config::black_or_white_on(fill);
        (0..=u8::MAX)
            .map(Color32::from_gray)
            .any(|grey| config::contrast(grey, fill) >= 3.0 && config::contrast(grey, words) >= 3.0)
    }

    /// What a stroke over `fill` is held to, whatever `fill` is. It is 2.5:1 from `fill` or
    /// more, and 3:1 or more where it is on the side of the words. The words are 2.75:1
    /// from it or more.
    #[track_caller]
    fn told_and_read(of: &str, fill: Color32) {
        let stroke = hatch_on(fill);
        let from_fill = config::contrast(stroke, fill);
        let least = if on_the_side_of_the_words(stroke, fill) {
            3.0
        } else {
            2.5
        };
        assert!(
            from_fill >= least,
            "{of}: hatching in {stroke:?} over {fill:?} is only {from_fill:.2}:1 from it"
        );
        let from_words = config::contrast(stroke, config::black_or_white_on(fill));
        assert!(
            from_words >= 2.75,
            "{of}: the words over {fill:?} are only {from_words:.2}:1 from hatching in {stroke:?}"
        );
    }

    /// Hatching is easy to tell on each color that it is drawn over, in both schemes, and on
    /// any color that a settings file can give a bar or a stage.
    #[test]
    fn hatching_is_easy_to_tell_on_every_color_that_it_is_drawn_over() {
        for (scheme, fill) in hatched_fills() {
            told_and_read(scheme, fill);
        }
        // Among them are the colors of what a command itself did and of a wait for a local
        // slot: the bar of the class `command` and its pale tint, and the stage of the wait,
        // which a wait that was cancelled is hatched over in a chronology.
        let fills = hatched_fills();
        let held = |scheme: &str, fill: Color32| fills.contains(&(scheme, fill));
        let wait = crate::detail::STAGES
            .iter()
            .position(|stage| stage.key == "local_queue_us")
            .expect("the wait for a local slot is a stage");
        for (scheme, palette) in [
            ("default", config::Palette::builtin()),
            (
                "color-vision-deficiency",
                config::Palette::color_vision_deficiency(),
            ),
        ] {
            let command = rgb(palette.class[usize::from(crate::types::CLASS_COMMAND)]);
            let ground = rgb(palette.ui[config::UI_STAGE_TAIL]);
            assert!(held(scheme, command), "{scheme}");
            assert!(held(scheme, not_at_work(command, ground)), "{scheme}");
            let waited = palette.stage[wait].expect("the wait has a color of its own");
            assert!(held(scheme, rgb(waited)), "{scheme}");
        }
        for red in (0..=255u8).step_by(15) {
            for green in (0..=255u8).step_by(15) {
                for blue in (0..=255u8).step_by(15) {
                    told_and_read("any color", Color32::from_rgb(red, green, blue));
                }
            }
        }
        // On the ground of a bar it is the grey of its mark in a legend.
        let builtin = config::Palette::builtin();
        assert_eq!(hatch_on(rgb(builtin.ui[config::UI_STAGE_TAIL])), HATCH);
    }

    /// The name of an action is written on its bar in black or in white, over the hatching
    /// of the bar, and is read through it. Wherever a grey is 3:1 from the color under the
    /// hatching and from the words too, the hatching is such a grey; over the colors of the
    /// two schemes the words are 2.8:1 from it at the least.
    #[test]
    fn hatching_leaves_the_words_over_it_to_be_read() {
        let mut fills = hatched_fills();
        // and any color: the greys, and a few of each hue
        fills.extend((0..=u8::MAX).map(|level| ("a grey", Color32::from_gray(level))));
        for red in (0..=255u8).step_by(51) {
            for green in (0..=255u8).step_by(51) {
                for blue in (0..=255u8).step_by(51) {
                    fills.push(("any color", Color32::from_rgb(red, green, blue)));
                }
            }
        }
        for (of, fill) in fills {
            let stroke = hatch_on(fill);
            let words = config::black_or_white_on(fill);
            let (from_fill, from_words) = (
                config::contrast(stroke, fill),
                config::contrast(stroke, words),
            );
            if of != "a grey" && of != "any color" {
                assert!(
                    from_words >= 2.8,
                    "{of}: the words over {fill:?} are only {from_words:.2}:1 from {stroke:?}"
                );
            }
            if a_grey_is_far_from_both(fill) {
                assert!(
                    from_fill >= 3.0 && from_words >= 3.0,
                    "{of}: hatching in {stroke:?} over {fill:?} is {from_fill:.2}:1 from it and \
                     {from_words:.2}:1 from the words, and a grey can be 3:1 from both"
                );
            }
        }

        let lighter = |a: Color32, b: Color32| config::luminance(a) > config::luminance(b);
        let from = config::contrast;
        let builtin = config::Palette::builtin();
        // On the far side from the words: light lines under the black words on the blue of a
        // compiler's bar and on execution's green.
        for fill in [builtin.class[0], builtin.ui[config::UI_EXECUTION_TOTAL]].map(rgb) {
            assert_eq!(config::black_or_white_on(fill), Color32::BLACK);
            assert!(lighter(hatch_on(fill), fill), "{fill:?}");
            assert!(from(hatch_on(fill), Color32::BLACK) > 15.0);
        }
        // On the far side too where white is 2.5:1 from the color and not 3:1: white lines
        // on the green of the bar of a binary, not dark ones that the black words are lost in.
        let green = rgb(builtin.class[2]);
        assert!((2.5..3.0).contains(&from(Color32::WHITE, green)));
        assert_eq!(hatch_on(green), Color32::WHITE);
        // On the side of the words, where white is too near the color: the pale tint of a
        // test's discarded run has dark lines that are 3:1 from the black words and from it.
        let test = usize::from(crate::types::CLASS_TEST);
        let ground = rgb(builtin.ui[config::UI_STAGE_TAIL]);
        let tint = not_at_work(rgb(builtin.class[test]), ground);
        let lines = hatch_on(tint);
        assert!(on_the_side_of_the_words(lines, tint));
        assert!(from(lines, Color32::BLACK) >= 3.0 && from(lines, tint) >= 3.0);
        assert!(
            from(lines, tint) < 3.8,
            "the lines are nearer the tint for the words"
        );

        // The second scheme. Dark lines under the white words on its blue.
        let second = config::Palette::color_vision_deficiency();
        let blue = rgb(second.class[0]);
        assert_eq!(config::black_or_white_on(blue), Color32::WHITE);
        assert!(lighter(blue, hatch_on(blue)));
        assert!(from(hatch_on(blue), Color32::WHITE) > 15.0);
        // Its bar of a test is a dark grey with white words, and black is too near it: light
        // lines, 3:1 from the grey and from the words.
        let dark_grey = rgb(second.class[test]);
        let lines = hatch_on(dark_grey);
        assert_eq!(config::black_or_white_on(dark_grey), Color32::WHITE);
        assert!(on_the_side_of_the_words(lines, dark_grey));
        assert!(from(lines, Color32::WHITE) >= 3.0 && from(lines, dark_grey) >= 3.0);
        // The tint of that bar's discarded run is a color that no grey is 3:1 from with the
        // words too: the lines keep 3:1 from the tint, and the words are 2.8:1 from them.
        let tint = not_at_work(dark_grey, rgb(second.ui[config::UI_STAGE_TAIL]));
        let lines = hatch_on(tint);
        assert!(!a_grey_is_far_from_both(tint));
        assert!(from(lines, tint) >= 3.0);
        assert!((2.8..3.0).contains(&from(lines, Color32::BLACK)));
    }

    /// The two greys that hatching is kept away from the words by are the nearest to black
    /// and to white that are 3:1 from them.
    #[test]
    fn the_greys_nearest_to_the_words_are_three_to_one_from_them() {
        let from_black = |level: u8| config::contrast(Color32::from_gray(level), Color32::BLACK);
        assert!(from_black(HATCH_FROM_BLACK_WORDS) >= HATCH_LEAST_CONTRAST);
        assert!(from_black(HATCH_FROM_BLACK_WORDS - 1) < HATCH_LEAST_CONTRAST);
        let from_white = |level: u8| config::contrast(Color32::from_gray(level), Color32::WHITE);
        assert!(from_white(HATCH_FROM_WHITE_WORDS) >= HATCH_LEAST_CONTRAST);
        assert!(from_white(HATCH_FROM_WHITE_WORDS + 1) < HATCH_LEAST_CONTRAST);
    }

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
