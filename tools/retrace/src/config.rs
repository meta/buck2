/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! User settings read from a TOML file at startup: the palette, the
//! handful of view defaults that are a matter of taste rather than of
//! what the trace says, and where links out of the window go.
//!
//! ```toml
//! [colors]
//! # the palette for colour vision deficiency
//! scheme = "color-vision-deficiency"
//! [appearance]
//! row_height = 12.0
//! [cache]
//! # the most the local cache may hold, in GiB; 0 is no limit
//! max_gb = 20
//! [commands]
//! # the most commands the list asks a record of commands for
//! max_listed = 1000
//! [links]
//! # `{id}` is the build ID; "" turns the link off.
//! build = "https://example.com/builds/{id}"
//! ```
//!
//! Three rules hold this together.
//!
//! **Colours are keyed by name, never by position.** A stage's colour is
//! configured under its `STAGE_ORDER` key and a class's under its
//! `CLASS_NAMES` name, so inserting a stage cannot silently repaint the
//! ones after it — the failure mode a positional list would have.
//!
//! **The configurable key set is derived, not restated.** `[colors.stage]`
//! accepts exactly the keys in [`crate::detail::STAGE_ORDER`] and
//! `[colors.ui]` exactly those in [`UI_COLORS`], so adding a stage or a
//! window colour makes it configurable with no edit here.
//!
//! **A name that retrace does not know costs only itself.** Every retrace on a machine reads
//! the one file, a newer one beside an older one, so a section or a key that this one does not
//! know is left out with a warning that names it, and the rest of the file is used. A mistyped
//! name is told the same way.
//!
//! **Settings are process-wide.** A binary's startup calls
//! [`install_from_disk`], and the Preferences window calls [`replace`] when
//! the person saves; nothing else reads the user's home directory or
//! changes the settings in use. Tests therefore see [`Settings::builtin`],
//! which is what keeps the snapshot suite from rendering a developer's
//! personal palette.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::RwLock;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use serde::Deserialize;

use crate::detail::STAGE_EXEC_IDX;
use crate::detail::STAGE_N;
use crate::detail::STAGE_ORDER;
use crate::detail::STAGES;
use crate::types::CLASS_NAMES;

/// Number of action classes, from the class-name table.
pub const CLASS_N: usize = CLASS_NAMES.len();

/// Every window colour that is neither a class nor a stage, with its
/// built-in value. One row here is the whole cost of making a new colour
/// configurable.
pub const UI_COLORS: &[(&str, [u8; 3])] = &[
    ("critical_path", [0xd0, 0x30, 0x30]),
    ("cache_outline", [0x1a, 0x7f, 0x37]),
    ("ancestry", [0x00, 0x9a, 0x9a]),
    ("failure", [0xe1, 0x57, 0x59]),
    ("unmeasured", [0xc4, 0xc4, 0xc4]),
    ("stage_tail", [0xe3, 0xe3, 0xe3]),
    ("gutter", [0xe9, 0xe7, 0xe4]),
    ("flash", [0xff, 0x20, 0x79]),
    ("focus", [0x10, 0x50, 0xd0]),
    ("caution", [0xd0, 0x8a, 0x1e]),
    ("success", [0x1a, 0x7f, 0x37]),
    ("execution_total", [0x2e, 0x8b, 0x57]),
    ("neutral_fill", [0xe0, 0xe0, 0xe0]),
    ("caution_fill", [0xf5, 0xe1, 0x9c]),
    ("failure_fill", [0xf0, 0xc0, 0xc0]),
    ("success_fill", [0xd2, 0xe8, 0xd2]),
];

/// Number of entries in [`UI_COLORS`].
pub const UI_N: usize = UI_COLORS.len();

/// Indices into [`UI_COLORS`]. A unit test pins each one to its key, so a
/// reordering of the table cannot quietly swap two colours.
pub const UI_CRITICAL_PATH: usize = 0;
pub const UI_CACHE_OUTLINE: usize = 1;
pub const UI_ANCESTRY: usize = 2;
pub const UI_FAILURE: usize = 3;
pub const UI_UNMEASURED: usize = 4;
pub const UI_STAGE_TAIL: usize = 5;
pub const UI_GUTTER: usize = 6;
pub const UI_FLASH: usize = 7;
pub const UI_FOCUS: usize = 8;
/// Evidence limits and other non-failure warnings in analysis panels.
pub const UI_CAUTION: usize = 9;
/// A command that ended well, in a list that says how each of its commands ended.
pub const UI_SUCCESS: usize = 10;
/// Execution in every stage bar and its legend, whatever the action's class, unless the palette
/// gives the stage `execute_us` a colour of its own.
pub const UI_EXECUTION_TOTAL: usize = 11;
/// The ground of a chip on the bar that reports no trouble. The words on a chip are black or
/// white, whichever is read more easily on its ground.
pub const UI_NEUTRAL_FILL: usize = 12;
/// The ground of a chip that warns of something, and of the strip of warnings across the
/// window.
pub const UI_CAUTION_FILL: usize = 13;
/// The ground of a chip that reports a failure.
pub const UI_FAILURE_FILL: usize = 14;
/// The ground of a chip that reports that all is well.
pub const UI_SUCCESS_FILL: usize = 15;

/// The built-in timeline palette, indexed by `Act::color`
/// (`parse::kind_of`), parallel to [`CLASS_NAMES`].
pub const CLASS_COLORS: [[u8; 3]; CLASS_N] = [
    [0x5b, 0x7d, 0xa8],
    [0xb0, 0x7a, 0xa5],
    [0x6f, 0xa8, 0x5b],
    [0xd9, 0xb8, 0x4a],
    [0xa8, 0x8a, 0x6f],
    [0xb8, 0xb2, 0xaa],
    [0x8a, 0xd0, 0xe6],
    [0x8f, 0x6b, 0xd1],
    // darker than every other class, and no stage's colour
    [0x39, 0x42, 0x4f],
];

// ------------------------------------------------------------- settings

/// The resolved palette: built-in values with any configured overrides
/// already applied, so no consumer has to know a config file exists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Palette {
    pub class: [[u8; 3]; CLASS_N],
    /// `None` is a stage with no colour of its own, drawn in `execution_total`: `execute_us`,
    /// in the built-in palette.
    pub stage: [Option<[u8; 3]>; STAGE_N],
    pub ui: [[u8; 3]; UI_N],
}

impl Palette {
    pub(crate) fn builtin() -> Self {
        let mut ui = [[0u8; 3]; UI_N];
        for (i, (_, c)) in UI_COLORS.iter().enumerate() {
            ui[i] = *c;
        }
        Self {
            class: CLASS_COLORS,
            stage: std::array::from_fn(|i| STAGES[i].color),
            ui,
        }
    }

    /// The built-in palette with the `color-vision-deficiency` scheme's colours over it.
    pub(crate) fn color_vision_deficiency() -> Self {
        let mut palette = Self::builtin();
        for (name, colour) in COLOR_VISION_DEFICIENCY_CLASS {
            if let Some(i) = CLASS_NAMES.iter().position(|n| n == name) {
                palette.class[i] = *colour;
            }
        }
        for (key, colour) in COLOR_VISION_DEFICIENCY_STAGE {
            if let Some(i) = STAGE_ORDER.iter().position(|k| k == key) {
                palette.stage[i] = Some(*colour);
            }
        }
        for (key, colour) in COLOR_VISION_DEFICIENCY_UI {
            if let Some(i) = UI_COLORS.iter().position(|(k, _)| k == key) {
                palette.ui[i] = *colour;
            }
        }
        palette
    }
}

/// The colours of the `color-vision-deficiency` scheme. The hues are those of Okabe and Ito's
/// colour-universal-design set, which stay apart under each of the three common kinds of colour
/// vision deficiency. The greys are far enough apart in lightness to be told from each other
/// and from the hues.
mod hue {
    pub(super) const BLUE: [u8; 3] = [0x00, 0x72, 0xb2];
    pub(super) const SKY_BLUE: [u8; 3] = [0x56, 0xb4, 0xe9];
    pub(super) const BLUISH_GREEN: [u8; 3] = [0x00, 0x9e, 0x73];
    pub(super) const YELLOW: [u8; 3] = [0xf0, 0xe4, 0x42];
    pub(super) const ORANGE: [u8; 3] = [0xe6, 0x9f, 0x00];
    pub(super) const VERMILLION: [u8; 3] = [0xd5, 0x5e, 0x00];
    pub(super) const REDDISH_PURPLE: [u8; 3] = [0xcc, 0x79, 0xa7];
    pub(super) const BROWN: [u8; 3] = [0x8c, 0x4a, 0x00];
    pub(super) const BLACK: [u8; 3] = [0x00, 0x00, 0x00];
    pub(super) const DARK_GREY: [u8; 3] = [0x48, 0x48, 0x48];
    pub(super) const GREY: [u8; 3] = [0x70, 0x70, 0x70];
    pub(super) const LIGHT_GREY: [u8; 3] = [0xc0, 0xc0, 0xc0];
}

/// The `color-vision-deficiency` scheme's colour for each action class, by its
/// [`CLASS_NAMES`] name.
const COLOR_VISION_DEFICIENCY_CLASS: &[(&str, [u8; 3])] = &[
    ("object", hue::BLUE),
    ("library", hue::REDDISH_PURPLE),
    ("binary", hue::BLUISH_GREEN),
    ("generated", hue::YELLOW),
    ("script", hue::ORANGE),
    ("other", hue::LIGHT_GREY),
    ("cache", hue::SKY_BLUE),
    ("test", hue::DARK_GREY),
    // the one of the set that nothing else has: no class, no stage and no failure
    ("command", hue::BLACK),
];

