/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! The settings that the Preferences window offers, and how a change to them is written to the
//! settings file: the lines that say them are changed or added, and everything else in the
//! file, comments too, is left as it was.

use std::collections::hash_map::RandomState;
use std::fs::File;
use std::fs::OpenOptions;
use std::fs::Permissions;
use std::hash::BuildHasher;
use std::io;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;

use toml_edit::DocumentMut;
use toml_edit::Item;
use toml_edit::Table;
use toml_edit::TableLike;
use toml_edit::Value;

use crate::config;
use crate::config::Scheme;
use crate::config::Settings;

/// The settings the Preferences window offers, each as a person sets it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Prefs {
    pub scheme: Scheme,
    /// The height of a timeline row, in points.
    pub row_height: f32,
    pub concurrency_strip: bool,
    pub lane_gutter: bool,
    /// Whether a popup is drawn inside the main window rather than as a window of its own.
    pub popups_inside: bool,
    /// The most the local cache may hold, in GiB. 0 is no limit.
    pub cache_max_gb: f64,
    /// The most commands the list asks a record of commands for.
    pub max_listed: usize,
}

impl Prefs {
    /// What `settings` say of them.
    pub fn of(settings: &Settings) -> Self {
        let appearance = &settings.appearance;
        Self {
            scheme: settings.scheme,
            row_height: appearance.row_height.unwrap_or(config::BUILTIN_ROW_HEIGHT),
            concurrency_strip: appearance.concurrency_strip.unwrap_or(true),
            lane_gutter: appearance.lane_gutter.unwrap_or(true),
            popups_inside: !settings.behavior.native_popups.unwrap_or(true),
            cache_max_gb: settings
                .cache
                .max_gb
                .unwrap_or(config::BUILTIN_CACHE_MAX_GB),
            max_listed: settings.commands.listed(),
        }
    }

    /// What the settings file is to say for these to hold, of what differs from `before`.
    fn changes(&self, before: &Self) -> Vec<Change> {
        let mut changes = Vec::new();
        let mut set = |differs: bool, section, key, value: String| {
            if differs {
                changes.push(Change {
                    section,
                    key,
                    value,
                });
            }
        };
        set(
            self.scheme != before.scheme,
            "colors",
            "scheme",
            format!("\"{}\"", self.scheme.name()),
        );
        // `{:?}` of a number always has its decimal point, which makes it a float in the file.
        set(
            self.row_height != before.row_height,
            "appearance",
            "row_height",
            format!("{:?}", self.row_height),
        );
        set(
            self.concurrency_strip != before.concurrency_strip,
            "appearance",
            "concurrency_strip",
            self.concurrency_strip.to_string(),
        );
        set(
            self.lane_gutter != before.lane_gutter,
            "appearance",
            "lane_gutter",
            self.lane_gutter.to_string(),
        );
        set(
            self.popups_inside != before.popups_inside,
            "behavior",
            "native_popups",
            (!self.popups_inside).to_string(),
        );
        set(
            self.cache_max_gb != before.cache_max_gb,
            "cache",
            "max_gb",
            format!("{:?}", self.cache_max_gb),
        );
        set(
            self.max_listed != before.max_listed,
            "commands",
            "max_listed",
            self.max_listed.to_string(),
        );
        changes
    }
}

/// One setting as the settings file is to say it: `key = value` under `[section]`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Change {
    section: &'static str,
    key: &'static str,
    value: String,
}

impl Change {
    /// The line that says it.
    fn line(&self) -> String {
        format!("{} = {}", self.key, self.value)
    }

    /// What a person is to do to a settings file that says `says`, for it to say this setting.
    /// Lines to add are not given: where the file has the section in another form, a second
    /// heading for it is an error, and the whole file is then not read.
    fn by_hand(&self, says: Option<&DocumentMut>) -> String {
        let Self {
            section,
            key,
            value,
        } = self;
        let said = says
            .and_then(|says| says.get(section))
            .and_then(|section| section.get(key));
        match said {
            Some(_) => format!(
                "It already sets {key} of {section}, where this window cannot reach it. \
                 Change it there to {value}."
            ),
            None => format!(
                "It does not set {key} of {section} yet. Add {} to its {section} settings.",
                self.line()
            ),
        }
    }
}

/// The section of `file` that is called `name`, in whichever form the file has it, to set a
/// setting in. A file that has no such section is given a heading for it at its end, set off
/// by an empty line from what is above it. So is a file that has only tables inside the
/// section: what is added reads as the section of a file that has only those.
fn section_of<'f>(file: &'f mut DocumentMut, name: &str) -> Option<&'f mut dyn TableLike> {
    let there = match file.get(name) {
        Some(Item::Table(inside)) => !inside.is_implicit() || inside.is_dotted(),
        said => said.is_some(),
    };
    if !there {
        // what the file ends with, after all that it says, stays above the heading
        let mut above = file.trailing().as_str()?.to_owned();
        if !above.is_empty() && !above.ends_with('\n') {
            above.push('\n');
        }
        let says_nothing = file.is_empty() && above.is_empty();
        let set_off = above
            .lines()
            .next_back()
            .is_some_and(|last| last.trim().is_empty());
        if !says_nothing && !set_off {
            above.push('\n');
        }
        file.set_trailing("");
        let heading = file.entry(name).or_insert(Item::Table(Table::new()));
        let heading = heading.as_table_mut()?;
        // a section that was there only as what its tables are inside of has a heading now:
        // the next setting goes under it, and nothing is put above it a second time
        heading.set_implicit(false);
        // after every table that the file has
        heading.set_position(Some(isize::MAX));
        heading.decor_mut().set_prefix(above);
    }
    file.get_mut(name)?.as_table_like_mut()
}

/// `text`, the text of a settings file, with each of `changes` made, or `None` if one cannot
/// be made. A setting that the file says is changed where it is said, in whatever form, and
/// what stands around its value stays: the space, and the comment that follows it. One that
/// the file does not say is added to its section, after what the section holds. Everything
/// else is left as it is.
fn edited(text: &str, changes: &[Change]) -> Option<String> {
    let mut file: DocumentMut = text.parse().ok()?;
    for change in changes {
        let mut value: Value = change.value.parse().ok()?;
        let section = section_of(&mut file, change.section)?;
        match section.get_mut(change.key) {
            Some(Item::Value(said)) => {
                *value.decor_mut() = said.decor().clone();
                *said = value;
            }
            // a table of that name, which no setting is
            Some(_) => return None,
            None => {
                section.insert(change.key, Item::Value(value));
            }
        }
    }
    let new = file.to_string();
    // `toml_edit` ends each line that it writes as Unix does
    Some(if text.contains("\r\n") {
        new.replace("\r\n", "\n").replace('\n', "\r\n")
    } else {
        new
    })
}

