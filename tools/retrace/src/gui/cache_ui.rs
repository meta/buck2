/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! The Local cache popup: what the cache holds, command by command, the opening of a command
//! to see what it is, and the removal of what is no longer wanted.
//!
//! Listing the cache and removing from it are jobs for a worker thread. Both wait for the disk,
//! and for any other retrace that is removing from the same cache, and the window is not to
//! stand still for either.

use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::SystemTime;

use super::Gone;
use super::Ready;
use super::Worker;
use super::driver;
use super::open::Request;
use super::open::short_id;
use super::open::typed_root;
use super::widgets;
use crate::analyses;
use crate::command_line;
use crate::config;
use crate::drive::Outside;
use crate::humanize;
use crate::ingest;
use crate::ingest::Source;
use crate::ingest::store;

/// What the popup is called, in its title bar and among the popups.
pub(super) const KEY: &str = "Local cache";

/// What a command's conversion is called in the cache, after its Command ID.
const CONVERSION: &str = ".retrace";

/// How big the popup starts out.
const SIZE: [f32; 2] = [900.0, 480.0];

/// What the list can be put in the order of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Col {
    LastUsed,
    Command,
    Size,
}

/// What a click in the popup asks for.
enum Act {
    /// Ask before removing everything.
    AskAll,
    Cancel,
    Do(Job),
}

/// What a worker does for the popup before it lists the cache again.
enum Job {
    List,
    Remove(String),
    Trim(u64),
    RemoveAll,
}

/// A job under way, and where its result comes back.
struct Working {
    /// What to say while it is under way.
    what: &'static str,
    done: Worker<Done>,
}

/// What a job hands back: the cache as it then is, and what there is to say of what was done.
struct Done {
    entries: Vec<store::Entry>,
    note: Option<String>,
}

/// The popup's state: the cache as last listed, and what was last done to it.
pub struct CacheView {
    dir: PathBuf,
    /// The cache as last listed. Empty until the first listing is in.
    entries: Vec<store::Entry>,
    /// What the list calls each of `entries`, in their order: see [`describe`]. Worked out
    /// when a listing comes in, not on every frame the list is drawn and put in order.
    described: Vec<String>,
    /// Whether a listing has come in yet.
    listed: bool,
    /// The job under way, if one is.
    working: Option<Working>,
    /// The column the list is in the order of, and whether its largest or latest comes first.
    sort: (Col, bool),
    /// What the last removal did.
    note: Option<String>,
    /// Whether "Remove all" has been asked for and not yet confirmed.
    asking_all: bool,
    /// The time to tell ages by, for a popup that has to draw the same thing whenever it is
    /// drawn. `None` goes by the clock.
    now: Option<SystemTime>,
}

impl CacheView {
    /// The popup over the cache at `dir`.
    pub fn open(dir: PathBuf) -> Self {
        Self::open_at(dir, None)
    }

    /// The popup over the cache at `dir`, telling ages from `now`. For a test that compares what
    /// it draws with a picture.
    pub fn open_at(dir: PathBuf, now: Option<SystemTime>) -> Self {
        let mut view = Self {
            dir,
            entries: Vec::new(),
            described: Vec::new(),
            listed: false,
            working: None,
            // the commands that take the most room are the ones worth looking at first
            sort: (Col::Size, true),
            note: None,
            asking_all: false,
            now,
        };
        view.start(Job::List);
        view
    }

    /// Hands `job` to a worker thread. Its result is taken in by [`Self::poll`].
    fn start(&mut self, job: Job) {
        let what = match job {
            Job::List => "Reading the cache\u{2026}",
            Job::Remove(_) | Job::Trim(_) | Job::RemoveAll => "Removing\u{2026}",
        };
        let dir = self.dir.clone();
        let (finished, done, _) = Worker::channel();
        std::thread::spawn(move || {
            let note = match job {
                Job::List => None,
                Job::Remove(id) => Some(match store::remove(&dir, &id) {
                    // someone else removed it after this popup listed it
                    Some(store::Freed {
                        files: 0, left: 0, ..
                    }) => format!("{id} was no longer in the cache."),
                    Some(freed) if freed.left == 0 => {
                        format!("Removed {} ({}).", id, size(freed.bytes))
                    }
                    Some(freed) => format!(
                        "Could not remove all of {id}: files taking {} are left.",
                        size(freed.left)
                    ),
                    None => format!("{id} is in use, and was not removed."),
                }),
                Job::Trim(limit) => Some(store::trim(&dir, limit, &[]).sentence_for(limit)),
                Job::RemoveAll => Some(store::remove_all(&dir).sentence()),
            };
            let entries = store::list(&dir);
            // the popup may be closed by now, and then nobody is waiting for this
            drop(finished.send(Done { entries, note }));
        });
        self.working = Some(Working { what, done });
    }