/// The `color-vision-deficiency` scheme's colour for each stage, by its [`STAGE_ORDER`] key.
/// Stages that share a built-in colour share one here too.
///
/// Execution has a colour here, though it has no built-in one: the scheme's `execution_total`.
const COLOR_VISION_DEFICIENCY_STAGE: &[(&str, [u8; 3])] = &[
    ("execute_us", hue::BLUISH_GREEN),
    ("cache_query_us", hue::YELLOW),
    ("cas_artifact_us", hue::YELLOW),
    ("local_cache_check_us", hue::YELLOW),
    ("input_upload_us", hue::REDDISH_PURPLE),
    ("upload_us", hue::REDDISH_PURPLE),
    ("exec_slot_wait_us", hue::DARK_GREY),
    ("queue_us", hue::LIGHT_GREY),
    // a command waits in the remote queue or for a local slot: one grey for a queue
    ("local_queue_us", hue::LIGHT_GREY),
    ("materialize_us", hue::SKY_BLUE),
    ("hashing_us", hue::ORANGE),
    ("prepare_us", hue::ORANGE),
    ("local_finalize_outputs_us", hue::ORANGE),
    ("result_wait_us", hue::VERMILLION),
    // the legacy result stage is in no trace that has a discarded run
    ("discarded_run_us", hue::VERMILLION),
    ("download_us", hue::BLUE),
    ("cache_hit_us", hue::BLUE),
    ("rtt_us", hue::BROWN),
    // The trace of an older retrace has the round trips and no memory hold. A hold is
    // drawn on the bar of its action too, so its colour is the colour of no class.
    ("memory_hold_us", hue::BROWN),
    ("daemon_us", hue::GREY),
];

/// The `color-vision-deficiency` scheme's window colours, by their [`UI_COLORS`] key: the
/// ones that say something by being red or green.
const COLOR_VISION_DEFICIENCY_UI: &[(&str, [u8; 3])] = &[
    ("failure", hue::VERMILLION),
    ("success", hue::BLUISH_GREEN),
    ("execution_total", hue::BLUISH_GREEN),
];

/// A ready-made palette, which `[colors] scheme` names.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Scheme {
    /// The built-in colours.
    #[default]
    Default,
    /// Colours that people who cannot tell certain colours apart can still tell apart.
    ColorVisionDeficiency,
}

/// What a settings file may also call a scheme. Such a name is read as the scheme's own is.
/// It is not what the scheme is written as, and no warning offers it.
const ALSO_NAMED: &[(&str, Scheme)] = &[("colorblind", Scheme::ColorVisionDeficiency)];

impl Scheme {
    pub const ALL: [Self; 2] = [Self::Default, Self::ColorVisionDeficiency];

    /// The scheme's name in the settings file.
    pub fn name(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::ColorVisionDeficiency => "color-vision-deficiency",
        }
    }

    /// The scheme that a settings file calls `name`.
    fn named(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .map(|scheme| (scheme.name(), scheme))
            .chain(ALSO_NAMED.iter().copied())
            .find_map(|(known, scheme)| (known == name).then_some(scheme))
    }

    fn palette(self) -> Palette {
        match self {
            Self::Default => Palette::builtin(),
            Self::ColorVisionDeficiency => Palette::color_vision_deficiency(),
        }
    }
}

/// Row-height limits, shared with the ctrl-scroll zoom
/// (`canvas::ROW_H_MIN`/`ROW_H_MAX` alias these). One pair of numbers, so
/// a height the file is allowed to ask for is always one the timeline can
/// actually hold.
pub const ROW_HEIGHT_MIN: f32 = 3.0;
pub const ROW_HEIGHT_MAX: f32 = 48.0;

/// The height of a timeline row when the config file does not say, in points.
pub const BUILTIN_ROW_HEIGHT: f32 = 11.0;

/// View defaults. `None` means "the code's own default" — an absent key
/// and an explicitly-set one are different things, and collapsing them
/// would make it impossible to ever change a default.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Appearance {
    /// Timeline row height in points.
    pub row_height: Option<f32>,
    /// Show the concurrency strip.
    pub concurrency_strip: Option<bool>,
    /// Show the lane gutter.
    pub lane_gutter: Option<bool>,
}

/// Where links out of the window go.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Links {
    /// The page for a build: `{id}` is replaced with the build ID, and an
    /// empty string turns the link off. `None` is [`BUILTIN_BUILD_LINK`].
    pub build: Option<String>,
}

/// The built-in build page: the Buck UI in Meta's build, and none in the
/// open-source one, as buck2 itself does for its console link.
pub const BUILTIN_BUILD_LINK: Option<&str> = if cfg!(fbcode_build) {
    Some("https://www.internalfb.com/buck2/{id}")
} else {
    None
};

/// Behaviour defaults.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Behavior {
    /// Open detail popups as native OS windows rather than in-window
    /// panels.
    pub native_popups: Option<bool>,
}

/// The local cache: the conversions retrace keeps of the commands it has opened.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Cache {
    /// The most the cache may hold, in GiB. `0` is no limit, and `None` is
    /// [`BUILTIN_CACHE_MAX_GB`].
    pub max_gb: Option<f64>,
}

/// The most the local cache may hold when the config file does not say, in GiB.
pub const BUILTIN_CACHE_MAX_GB: f64 = 20.0;

/// The list of commands.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Commands {
    /// The most commands the list asks a record of commands for: of the asker's own, and of
    /// what a search finds. `None` is [`BUILTIN_LISTED`].
    pub max_listed: Option<i64>,
}

impl Commands {
    /// The most commands the list asks a record of commands for.
    pub fn listed(&self) -> usize {
        self.max_listed
            .and_then(|most| usize::try_from(most).ok())
            .unwrap_or(BUILTIN_LISTED)
    }
}

/// The most commands the list asks a record of commands for when the config file does not say.
pub const BUILTIN_LISTED: usize = 1000;

/// The fewest and the most that the config file can have the list ask for. Fewer than a
/// handful is no list. The list is made again in every frame it is drawn in, so a frame takes
/// longer the more commands it has.
pub const LISTED_MIN: usize = 10;
pub const LISTED_MAX: usize = 5000;

/// Everything the config file can say, resolved.
#[derive(Clone, Debug)]
pub struct Settings {
    /// The ready-made palette that [`Settings::palette`] starts from.
    pub scheme: Scheme,
    pub palette: Palette,
    pub appearance: Appearance,
    pub behavior: Behavior,
    pub links: Links,
    pub cache: Cache,
    pub commands: Commands,
    /// The file these came from; `None` when nothing was read.
    pub source: Option<PathBuf>,
}

impl Settings {
    /// The compiled-in defaults: what every test and every user without a
    /// config file sees.
    pub fn builtin() -> Self {
        Self {
            scheme: Scheme::default(),
            palette: Palette::builtin(),
            appearance: Appearance::default(),
            behavior: Behavior::default(),
            links: Links::default(),
            cache: Cache::default(),
            commands: Commands::default(),
            source: None,
        }
    }
}

// ------------------------------------------------------------ the file

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileColors {
    /// A ready-made palette, by the name of a [`Scheme`]. Colours set by name are applied over
    /// it.
    scheme: Option<String>,
    #[serde(default)]
    class: BTreeMap<String, String>,
    #[serde(default)]
    stage: BTreeMap<String, String>,
    #[serde(default)]
    ui: BTreeMap<String, String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileRoot {
    #[serde(default)]
    colors: FileColors,
    #[serde(default)]
    appearance: Appearance,
    #[serde(default)]
    behavior: Behavior,
    #[serde(default)]
    links: Links,
    #[serde(default)]
    cache: Cache,
    #[serde(default)]
    commands: Commands,
}

/// The sections of the file that have a fixed set of keys, each with its keys. The tables of
/// `[colors]` are not among them: their keys are names of colours, which [`apply`] goes
/// through.
const SECTIONS: &[(&str, &[&str])] = &[
    ("colors", &["scheme", "class", "stage", "ui"]),
    (
        "appearance",
        &["row_height", "concurrency_strip", "lane_gutter"],
    ),
    ("behavior", &["native_popups"]),
    ("links", &["build"]),
    ("cache", &["max_gb"]),
    ("commands", &["max_listed"]),
];

/// Takes out of `file` every section, and every key of a section, that this retrace does not
/// know, each with a warning that names it and what is known in its place.
fn leave_out_the_unknown(file: &mut toml::Table, warnings: &mut Vec<String>) {
    file.retain(|name, value| {
        let known = SECTIONS.iter().any(|(section, _)| *section == name);
        if !known {
            let sections: Vec<&str> = SECTIONS.iter().map(|(section, _)| *section).collect();
            let what = if value.is_table() {
                format!("section `[{name}]`")
            } else {
                format!("key `{name}` outside the sections")
            };
            warnings.push(format!(
                "this retrace knows no {what} (it knows the sections {}), so it is not used",
                sections.join(", ")
            ));
        }
        known
    });
    for (section, keys) in SECTIONS {
        let Some(toml::Value::Table(table)) = file.get_mut(*section) else {
            continue;
        };
        table.retain(|key, _| {
            let known = keys.contains(&key);
            if !known {
                warnings.push(format!(
                    "[{section}]: this retrace knows no key `{key}` (it knows {}), so it is \
                     not used",
                    keys.join(", ")
                ));
            }
            known
        });
    }
}

/// Where the config file lives, honouring `RETRACE_CONFIG` first and
/// otherwise the platform's own config directory (`~/.config/retrace/` on
/// Linux, `~/Library/Application Support/retrace/` on macOS,
/// `%APPDATA%\retrace\` on Windows).
pub fn config_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("RETRACE_CONFIG") {
        if !p.is_empty() {
            return Some(PathBuf::from(p));
        }
    }
    Some(dirs::config_dir()?.join("retrace").join("config.toml"))
}