/// Why preferences were not saved. In every case the settings file is as it was.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NotSaved {
    /// The file cannot be read at all: why.
    Unreadable(String),
    /// The file has an error that is to be put right first: where.
    Faulty(String),
    /// The file is written in a way that these changes cannot safely be made to: what is to
    /// be done to it by hand, a line for each setting.
    NotEditable(Vec<String>),
    /// The file could not be written: why.
    NotWritten(String),
}

impl NotSaved {
    /// What to tell the person.
    pub fn says(&self) -> String {
        match self {
            Self::Unreadable(why) => format!(
                "The settings file cannot be read, so it is left as it is: {why}. Put that \
                 right, or remove the file, and open Preferences again."
            ),
            Self::Faulty(wrong) => format!(
                "The settings file has an error, so it is left as it is: {wrong}. Put that \
                 right, or remove the file, and open Preferences again."
            ),
            Self::NotEditable(lines) => format!(
                "The settings file is written in a way that cannot be changed safely from \
                 here, so it is left as it is. To make the change, edit it by hand:\n{}",
                lines.join("\n")
            ),
            Self::NotWritten(why) => format!("The settings file could not be written: {why}."),
        }
    }
}

/// What a settings file says, as the Preferences window reads it: its text, the settings it
/// comes to, and a line for each thing in it that is not used. A file that does not exist says
/// nothing: the built-in settings hold.
fn on_file(file: &Path) -> Result<(String, Settings, Vec<String>), NotSaved> {
    let text = match std::fs::read_to_string(file) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) if e.kind() == io::ErrorKind::InvalidData => {
            let why = "it holds something that is not text";
            return Err(NotSaved::Unreadable(why.to_owned()));
        }
        Err(e) => return Err(NotSaved::Unreadable(e.to_string())),
    };
    let (mut settings, unused) =
        config::parse(&text).map_err(|e| NotSaved::Faulty(in_a_sentence(&format!("{e:#}"))))?;
    settings.source = Some(file.to_owned());
    Ok((text, settings, unused))
}

/// What `error`, the error of a settings file, says of where the error is, as it reads in a
/// sentence. Its first line gives the line and column of text that is not TOML. Of a value of
/// the wrong kind the first line says what is wrong, and the line after it names the setting:
/// both are said. The lines that draw the place do not read in a sentence, and are left out.
fn in_a_sentence(error: &str) -> String {
    let mut lines = error.lines();
    let first = lines.next().unwrap_or_default();
    match lines.next().filter(|line| line.starts_with("in `")) {
        Some(setting) => format!("{first}, {setting}"),
        None => first.to_owned(),
    }
}

/// The preferences that the settings file `file` holds.
pub fn read(file: &Path) -> Result<Prefs, NotSaved> {
    on_file(file).map(|(_, settings, _)| Prefs::of(&settings))
}

/// What the settings file `file` says that is not used, a line for each: a section or a key
/// that this retrace does not know, a number that its setting cannot take. The preferences
/// show the built-in setting in place of such a number. A file that cannot be read, or that
/// has an error, has no such lines: [`read`] says what is wrong with it.
pub fn unused(file: &Path) -> Vec<String> {
    on_file(file)
        .map(|(_, _, unused)| unused)
        .unwrap_or_default()
}

/// Writes to the settings file `file` what makes `wanted` hold, of what differs from `before`,
/// which is what the file said when the person began. Gives the settings the file then holds,
/// to put in use. The file is written only if it then says what was asked: one that would not
/// is left as it was.
pub fn save(file: &Path, before: &Prefs, wanted: &Prefs) -> Result<Settings, NotSaved> {
    let changes = wanted.changes(before);
    let (text, settings, _) = on_file(file)?;
    if changes.is_empty() {
        return Ok(settings);
    }
    let by_hand = || {
        let says = text.parse::<DocumentMut>().ok();
        let lines = changes.iter().map(|change| change.by_hand(says.as_ref()));
        NotSaved::NotEditable(lines.collect())
    };
    let new = edited(&text, &changes).ok_or_else(by_hand)?;
    let (mut settings, _) = config::parse(&new).map_err(|_| by_hand())?;
    // what the file would now say of each setting that was to change
    let holds = wanted.changes(&Prefs::of(&settings));
    if changes.iter().any(|change| {
        holds
            .iter()
            .any(|still| (still.section, still.key) == (change.section, change.key))
    }) {
        return Err(by_hand());
    }
    write(file, &new).map_err(|e| NotSaved::NotWritten(e.to_string()))?;
    settings.source = Some(file.to_owned());
    Ok(settings)
}

/// Puts `text` in `file` whole or not at all: it is written beside the file and moved over it.
/// A link is written through, so that a settings file kept elsewhere stays a link, and the
/// file keeps the permissions it has. An error names the file.
fn write(file: &Path, text: &str) -> io::Result<()> {
    let file = linked_to(file);
    put_in_place(&file, |new| put(text, new))
        .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", file.display())))
}

/// The file that `file` is a link to, through every link on the way, whether or not that file
/// is there yet. `file` itself, where it is no link.
fn linked_to(file: &Path) -> PathBuf {
    // more links than any real chain has: links that lead back to themselves end here, and
    // the write then fails on them
    const FOLLOWED: usize = 40;
    let mut file = file.to_owned();
    for _ in 0..FOLLOWED {
        let Ok(to) = std::fs::read_link(&file) else {
            break;
        };
        // what a link names is looked for from where the link is
        file = match file.parent() {
            Some(dir) => dir.join(to),
            None => to,
        };
    }
    file
}

/// Puts in the place of `file` a new file that `fill` writes. A file that is there and is not
/// this person's to write is left alone.
fn put_in_place(file: &Path, fill: impl FnOnce(&mut File) -> io::Result<()>) -> io::Result<()> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let there = match std::fs::metadata(file) {
        Ok(there) => Some(there),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    // Moving a file over another asks only for a directory that can be written to. A file is
    // replaced only where it could have been written to itself.
    if let Some(there) = there.as_ref().filter(|there| there.is_file()) {
        if there.permissions().readonly() {
            let read_only = "it is read-only";
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, read_only));
        }
        OpenOptions::new().write(true).open(file)?;
    }
    let had = there.map(|there| there.permissions());
    let (beside, mut new) = made_beside(file, had.as_ref())?;
    let moved = fill(&mut new)
        .and_then(|()| had.map_or(Ok(()), |had| new.set_permissions(had)))
        .and_then(|()| std::fs::rename(&beside, file));
    if moved.is_err() {
        // nothing is left behind of a file that did not get there
        std::fs::remove_file(&beside).ok();
    }
    moved
}