    /// Takes in the job that finished since the last frame, if one did.
    fn poll(&mut self, ctx: &egui::Context) {
        let Some(working) = &self.working else {
            return;
        };
        let Some(done) = working.done.poll(ctx, Duration::from_millis(100)) else {
            return;
        };
        self.working = None;
        match done {
            Ok(done) => {
                self.list(done.entries);
                self.note = done.note;
                self.listed = true;
            }
            Err(Gone) => self.note = Some("The cache could not be read.".to_owned()),
        }
    }

    /// The popup as it goes on over a command that has just been opened: it lists the cache
    /// again, where that command is now in use. A job that is under way is left to end, which
    /// it does by listing the cache: the popup does one job at a time, and a job that was
    /// replaced would never say what it did.
    pub(super) fn listing_again(mut self) -> Self {
        if self.working.is_none() {
            self.start(Job::List);
        }
        self
    }

    /// The conversion the cache holds of command `id`, where this retrace can open it.
    /// `None` when it holds none that it can: a command that was downloaded and not
    /// converted, one whose conversion has been taken away, and one whose conversion
    /// another version of the converter made, or is not the file that was written.
    fn conversion_of(&self, id: &str) -> Option<PathBuf> {
        let file = self.dir.join(format!("{id}{CONVERSION}"));
        ingest::kept(&file).is_ok().then_some(file)
    }

    /// The Command ID of the command whose conversion is at `file`, when that is a conversion
    /// of this cache: the one a window has on screen is not opened over itself.
    fn id_of(&self, file: &Path) -> Option<String> {
        let id = file.file_name()?.to_str()?.strip_suffix(CONVERSION)?;
        (file.parent() == Some(self.dir.as_path())).then(|| id.to_owned())
    }

    /// Takes a listing in, with what the list calls each of its commands.
    fn list(&mut self, entries: Vec<store::Entry>) {
        self.described = entries.iter().map(|entry| describe(&entry.args)).collect();
        self.entries = entries;
    }

    fn total(&self) -> u64 {
        self.entries.iter().map(|entry| entry.bytes).sum()
    }

    /// The commands a removal could take: the ones no retrace has open.
    fn removable(&self) -> (usize, u64) {
        self.entries
            .iter()
            .filter(|entry| !entry.in_use)
            .fold((0, 0), |(n, bytes), entry| (n + 1, bytes + entry.bytes))
    }

    /// The commands in the order the list is in.
    fn sorted(&self) -> Vec<(&store::Entry, &str)> {
        let (column, descending) = self.sort;
        let mut rows: Vec<(&store::Entry, &str)> = self
            .entries
            .iter()
            .zip(self.described.iter().map(String::as_str))
            .collect();
        rows.sort_by(|(a, a_described), (b, b_described)| {
            let order = match column {
                Col::LastUsed => a.last_used.cmp(&b.last_used),
                Col::Command => a_described.cmp(b_described),
                Col::Size => a.bytes.cmp(&b.bytes),
            };
            // the Command ID settles a tie, so that the order does not depend on the listing
            let order = if descending { order.reverse() } else { order };
            order.then_with(|| a.id.cmp(&b.id))
        });
        rows
    }

    fn apply(&mut self, act: Act, ctx: &egui::Context) {
        self.asking_all = false;
        match act {
            Act::AskAll => self.asking_all = true,
            Act::Cancel => {}
            Act::Do(job) => {
                // Listing removes nothing. Removing is a person's to ask for: a window in the
                // hands of a program that drives it removes nothing.
                if !matches!(job, Job::List)
                    && let Err(refused) = driver::may(ctx, Outside::Remove)
                {
                    self.note = Some(refused.to_string());
                    return;
                }
                self.start(job);
            }
        }
    }
}

fn size(bytes: u64) -> String {
    analyses::fmt_bytes(i64::try_from(bytes).unwrap_or(i64::MAX))
}