fn parse_hex(s: &str) -> anyhow::Result<[u8; 3]> {
    let h = s.strip_prefix('#').unwrap_or(s);
    if h.len() != 6 || !h.bytes().all(|b| b.is_ascii_hexdigit()) {
        anyhow::bail!("`{s}` is not a colour: want `#rrggbb`");
    }
    let pair = |i: usize| u8::from_str_radix(&h[i..i + 2], 16);
    Ok([pair(0)?, pair(2)?, pair(4)?])
}

/// Apply one `key = "#rrggbb"` table onto `slot`, resolving keys through
/// `index`. Unknown keys and unparseable colours are reported and
/// skipped: a typo in a colour name must not cost the user every other
/// setting in the file.
fn apply<'a>(
    table: &BTreeMap<String, String>,
    section: &str,
    index: impl Fn(&str) -> Option<usize>,
    known: impl Fn() -> Vec<&'a str>,
    warnings: &mut Vec<String>,
    mut slot: impl FnMut(usize, [u8; 3]),
) {
    for (k, v) in table {
        let Some(i) = index(k) else {
            warnings.push(format!(
                "[colors.{section}]: no such key `{k}` (known: {})",
                known().join(", ")
            ));
            continue;
        };
        match parse_hex(v) {
            Ok(c) => slot(i, c),
            Err(e) => warnings.push(format!("[colors.{section}] {k}: {e}")),
        }
    }
}

/// Read and resolve `text` as a config file. Returns the settings plus
/// every complaint about the file's contents; a malformed file is an
/// error, a merely surprising one is a warning. A section or a key that this retrace does not
/// know is a warning, and the rest of the file is used.
pub fn parse(text: &str) -> anyhow::Result<(Settings, Vec<String>)> {
    let mut file: toml::Table = toml::from_str(text)?;
    let mut warnings = Vec::new();
    leave_out_the_unknown(&mut file, &mut warnings);
    let root: FileRoot = file.try_into()?;
    let mut s = Settings::builtin();

    if let Some(name) = root.colors.scheme.as_deref() {
        match Scheme::named(name) {
            Some(scheme) => s.scheme = scheme,
            None => warnings.push(format!(
                "[colors] scheme: no such scheme `{name}` (known: {})",
                Scheme::ALL.map(Scheme::name).join(", ")
            )),
        }
    }
    s.palette = s.scheme.palette();
    let scheme_colours_execution = s.palette.stage[STAGE_EXEC_IDX].is_some();

    apply(
        &root.colors.class,
        "class",
        |k| CLASS_NAMES.iter().position(|n| *n == k),
        || CLASS_NAMES.to_vec(),
        &mut warnings,
        |i, c| s.palette.class[i] = c,
    );
    // whether the file's `execute_us` was applied: one that is no colour is refused, not applied
    let mut execute_us_named = false;
    apply(
        &root.colors.stage,
        "stage",
        |k| STAGE_ORDER.iter().position(|n| *n == k),
        || STAGE_ORDER.to_vec(),
        &mut warnings,
        |i, c| {
            execute_us_named |= i == STAGE_EXEC_IDX;
            s.palette.stage[i] = Some(c)
        },
    );
    apply(
        &root.colors.ui,
        "ui",
        |k| UI_COLORS.iter().position(|(n, _)| *n == k),
        || UI_COLORS.iter().map(|(n, _)| *n).collect(),
        &mut warnings,
        |i, c| s.palette.ui[i] = c,
    );
    // A scheme that gives execution a stage colour has every bar draw execution in it, so
    // `execution_total`, the name of execution's colour where the stage has none, would name
    // nothing. Under such a scheme it names execution's one colour, unless `execute_us`, the
    // stage's own name, was applied from the file too.
    if scheme_colours_execution
        && root.colors.ui.contains_key("execution_total")
        && !execute_us_named
    {
        s.palette.stage[STAGE_EXEC_IDX] = Some(s.palette.ui[UI_EXECUTION_TOTAL]);
    }

    let mut appearance = root.appearance;
    if let Some(h) = appearance.row_height {
        if !(ROW_HEIGHT_MIN..=ROW_HEIGHT_MAX).contains(&h) {
            warnings.push(format!(
                "[appearance] row_height: {h} is outside \
                 {ROW_HEIGHT_MIN}..={ROW_HEIGHT_MAX}, ignoring"
            ));
            appearance.row_height = None;
        }
    }

    let behavior = root.behavior;

    let mut links = root.links;
    if let Some(t) = &links.build
        && !t.is_empty()
        && !t.contains("{id}")
    {
        warnings.push(format!(
            "[links] build: `{t}` has no `{{id}}` to put the build ID in, ignoring"
        ));
        links.build = None;
    }

    let mut cache = root.cache;
    if let Some(gb) = cache.max_gb
        && !(gb.is_finite() && gb >= 0.0)
    {
        warnings.push(format!(
            "[cache] max_gb: {gb} is not a size, ignoring (0 is no limit)"
        ));
        cache.max_gb = None;
    }

    let mut commands = root.commands;
    if let Some(most) = commands.max_listed
        && !usize::try_from(most).is_ok_and(|most| (LISTED_MIN..=LISTED_MAX).contains(&most))
    {
        warnings.push(format!(
            "[commands] max_listed: {most} is outside {LISTED_MIN} to {LISTED_MAX}, so it is \
             not used"
        ));
        commands.max_listed = None;
    }

    s.appearance = appearance;
    s.behavior = behavior;
    s.links = links;
    s.cache = cache;
    s.commands = commands;
    Ok((s, warnings))
}

// ------------------------------------------------------- the singleton

/// The settings in use, which can be replaced. What [`InUse::get`] gives is good for as long as
/// the program runs, so settings that are replaced are kept and not freed: one more of them, a
/// few hundred bytes, each time a person saves their preferences.
struct InUse {
    all: RwLock<Vec<&'static Settings>>,
    /// How often the settings in use were replaced.
    changes: AtomicU64,
    /// How often [`InUse::get`] was called, and so the lock taken.
    #[cfg(test)]
    locked: AtomicU64,
}

/// What a thread last saw of the settings in use: how often they had been replaced by then,
/// and the settings.
type Seen = Cell<Option<(u64, &'static Settings)>>;

impl InUse {
    const fn new() -> Self {
        Self {
            all: RwLock::new(Vec::new()),
            changes: AtomicU64::new(0),
            #[cfg(test)]
            locked: AtomicU64::new(0),
        }
    }

    /// The settings in use: the built-in ones, where none were put in use.
    fn get(&self) -> &'static Settings {
        #[cfg(test)]
        self.locked.fetch_add(1, Ordering::Relaxed);
        // A thread that panicked while it held the lock left the list whole.
        let in_use = self
            .all
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .last()
            .copied();
        if let Some(settings) = in_use {
            return settings;
        }
        let mut all = self.all.write().unwrap_or_else(PoisonError::into_inner);
        // another thread may have put some in use between the two locks
        match all.last() {
            Some(settings) => settings,
            None => {
                let builtin: &'static Settings = Box::leak(Box::new(Settings::builtin()));
                all.push(builtin);
                builtin
            }
        }
    }

    /// The settings in use, for a thread that keeps what it last saw of them in `seen`. Such a
    /// thread takes the lock only once they have been replaced: the timeline asks for a
    /// colour for every bar it draws.
    fn get_seen(&self, seen: &Seen) -> &'static Settings {
        // Read before the settings are: a replacement that comes between the two is then
        // looked for once more by the next call, and never missed.
        let changes = self.changes.load(Ordering::Acquire);
        if let Some((at, settings)) = seen.get()
            && at == changes
        {
            return settings;
        }
        let settings = self.get();
        seen.set(Some((changes, settings)));
        settings
    }

    /// Puts `settings` in use where none are yet, and says whether it did.
    fn start_with(&self, settings: Settings) -> bool {
        let mut all = self.all.write().unwrap_or_else(PoisonError::into_inner);
        if !all.is_empty() {
            return false;
        }
        all.push(Box::leak(Box::new(settings)));
        true
    }

    /// Puts `settings` in use in place of any that are.
    fn replace(&self, settings: Settings) {
        let mut all = self.all.write().unwrap_or_else(PoisonError::into_inner);
        all.push(Box::leak(Box::new(settings)));
        self.changes.fetch_add(1, Ordering::Release);
    }
}

static SETTINGS: InUse = InUse::new();

thread_local! {
    /// What this thread last saw of the process-wide settings.
    static SEEN: Seen = const { Cell::new(None) };
    /// Settings of this thread's own, which it uses in place of the process-wide ones: see
    /// [`on_this_thread`].
    static OWN: Cell<Option<&'static Settings>> = const { Cell::new(None) };
}

/// Every settings that a thread was given for its own. They are kept for as long as the
/// process runs, as those in use are.
static GIVEN: Mutex<Vec<&'static Settings>> = Mutex::new(Vec::new());

/// The process-wide settings, defaulting to [`Settings::builtin`] for any
/// caller that never installed a file — which is every test.
pub fn get() -> &'static Settings {
    if let Ok(Some(own)) = OWN.try_with(Cell::get) {
        return own;
    }
    SEEN.try_with(|seen| SETTINGS.get_seen(seen))
        // a thread that is ending no longer has what it last saw
        .unwrap_or_else(|_| SETTINGS.get())
}

/// Gives the calling thread `settings` of its own: from now on [`get`] answers with them on
/// this thread, whatever is in use, and every other thread goes on as before. A test draws a
/// scene under a color scheme this way, and changes nothing that another test sees.
pub fn on_this_thread(settings: Settings) {
    let settings: &'static Settings = Box::leak(Box::new(settings));
    GIVEN
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(settings);
    OWN.with(|own| own.set(Some(settings)));
}