/// Makes the file that is to take the place of `file`, beside it and empty. Its name cannot
/// be guessed, so nothing can have been put there for it to be written into. It is made
/// with no more than the permissions `had`, those of the file that is there: a file that
/// only its owner may read is at no moment one that others may read.
fn made_beside(file: &Path, had: Option<&Permissions>) -> io::Result<(PathBuf, File)> {
    let mut beside = file.as_os_str().to_owned();
    // the standard library takes the keys of each `RandomState` from the system's random
    // numbers
    let unguessable = RandomState::new().hash_one(file);
    beside.push(format!(".{unguessable:016x}.tmp"));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    if let Some(had) = had {
        no_more_open_than(had, &mut options);
    }
    let new = options.open(&beside)?;
    Ok((PathBuf::from(beside), new))
}

/// Has `options` make a file that no more people may read or write than `had` allows.
#[cfg(unix)]
fn no_more_open_than(had: &Permissions, options: &mut OpenOptions) {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::fs::PermissionsExt;
    options.mode(had.mode() & 0o777);
}

/// A file is made here with the permissions of its directory, whatever `had` are.
#[cfg(not(unix))]
fn no_more_open_than(_had: &Permissions, _options: &mut OpenOptions) {}

/// A file whose text can be made to reach the disk.
trait OnDisk: Write {
    fn reach_the_disk(&self) -> io::Result<()>;
}

impl OnDisk for File {
    fn reach_the_disk(&self) -> io::Result<()> {
        self.sync_all()
    }
}