/// The most characters a command is described in. The hover text has the whole command line.
const DESCRIBED: usize = 90;

/// What a cached command was, for the list: its subcommand and what it was run on. Its options
/// are left out, as in the list of recent commands.
fn describe(argv: &[String]) -> String {
    // the trace keeps the program's name first
    let args = argv.get(1..).unwrap_or_default();
    if args.is_empty() {
        return "command line not recorded".to_owned();
    }
    let targets = command_line::targets(args);
    let text = match command_line::subcommand(args) {
        Some(command) if targets.is_empty() => command.to_owned(),
        Some(command) => format!("{command} {targets}"),
        // a subcommand this does not know: the command line as it was typed
        None => args.join(" "),
    };
    if text.chars().count() <= DESCRIBED {
        return text;
    }
    text.chars()
        .take(DESCRIBED - 1)
        .chain(['\u{2026}'])
        .collect()
}

/// What the popup says about the limit.
fn limit_text(limit: Option<u64>) -> String {
    match limit {
        Some(limit) => format!(
            "Limit: {}. When a command is opened and the cache is over the limit, the least \
             recently used commands are removed. View \u{2192} Preferences changes the limit.",
            size(limit)
        ),
        None => "No limit. View \u{2192} Preferences sets one.".to_owned(),
    }
}

/// A heading that puts the list in its column's order when clicked.
fn heading(ui: &mut egui::Ui, view: &CacheView, column: Col, title: &str) -> bool {
    let (sorted_by, descending) = view.sort;
    let arrow = match (sorted_by == column, descending) {
        (true, true) => " \u{25be}",
        (true, false) => " \u{25b4}",
        (false, _) => "",
    };
    ui.add(egui::Button::new(egui::RichText::new(format!("{title}{arrow}")).strong()).frame(false))
        .on_hover_text("click to sort")
        .clicked()
}