/// Puts `settings` in use from now on, for everything that calls [`get`] after this. For the
/// Preferences window, when the person saves.
pub fn replace(settings: Settings) {
    SETTINGS.replace(settings);
}

/// The resolved palette, for the common case.
pub fn palette() -> &'static Palette {
    &get().palette
}

/// The timeline colour for an action class, by `Act::color`.
pub fn class_color(i: usize) -> egui::Color32 {
    let [r, g, b] = palette().class[i.min(CLASS_N - 1)];
    egui::Color32::from_rgb(r, g, b)
}

/// The colour of a stage, in every stage bar and legend. A stage that the palette has no
/// colour of its own for is drawn in `execution_total`: `execute_us`, in the built-in palette.
pub fn stage_color(i: usize) -> egui::Color32 {
    let [r, g, b] = stage_in(palette(), i);
    egui::Color32::from_rgb(r, g, b)
}

/// What a stage is drawn in: its own colour, or execution's where it has none.
fn stage_in(palette: &Palette, stage: usize) -> [u8; 3] {
    palette.stage[stage].unwrap_or(palette.ui[UI_EXECUTION_TOTAL])
}

/// The colour of an action class where it is drawn among stage colours and read against
/// their legend, as a step of the critical path with no stage counters is. `None` when a stage
/// is drawn in that very colour in this palette: the step would read as that stage, and is to
/// be drawn as not measured instead. The built-in palette has no such class; a scheme whose
/// classes and stages draw on the same few hues does.
pub fn class_color_among_stages(i: usize) -> Option<egui::Color32> {
    class_among_stages(palette(), i).map(|[r, g, b]| egui::Color32::from_rgb(r, g, b))
}

fn class_among_stages(palette: &Palette, class: usize) -> Option<[u8; 3]> {
    let colour = palette.class[class.min(CLASS_N - 1)];
    let taken = (0..STAGE_N).any(|stage| stage_in(palette, stage) == colour);
    (!taken).then_some(colour)
}