/// Writes `text` to `new`, a new file, and has it reach the disk. A file that is moved into
/// its place before its text is on the disk can be found empty after a loss of power.
fn put(text: &str, new: &mut impl OnDisk) -> io::Result<()> {
    new.write_all(text.as_bytes())?;
    new.reach_the_disk()
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::sync::atomic::AtomicU64;
    use std::sync::atomic::Ordering;

    use super::*;

    /// A directory of the test's own, removed when dropped.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "retrace-prefs-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        /// A settings file there that holds `text`.
        fn file(&self, text: &str) -> PathBuf {
            let file = self.0.join("config.toml");
            std::fs::write(&file, text).unwrap();
            file
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    fn builtin() -> Prefs {
        Prefs::of(&Settings::builtin())
    }

    fn change(section: &'static str, key: &'static str, value: &str) -> Change {
        Change {
            section,
            key,
            value: value.to_owned(),
        }
    }

    /// `text` with `changes` made: a text of settings that they can be made to.
    fn edited(text: &str, changes: &[Change]) -> String {
        super::edited(text, changes).unwrap_or_else(|| panic!("no change is made to {text}"))
    }

    #[test]
    fn the_built_in_settings_are_what_a_person_starts_from() {
        assert_eq!(
            builtin(),
            Prefs {
                scheme: Scheme::Default,
                row_height: 11.0,
                concurrency_strip: true,
                lane_gutter: true,
                popups_inside: false,
                cache_max_gb: 20.0,
                max_listed: 1000,
            }
        );
        let (said, _) = config::parse(
            "[colors]\nscheme = \"color-vision-deficiency\"\n[appearance]\nrow_height = 20\n\
             concurrency_strip = false\nlane_gutter = false\n[behavior]\nnative_popups = false\n\
             [cache]\nmax_gb = 2.5\n[commands]\nmax_listed = 250\n",
        )
        .unwrap();
        assert_eq!(
            Prefs::of(&said),
            Prefs {
                scheme: Scheme::ColorVisionDeficiency,
                row_height: 20.0,
                concurrency_strip: false,
                lane_gutter: false,
                popups_inside: true,
                cache_max_gb: 2.5,
                max_listed: 250,
            }
        );
    }

    #[test]
    fn only_what_differs_is_to_be_written() {
        let before = builtin();
        assert!(before.changes(&before).is_empty());
        let wanted = Prefs {
            scheme: Scheme::ColorVisionDeficiency,
            popups_inside: true,
            ..before
        };
        assert_eq!(
            wanted.changes(&before),
            [
                change("colors", "scheme", "\"color-vision-deficiency\""),
                // the file says it the other way round
                change("behavior", "native_popups", "false"),
            ]
        );
        let all = Prefs {
            scheme: Scheme::ColorVisionDeficiency,
            row_height: 20.0,
            concurrency_strip: false,
            lane_gutter: false,
            popups_inside: true,
            cache_max_gb: 0.0,
            max_listed: 250,
        };
        assert_eq!(
            all.changes(&before),
            [
                change("colors", "scheme", "\"color-vision-deficiency\""),
                // a number is written with its decimal point
                change("appearance", "row_height", "20.0"),
                change("appearance", "concurrency_strip", "false"),
                change("appearance", "lane_gutter", "false"),
                change("behavior", "native_popups", "false"),
                change("cache", "max_gb", "0.0"),
                // a whole number, and written as one
                change("commands", "max_listed", "250"),
            ]
        );
        assert_eq!(
            before.changes(&all)[0],
            change("colors", "scheme", "\"default\"")
        );
        let half = Prefs {
            row_height: 12.5,
            ..before
        };
        assert_eq!(
            half.changes(&before),
            [change("appearance", "row_height", "12.5")]
        );
    }

    #[test]
    fn a_setting_is_changed_on_the_line_that_says_it() {
        let text = "# my settings\n\
                    [appearance]\n\
                    \x20 row_height = 12.0   # tall rows\n\
                    lane_gutter = false\n\
                    \n\
                    [colors]\n\
                    scheme = 'default'  # not \"color-vision-deficiency\" # yet\n\
                    [links]\n\
                    build = \"https://example.com/#{id}\" # a `#` in a value\n";
        let new = edited(
            text,
            &[
                change("appearance", "row_height", "20.0"),
                change("colors", "scheme", "\"color-vision-deficiency\""),
            ],
        );
        assert_eq!(
            new,
            "# my settings\n\
             [appearance]\n\
             \x20 row_height = 20.0   # tall rows\n\
             lane_gutter = false\n\
             \n\
             [colors]\n\
             scheme = \"color-vision-deficiency\"  # not \"color-vision-deficiency\" # yet\n\
             [links]\n\
             build = \"https://example.com/#{id}\" # a `#` in a value\n"
        );
    }

    #[test]
    fn a_setting_that_is_not_said_is_added_after_the_last_one_of_its_section() {
        let text = "[appearance]\n\
                    # how tall\n\
                    row_height = 12.0\n\
                    \n\
                    # the cache\n\
                    [cache]\n\
                    max_gb = 5\n";
        assert_eq!(
            edited(text, &[change("appearance", "lane_gutter", "false")]),
            "[appearance]\n\
             # how tall\n\
             row_height = 12.0\n\
             lane_gutter = false\n\
             \n\
             # the cache\n\
             [cache]\n\
             max_gb = 5\n"
        );
        // a section with no setting in it yet: under its heading
        assert_eq!(
            edited(
                "[appearance] # the view\n# nothing yet\n[cache]\n",
                &[change("appearance", "lane_gutter", "false")]
            ),
            "[appearance] # the view\nlane_gutter = false\n# nothing yet\n[cache]\n"
        );
        // the last section of a file whose last line has no ending
        assert_eq!(
            edited("[cache]\nmax_gb = 5", &[change("cache", "other", "1")]),
            "[cache]\nmax_gb = 5\nother = 1\n"
        );
        assert_eq!(
            edited("[cache]", &[change("cache", "max_gb", "5.0")]),
            "[cache]\nmax_gb = 5.0\n"
        );
    }

    #[test]
    fn a_section_that_is_not_there_is_added_at_the_end() {
        assert_eq!(
            edited(
                "",
                &[change("colors", "scheme", "\"color-vision-deficiency\"")]
            ),
            "[colors]\nscheme = \"color-vision-deficiency\"\n"
        );
        // set off by an empty line, after a last line that is given its ending
        assert_eq!(
            edited(
                "[cache]\nmax_gb = 5",
                &[
                    change("appearance", "row_height", "20.0"),
                    change("appearance", "lane_gutter", "false"),
                ]
            ),
            "[cache]\nmax_gb = 5\n\n[appearance]\nrow_height = 20.0\nlane_gutter = false\n"
        );
        // no second empty line after one that is there
        assert_eq!(
            edited("[cache]\n\n", &[change("colors", "scheme", "\"default\"")]),
            "[cache]\n\n[colors]\nscheme = \"default\"\n"
        );
        // a comment that the file ends with stays where it is, above the section
        assert_eq!(
            edited(
                "[cache]\nmax_gb = 5\n# the end",
                &[change("colors", "scheme", "\"default\"")]
            ),
            "[cache]\nmax_gb = 5\n# the end\n\n[colors]\nscheme = \"default\"\n"
        );
        // A table inside the section is not the section. What is added reads as the section
        // of a file that has only the table.
        let text = "[colors.class]\nobject = \"#010203\"\n";
        let new = edited(
            text,
            &[change("colors", "scheme", "\"color-vision-deficiency\"")],
        );
        assert_eq!(
            new,
            "[colors.class]\nobject = \"#010203\"\n\n[colors]\n\
             scheme = \"color-vision-deficiency\"\n"
        );
        let (settings, warnings) = config::parse(&new).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(settings.scheme, Scheme::ColorVisionDeficiency);
        assert_eq!(settings.palette.class[0], [1, 2, 3]);
    }

    #[test]
    fn a_file_with_windows_line_endings_keeps_them() {
        assert_eq!(
            edited(
                "[appearance]\r\nrow_height = 12.0 # tall\r\n",
                &[
                    change("appearance", "row_height", "20.0"),
                    change("appearance", "lane_gutter", "false"),
                    change("cache", "max_gb", "5.0"),
                ]
            ),
            "[appearance]\r\nrow_height = 20.0 # tall\r\nlane_gutter = false\r\n\r\n[cache]\r\n\
             max_gb = 5.0\r\n"
        );
    }

    #[test]
    fn what_does_not_set_a_setting_is_not_taken_for_the_line_that_does() {
        // a setting in a comment, the same key in another section, and a key that only starts
        // the same
        let text = "[other]\n\
                    row_height = 1\n\
                    [appearance]\n\
                    # row_height = 3.0\n\
                    row_height_max = 4\n";
        assert_eq!(
            edited(text, &[change("appearance", "row_height", "20.0")]),
            "[other]\n\
             row_height = 1\n\
             [appearance]\n\
             # row_height = 3.0\n\
             row_height_max = 4\n\
             row_height = 20.0\n"
        );
        // no change is made to a text that is not TOML, or where a table has the setting's
        // name, and none is made of a value that is not TOML
        let taller = [change("appearance", "row_height", "20.0")];
        assert_eq!(super::edited("[appearance\n", &taller), None);
        assert_eq!(
            super::edited("[appearance.row_height]\nmost = 48\n", &taller),
            None
        );
        let tall = [change("appearance", "row_height", "tall")];
        assert_eq!(super::edited("[appearance]\n", &tall), None);
    }

    #[test]
    fn saving_changes_the_lines_and_gives_the_settings_to_put_in_use() {
        let scratch = Scratch::new();
        let file = scratch.file("# mine\n[appearance]\nrow_height = 12.0 # tall\n");
        let before = read(&file).unwrap();
        assert_eq!(before.row_height, 12.0);
        let wanted = Prefs {
            scheme: Scheme::ColorVisionDeficiency,
            row_height: 20.0,
            ..before
        };
        let settings = save(&file, &before, &wanted).unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "# mine\n[appearance]\nrow_height = 20.0 # tall\n\n[colors]\n\
             scheme = \"color-vision-deficiency\"\n"
        );
        assert_eq!(Prefs::of(&settings), wanted);
        assert_eq!(settings.source.as_deref(), Some(file.as_path()));
        assert_eq!(read(&file).unwrap(), wanted);
        // nothing is left beside it
        let left: Vec<_> = std::fs::read_dir(&scratch.0)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left, ["config.toml"]);
    }

    #[test]
    fn saving_makes_a_file_that_is_not_there_and_its_directory() {
        let scratch = Scratch::new();
        let file = scratch.0.join("retrace").join("config.toml");
        let before = read(&file).unwrap();
        assert_eq!(before, builtin(), "no file says nothing");
        let wanted = Prefs {
            cache_max_gb: 0.0,
            ..before
        };
        let settings = save(&file, &before, &wanted).unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "[cache]\nmax_gb = 0.0\n"
        );
        assert_eq!(settings.cache.max_gb, Some(0.0));
    }

    #[test]
    fn saving_what_the_file_says_already_writes_nothing() {
        let scratch = Scratch::new();
        let file = scratch.0.join("config.toml");
        let before = read(&file).unwrap();
        let settings = save(&file, &before, &before).unwrap();
        assert!(!file.exists(), "no file is made to say nothing");
        assert_eq!(Prefs::of(&settings), before);
    }

    /// The file may have been changed by hand since the window read it. What was changed in
    /// the window is written, and the rest of the file is as the person left it.
    #[test]
    fn a_change_made_to_the_file_meanwhile_is_kept() {
        let scratch = Scratch::new();
        let file = scratch.file("[appearance]\nrow_height = 12.0\n");
        let before = read(&file).unwrap();
        std::fs::write(
            &file,
            "[appearance]\nrow_height = 30.0\nlane_gutter = false\n",
        )
        .unwrap();
        let wanted = Prefs {
            scheme: Scheme::ColorVisionDeficiency,
            ..before
        };
        let settings = save(&file, &before, &wanted).unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "[appearance]\nrow_height = 30.0\nlane_gutter = false\n\n[colors]\n\
             scheme = \"color-vision-deficiency\"\n"
        );
        assert_eq!(settings.appearance.row_height, Some(30.0));
        assert_eq!(settings.scheme, Scheme::ColorVisionDeficiency);
    }

    /// A file may also call the scheme `colorblind`. It is left to call it that for as long as
    /// the scheme is not changed, and a scheme that is changed is written by its name.
    #[test]
    fn a_file_that_calls_the_scheme_colorblind_says_so_until_the_scheme_is_changed() {
        let scratch = Scratch::new();
        let text = "[colors]\nscheme = \"colorblind\" # mine\n[appearance]\nrow_height = 12.0\n";
        let file = scratch.file(text);
        let said = || std::fs::read_to_string(&file).unwrap();
        let before = read(&file).unwrap();
        assert_eq!(before.scheme, Scheme::ColorVisionDeficiency);

        // nothing is changed, and then another setting is
        save(&file, &before, &before).unwrap();
        assert_eq!(said(), text);
        let taller = Prefs {
            row_height: 20.0,
            ..before
        };
        let settings = save(&file, &before, &taller).unwrap();
        assert_eq!(
            said(),
            "[colors]\nscheme = \"colorblind\" # mine\n[appearance]\nrow_height = 20.0\n"
        );
        assert_eq!(settings.scheme, Scheme::ColorVisionDeficiency);

        // the scheme is changed, and changed back
        let built_in = Prefs {
            scheme: Scheme::Default,
            ..taller
        };
        save(&file, &taller, &built_in).unwrap();
        assert_eq!(
            said(),
            "[colors]\nscheme = \"default\" # mine\n[appearance]\nrow_height = 20.0\n"
        );
        save(&file, &built_in, &taller).unwrap();
        assert_eq!(
            said(),
            "[colors]\nscheme = \"color-vision-deficiency\" # mine\n[appearance]\n\
             row_height = 20.0\n"
        );
    }

    #[test]
    fn a_file_with_an_error_is_left_as_it_is() {
        let scratch = Scratch::new();
        let text = "[appearance\nrow_height = 12.0\n";
        let file = scratch.file(text);
        // where the error is, and not the lines that draw the place
        assert_eq!(
            read(&file),
            Err(NotSaved::Faulty(
                "TOML parse error at line 1, column 12".to_owned()
            ))
        );
        let wanted = Prefs {
            row_height: 20.0,
            ..builtin()
        };
        let not_saved = save(&file, &builtin(), &wanted).unwrap_err();
        assert_eq!(
            not_saved.says(),
            "The settings file has an error, so it is left as it is: TOML parse error at line 1, \
             column 12. Put that right, or remove the file, and open Preferences again."
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
    }

    /// A value of the wrong kind is an error of the whole file, as text that is not TOML is. The
    /// person is told which setting has it: the file may be long, and a name that is not
    /// known is no error to look for.
    #[test]
    fn a_value_of_the_wrong_kind_is_told_with_the_setting_that_has_it() {
        let scratch = Scratch::new();
        let text =
            "[cache]\nmax_gb = 40\n[later]\nmost = 250\n[appearance]\nrow_height = \"tall\"\n";
        let file = scratch.file(text);
        let not_read = read(&file).unwrap_err();
        assert_eq!(
            not_read,
            NotSaved::Faulty(
                "invalid type: string \"tall\", expected f32, in `appearance.row_height`"
                    .to_owned()
            )
        );
        assert_eq!(
            not_read.says(),
            "The settings file has an error, so it is left as it is: invalid type: string \
             \"tall\", expected f32, in `appearance.row_height`. Put that right, or remove the \
             file, and open Preferences again."
        );
        assert_eq!(unused(&file), Vec::<String>::new());
        let wanted = Prefs {
            cache_max_gb: 5.0,
            ..builtin()
        };
        assert_eq!(save(&file, &builtin(), &wanted).unwrap_err(), not_read);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
    }

    /// A file that cannot be read at all has no error to put right in it: it is said to be
    /// what it is.
    #[test]
    fn a_file_that_cannot_be_read_is_not_said_to_have_an_error() {
        let scratch = Scratch::new();
        let file = scratch.0.join("config.toml");
        std::fs::write(&file, [b'[', 0xff, 0xfe, b']']).unwrap();
        let not_read = read(&file).unwrap_err();
        assert_eq!(
            not_read,
            NotSaved::Unreadable("it holds something that is not text".to_owned())
        );
        assert_eq!(
            not_read.says(),
            "The settings file cannot be read, so it is left as it is: it holds something that \
             is not text. Put that right, or remove the file, and open Preferences again."
        );
        assert_eq!(save(&file, &builtin(), &builtin()).unwrap_err(), not_read);
    }

    /// A file can say a setting in other ways than on a line of its own under the heading of
    /// its section. The setting is changed where it is said, one that is not said is added to
    /// the section in the form the file has it, and the rest of the file is as it was.
    #[test]
    fn a_setting_is_changed_or_added_in_whatever_form_the_file_has_its_section() {
        let wanted = Prefs {
            scheme: Scheme::Default,
            row_height: 20.0,
            lane_gutter: false,
            ..builtin()
        };
        for (text, saved) in [
            // the setting by its whole name, outside its section
            (
                "appearance.row_height = 12.0\n[links]\n# the end\n",
                "appearance.row_height = 20.0\nappearance.lane_gutter = false\n[links]\n\
                 # the end\n",
            ),
            // the section on one line: the space that stood before its closing brace stays
            // where it stood
            (
                "appearance = { row_height = 12.0 }\n",
                "appearance = { row_height = 20.0 , lane_gutter = false }\n",
            ),
            // the key in quotes
            (
                "[appearance]\n\"row_height\" = 12.0 # tall\n",
                "[appearance]\n\"row_height\" = 20.0 # tall\nlane_gutter = false\n",
            ),
            // a value that goes on over the next line
            (
                "[colors]\nscheme = \"\"\"\ncolor-vision-deficiency\"\"\"\n[appearance]\n\
                 row_height = 12.0\n",
                "[colors]\nscheme = \"default\"\n[appearance]\nrow_height = 20.0\n\
                 lane_gutter = false\n",
            ),
        ] {
            let scratch = Scratch::new();
            let file = scratch.file(text);
            let before = read(&file).unwrap_or_else(|e| panic!("{text}: {e:?}"));
            let settings =
                save(&file, &before, &wanted).unwrap_or_else(|e| panic!("{text}: {e:?}"));
            assert_eq!(std::fs::read_to_string(&file).unwrap(), saved, "{text}");
            assert_eq!(Prefs::of(&settings), wanted, "{text}");
        }
    }

    /// A section that the file has only tables inside of gets one heading, however many of its
    /// settings are added, and what the file ended with stays above that heading. Every line
    /// that the file had is still there.
    #[test]
    fn settings_added_to_a_section_that_had_only_tables_keep_what_the_file_ended_with() {
        let both = [
            change("appearance", "row_height", "20.0"),
            change("appearance", "lane_gutter", "false"),
        ];
        for (text, saved) in [
            (
                "[appearance.foo]\nx = 1\n# note\n",
                "[appearance.foo]\nx = 1\n# note\n\n[appearance]\nrow_height = 20.0\n\
                 lane_gutter = false\n",
            ),
            // two such tables, with a comment between them and one after
            (
                "[appearance.foo]\nx = 1\n# mid\n[appearance.bar]\ny = 2\n# end\n",
                "[appearance.foo]\nx = 1\n# mid\n[appearance.bar]\ny = 2\n# end\n\n\
                 [appearance]\nrow_height = 20.0\nlane_gutter = false\n",
            ),
            // a comment inside the table, and none after it
            (
                "[appearance.foo]\n# inside\nx = 1\n",
                "[appearance.foo]\n# inside\nx = 1\n\n[appearance]\nrow_height = 20.0\n\
                 lane_gutter = false\n",
            ),
            // lines that end as Windows ends them
            (
                "[appearance.foo]\r\nx = 1\r\n# note\r\n",
                "[appearance.foo]\r\nx = 1\r\n# note\r\n\r\n[appearance]\r\n\
                 row_height = 20.0\r\nlane_gutter = false\r\n",
            ),
        ] {
            assert_eq!(edited(text, &both), saved, "{text}");
        }
    }

    /// A file whose last line is a comment with no end of line keeps that comment last where
    /// the section is said by whole names, and a table that follows the section's own heading
    /// keeps the comment after it.
    #[test]
    fn a_comment_that_ends_the_file_stays_where_it_is() {
        let both = [
            change("appearance", "row_height", "20.0"),
            change("appearance", "lane_gutter", "false"),
        ];
        for (text, saved) in [
            (
                "appearance.row_height = 12.0 # x\n# end",
                "appearance.row_height = 20.0 # x\nappearance.lane_gutter = false\n# end",
            ),
            (
                "[appearance]\nrow_height = 12.0\n[appearance.foo]\nx = 1\n# end\n",
                "[appearance]\nrow_height = 20.0\nlane_gutter = false\n[appearance.foo]\n\
                 x = 1\n# end\n",
            ),
            (
                "[appearance.foo]\nx = 1\n[appearance]\nrow_height = 12.0\n# end\n",
                "[appearance.foo]\nx = 1\n[appearance]\nrow_height = 20.0\n\
                 lane_gutter = false\n# end\n",
            ),
        ] {
            assert_eq!(edited(text, &both), saved, "{text}");
        }
    }

    /// A file that reads without error after the change, but not as what was asked, is not
    /// written either: a row height that the settings refuse is such a change.
    #[test]
    fn a_change_that_would_not_hold_is_not_written() {
        let scratch = Scratch::new();
        let text = "[appearance]\nrow_height = 12.0\n";
        let file = scratch.file(text);
        let before = read(&file).unwrap();
        let wanted = Prefs {
            row_height: 1000.0,
            lane_gutter: false,
            ..before
        };
        let not_saved = save(&file, &before, &wanted).unwrap_err();
        assert_eq!(
            not_saved,
            NotSaved::NotEditable(
                [
                    "It already sets row_height of appearance, where this window cannot reach \
                     it. Change it there to 1000.0.",
                    "It does not set lane_gutter of appearance yet. Add lane_gutter = false to \
                     its appearance settings.",
                ]
                .map(str::to_owned)
                .to_vec()
            )
        );
        assert_eq!(
            not_saved.says(),
            "The settings file is written in a way that cannot be changed safely from here, so \
             it is left as it is. To make the change, edit it by hand:\n\
             It already sets row_height of appearance, where this window cannot reach it. \
             Change it there to 1000.0.\n\
             It does not set lane_gutter of appearance yet. Add lane_gutter = false to its \
             appearance settings."
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
    }

    /// A value that goes on over several lines can hold a line that reads as a heading, and
    /// lines that read as settings under it.
    const HEADING_IN_A_VALUE: &str = "[links]\n\
                                      build = \"\"\"\n\
                                      [appearance]\n\
                                      row_height = 12.0\n\
                                      https://example.com/{id}\"\"\"\n\
                                      [appearance]\n\
                                      row_height = 12.0\n";

    /// The setting is changed under the heading of its section, and the value is as it was.
    #[test]
    fn a_heading_inside_a_value_is_not_taken_for_the_section() {
        let scratch = Scratch::new();
        let file = scratch.file(HEADING_IN_A_VALUE);
        let before = read(&file).unwrap();
        assert_eq!(before.row_height, 12.0);
        let wanted = Prefs {
            row_height: 20.0,
            ..before
        };
        let settings = save(&file, &before, &wanted).unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            HEADING_IN_A_VALUE.replace(
                "{id}\"\"\"\n[appearance]\nrow_height = 12.0\n",
                "{id}\"\"\"\n[appearance]\nrow_height = 20.0\n",
            )
        );
        assert_eq!(settings.appearance.row_height, Some(20.0));
        assert_eq!(
            settings.links.build.as_deref(),
            Some("[appearance]\nrow_height = 12.0\nhttps://example.com/{id}")
        );
    }

    /// A file that says what this retrace does not use is no file with an error: it is read,
    /// what is not used is told, and a save leaves those lines as they are.
    #[test]
    fn what_a_file_says_that_is_not_used_is_told_and_is_saved_around() {
        let scratch = Scratch::new();
        let text = "[cache]\nmax_gb = 40\n\n# of a newer retrace\n[later]\nmost = 250\n\
                    [commands]\nmax_listed = 7\n";
        let file = scratch.file(text);
        let before = read(&file).unwrap();
        assert_eq!(
            before,
            Prefs {
                cache_max_gb: 40.0,
                max_listed: 1000,
                ..builtin()
            },
            "the rest of the file holds, and the number that is not used is the built-in one"
        );
        let later = "this retrace knows no section `[later]` (it knows the sections colors, \
                     appearance, behavior, links, cache, commands), so it is not used";
        let seven = "[commands] max_listed: 7 is outside 10 to 5000, so it is not used";
        assert_eq!(unused(&file), [later, seven]);

        let wanted = Prefs {
            row_height: 20.0,
            ..before
        };
        let settings = save(&file, &before, &wanted).unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            format!("{text}\n[appearance]\nrow_height = 20.0\n")
        );
        assert_eq!(settings.cache.max_gb, Some(40.0));
        assert_eq!(
            unused(&file),
            [later, seven],
            "what was not used is as it was"
        );

        let wanted = Prefs {
            max_listed: 20,
            ..wanted
        };
        let settings = save(&file, &Prefs::of(&settings), &wanted).unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "[cache]\nmax_gb = 40\n\n# of a newer retrace\n[later]\nmost = 250\n\
             [commands]\nmax_listed = 20\n\n[appearance]\nrow_height = 20.0\n"
        );
        assert_eq!(settings.commands.listed(), 20);
        assert_eq!(
            unused(&file),
            [later],
            "the number is one the setting takes now"
        );

        // of a file with an error, `read` says what is wrong
        let file = scratch.file("[cache\n");
        assert_eq!(unused(&file), Vec::<String>::new());
        assert!(matches!(read(&file), Err(NotSaved::Faulty(_))));
    }

    #[test]
    fn a_settings_file_that_cannot_be_read_is_not_saved_to() {
        let scratch = Scratch::new();
        // a file where the settings file's directory is to be
        let in_the_way = scratch.file("not a directory");
        let file = in_the_way.join("config.toml");
        let wanted = Prefs {
            row_height: 20.0,
            ..builtin()
        };
        let not_saved = save(&file, &builtin(), &wanted).unwrap_err();
        // Windows says of a file under a file that it is not there, as of any file that is
        // yet to be made, and the save then fails where it makes the directory.
        let told = match not_saved {
            NotSaved::Unreadable(_) => cfg!(not(windows)),
            NotSaved::NotWritten(_) => cfg!(windows),
            _ => false,
        };
        assert!(told, "{not_saved:?}");
        assert_eq!(
            std::fs::read_to_string(&in_the_way).unwrap(),
            "not a directory"
        );
    }

    /// A file that is not there reads as one that says nothing. Where it then cannot be made,
    /// the save says so.
    #[cfg(unix)]
    #[test]
    fn a_settings_file_that_cannot_be_written_says_why() {
        let scratch = Scratch::new();
        // a link to nowhere where the settings file's directory is to be: nothing is found
        // under it, and no directory can be made of it
        let nowhere = scratch.0.join("nowhere");
        std::os::unix::fs::symlink(scratch.0.join("gone"), &nowhere).unwrap();
        let file = nowhere.join("config.toml");
        let before = read(&file).unwrap();
        assert_eq!(before, builtin());
        let wanted = Prefs {
            row_height: 20.0,
            ..before
        };
        let not_saved = save(&file, &before, &wanted).unwrap_err();
        assert!(
            matches!(not_saved, NotSaved::NotWritten(_)),
            "{not_saved:?}"
        );
        let begins = format!(
            "The settings file could not be written: {}: ",
            file.display()
        );
        assert!(
            not_saved.says().starts_with(&begins),
            "{}",
            not_saved.says()
        );
    }

    /// A file that does not get to its place leaves nothing beside it.
    #[test]
    fn a_write_that_fails_leaves_nothing_behind() {
        let scratch = Scratch::new();
        // a directory with something in it, where the file is to be: nothing can be moved
        // over it
        let file = scratch.0.join("config.toml");
        std::fs::create_dir_all(file.join("inside")).unwrap();
        assert!(write(&file, "[cache]\n").is_err());
        let left: Vec<_> = std::fs::read_dir(&scratch.0)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left, ["config.toml"]);
        assert!(file.join("inside").is_dir());
    }

    /// A file that could not be written whole leaves nothing beside the settings file
    /// either, and the settings file is as it was.
    #[test]
    fn a_new_file_that_cannot_be_written_whole_is_removed() {
        let scratch = Scratch::new();
        let file = scratch.file("[cache]\nmax_gb = 5\n");
        let no_room = |new: &mut File| {
            new.write_all(b"[cache]\nmax")?;
            Err(io::Error::other("no room"))
        };
        assert_eq!(
            put_in_place(&file, no_room).unwrap_err().to_string(),
            "no room"
        );
        let left: Vec<_> = std::fs::read_dir(&scratch.0)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left, ["config.toml"]);
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "[cache]\nmax_gb = 5\n"
        );
    }

    /// What is written to a file, and when it is made to reach the disk.
    #[derive(Default)]
    struct Watched {
        done: RefCell<Vec<String>>,
        /// Whether the disk refuses.
        fails: bool,
    }

    impl Write for Watched {
        fn write(&mut self, text: &[u8]) -> io::Result<usize> {
            let wrote = format!("wrote {:?}", String::from_utf8_lossy(text));
            self.done.get_mut().push(wrote);
            Ok(text.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl OnDisk for Watched {
        fn reach_the_disk(&self) -> io::Result<()> {
            self.done.borrow_mut().push("reached the disk".to_owned());
            if self.fails {
                Err(io::Error::other("the disk refused"))
            } else {
                Ok(())
            }
        }
    }

    /// The new file is moved into place only after its text has reached the disk: a text
    /// that did not is an error, and what fails is not moved.
    #[test]
    fn the_text_of_a_new_file_is_to_reach_the_disk() {
        let mut new = Watched::default();
        put("[cache]\n", &mut new).unwrap();
        assert_eq!(
            new.done.into_inner(),
            ["wrote \"[cache]\\n\"", "reached the disk"]
        );
        let mut refused = Watched {
            fails: true,
            ..Watched::default()
        };
        assert_eq!(
            put("[cache]\n", &mut refused).unwrap_err().to_string(),
            "the disk refused"
        );
    }

    /// A file can be replaced wherever its directory can be written to. One that is
    /// read-only is not.
    #[test]
    fn a_settings_file_that_is_read_only_is_left_alone() {
        let scratch = Scratch::new();
        let text = "[cache]\nmax_gb = 5\n";
        let file = scratch.file(text);
        let mut read_only = std::fs::metadata(&file).unwrap().permissions();
        read_only.set_readonly(true);
        std::fs::set_permissions(&file, read_only).unwrap();

        let before = read(&file).unwrap();
        let wanted = Prefs {
            cache_max_gb: 7.5,
            ..before
        };
        let not_saved = save(&file, &before, &wanted).unwrap_err();
        assert_eq!(
            not_saved.says(),
            format!(
                "The settings file could not be written: {}: it is read-only.",
                file.display()
            )
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
        assert!(std::fs::metadata(&file).unwrap().permissions().readonly());
        let left: Vec<_> = std::fs::read_dir(&scratch.0)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left, ["config.toml"]);
    }

    /// A file that others may write to and this person may not, as one that belongs to
    /// someone else is.
    #[cfg(unix)]
    #[test]
    fn a_settings_file_that_this_person_may_not_write_to_is_left_alone() {
        use std::os::unix::fs::PermissionsExt;

        let scratch = Scratch::new();
        let text = "[cache]\nmax_gb = 5\n";
        let file = scratch.file(text);
        // its group may write to it, and its owner, who runs this test, may not
        std::fs::set_permissions(&file, Permissions::from_mode(0o464)).unwrap();
        if OpenOptions::new().write(true).open(&file).is_ok() {
            // permissions do not hold whoever runs this test: an administrator
            return;
        }

        let before = read(&file).unwrap();
        let wanted = Prefs {
            cache_max_gb: 7.5,
            ..before
        };
        let not_saved = save(&file, &before, &wanted).unwrap_err();
        let begins = format!(
            "The settings file could not be written: {}: ",
            file.display()
        );
        assert!(
            not_saved.says().starts_with(&begins),
            "{}",
            not_saved.says()
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o464);
    }

    /// The file that takes the settings file's place holds what the settings file holds. It
    /// is never open to more people than the settings file is, and its name is not one that
    /// can be known beforehand.
    #[cfg(unix)]
    #[test]
    fn the_file_beside_is_made_as_private_as_the_settings_file_under_a_name_of_its_own() {
        use std::os::unix::fs::PermissionsExt;

        let scratch = Scratch::new();
        let file = scratch.file("[cache]\nmax_gb = 5\n");
        std::fs::set_permissions(&file, Permissions::from_mode(0o600)).unwrap();
        let had = std::fs::metadata(&file).unwrap().permissions();

        let (beside, _new) = made_beside(&file, Some(&had)).unwrap();
        let mode = std::fs::metadata(&beside).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "as it is made, before it is written");
        assert_eq!(beside.parent(), file.parent());

        // another is made while the first is there, under another name
        let (other, _new) = made_beside(&file, Some(&had)).unwrap();
        assert_ne!(other, beside);
        for made in [&beside, &other] {
            let name = made.file_name().unwrap().to_str().unwrap();
            let own = name
                .strip_prefix("config.toml.")
                .and_then(|rest| rest.strip_suffix(".tmp"))
                .unwrap_or_else(|| panic!("{name}"));
            assert_eq!(own.len(), 16, "{name}");
        }
    }

    /// A settings file is often a link to a file kept with a person's other settings.
    #[cfg(unix)]
    #[test]
    fn a_settings_file_that_is_a_link_stays_one_and_keeps_its_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let scratch = Scratch::new();
        let kept = scratch.0.join("kept-elsewhere.toml");
        std::fs::write(&kept, "[cache]\nmax_gb = 5\n").unwrap();
        std::fs::set_permissions(&kept, std::fs::Permissions::from_mode(0o600)).unwrap();
        let file = scratch.0.join("config.toml");
        std::os::unix::fs::symlink(&kept, &file).unwrap();

        let before = read(&file).unwrap();
        let wanted = Prefs {
            cache_max_gb: 7.5,
            ..before
        };
        save(&file, &before, &wanted).unwrap();
        assert!(
            std::fs::symlink_metadata(&file).unwrap().is_symlink(),
            "the link was replaced by a file"
        );
        assert_eq!(
            std::fs::read_to_string(&kept).unwrap(),
            "[cache]\nmax_gb = 7.5\n"
        );
        let mode = std::fs::metadata(&kept).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    /// A link to a file that is not there yet reads as a file that says nothing. The file is
    /// made where the link says it is, through a second link too.
    #[cfg(unix)]
    #[test]
    fn a_link_to_a_file_that_is_not_there_yet_stays_a_link() {
        let scratch = Scratch::new();
        let kept = scratch.0.join("kept").join("elsewhere.toml");
        // a link that names its file from where the link is, and a link to that link
        let link = scratch.0.join("link.toml");
        std::os::unix::fs::symlink("kept/elsewhere.toml", &link).unwrap();
        let file = scratch.0.join("config.toml");
        std::os::unix::fs::symlink(&link, &file).unwrap();
        assert_eq!(linked_to(&file), kept);

        let before = read(&file).unwrap();
        assert_eq!(before, builtin());
        let wanted = Prefs {
            cache_max_gb: 7.5,
            ..before
        };
        save(&file, &before, &wanted).unwrap();
        for link in [&file, &link] {
            assert!(
                std::fs::symlink_metadata(link).unwrap().is_symlink(),
                "the link was replaced by a file"
            );
        }
        assert_eq!(
            std::fs::read_to_string(&kept).unwrap(),
            "[cache]\nmax_gb = 7.5\n"
        );
        assert_eq!(read(&file).unwrap(), wanted);

        // links that lead back to themselves are followed no further, and say what they are
        let round = scratch.0.join("round.toml");
        std::os::unix::fs::symlink(&round, &round).unwrap();
        assert_eq!(linked_to(&round), round);
        assert!(write(&round, "[cache]\n").is_err());
    }
}