/// Draws the popup's contents. `on_screen` is the Command ID of the cache's command that the
/// window shows, if it shows one. Returns the Command ID of the command to open, when its Open
/// was pressed.
fn show(
    view: &mut CacheView,
    limit: Option<u64>,
    on_screen: Option<&str>,
    ui: &mut egui::Ui,
) -> Option<String> {
    let total = view.total();
    let (removable, removable_bytes) = view.removable();
    let now = view.now.unwrap_or_else(SystemTime::now);
    // one job at a time: nothing else is started while one is under way
    let idle = view.working.is_none();
    let mut act = None;
    let mut wanted = None;

    let headline = match view.entries.len() {
        // nothing is known of the cache yet but where it is
        _ if !view.listed => view.dir.display().to_string(),
        1 => format!("{} in 1 command", size(total)),
        n => format!("{} in {n} commands", size(total)),
    };
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new(headline).size(13.0).strong());
        // a long path, and a different one on every machine: said when it is asked for, and
        // not asked for while it is the headline
        if view.listed {
            widgets::info(ui, "where the cache is", &view.dir.display().to_string());
        }
    });
    ui.label(egui::RichText::new(limit_text(limit)).size(10.5));
    ui.horizontal(|ui| {
        let over = limit.filter(|limit| total > *limit);
        let trim = ui
            .add_enabled(
                idle && over.is_some(),
                egui::Button::new("Trim to the limit"),
            )
            .on_hover_text(
                "remove the least recently used commands until the cache is under its limit",
            );
        let trim = if view.listed && over.is_none() {
            trim.on_disabled_hover_text("the cache is under its limit")
        } else {
            trim
        };
        if trim.clicked()
            && let Some(limit) = over
        {
            act = Some(Act::Do(Job::Trim(limit)));
        }
        if ui
            .add_enabled(
                idle && removable > 0,
                egui::Button::new("Remove all\u{2026}"),
            )
            .on_hover_text("remove every command that no retrace has open; asks first")
            .clicked()
        {
            act = Some(Act::AskAll);
        }
        if ui.add_enabled(idle, egui::Button::new("Refresh")).clicked() {
            act = Some(Act::Do(Job::List));
        }
        if let Some(working) = &view.working {
            ui.spinner();
            ui.label(working.what);
        }
    });
    if view.asking_all {
        ui.horizontal(|ui| {
            ui.label(match removable {
                1 => format!(
                    "Remove the one command that is not in use ({})?",
                    size(removable_bytes)
                ),
                n => format!(
                    "Remove all {n} commands that are not in use ({})?",
                    size(removable_bytes)
                ),
            });
            if ui
                .add_enabled(idle, egui::Button::new("Remove them"))
                .clicked()
            {
                act = Some(Act::Do(Job::RemoveAll));
            }
            if ui.button("Cancel").clicked() {
                act = Some(Act::Cancel);
            }
        });
    }
    if let Some(note) = &view.note {
        ui.label(note);
    }
    ui.separator();

    if view.listed && view.entries.is_empty() {
        ui.weak("The cache is empty.");
    }
    let mut sort = None;
    egui::ScrollArea::vertical()
        .auto_shrink([false, true])
        .show(ui, |ui| {
            egui::Grid::new("local-cache")
                .striped(true)
                .num_columns(5)
                .spacing([18.0, 6.0])
                .show(ui, |ui| {
                    for (column, title) in [
                        (Col::LastUsed, "Last used"),
                        (Col::Command, "Command"),
                        (Col::Size, "Size"),
                    ] {
                        if heading(ui, view, column, title) {
                            sort = Some(column);
                        }
                    }
                    ui.strong("Command ID");
                    ui.label("");
                    ui.end_row();

                    for (entry, described) in view.sorted() {
                        let used = entry.last_used.map_or_else(
                            || "unknown".to_owned(),
                            // a time ahead of this machine's clock reads as just now
                            |at| humanize::ago(now.duration_since(at).unwrap_or_default()),
                        );
                        ui.label(used);
                        let described = ui.label(described);
                        if !entry.args.is_empty() {
                            described.on_hover_text(entry.args.join(" "));
                        }
                        // against the right edge, so that the sizes line up
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(size(entry.bytes));
                        });
                        ui.label(egui::RichText::new(short_id(&entry.id)).weak())
                            .on_hover_text(&entry.id);
                        ui.horizontal(|ui| {
                            let shown = on_screen == Some(entry.id.as_str());
                            let can_open = idle && !shown;
                            let open = ui.add_enabled(can_open, egui::Button::new("Open").small());
                            let open = if shown {
                                open.on_disabled_hover_text("this command is on screen")
                            } else {
                                open.on_hover_text(
                                    "shows this command in the window, as the cache holds it, \
                                     to see what it is",
                                )
                            };
                            // every row has an Open and a Remove; its command is what tells
                            // them apart
                            open.widget_info(|| {
                                egui::WidgetInfo::labeled(
                                    egui::WidgetType::Button,
                                    can_open,
                                    format!("Open {}", entry.id),
                                )
                            });
                            if open.clicked() {
                                wanted = Some(entry.id.clone());
                            }
                            let can_remove = idle && !entry.in_use;
                            let remove =
                                ui.add_enabled(can_remove, egui::Button::new("Remove").small());
                            let remove = if entry.in_use {
                                remove.on_disabled_hover_text(
                                    "in use: a retrace window has this command open, or is \
                                     converting or downloading it",
                                )
                            } else {
                                remove
                            };
                            remove.widget_info(|| {
                                egui::WidgetInfo::labeled(
                                    egui::WidgetType::Button,
                                    can_remove,
                                    format!("Remove {}", entry.id),
                                )
                            });
                            if remove.clicked() {
                                act = Some(Act::Do(Job::Remove(entry.id.clone())));
                            }
                        });
                        ui.end_row();
                    }
                });
        });

    if let Some(column) = sort {
        view.sort = match view.sort {
            (current, descending) if current == column => (column, !descending),
            _ => (column, true),
        };
    }
    if let Some(act) = act {
        view.apply(act, ui.ctx());
        // the next frame is the one that shows the job as under way, and looks for its result
        ui.ctx().request_repaint();
    }
    wanted
}