/// WCAG relative luminance of a colour, from 0 (black) to 1 (white).
pub(crate) fn luminance(c: egui::Color32) -> f32 {
    let lin = |v: u8| {
        let v = f32::from(v) / 255.0;
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * lin(c.r()) + 0.7152 * lin(c.g()) + 0.0722 * lin(c.b())
}

/// WCAG contrast ratio between two colours, from 1 (identical) to 21.
pub fn contrast(a: egui::Color32, b: egui::Color32) -> f32 {
    let (la, lb) = (luminance(a), luminance(b));
    (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
}

/// The colour for text on `bg`: `dark` or `light`, whichever contrasts more with it. Class,
/// stage and window colours can be set in the settings file and by a scheme, so no one text
/// colour is readable on all of them.
pub fn readable_on(bg: egui::Color32, dark: egui::Color32, light: egui::Color32) -> egui::Color32 {
    if contrast(dark, bg) >= contrast(light, bg) {
        dark
    } else {
        light
    }
}

/// Whether `bg` is a light ground: one that black is read on more easily than white.
pub fn is_light(bg: egui::Color32) -> bool {
    black_or_white_on(bg) == egui::Color32::BLACK
}

/// Black or white, for the words on a chip or a pill that is filled with `bg`.
pub fn black_or_white_on(bg: egui::Color32) -> egui::Color32 {
    readable_on(bg, egui::Color32::BLACK, egui::Color32::WHITE)
}

/// One of the named window colours, by its `UI_*` index.
pub fn ui_color(i: usize) -> egui::Color32 {
    let [r, g, b] = palette().ui[i];
    egui::Color32::from_rgb(r, g, b)
}

/// The page for build `id`, from `[links] build` or [`BUILTIN_BUILD_LINK`];
/// `None` when there is no link to offer.
pub fn build_link(id: &str) -> Option<String> {
    build_link_in(&get().links, id)
}

fn build_link_in(links: &Links, id: &str) -> Option<String> {
    let template = match &links.build {
        Some(t) => t.as_str(),
        None => BUILTIN_BUILD_LINK?,
    };
    (!template.is_empty()).then(|| template.replace("{id}", id))
}

/// Whether a popup is a window of its own rather than drawn inside the main window, until the
/// View menu says otherwise.
pub fn native_popups() -> bool {
    get().behavior.native_popups.unwrap_or(true)
}

/// The most the local cache may hold, in bytes, from `[cache] max_gb` or
/// [`BUILTIN_CACHE_MAX_GB`]; `None` when there is no limit.
pub fn cache_limit() -> Option<u64> {
    cache_limit_in(&get().cache)
}

fn cache_limit_in(cache: &Cache) -> Option<u64> {
    let gb = cache.max_gb.unwrap_or(BUILTIN_CACHE_MAX_GB);
    (gb > 0.0).then_some((gb * (1u64 << 30) as f64) as u64)
}

/// The most commands the list asks a record of commands for, from `[commands] max_listed` or
/// [`BUILTIN_LISTED`].
pub fn max_listed() -> usize {
    get().commands.listed()
}

/// Read the config file and install it. Returns what to tell the user:
/// an unreadable or malformed file degrades to the built-in defaults with
/// a complaint rather than refusing to start, because a colour typo is
/// not a reason to be unable to look at a build.
///
/// Call once, before anything reads [`get`]. A later call cannot displace
/// settings already in use, and says so.
pub fn install_from_disk() -> Vec<String> {
    let Some(path) = config_path() else {
        return Vec::new();
    };
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        // No config file is the normal case, not a problem to report.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(e) => return vec![format!("{}: {e}", path.display())],
    };
    let (mut settings, mut warnings) = match parse(&text) {
        Ok(x) => x,
        Err(e) => return vec![format!("{}: {e:#}", path.display())],
    };
    settings.source = Some(path);
    if !SETTINGS.start_with(settings) {
        warnings.push("settings were already in use; config file ignored".to_owned());
    }
    warnings
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_configured_build_link_replaces_the_builtin_one() {
        let (s, warnings) = parse("[links]\nbuild = \"https://ci.example/b/{id}\"\n").unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(
            build_link_in(&s.links, "abc").as_deref(),
            Some("https://ci.example/b/abc")
        );
        let (off, _) = parse("[links]\nbuild = \"\"\n").unwrap();
        assert_eq!(
            build_link_in(&off.links, "abc"),
            None,
            "an empty template turns the link off"
        );
    }

    #[test]
    fn a_build_link_without_a_place_for_the_id_is_refused() {
        let (s, warnings) = parse("[links]\nbuild = \"https://ci.example/latest\"\n").unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert_eq!(s.links.build, None, "falls back to the built-in link");
    }

    #[test]
    fn the_builtin_build_link_follows_the_build() {
        let link = build_link_in(&Links::default(), "abc");
        if cfg!(fbcode_build) {
            assert_eq!(
                link.as_deref(),
                Some("https://www.internalfb.com/buck2/abc")
            );
        } else {
            assert_eq!(
                link, None,
                "the open-source build has no build page to link to"
            );
        }
    }

    #[test]
    fn out_of_range_class_uses_the_final_palette_entry() {
        assert_eq!(class_color(usize::MAX), class_color(CLASS_N - 1));
    }

    #[test]
    fn ui_index_constants_name_their_own_rows() {
        // These indices are how call sites reach a colour, so a
        // reordering of UI_COLORS that left them behind would repaint the
        // window with no test failing anywhere else.
        for (i, key) in [
            (UI_CRITICAL_PATH, "critical_path"),
            (UI_CACHE_OUTLINE, "cache_outline"),
            (UI_ANCESTRY, "ancestry"),
            (UI_FAILURE, "failure"),
            (UI_UNMEASURED, "unmeasured"),
            (UI_STAGE_TAIL, "stage_tail"),
            (UI_GUTTER, "gutter"),
            (UI_FLASH, "flash"),
            (UI_FOCUS, "focus"),
            (UI_CAUTION, "caution"),
            (UI_SUCCESS, "success"),
            (UI_EXECUTION_TOTAL, "execution_total"),
            (UI_NEUTRAL_FILL, "neutral_fill"),
            (UI_CAUTION_FILL, "caution_fill"),
            (UI_FAILURE_FILL, "failure_fill"),
            (UI_SUCCESS_FILL, "success_fill"),
        ] {
            assert_eq!(UI_COLORS[i].0, key, "UI_COLORS[{i}] is not {key}");
        }
        assert_eq!(UI_COLORS.len(), UI_N);
    }

    #[test]
    fn colour_keys_are_unique() {
        // Two rows with one key would make the second unreachable: the
        // `position` lookups in `parse` always find the first.
        let mut keys: Vec<&str> = UI_COLORS.iter().map(|(n, _)| *n).collect();
        keys.sort_unstable();
        let n = keys.len();
        keys.dedup();
        assert_eq!(keys.len(), n, "duplicate key in UI_COLORS");
    }

    #[test]
    fn an_empty_file_is_the_built_in_palette() {
        let (s, w) = parse("").unwrap();
        assert!(w.is_empty(), "{w:?}");
        assert_eq!(s.palette, Palette::builtin());
        assert_eq!(s.appearance, Appearance::default());
    }

    #[test]
    fn the_color_vision_deficiency_scheme_is_chosen_by_name_and_a_named_colour_still_wins() {
        let (s, w) = parse(
            r##"
            [colors]
            scheme = "color-vision-deficiency"
            [colors.class]
            binary = "#010203"
            "##,
        )
        .unwrap();
        assert!(w.is_empty(), "{w:?}");
        let class =
            |name: &str| s.palette.class[CLASS_NAMES.iter().position(|n| *n == name).unwrap()];
        assert_eq!(class("object"), hue::BLUE, "the scheme's colour");
        assert_eq!(
            class("binary"),
            [0x01, 0x02, 0x03],
            "a colour set by name is applied over the scheme"
        );
        assert_eq!(s.palette.ui[UI_FAILURE], hue::VERMILLION);
        let exec = STAGE_ORDER.iter().position(|n| *n == "execute_us").unwrap();
        assert_eq!(
            s.palette.stage[exec],
            Some(hue::BLUISH_GREEN),
            "execution has a stage colour of its own in the scheme"
        );

        let (named_default, w) = parse("[colors]\nscheme = \"default\"\n").unwrap();
        assert!(w.is_empty(), "{w:?}");
        assert_eq!(named_default.palette, Palette::builtin());
    }

    #[test]
    fn under_the_color_vision_deficiency_scheme_execution_has_one_colour_whichever_name_sets_it() {
        // the colour every stage bar draws execution in, and the one named `execution_total`
        let execution = |named: &str| {
            let (s, w) = parse(&format!(
                "[colors]\nscheme = \"color-vision-deficiency\"\n{named}"
            ))
            .unwrap();
            assert!(w.is_empty(), "{w:?}");
            (
                s.palette.stage[STAGE_EXEC_IDX],
                s.palette.ui[UI_EXECUTION_TOTAL],
            )
        };
        const MAGENTA: [u8; 3] = [0xff, 0x00, 0xff];
        assert_eq!(execution(""), (Some(hue::BLUISH_GREEN), hue::BLUISH_GREEN));
        assert_eq!(
            execution("[colors.ui]\nexecution_total = \"#ff00ff\"\n"),
            (Some(MAGENTA), MAGENTA),
            "a named `execution_total` should be the colour execution is drawn in, not a colour \
             nothing draws"
        );
        assert_eq!(
            execution("[colors.stage]\nexecute_us = \"#010203\"\n").0,
            Some([0x01, 0x02, 0x03])
        );
        assert_eq!(
            execution(
                "[colors.stage]\nexecute_us = \"#010203\"\n\
                 [colors.ui]\nexecution_total = \"#ff00ff\"\n"
            )
            .0,
            Some([0x01, 0x02, 0x03]),
            "`execute_us` is the stage's own name, and wins"
        );

        // an `execute_us` that is no colour is not applied, so it must not stand in the way
        let (s, w) = parse(
            "[colors]\nscheme = \"color-vision-deficiency\"\n\
             [colors.stage]\nexecute_us = \"green\"\n\
             [colors.ui]\nexecution_total = \"#ff00ff\"\n",
        )
        .unwrap();
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(w[0].contains("execute_us"), "{w:?}");
        assert_eq!(
            s.palette.stage[STAGE_EXEC_IDX],
            Some(MAGENTA),
            "a named `execution_total` should be drawn when the `execute_us` beside it was refused"
        );

        // without the scheme execution has no stage colour, and `execution_total` is the one
        // colour that every bar draws it in
        let (s, w) = parse("[colors.ui]\nexecution_total = \"#ff00ff\"\n").unwrap();
        assert!(w.is_empty(), "{w:?}");
        assert_eq!(s.palette.stage[STAGE_EXEC_IDX], None);
        assert_eq!(s.palette.ui[UI_EXECUTION_TOTAL], MAGENTA);
        assert_eq!(stage_in(&s.palette, STAGE_EXEC_IDX), MAGENTA);
    }

    /// Execution is one colour in every stage bar and legend, whatever the class of the action:
    /// the green named `execution_total`, until a settings file names another.
    #[test]
    fn execution_is_drawn_in_one_colour_whatever_the_class_of_the_action() {
        const GREEN: [u8; 3] = [0x2e, 0x8b, 0x57];
        let built_in = Palette::builtin();
        assert_eq!(built_in.ui[UI_EXECUTION_TOTAL], GREEN);
        assert_eq!(stage_in(&built_in, STAGE_EXEC_IDX), GREEN);
        assert!(
            !built_in.class.contains(&GREEN),
            "execution's colour should be the colour of no class"
        );
        // what the window draws with, under the built-in settings that a test sees
        assert_eq!(
            stage_color(STAGE_EXEC_IDX),
            egui::Color32::from_rgb(0x2e, 0x8b, 0x57)
        );
        assert_eq!(stage_color(STAGE_EXEC_IDX), ui_color(UI_EXECUTION_TOTAL));
        // every other stage keeps the colour that the stage table gives it
        for (i, stage) in STAGES.iter().enumerate() {
            if let Some([r, g, b]) = stage.color {
                assert_eq!(
                    stage_color(i),
                    egui::Color32::from_rgb(r, g, b),
                    "{}",
                    stage.key
                );
            } else {
                assert_eq!(i, STAGE_EXEC_IDX, "{} has no colour of its own", stage.key);
            }
        }

        // `execute_us` sets it, as for any stage, and wins over `execution_total`
        let (s, w) = parse(
            "[colors.stage]\nexecute_us = \"#010203\"\n\
             [colors.ui]\nexecution_total = \"#ff00ff\"\n",
        )
        .unwrap();
        assert!(w.is_empty(), "{w:?}");
        assert_eq!(stage_in(&s.palette, STAGE_EXEC_IDX), [0x01, 0x02, 0x03]);
    }

    /// Execution has one colour in every bar, so it has to be told at a glance from the other
    /// stages of the bar, the light greens among them: with full colour vision it is 30 or more
    /// from each, by the CIE76 colour difference, where about 2 is just noticeable.
    #[test]
    fn execution_is_told_from_every_other_stage_in_the_built_in_palette() {
        let built_in = Palette::builtin();
        let full_vision = &VISIONS[0].1;
        let apart = |a: [u8; 3], b: [u8; 3]| {
            let (a, b) = (seen(a, full_vision), seen(b, full_vision));
            (0..3).map(|k| (a[k] - b[k]).powi(2)).sum::<f64>().sqrt()
        };
        let execution = stage_in(&built_in, STAGE_EXEC_IDX);
        for (key, colour) in STAGE_ORDER.into_iter().zip(built_in.stage) {
            let Some(colour) = colour else {
                continue;
            };
            assert!(
                apart(execution, colour) >= 30.0,
                "execution and {key} are only {:.1} apart",
                apart(execution, colour)
            );
        }
        for tail in [UI_STAGE_TAIL, UI_UNMEASURED] {
            assert!(apart(execution, built_in.ui[tail]) >= 30.0);
        }
    }

    /// The grounds of the bar's chips are window colours like any other: a settings file
    /// changes one by its name, and leaves the others as they are.
    #[test]
    fn a_settings_file_changes_the_ground_of_a_chip() {
        let (s, w) = parse("[colors.ui]\ncaution_fill = \"#102030\"\n").unwrap();
        assert!(w.is_empty(), "{w:?}");
        assert_eq!(s.palette.ui[UI_CAUTION_FILL], [0x10, 0x20, 0x30]);
        let built_in = Palette::builtin();
        for unchanged in [UI_NEUTRAL_FILL, UI_FAILURE_FILL, UI_SUCCESS_FILL] {
            assert_eq!(s.palette.ui[unchanged], built_in.ui[unchanged]);
        }
        assert_eq!(built_in.ui[UI_CAUTION_FILL], [0xf5, 0xe1, 0x9c]);
    }

    #[test]
    fn a_class_colour_that_a_stage_has_too_is_not_used_among_the_stages() {
        let built_in = Palette::builtin();
        for (i, colour) in built_in.class.into_iter().enumerate() {
            assert_eq!(
                class_among_stages(&built_in, i),
                Some(colour),
                "no built-in class colour is a stage's too"
            );
        }
        // In the scheme a class's colour is also a stage's, or execution's, but for the class
        // of the command's own work, whose black no stage has.
        let scheme = Palette::color_vision_deficiency();
        for (i, class) in CLASS_NAMES.into_iter().enumerate() {
            let own = (class == "command").then_some(hue::BLACK);
            assert_eq!(class_among_stages(&scheme, i), own, "{class}");
        }
        // the rule goes by the colours, not by the scheme's name
        let mut custom = Palette::builtin();
        custom.stage[0] = Some(custom.class[2]);
        assert_eq!(class_among_stages(&custom, 2), None);
        assert_eq!(class_among_stages(&custom, 1), Some(custom.class[1]));

        // Execution's own colour counts only while a stage is drawn in it: execution is, until
        // it is given a stage colour.
        let mut named = Palette::builtin();
        named.ui[UI_EXECUTION_TOTAL] = named.class[1];
        assert_eq!(class_among_stages(&named, 1), None);
        named.stage[STAGE_EXEC_IDX] = Some([1, 2, 3]);
        assert_eq!(
            class_among_stages(&named, 1),
            Some(named.class[1]),
            "no stage is drawn in execution's own colour once execution has a stage colour"
        );
    }

    #[test]
    fn the_words_on_a_chip_or_a_pill_are_black_or_white_by_contrast() {
        let colour = |[r, g, b]: [u8; 3]| egui::Color32::from_rgb(r, g, b);
        for (scheme, palette) in [
            ("default", Palette::builtin()),
            (
                "color-vision-deficiency",
                Palette::color_vision_deficiency(),
            ),
        ] {
            let chips = palette.class.into_iter().map(colour);
            let pills = [UI_SUCCESS, UI_FAILURE].map(|i| colour(palette.ui[i]));
            for bg in chips.chain(pills) {
                assert!(
                    contrast(black_or_white_on(bg), bg) >= 4.0,
                    "{scheme}: the words on {bg:?}"
                );
            }
        }
        // The legend chip that black is hard to read on: the scheme's strong blue.
        assert_eq!(
            black_or_white_on(colour(hue::BLUE)),
            egui::Color32::WHITE,
            "black on this blue is {:.1} to 1",
            contrast(egui::Color32::BLACK, colour(hue::BLUE))
        );
        // Every built-in class keeps the black it had. The class of the command's own work
        // is darker than them all, and has white.
        for (class, bg) in CLASS_NAMES.into_iter().zip(Palette::builtin().class) {
            let words = if class == "command" {
                egui::Color32::WHITE
            } else {
                egui::Color32::BLACK
            };
            assert_eq!(black_or_white_on(colour(bg)), words, "{class}");
        }
        assert_eq!(
            readable_on(
                egui::Color32::from_gray(0x30),
                egui::Color32::from_gray(0x10),
                egui::Color32::from_gray(0xf0)
            ),
            egui::Color32::from_gray(0xf0),
            "the lighter of the two given goes on a dark colour"
        );
    }

    #[test]
    fn an_unknown_scheme_is_a_warning_and_keeps_the_built_in_palette() {
        let (s, w) = parse("[colors]\nscheme = \"sepia\"\n").unwrap();
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(
            w[0].contains("sepia") && w[0].ends_with("(known: default, color-vision-deficiency)"),
            "the warning should name the scheme asked for and the ones on offer: {w:?}"
        );
        assert_eq!(s.palette, Palette::builtin());
        assert_eq!(s.scheme, Scheme::Default);
    }

    /// A settings file that calls the scheme `colorblind` is read as one that calls it by its
    /// name, without a word of complaint.
    #[test]
    fn a_settings_file_may_also_call_the_scheme_colorblind() {
        let named = "[colors]\nscheme = \"color-vision-deficiency\"\n";
        let also = "[colors]\nscheme = \"colorblind\"\n";
        let over_it = "[colors.class]\nbinary = \"#010203\"\n";
        for rest in ["", over_it] {
            let (by_name, w) = parse(&format!("{named}{rest}")).unwrap();
            assert!(w.is_empty(), "{w:?}");
            let (also_named, w) = parse(&format!("{also}{rest}")).unwrap();
            assert!(w.is_empty(), "the other name should draw no warning: {w:?}");
            assert_eq!(also_named.scheme, Scheme::ColorVisionDeficiency);
            assert_eq!(also_named.palette, by_name.palette);
        }
        // it is a name that is read, and not the one that is written
        assert_eq!(
            Scheme::ColorVisionDeficiency.name(),
            "color-vision-deficiency"
        );
        // only that word, whole and in small letters
        for unknown in ["Colorblind", "colorblind ", "colourblind", "color-blind"] {
            let (s, w) = parse(&format!("[colors]\nscheme = \"{unknown}\"\n")).unwrap();
            assert_eq!(w.len(), 1, "{unknown}: {w:?}");
            assert_eq!(s.scheme, Scheme::Default, "{unknown}");
        }
    }

    #[test]
    fn the_settings_say_which_scheme_their_palette_starts_from() {
        for scheme in Scheme::ALL {
            let text = format!("[colors]\nscheme = \"{}\"\n", scheme.name());
            let (s, w) = parse(&text).unwrap();
            assert!(w.is_empty(), "{w:?}");
            assert_eq!(s.scheme, scheme);
            assert_eq!(s.palette, scheme.palette());
        }
        let (unsaid, _) = parse("").unwrap();
        assert_eq!(unsaid.scheme, Scheme::Default);
        assert_ne!(
            Scheme::ColorVisionDeficiency.palette(),
            Scheme::Default.palette()
        );
    }

    /// A thread that is given settings of its own uses them, and no other thread does.
    #[test]
    fn settings_given_to_a_thread_are_that_threads_alone() {
        let own = std::thread::spawn(|| {
            let before = get().appearance.row_height;
            on_this_thread(with_height(41.0));
            (before, get().appearance.row_height)
        })
        .join()
        .unwrap();
        assert_eq!(own, (None, Some(41.0)));
        assert_eq!(
            get().appearance.row_height,
            None,
            "this thread has the built-in ones"
        );
        let other = std::thread::spawn(|| get().appearance.row_height)
            .join()
            .unwrap();
        assert_eq!(other, None, "and so has a thread that starts afterwards");
    }

    fn with_height(height: f32) -> Settings {
        let mut settings = Settings::builtin();
        settings.appearance.row_height = Some(height);
        settings
    }

    /// A thread that keeps what it last saw of the settings takes the lock again only once
    /// they have been replaced.
    #[test]
    fn a_thread_takes_the_lock_only_after_the_settings_were_replaced() {
        static IN_USE: InUse = InUse::new();
        let locked = || IN_USE.locked.load(Ordering::Relaxed);
        let seen = Seen::new(None);
        let first = IN_USE.get_seen(&seen);
        assert_eq!(first.appearance.row_height, None);
        assert_eq!(locked(), 1);
        for _ in 0..3 {
            assert!(std::ptr::eq(IN_USE.get_seen(&seen), first));
        }
        assert_eq!(locked(), 1, "what the thread last saw is still in use");

        IN_USE.replace(with_height(30.0));
        assert_eq!(IN_USE.get_seen(&seen).appearance.row_height, Some(30.0));
        assert_eq!(locked(), 2);
        assert_eq!(IN_USE.get_seen(&seen).appearance.row_height, Some(30.0));
        assert_eq!(locked(), 2);

        // a thread that has seen nothing yet gets the settings that are in use now
        let unseen = Seen::new(None);
        assert_eq!(IN_USE.get_seen(&unseen).appearance.row_height, Some(30.0));
    }

    /// The process's own settings are read by way of what the thread last saw of them.
    #[test]
    fn the_settings_of_the_process_are_kept_by_the_thread_that_read_them() {
        let read = get();
        let (_, kept) = SEEN
            .with(Cell::get)
            .expect("this thread has read the settings");
        assert!(std::ptr::eq(kept, read));
    }

    /// The settings in use are the built-in ones until some are put in use, and those can be
    /// replaced. This is of settings of the test's own: no test changes the process's.
    #[test]
    fn settings_in_use_can_be_replaced() {
        // In statics, as the settings of a process are: what they keep then always has an
        // owner, and a check for leaked memory has nothing to report.
        static IN_USE: InUse = InUse::new();
        static FRESH: InUse = InUse::new();
        let (in_use, fresh) = (&IN_USE, &FRESH);
        assert_eq!(
            in_use.get().appearance.row_height,
            None,
            "the built-in ones"
        );
        assert!(
            !in_use.start_with(with_height(20.0)),
            "settings that were read are in use"
        );
        assert_eq!(in_use.get().appearance.row_height, None);
        let before = in_use.get();
        in_use.replace(with_height(30.0));
        assert_eq!(in_use.get().appearance.row_height, Some(30.0));
        assert_eq!(
            before.appearance.row_height, None,
            "a reader keeps the settings it was given"
        );

        assert!(fresh.start_with(with_height(20.0)));
        assert_eq!(fresh.get().appearance.row_height, Some(20.0));
        fresh.replace(with_height(30.0));
        assert_eq!(fresh.get().appearance.row_height, Some(30.0));
    }

    #[test]
    fn the_color_vision_deficiency_scheme_covers_every_class_and_every_coloured_stage() {
        for name in CLASS_NAMES {
            assert!(
                COLOR_VISION_DEFICIENCY_CLASS
                    .iter()
                    .any(|(n, _)| *n == name),
                "class {name} has no colour in the scheme"
            );
        }
        for key in STAGE_ORDER {
            assert!(
                COLOR_VISION_DEFICIENCY_STAGE.iter().any(|(k, _)| *k == key),
                "stage {key} has no colour in the scheme"
            );
        }
        for (key, _) in COLOR_VISION_DEFICIENCY_STAGE {
            assert!(STAGE_ORDER.contains(key), "{key} is not a stage");
        }
        for (name, _) in COLOR_VISION_DEFICIENCY_CLASS {
            assert!(CLASS_NAMES.contains(name), "{name} is not a class");
        }
        for (key, _) in COLOR_VISION_DEFICIENCY_UI {
            assert!(
                UI_COLORS.iter().any(|(k, _)| k == key),
                "{key} is not a window colour"
            );
        }
    }

    /// How a colour looks with full colour vision, and without working long-, medium- or
    /// short-wavelength cones. The three matrices are the full-severity ones of Machado,
    /// Oliveira and Fernandes (2009), applied to linear RGB.
    const VISIONS: [(&str, [[f64; 3]; 3]); 4] = [
        (
            "full colour vision",
            [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
        ),
        (
            "protanopia",
            [
                [0.152286, 1.052583, -0.204868],
                [0.114503, 0.786281, 0.099216],
                [-0.003882, -0.048116, 1.051998],
            ],
        ),
        (
            "deuteranopia",
            [
                [0.367322, 0.860646, -0.227968],
                [0.280085, 0.672501, 0.047413],
                [-0.011820, 0.042940, 0.968881],
            ],
        ),
        (
            "tritanopia",
            [
                [1.255528, -0.076749, -0.178779],
                [-0.078411, 0.930809, 0.147602],
                [0.004733, 0.691367, 0.303900],
            ],
        ),
    ];

    /// `rgb` as seen through `vision`, in CIE L*a*b* (D65).
    fn seen(rgb: [u8; 3], vision: &[[f64; 3]; 3]) -> [f64; 3] {
        let linear = rgb.map(|channel| {
            let c = f64::from(channel) / 255.0;
            if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        });
        let [r, g, b] = vision.map(|row| {
            (row[0] * linear[0] + row[1] * linear[1] + row[2] * linear[2]).clamp(0.0, 1.0)
        });
        let x = 0.4124564 * r + 0.3575761 * g + 0.1804375 * b;
        let y = 0.2126729 * r + 0.7151522 * g + 0.0721750 * b;
        let z = 0.0193339 * r + 0.1191920 * g + 0.9503041 * b;
        let f = |t: f64| {
            if t > 216.0 / 24389.0 {
                t.cbrt()
            } else {
                (24389.0 / 27.0 * t + 16.0) / 116.0
            }
        };
        let (fx, fy, fz) = (f(x / 0.95047), f(y), f(z / 1.08883));
        [116.0 * fy - 16.0, 500.0 * (fx - fy), 200.0 * (fy - fz)]
    }

    /// The two of `colours` that are hardest to tell apart for any of [`VISIONS`], with how far
    /// apart they are: the CIE76 colour difference, where about 2 is just noticeable.
    fn least_apart(colours: &[(&str, [u8; 3])]) -> (f64, String) {
        let mut least = (f64::INFINITY, String::new());
        for (vision, matrix) in &VISIONS {
            for (i, (a, colour_a)) in colours.iter().enumerate() {
                for (b, colour_b) in &colours[i + 1..] {
                    let (lab_a, lab_b) = (seen(*colour_a, matrix), seen(*colour_b, matrix));
                    let apart = (0..3)
                        .map(|k| (lab_a[k] - lab_b[k]).powi(2))
                        .sum::<f64>()
                        .sqrt();
                    if apart < least.0 {
                        least = (apart, format!("{a} and {b} with {vision}"));
                    }
                }
            }
        }
        least
    }

    /// The bars of what a command itself did are not to be taken for actions: the colour of
    /// their class is easy to tell from that of every other class, and from the colour of
    /// a failure, with each kind of colour vision and in both palettes.
    #[test]
    fn the_class_of_the_commands_own_work_is_easy_to_tell_from_every_other() {
        let command = CLASS_NAMES.iter().position(|n| *n == "command").unwrap();
        for (palette, named) in [
            (Palette::builtin(), "built-in"),
            (
                Palette::color_vision_deficiency(),
                "color-vision-deficiency",
            ),
        ] {
            let own = ("command", palette.class[command]);
            let others = CLASS_NAMES.into_iter().zip(palette.class);
            let others = others.filter(|(class, _)| *class != "command");
            for other in others.chain([("failure", palette.ui[UI_FAILURE])]) {
                let (apart, which) = least_apart(&[own, other]);
                assert!(apart >= 25.0, "{named}: {which} are only {apart:.1} apart");
            }
        }
        // where the rest of the built-in palette is: its closest two classes
        let classes: Vec<_> = CLASS_NAMES
            .into_iter()
            .zip(Palette::builtin().class)
            .collect();
        let (closest, which) = least_apart(&classes[..command]);
        assert!(closest < 10.0, "{which} are {closest:.1} apart");
    }

    #[test]
    fn the_color_vision_deficiency_scheme_keeps_its_colours_apart_for_each_kind_of_colour_vision() {
        let scheme = Palette::color_vision_deficiency();
        let built_in = Palette::builtin();

        // what is drawn side by side on the timeline: an action of each class, and a failed one
        let timeline = |palette: &Palette| -> Vec<(&str, [u8; 3])> {
            let mut colours: Vec<_> = CLASS_NAMES.into_iter().zip(palette.class).collect();
            colours.push(("failure", palette.ui[UI_FAILURE]));
            colours
        };
        let (apart, which) = least_apart(&timeline(&scheme));
        assert!(
            apart >= 15.0,
            "the scheme's {which} are only {apart:.1} apart"
        );
        let (apart, which) = least_apart(&timeline(&built_in));
        assert!(
            apart < 5.0,
            "the built-in palette's {which} are {apart:.1} apart: if every pair of it now stays \
             apart, the scheme may have nothing left to add"
        );

        // What is drawn side by side in a stage bar: each stage's colour, and execution's.
        let exec = STAGE_ORDER
            .iter()
            .position(|key| *key == "execute_us")
            .unwrap();
        let stages = |palette: &Palette| -> Vec<(&str, [u8; 3])> {
            let mut colours: Vec<(&str, [u8; 3])> = Vec::new();
            for (i, (key, colour)) in STAGE_ORDER.into_iter().zip(palette.stage).enumerate() {
                // stages that share a colour are meant to read as one
                if let Some(colour) = colour
                    && i != exec
                    && !colours.iter().any(|(_, c)| *c == colour)
                {
                    colours.push((key, colour));
                }
            }
            // execution is a stage of its own whatever its colour: if another stage has the
            // same one, the two are 0 apart
            colours.push(("execution", stage_in(palette, exec)));
            colours
        };
        let (apart, which) = least_apart(&stages(&scheme));
        assert!(
            apart >= 12.0,
            "in a stage bar the scheme's {which} are only {apart:.1} apart"
        );
        // a step of the critical path with no stage counters is drawn whole, among the stage
        // colours: in its class's colour, where the palette lets that colour be used there
        for (i, class) in CLASS_NAMES.into_iter().enumerate() {
            let Some(colour) = class_among_stages(&scheme, i) else {
                continue;
            };
            let mut strip = stages(&scheme);
            strip.push((class, colour));
            let (apart, which) = least_apart(&strip);
            assert!(
                apart >= 12.0,
                "in the critical path's strip the scheme's {which} are only {apart:.1} apart"
            );
        }
        let (apart, which) = least_apart(&stages(&built_in));
        assert!(
            apart < 5.0,
            "the built-in palette's {which} are {apart:.1} apart"
        );

        let status = |palette: &Palette| {
            [
                ("failure", palette.ui[UI_FAILURE]),
                ("success", palette.ui[UI_SUCCESS]),
            ]
        };
        let (apart, _) = least_apart(&status(&scheme));
        let (built_in_apart, _) = least_apart(&status(&built_in));
        assert!(
            apart >= 30.0 && apart > built_in_apart,
            "a failure and a success should be further apart in the scheme ({apart:.1}) than \
             in the built-in palette ({built_in_apart:.1})"
        );
    }

    #[test]
    fn the_list_asks_for_a_thousand_commands_unless_the_file_says_otherwise() {
        assert_eq!(Commands::default().listed(), 1000);
        assert_eq!(Settings::builtin().commands.listed(), BUILTIN_LISTED);

        for (said, listed) in [(250, 250), (10, 10), (5000, 5000)] {
            let (s, w) = parse(&format!("[commands]\nmax_listed = {said}\n")).unwrap();
            assert!(w.is_empty(), "{said}: {w:?}");
            assert_eq!(s.commands.listed(), listed);
        }
        for said in [9, 5001, 0, -1] {
            let (s, w) = parse(&format!("[commands]\nmax_listed = {said}\n")).unwrap();
            assert_eq!(
                w,
                [format!(
                    "[commands] max_listed: {said} is outside 10 to 5000, so it is not used"
                )]
            );
            assert_eq!(
                s.commands.listed(),
                1000,
                "a number that the list cannot ask for falls back to the built-in one"
            );
        }
        // the rest of the file holds whatever this setting says
        let (s, _) = parse("[commands]\nmax_listed = 0\n[cache]\nmax_gb = 2.5\n").unwrap();
        assert_eq!(s.cache.max_gb, Some(2.5));
    }

    #[test]
    fn the_cache_limit_is_twenty_gib_unless_the_file_says_otherwise() {
        assert_eq!(cache_limit_in(&Cache::default()), Some(20 << 30));

        let (s, w) = parse("[cache]\nmax_gb = 2.5\n").unwrap();
        assert!(w.is_empty(), "{w:?}");
        assert_eq!(cache_limit_in(&s.cache), Some(5 << 29));

        let (s, w) = parse("[cache]\nmax_gb = 0\n").unwrap();
        assert!(w.is_empty(), "{w:?}");
        assert_eq!(cache_limit_in(&s.cache), None, "0 is no limit");

        let (s, w) = parse("[cache]\nmax_gb = -1\n").unwrap();
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(w[0].contains("max_gb"), "{w:?}");
        assert_eq!(
            cache_limit_in(&s.cache),
            Some(20 << 30),
            "a size that is not one falls back to the built-in limit"
        );
    }

    #[test]
    fn colours_are_applied_by_name() {
        let (s, w) = parse(
            r##"
            [colors.class]
            binary = "#010203"
            [colors.stage]
            execute_us = "112233"
            cache_hit_us = "112233"
            prepare_us = "112233"
            cas_artifact_us = "112233"
            local_finalize_outputs_us = "112233"
            local_cache_check_us = "112233"
            memory_hold_us = "112233"
            discarded_run_us = "112233"
            local_queue_us = "112233"
            [colors.ui]
            focus = "#ffffff"
            "##,
        )
        .unwrap();
        assert!(w.is_empty(), "{w:?}");
        let binary = CLASS_NAMES.iter().position(|n| *n == "binary").unwrap();
        assert_eq!(s.palette.class[binary], [0x01, 0x02, 0x03]);
        let exec = STAGE_ORDER.iter().position(|n| *n == "execute_us").unwrap();
        // `execute_us` is the one stage with no built-in colour; naming it
        // in the file gives it one that is not `execution_total`'s.
        assert_eq!(s.palette.stage[exec], Some([0x11, 0x22, 0x33]));
        for key in [
            "cache_hit_us",
            "prepare_us",
            "cas_artifact_us",
            "local_finalize_outputs_us",
            "local_cache_check_us",
            "memory_hold_us",
            "discarded_run_us",
            "local_queue_us",
        ] {
            let stage = STAGE_ORDER.iter().position(|name| *name == key).unwrap();
            assert_eq!(s.palette.stage[stage], Some([0x11, 0x22, 0x33]));
        }
        assert_eq!(s.palette.ui[UI_FOCUS], [0xff, 0xff, 0xff]);
    }

    #[test]
    fn a_bad_colour_is_a_warning_and_costs_only_itself() {
        let (s, w) = parse(
            r##"
            [colors.class]
            binary = "not-a-colour"
            library = "#040506"
            "##,
        )
        .unwrap();
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(w[0].contains("binary"), "{w:?}");
        let binary = CLASS_NAMES.iter().position(|n| *n == "binary").unwrap();
        let library = CLASS_NAMES.iter().position(|n| *n == "library").unwrap();
        assert_eq!(s.palette.class[binary], CLASS_COLORS[binary]);
        assert_eq!(s.palette.class[library], [0x04, 0x05, 0x06]);
    }

    #[test]
    fn an_unknown_colour_key_names_the_ones_that_exist() {
        let (_, w) = parse("[colors.stage]\nexecute = \"#000000\"\n").unwrap();
        assert_eq!(w.len(), 1, "{w:?}");
        // the misspelling has to be diagnosable from the message alone
        assert!(w[0].contains("execute_us"), "{w:?}");
    }

    /// What the rest of a file says in the tests of names that retrace does not know, and what
    /// the settings then hold of it: a cache limit that is not the built-in one.
    const THE_REST: &str = "[cache]\nmax_gb = 40\n[appearance]\nlane_gutter = false\n";

    fn the_rest_is_used(s: &Settings, file: &str) {
        assert_eq!(s.cache.max_gb, Some(40.0), "{file}");
        assert_eq!(cache_limit_in(&s.cache), Some(40 << 30), "{file}");
        assert_eq!(s.appearance.lane_gutter, Some(false), "{file}");
    }

    /// A newer retrace's section, or a mistyped one, costs an older retrace that section and
    /// nothing else: the cache keeps the limit that the file gives it.
    #[test]
    fn a_section_that_is_not_known_is_a_warning_and_the_rest_of_the_file_is_used() {
        for section in ["later", "colours", "command"] {
            for file in [
                format!("[{section}]\nmost = 250\n{THE_REST}"),
                format!("{THE_REST}[{section}]\n"),
                format!("{THE_REST}[{section}.more]\nmost = 250\n"),
            ] {
                let (s, w) = parse(&file).unwrap_or_else(|e| panic!("{file}: {e:#}"));
                assert_eq!(
                    w,
                    [format!(
                        "this retrace knows no section `[{section}]` (it knows the sections \
                         colors, appearance, behavior, links, cache, commands), so it is not \
                         used"
                    )],
                    "{file}"
                );
                the_rest_is_used(&s, &file);
            }
        }
    }

    #[test]
    fn a_key_outside_the_sections_is_a_warning_and_the_rest_of_the_file_is_used() {
        let file = format!("max_gb = 5\n{THE_REST}");
        let (s, w) = parse(&file).unwrap();
        assert_eq!(
            w,
            [
                "this retrace knows no key `max_gb` outside the sections (it knows the sections \
              colors, appearance, behavior, links, cache, commands), so it is not used"
            ]
        );
        the_rest_is_used(&s, &file);
    }

    /// Every table of the file with a fixed set of keys, not only the top of it.
    #[test]
    fn a_key_that_is_not_known_is_a_warning_and_the_rest_of_the_file_is_used() {
        for (section, keys) in SECTIONS {
            // under the section's heading, which the rest of the file may have already
            let heading = format!("[{section}]\n");
            let file = if THE_REST.contains(&heading) {
                THE_REST.replace(&heading, &format!("{heading}later = 250\n"))
            } else {
                format!("{THE_REST}{heading}later = 250\n")
            };
            let (s, w) = parse(&file).unwrap_or_else(|e| panic!("{file}: {e:#}"));
            assert_eq!(
                w,
                [format!(
                    "[{section}]: this retrace knows no key `later` (it knows {}), so it is not \
                     used",
                    keys.join(", ")
                )],
                "{file}"
            );
            the_rest_is_used(&s, &file);
        }
        // a table where a section has none
        let file = format!("{THE_REST}[colors.klass]\nbinary = \"#010203\"\n");
        let (s, w) = parse(&file).unwrap();
        assert_eq!(
            w,
            [
                "[colors]: this retrace knows no key `klass` (it knows scheme, class, stage, ui), \
              so it is not used"
            ]
        );
        the_rest_is_used(&s, &file);
        assert_eq!(s.palette.class, Palette::builtin().class);
    }

    /// The warning names the key as it was typed and the keys that exist, so that the slip
    /// can be found from the warning alone. The setting that was meant holds its built-in
    /// value, and its neighbours hold what the file says.
    #[test]
    fn a_mistyped_key_is_told_with_the_keys_that_exist_and_costs_only_itself() {
        let file = "[appearance]\nrow_hight = 30.0\nconcurrency_strip = false\n\
                    [cache]\nmax_bg = 5\n[commands]\nmax_listed = 250\n";
        let (s, w) = parse(file).unwrap();
        assert_eq!(
            w,
            [
                "[appearance]: this retrace knows no key `row_hight` (it knows row_height, \
                 concurrency_strip, lane_gutter), so it is not used",
                "[cache]: this retrace knows no key `max_bg` (it knows max_gb), so it is not \
                 used",
            ]
        );
        assert_eq!(s.appearance.row_height, None);
        assert_eq!(s.appearance.concurrency_strip, Some(false));
        assert_eq!(cache_limit_in(&s.cache), Some(20 << 30));
        assert_eq!(s.commands.listed(), 250);
    }

    /// Holds [`SECTIONS`] to what the file is read for: a key that is listed there and not
    /// read is an error here, and one that is read and not listed is a warning here.
    #[test]
    fn every_key_of_every_section_is_known_and_read() {
        const FILE: &str = "[colors]\nscheme = \"color-vision-deficiency\"\n\
             [colors.class]\nbinary = \"#010203\"\n\
             [colors.stage]\nexecute_us = \"#010203\"\n\
             [colors.ui]\nfocus = \"#010203\"\n\
             [appearance]\nrow_height = 20.0\nconcurrency_strip = false\nlane_gutter = false\n\
             [behavior]\nnative_popups = false\n\
             [links]\nbuild = \"https://example.com/{id}\"\n\
             [cache]\nmax_gb = 40\n\
             [commands]\nmax_listed = 250\n";
        let (s, w) = parse(FILE).unwrap();
        assert!(w.is_empty(), "{w:?}");
        assert_eq!(s.scheme, Scheme::ColorVisionDeficiency);
        let binary = CLASS_NAMES.iter().position(|n| *n == "binary").unwrap();
        assert_eq!(s.palette.class[binary], [1, 2, 3]);
        assert_eq!(s.palette.stage[STAGE_EXEC_IDX], Some([1, 2, 3]));
        assert_eq!(s.palette.ui[UI_FOCUS], [1, 2, 3]);
        assert_eq!(
            s.appearance,
            Appearance {
                row_height: Some(20.0),
                concurrency_strip: Some(false),
                lane_gutter: Some(false),
            }
        );
        assert_eq!(s.behavior.native_popups, Some(false));
        assert_eq!(s.links.build.as_deref(), Some("https://example.com/{id}"));
        assert_eq!(s.cache.max_gb, Some(40.0));
        assert_eq!(s.commands.max_listed, Some(250));
        for (section, keys) in SECTIONS {
            for key in *keys {
                assert!(
                    FILE.contains(&format!("{key} = ")) || FILE.contains(&format!(".{key}]")),
                    "[{section}] {key} is to be in the file above"
                );
            }
        }
    }

    /// A file that is not TOML, or that gives a setting a value of the wrong kind, is still
    /// refused whole: what it means is not known.
    #[test]
    fn a_file_that_cannot_be_read_as_settings_is_an_error() {
        assert!(parse("[appearance\nrow_height = 12.0\n").is_err());
        assert!(parse("[behavior]\nnative_popups = \"q\"\n").is_err());
        assert!(parse("cache = 40\n").is_err());
    }

    #[test]
    fn out_of_range_scalars_are_refused_rather_than_obeyed() {
        let (s, w) = parse("[appearance]\nrow_height = 0.0\n").unwrap();
        assert_eq!(w.len(), 1, "{w:?}");
        assert_eq!(s.appearance.row_height, None);
    }

    #[test]
    fn scalars_survive_when_they_are_in_range() {
        let (s, w) = parse(
            "[appearance]\nrow_height = 22.5\nlane_gutter = false\n\
             [behavior]\nnative_popups = true\n",
        )
        .unwrap();
        assert!(w.is_empty(), "{w:?}");
        assert_eq!(s.appearance.row_height, Some(22.5));
        assert_eq!(s.appearance.lane_gutter, Some(false));
        assert_eq!(s.appearance.concurrency_strip, None);
        assert_eq!(s.behavior.native_popups, Some(true));
    }

    #[test]
    fn every_stage_is_configurable_by_its_own_key() {
        // The point of deriving the key set from the stage table: a stage
        // added there is configurable here with no edit to this module.
        for (i, key) in STAGE_ORDER.iter().enumerate() {
            let (s, w) = parse(&format!("[colors.stage]\n{key} = \"#0a0b0c\"\n")).unwrap();
            assert!(w.is_empty(), "{key}: {w:?}");
            assert_eq!(s.palette.stage[i], Some([0x0a, 0x0b, 0x0c]), "{key}");
        }
    }

    #[test]
    fn hex_accepts_both_spellings_and_rejects_the_rest() {
        assert_eq!(parse_hex("#aabbcc").unwrap(), [0xaa, 0xbb, 0xcc]);
        assert_eq!(parse_hex("AABBCC").unwrap(), [0xaa, 0xbb, 0xcc]);
        for bad in ["#abc", "#aabbccdd", "", "#gg0000", "0x00ff00"] {
            assert!(parse_hex(bad).is_err(), "{bad} should not parse");
        }
    }
}