/// The popup, while it is open. Closing it and Escape both close it. Open in a row asks the
/// window for that command, and the popup stays: the next command can be looked at from it.
pub fn window(app: &mut Ready, ctx: &egui::Context) {
    let native = app.native_popups;
    let Some(view) = &mut app.open.cache else {
        return;
    };
    view.poll(ctx);
    let on_screen = view.id_of(Path::new(&app.tr.path));
    let mut open = true;
    let mut escaped = false;
    let mut wanted = None;
    widgets::popup(ctx, native, KEY, KEY, &mut open, SIZE, |ui| {
        wanted = show(view, config::cache_limit(), on_screen.as_deref(), ui);
        // read here, because a popup in a window of its own has the keyboard to itself
        escaped = ui.input(|i| i.key_pressed(egui::Key::Escape) && !i.modifiers.shift);
    });
    // The conversion as the cache holds it: nothing is converted or fetched to show it, and
    // nothing is removed to make room for it, which would change the cache under whoever is
    // clearing it out. A command the cache has no conversion of that can be opened is
    // opened by its Command ID, which converts its log.
    let wanted = wanted.map(|id| view.conversion_of(&id).ok_or(id));
    if !open || escaped {
        app.open.cache = None;
    }
    if let Some(wanted) = wanted {
        let request = match wanted {
            Ok(file) => Request::Trace(file),
            Err(id) => Request::Ingest(Source::TraceId(id), typed_root(app)),
        };
        app.open.req = Some(request);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(line: &[&str]) -> Vec<String> {
        line.iter().map(|arg| (*arg).to_owned()).collect()
    }

    #[test]
    fn a_cached_command_is_described_by_what_it_ran_on_not_by_its_options() {
        assert_eq!(
            describe(&args(&[
                "buck2",
                "build",
                "--show-output",
                "@fbcode//mode/opt",
                "fbcode//demo:lib"
            ])),
            "build fbcode//demo:lib"
        );
        assert_eq!(describe(&args(&["buck2", "clean"])), "clean");
        assert_eq!(describe(&args(&["buck2"])), "command line not recorded");
        assert_eq!(describe(&[]), "command line not recorded");
    }

    #[test]
    fn a_cached_command_is_described_whatever_comes_before_its_subcommand() {
        // the shape of the command lines in real traces: the program by its path, then buck2's
        // own options and their values, then the subcommand
        assert_eq!(
            describe(&args(&[
                "/usr/local/bin/buck2",
                "--agent-context",
                "reason=fresh baseline and before-after measurement",
                "--isolation-dir",
                "v2",
                "build",
                "--modifier=opt",
                "fbcode//demo:lib"
            ])),
            "build fbcode//demo:lib"
        );
        assert_eq!(
            describe(&args(&["buck2", "frobnicate", "--fast"])),
            "frobnicate --fast",
            "a subcommand that is not known is shown as it was typed"
        );
        let long = describe(&args(&[
            "buck2",
            "build",
            &format!("fbcode//{}:lib", "x".repeat(200)),
        ]));
        assert_eq!(long.chars().count(), DESCRIBED);
        assert!(long.starts_with("build fbcode//xxx"), "{long}");
        assert!(long.ends_with('\u{2026}'), "{long}");
    }

    #[test]
    fn the_list_is_put_in_order_of_what_the_commands_were() {
        let entry = |id: &str, line: &[&str]| store::Entry {
            id: id.to_owned(),
            bytes: 1,
            last_used: None,
            args: args(line),
            in_use: false,
        };
        let mut view = popup_over(PathBuf::new());
        view.sort = (Col::Command, false);
        view.list(vec![
            entry("c", &["buck2", "test", "//b:b"]),
            entry("b", &["buck2", "build", "//z:z"]),
            entry("a", &["buck2", "build", "//z:z"]),
            entry("d", &["buck2", "build", "//a:a"]),
        ]);
        let ids = |view: &CacheView| -> Vec<String> {
            view.sorted()
                .into_iter()
                .map(|(entry, _)| entry.id.clone())
                .collect()
        };
        assert_eq!(
            ids(&view),
            ["d", "a", "b", "c"],
            "by what the list calls them; the Command ID settles a tie"
        );
        assert_eq!(view.sorted()[0].1, "build //a:a");
        view.sort = (Col::Command, true);
        assert_eq!(ids(&view), ["c", "a", "b", "d"]);
    }

    /// A popup over the cache at `dir`, with nothing listed and nothing under way.
    fn popup_over(dir: PathBuf) -> CacheView {
        CacheView {
            dir,
            entries: Vec::new(),
            described: Vec::new(),
            listed: true,
            working: None,
            sort: (Col::Size, true),
            note: None,
            asking_all: false,
            now: None,
        }
    }

    /// What a screen reader is told of the parts the popup draws: the name of each, or its words.
    fn parts_drawn(view: &mut CacheView) -> Vec<String> {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                show(view, None, None, ui);
            });
        });
        out.textures_delta.clear();
        let told = out.platform_output.accesskit_update.take();
        let told = told.expect("a screen reader is told what was drawn");
        told.nodes
            .iter()
            .filter_map(|(_, node)| node.label().or_else(|| node.value()))
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn where_the_cache_is_can_be_asked_for_once_the_headline_is_not_that_place() {
        const ASK: &str = "About where the cache is";
        let place = "/a/place/for/the/cache".to_owned();
        let mut view = popup_over(PathBuf::from(&place));
        view.listed = false;
        let parts = parts_drawn(&mut view);
        assert!(
            parts.contains(&place),
            "the headline is the place: {parts:?}"
        );
        assert!(
            !parts.iter().any(|part| part == ASK),
            "an \u{201c}i\u{201d} would say the headline over again: {parts:?}"
        );

        view.listed = true;
        let parts = parts_drawn(&mut view);
        assert!(!parts.contains(&place), "{parts:?}");
        assert!(parts.iter().any(|part| part == ASK), "{parts:?}");
    }

    #[test]
    fn a_command_is_opened_by_the_conversion_the_cache_holds_of_it() {
        let (dir, _scratch) = crate::scratch_dir();
        let file = crate::ingest::testlog::conversion_file(&dir, "aaaa-bbbb", &[], 0);
        let view = popup_over(dir.clone());
        assert_eq!(view.conversion_of("aaaa-bbbb"), Some(file.clone()));
        assert_eq!(
            view.conversion_of("cccc-dddd"),
            None,
            "a command the cache has no conversion of has none to open"
        );

        // the command on screen is told from the others by where its conversion is
        assert_eq!(view.id_of(&file), Some("aaaa-bbbb".to_owned()));
        assert_eq!(
            view.id_of(Path::new("/somewhere/else/aaaa-bbbb.retrace")),
            None,
            "a conversion outside the cache is none of its commands"
        );
        assert_eq!(view.id_of(&dir.join("aaaa-bbbb.pb.zst")), None);

        // The same file as another version of the converter would have left it: it is not
        // opened as it is, so that its command is opened by its Command ID.
        let mut bytes = std::fs::read(&file).unwrap();
        let version = b"\"conversion_version\":";
        let at = bytes
            .windows(version.len())
            .position(|part| part == version);
        bytes[at.unwrap() + version.len()] += 1;
        std::fs::write(&file, bytes).unwrap();
        assert_eq!(view.conversion_of("aaaa-bbbb"), None);
    }

    #[test]
    fn a_popup_that_stays_over_a_newly_opened_command_lists_the_cache_again() {
        let (dir, _scratch) = crate::scratch_dir();
        let view = popup_over(dir.clone());
        assert!(view.working.is_none());
        let view = view.listing_again();
        let working = view
            .working
            .as_ref()
            .expect("a listing should be under way");
        assert_eq!(working.what, "Reading the cache\u{2026}");
        // the listing is waited for, so that nothing reads the directory once it is gone
        drop(working.done.recv_timeout(Duration::from_secs(30)));
    }

    #[test]
    fn a_job_that_is_under_way_is_left_to_end_when_the_popup_stays() {
        let (removal, done, _) = Worker::channel();
        let mut view = popup_over(PathBuf::from("/nowhere"));
        view.working = Some(Working {
            what: "Removing\u{2026}",
            done,
        });
        let mut view = view.listing_again();
        assert_eq!(
            view.working.as_ref().map(|working| working.what),
            Some("Removing\u{2026}"),
            "the popup does one job at a time: the removal is not replaced by a listing"
        );
        // and what the removal did is still said when it ends
        removal
            .send(Done {
                entries: Vec::new(),
                note: Some("Removed aaaa-bbbb (1.0 MiB).".to_owned()),
            })
            .expect("the popup should still be waiting for the removal");
        view.poll(&egui::Context::default());
        assert_eq!(view.note.as_deref(), Some("Removed aaaa-bbbb (1.0 MiB)."));
        assert!(view.working.is_none());
    }

    #[test]
    fn the_limit_is_explained_with_how_to_change_it() {
        let limited = limit_text(Some(10 << 30));
        assert!(limited.starts_with("Limit: 10.0 GiB."), "{limited}");
        assert!(
            limited.ends_with("View \u{2192} Preferences changes the limit."),
            "{limited}"
        );
        assert_eq!(
            limit_text(None),
            "No limit. View \u{2192} Preferences sets one."
        );
    }
}
