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

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashSet;
use std::io::Read as _;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;

use super::Ready;
use super::Worker;
use super::driver;
use super::looks;
use super::widgets;
use crate::analyses;
use crate::command_line;
use crate::config;
use crate::drive::Outside;
use crate::drive::Refused;
use crate::humanize;
use crate::ingest;
use crate::remote;
use crate::types::Outcome;

/// How many local logs the recent-commands list offers. buck2 keeps
/// fewer than this in most checkouts; the cap is so a log directory
/// nobody has cleaned cannot produce a menu taller than the screen.
const RECENT_LIMIT: usize = 20;

/// What the list says where there is no checkout to list the commands of.
const NO_CHECKOUT: &str = "no Buck checkout here, so there are no recent invocations to list \u{2014} \
                           paste a Command ID or a path above, or open a file";

/// What opens the file dialog is called, wherever it is: beside the chooser's box, and on
/// the start page. The file is one on this machine. A command whose log is not here is
/// opened by its Command ID.
const A_FILE: &str = "Local log or trace file\u{2026}";

/// What the file dialog opens, for a hover.
const A_FILE_OPENS: &str = "an event log, or a retrace `-trace.json`; the `-graph.json` beside a \
                            trace is picked up too";

/// Why what opens the file dialog is off, for a hover: there is one dialog at a time.
const DIALOG_UP: &str = "a file dialog is already open";

/// Commands buck2 runs on its own, to tidy up after the ones somebody asked for. Nobody looks
/// for one in a list of what they ran, so the list leaves them out until the box is searching.
const HOUSEKEEPING: [&str; 1] = ["clean-stale"];

/// What the list says in place of its rows when every command it has is one of [`HOUSEKEEPING`].
const ONLY_HOUSEKEEPING: &str = "only buck2's own housekeeping so far \u{2014} search for \
                                 clean-stale to list it, or run a Buck command";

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
    /// The Local cache popup, while it is open.
    pub cache: Option<super::cache_ui::CacheView>,
    /// The directory the Local cache popup shows, for a test that must not show this machine's.
    /// `None` is the local cache.
    pub cache_dir: Option<PathBuf>,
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

    /// Takes over what is still up on what this window's command replaces.
    ///
    /// A file dialog, on the start screen's chooser or on the command that was open before:
    /// what is picked in it then opens over this command. And the Local cache popup, which
    /// stays open over a command that was opened while it was up, so that the next one can be
    /// looked at from it; it lists the cache again, where this command is now in use.
    pub(super) fn inherit(&mut self, start_screen: Chooser, replaced: Option<OpenState>) {
        let (cache, dialog) = match replaced {
            Some(mut replaced) => {
                self.cache_dir = replaced.cache_dir.take();
                (replaced.cache.take(), replaced.into_dialog())
            }
            None => (None, None),
        };
        self.picking = start_screen.picking.or(dialog);
        self.cache = cache.map(super::cache_ui::CacheView::listing_again);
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

/// The checkout whose logs the list over a command offers, or `None` if there
/// is not one to offer.
///
/// The build on screen first, then the process's working directory. A
/// window is as likely to have been opened from a desktop icon as from a
/// shell inside a checkout, so the working directory is a last resort
/// rather than the answer: it is neither chosen by nor visible to the
/// person clicking.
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

/// The menu itself. Drawn inside `Open` in the menu bar. Everything that opens a command is
/// in the list's window, the file dialog included: the menu has that window, and the cache.
pub fn menu(app: &mut Ready, ui: &mut egui::Ui) {
    if ui
        .button(CHOOSER_ITEM)
        .on_hover_text(
            "the Buck2 invocations to pick from, a box for a Command ID, a link or a path, and \
             the dialog for a file on this machine",
        )
        .clicked()
    {
        app.open.open_chooser();
        widgets::popup_raise(ui.ctx(), CHOOSER_KEY);
        ui.close();
    }

    if ui
        .button("Local cache\u{2026}")
        .on_hover_text(
            "what retrace keeps of the commands it has opened, how much room that takes, and \
             removing what is no longer wanted",
        )
        .clicked()
    {
        let dir = app
            .open
            .cache_dir
            .clone()
            .unwrap_or_else(ingest::default_out_dir);
        app.open.cache = Some(super::cache_ui::CacheView::open(dir));
        widgets::popup_raise(ui.ctx(), super::cache_ui::KEY);
        ui.close();
    }
}

/// What a worker thread has read from one of the listed logs.
enum Read {
    /// From the log's header: how its command was started.
    Started(ingest::Invoked),
    /// From the rest of the log: how its command ended.
    Ended(Outcome),
}

/// What a row of the recent-commands table opens.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Opens {
    /// A log on this machine.
    Log(PathBuf),
    /// A command that a record of commands lists, by its Command ID and by the checkout that
    /// the record says it ran in. Opening it looks for its log in that checkout, if this
    /// machine has it, and fetches the log otherwise.
    Elsewhere(String, PathBuf),
}

impl Opens {
    /// What a row of a command from a record of commands opens.
    fn recorded(command: &remote::Command) -> Self {
        Opens::Elsewhere(command.id.clone(), PathBuf::from(&command.checkout))
    }

    /// What to load. `root` is the checkout whose logs a Command ID is looked for in, unless
    /// this machine has the checkout that the command ran in: its log is there if anywhere.
    fn request(self, root: &Path) -> Request {
        match self {
            Opens::Log(log) => Request::Ingest(ingest::Source::Path(log), root.to_owned()),
            Opens::Elsewhere(id, ran_in) => {
                let here = ran_in.is_absolute() && ran_in.is_dir();
                let root = if here { ran_in } else { root.to_owned() };
                Request::Ingest(ingest::Source::TraceId(id), root)
            }
        }
    }
}

/// What a record of commands was asked, and what it answered.
struct Asked {
    query: remote::Query,
    /// The answer. Nothing is in it until it is in.
    found: remote::Found,
    /// Why there is no answer, when the asking failed.
    failed: Option<String>,
    /// The asking, on a thread of its own. `None` once its answer has been taken in.
    asking: Option<Worker<remote::Answer>>,
}

impl Asked {
    /// Asks `source` for `query` on a thread of its own. Once this is dropped, nobody waits for
    /// the answer, and the source is told so.
    fn start(source: remote::Source, query: remote::Query) -> Self {
        let (tx, worker, unwanted) = Worker::channel();
        let asked = query.clone();
        let started = std::thread::Builder::new()
            .name("retrace-elsewhere".into())
            .spawn(move || {
                // the list may be gone by now, and then nobody is waiting for the answer
                drop(tx.send(source(&asked, &unwanted)));
            });
        Self {
            query,
            found: remote::Found::default(),
            failed: started.is_err().then(|| "no thread to ask on".to_owned()),
            asking: started.ok().map(|_| worker),
        }
    }

    /// Takes in the answer, if it has come since the last frame.
    fn poll(&mut self, ctx: &egui::Context) {
        let Some(asking) = &self.asking else {
            return;
        };
        let answer = match asking.try_recv() {
            Ok(answer) => answer,
            Err(mpsc::TryRecvError::Empty) => {
                // nothing else wakes the window when the answer comes
                ctx.request_repaint_after(Duration::from_millis(100));
                return;
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(anyhow::anyhow!("the asking ended without an answer"))
            }
        };
        self.asking = None;
        match answer {
            Ok(found) => self.found = found,
            Err(why) => self.failed = Some(format!("{why:#}")),
        }
    }
}

/// The commands with no log on this machine that the list can show: see [`remote`].
struct Elsewhere {
    source: remote::Source,
    /// The asker's own commands, from any machine.
    mine: Asked,
    /// Everyone's commands that the text in the box was found in, once that was asked for.
    search: Option<Asked>,
}

/// Where a search of everyone's commands for the text in the box stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Searched {
    /// Not asked for.
    No,
    /// Asked for, and the asking failed: it can be asked for again.
    Failed,
    /// Asked for, and the answer has yet to come.
    Asking,
    /// The list shows what it found.
    Answered,
}

impl Elsewhere {
    /// The search for `typed`, the text in the box, if that is what was last searched for.
    fn search_for(&self, typed: &str) -> Option<&Asked> {
        self.search
            .as_ref()
            .filter(|search| search.query.text == typed)
    }

    /// Where the search of everyone's commands for `typed`, the text in the box, stands.
    fn searched(&self, typed: &str) -> Searched {
        match self.search_for(typed) {
            None => Searched::No,
            Some(search) if search.asking.is_some() => Searched::Asking,
            Some(search) if search.failed.is_some() => Searched::Failed,
            Some(_) => Searched::Answered,
        }
    }

    /// What the list says of the commands it shows, given the text in the box.
    fn says(&self, typed: &str) -> String {
        if let Some(search) = self.search_for(typed) {
            return match (&search.asking, &search.failed) {
                (Some(_), _) => "searching everyone's invocations\u{2026}".to_owned(),
                (None, Some(why)) => format!("the search failed: {why}"),
                (None, None) => found_says(search),
            };
        }
        match (&self.mine.asking, &self.mine.failed) {
            (Some(_), _) => "asking for your invocations on every machine\u{2026}".to_owned(),
            (None, Some(why)) => {
                format!("your invocations from elsewhere are not listed: {why}")
            }
            (None, None) => mine_says(&self.mine, typed),
        }
    }
}

/// How many commands `asked` was answered with, written out, when that is as many as it asked
/// for: the record then has more of them, and these are the newest.
fn newest_only(asked: &Asked) -> Option<String> {
    let answered = asked.found.commands.len();
    (answered >= asked.query.limit).then(|| humanize::count(answered as u64))
}

/// What the list says of the asker's own commands, given the text in the box. A list that
/// has only the newest of them says so: nobody is to look in it for a command it cannot have.
fn mine_says(mine: &Asked, typed: &str) -> String {
    let days = mine.query.days;
    match (newest_only(mine), typed.is_empty()) {
        (None, true) => format!("your invocations of the last {days} days, on every machine"),
        (None, false) => "your invocations that have this text".to_owned(),
        (Some(newest), true) => {
            format!("your newest {newest} invocations of the last {days} days, on every machine")
        }
        (Some(newest), false) => {
            format!("those of your newest {newest} invocations that have this text")
        }
    }
}

/// What Enter in the box does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Enter {
    /// Opens what the text names, or the one command the text leaves in the list.
    Open,
    /// Searches everyone's commands for the text.
    Search,
    Nothing,
}

/// What Enter does with `typed`, the text in the box. `names` is whether the text names what to
/// open outright, and `searched` where a search of everyone's commands for it stands: `None`
/// where there is no record of commands to ask.
///
/// Text that names nothing is searched for before it opens anything: the commands it leaves in
/// the list are the asker's own, and whoever types a target or a person is as likely after
/// someone else's. Once the list shows what the search found, Enter opens the one command left.
fn enter(typed: &str, names: bool, searched: Option<Searched>) -> Enter {
    if names {
        return Enter::Open;
    }
    match searched {
        // no record to ask: the text can only narrow the list
        None => Enter::Open,
        Some(_) if typed.is_empty() => Enter::Nothing,
        Some(Searched::No | Searched::Failed) => Enter::Search,
        // the answer can change what the text leaves in the list
        Some(Searched::Asking) => Enter::Nothing,
        Some(Searched::Answered) => Enter::Open,
    }
}

/// What the list says Enter does, where there is a record of commands to ask. `opens` is whether
/// there is anything for [`Enter::Open`] to open.
fn enter_says(typed: &str, does: Enter, searched: Searched, opens: bool) -> Option<&'static str> {
    match does {
        _ if typed.is_empty() => {
            Some("type to narrow the list, Enter to search everyone's invocations")
        }
        Enter::Search if searched == Searched::Failed => Some("Enter asks again"),
        Enter::Search => Some("Enter searches everyone's invocations"),
        Enter::Open if opens => Some("Enter opens it"),
        Enter::Open | Enter::Nothing => None,
    }
}

/// What a search of everyone's commands looks for, for whoever asks beside what the list says
/// of its commands.
const SEARCHED_BY: &str = "A search finds the invocations anyone ran in the last week that have \
    every word in the box: in the command line or the machine's name, or as the Command ID or \
    the login name of who ran it. Two or three words in a row can be the first and last name of \
    who ran it.";

/// [`SEARCHED_BY`], and then how many commands the record is asked for: `limit` at most.
fn list_says_more(limit: usize) -> String {
    format!(
        "{SEARCHED_BY} The list asks for {} invocations at most, the newest first: View \u{2192} \
         Preferences sets how many.",
        humanize::count(limit as u64)
    )
}

/// What the list says of its commands where there is no record of commands to ask.
const THIS_CHECKOUT: &str = "invocations run in this checkout";

/// What the list says when the record of commands was not asked for it: why not, and how a
/// person gets the commands that it leaves out.
fn only_this_machine(unasked: Refused) -> String {
    format!(
        "{unasked} This list has this machine's invocations only: Refresh it yourself for the rest."
    )
}

/// What the list says of what a search of everyone's commands found: how many commands, or
/// that they are only the newest of what there is to find; who the words were taken to name;
/// and how a person is named when nothing says so otherwise.
fn found_says(search: &Asked) -> String {
    let (found, days) = (&search.found, search.query.days);
    let mut says = match (found.commands.len(), newest_only(search)) {
        (0, _) => format!("nothing found in everyone's invocations of the last {days} days"),
        (_, Some(newest)) => {
            format!("the newest {newest} found in everyone's invocations of the last {days} days")
        }
        (n, None) => format!("{n} of everyone's invocations of the last {days} days"),
    };
    if found.commands.is_empty() && found.named.is_empty() {
        says.push_str(": a person is found by login name, or by first and last name");
    }
    for named in &found.named {
        says.push_str("; ");
        says.push_str(&read_as(named));
    }
    if let Some(why) = &found.names_unread {
        says.push_str("; names were not looked up: ");
        says.push_str(why);
    }
    says
}

/// Who words of a search were read as: the first few people by name and login name, and how
/// many more there are.
fn read_as(named: &remote::Named) -> String {
    const SHOWN: usize = 3;
    let mut people: Vec<String> = named
        .people
        .iter()
        .take(SHOWN)
        .map(|person| format!("{} ({})", person.name, person.login))
        .collect();
    if named.people.len() > SHOWN {
        people.push(format!("{} more", named.people.len() - SHOWN));
    }
    let people = match people.as_slice() {
        [others @ .., last] if !others.is_empty() => format!("{} and {last}", others.join(", ")),
        _ => people.concat(),
    };
    format!("\"{}\" was read as {people}", named.words)
}

/// One of the commands a [`RecentList`] has, by where the list has it.
#[derive(Clone, Copy)]
enum Listed<'a> {
    /// The log at this place among [`RecentList::logs`].
    Log(usize),
    /// One of the asker's own commands that has no log on this machine.
    Elsewhere(&'a remote::Command),
}

/// One checkout's local logs as last listed, with what has been read from each so far.
struct RecentList {
    /// Why there is no list, when there is none: the answer belongs where the list would be.
    logs: Result<Vec<ingest::RecentLog>, String>,
    /// How the command of each of `logs` was started, in the same order. `None` until its header
    /// has been read, and for good when the header cannot be read.
    invoked: Vec<Option<ingest::Invoked>>,
    /// How the command of each of `logs` ended, in the same order. `None` until its log has been
    /// read through, and for good when it cannot be.
    outcomes: Vec<Option<Outcome>>,
    /// Reads the logs off the UI thread. `None` once the last of them has been taken in.
    reading: Option<Worker<(usize, Read)>>,
    /// The checkout the logs belong to. Where a command was started is shown relative to it.
    checkout: Option<PathBuf>,
    /// Commands that have no log on this machine. `None` where there is no record of commands
    /// to ask for them.
    elsewhere: Option<Elsewhere>,
    /// Why the record of commands was not asked for this list, when there is one and a program
    /// that drives the window had the list read. The list is then of this machine's logs only.
    unasked: Option<Refused>,
}

impl RecentList {
    /// Lists the logs of the checkout around `root` and starts reading them, and asks `source`
    /// for the asker's own commands: `limit` of them at most.
    ///
    /// The listing is a directory read plus a stat per log: too much to repeat every frame, and
    /// little enough to do here. The rest needs each log opened, so a worker thread reads it.
    fn read(root: &Path, source: Option<remote::Source>, limit: usize) -> Self {
        let checkout = ingest::project_root(root);
        let logs = match &checkout {
            Some(_) => ingest::recent_logs(RECENT_LIMIT, root).map_err(|e| format!("{e:#}")),
            None => Err(NO_CHECKOUT.to_owned()),
        };
        let paths: Vec<PathBuf> = logs.iter().flatten().map(|log| log.path.clone()).collect();
        Self {
            invoked: vec![None; paths.len()],
            outcomes: vec![None; paths.len()],
            reading: read_logs(paths),
            logs,
            checkout,
            elsewhere: source.map(|source| Elsewhere {
                source,
                mine: Asked::start(source, remote::Query::mine().at_most(limit)),
                search: None,
            }),
            unasked: None,
        }
    }

    /// The rows to draw, each with the log it opens, in the order `sort` asks for. With nothing
    /// in the box these are the listed commands, less the ones buck2 runs for its own
    /// housekeeping. With something in it, they are every command it is found in.
    fn rows(&self, filter: &str, clock: &Clock, sort: Sort) -> Vec<(Opens, RecentRow)> {
        let typed = filter;
        let filter = filter.to_lowercase();
        let listed = |command: &str| !filter.is_empty() || !HOUSEKEEPING.contains(&command);
        let mut rows: Vec<(Opens, RecentRow)> = self
            .logs
            .iter()
            .flatten()
            .zip(self.invoked.iter().zip(&self.outcomes))
            .filter(|(log, _)| listed(&log.command))
            .map(|(log, (invoked, outcome))| {
                let checkout = self.checkout.as_deref();
                let row = RecentRow::new(log, invoked.as_ref(), *outcome, checkout, clock);
                (Opens::Log(log.path.clone()), row)
            })
            .filter(|(_, row)| row.matches(&filter))
            .collect();
        if let Some(elsewhere) = &self.elsewhere {
            // A command is listed once: by its log here when it has one, and as the asker's
            // own before it is listed as something a search found.
            let mut seen: HashSet<&str> = self
                .logs
                .iter()
                .flatten()
                .map(|log| log.trace_id.as_str())
                .collect();
            let mine = elsewhere
                .mine
                .found
                .commands
                .iter()
                .map(|command| (command, false));
            let found = elsewhere
                .search
                .iter()
                .filter(|search| search.query.text == typed)
                .flat_map(|search| &search.found.commands)
                .map(|command| (command, true));
            for (command, searched) in mine.chain(found) {
                if !listed(&command.command) || !seen.insert(command.id.as_str()) {
                    continue;
                }
                let row = RecentRow::elsewhere(command, clock);
                // What a search found was matched where it was asked, and by more than a row
                // is searched by here: its user and its machine.
                if searched || row.matches(&filter) {
                    rows.push((Opens::recorded(command), row));
                }
            }
        }
        let column = sort.column as usize;
        let order = widgets::order_by(
            &rows,
            sort.descending,
            |(_, row)| row.cells[column].as_str(),
            |(_, row)| row.keys[column],
        );
        let mut rows: Vec<Option<(Opens, RecentRow)>> = rows.into_iter().map(Some).collect();
        order
            .into_iter()
            .filter_map(|index| rows[index].take())
            .collect()
    }

    /// The checkouts that the asker's own commands ran in, on whichever machine: the newest
    /// command's first.
    fn ran_in(&self) -> impl Iterator<Item = &Path> {
        self.elsewhere
            .iter()
            .flat_map(|elsewhere| &elsewhere.mine.found.commands)
            .map(|command| Path::new(&command.checkout))
    }

    /// The newest of the commands that are listed with nothing in the box, and when it started:
    /// of two that started together, or that do not say when, the one the table has first.
    /// No row is made to find it: a list can hold thousands of commands, and the start page
    /// asks on every frame.
    fn newest(&self) -> Option<(Listed<'_>, Option<SystemTime>)> {
        let listed = |command: &str| !HOUSEKEEPING.contains(&command);
        let logs = self
            .logs
            .iter()
            .flatten()
            .zip(&self.invoked)
            .enumerate()
            .filter(|(_, (log, _))| listed(&log.command))
            .map(|(index, (log, invoked))| {
                let recorded_start = invoked.as_ref().and_then(|invoked| invoked.started);
                (Listed::Log(index), recorded_start.or(log.modified))
            });
        // a command is listed once: by its log here when it has one
        let here: HashSet<&str> = self
            .logs
            .iter()
            .flatten()
            .map(|log| log.trace_id.as_str())
            .collect();
        let mine = self
            .elsewhere
            .iter()
            .flat_map(|elsewhere| &elsewhere.mine.found.commands)
            .filter(|command| listed(&command.command) && !here.contains(command.id.as_str()))
            .map(|command| (Listed::Elsewhere(command), command.started));
        logs.chain(mine)
            .reduce(|newest, next| if next.1 > newest.1 { next } else { newest })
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

    /// Takes in what has been read since the last frame.
    fn poll(&mut self, ctx: &egui::Context) {
        if let Some(elsewhere) = &mut self.elsewhere {
            elsewhere.mine.poll(ctx);
            if let Some(search) = &mut elsewhere.search {
                search.poll(ctx);
            }
        }
        let Some(reading) = &self.reading else {
            return;
        };
        loop {
            match reading.try_recv() {
                Ok((index, Read::Started(invoked))) => {
                    if let Some(slot) = self.invoked.get_mut(index) {
                        *slot = Some(invoked);
                    }
                }
                Ok((index, Read::Ended(outcome))) => {
                    if let Some(slot) = self.outcomes.get_mut(index) {
                        *slot = Some(outcome);
                    }
                }
                Err(mpsc::TryRecvError::Empty) => {
                    // nothing else wakes the window when the worker sends something
                    ctx.request_repaint_after(Duration::from_millis(100));
                    return;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.reading = None;
                    // what this frame drew before now has not seen the last of what was read
                    ctx.request_repaint();
                    return;
                }
            }
        }
    }
}

/// Reads `logs` on a worker thread, sending back what it reads with the log's place in the
/// list. It reads every header first: that is quick, and fills in most of a row. Then it reads
/// each log through for how its command ended, which takes as long as the log is big. A log that
/// cannot be read sends nothing. `None` when there is nothing to read, or no thread to read it
/// on.
fn read_logs(logs: Vec<PathBuf>) -> Option<Worker<(usize, Read)>> {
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
                if let Ok(invoked) = ingest::invoked(log)
                    && tx.send((index, Read::Started(invoked))).is_err()
                {
                    // the list was dropped while this was still reading
                    return;
                }
            }
            for (index, log) in logs.iter().enumerate() {
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                if let Ok(outcome) = ingest::outcome(log, &cancel)
                    && tx.send((index, Read::Ended(outcome))).is_err()
                {
                    return;
                }
            }
        })
        .ok()
        .map(|_| worker)
}

/// The columns of the recent-commands table, in the order they are drawn. A command line's
/// options have no column: they are what makes two builds of one target hard to tell apart at
/// a glance. The box above the table searches them all the same.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Col {
    Timestamp,
    User,
    Command,
    Outcome,
    Duration,
    CommandId,
    Target,
    Mode,
    Size,
    StartedIn,
}

impl Col {
    const ALL: [Col; 10] = [
        Col::Timestamp,
        Col::User,
        Col::Command,
        Col::Outcome,
        Col::Duration,
        Col::CommandId,
        Col::Target,
        Col::Mode,
        Col::Size,
        Col::StartedIn,
    ];

    /// The columns whose heading has a filter: the ones in which many commands share a few
    /// values.
    const FILTERED: [Col; 2] = [Col::Command, Col::Outcome];

    fn title(self) -> &'static str {
        match self {
            Col::Timestamp => "Timestamp",
            Col::User => "User",
            Col::Command => "Command",
            Col::Outcome => "Outcome",
            Col::Duration => "Duration",
            Col::CommandId => "Command ID",
            Col::Target => "Target",
            Col::Mode => "Mode",
            Col::Size => "Size",
            Col::StartedIn => "Started in",
        }
    }

    /// Numbers are set against the right edge of their column, so that they line up.
    fn right_aligned(self) -> bool {
        matches!(self, Col::Duration | Col::Size)
    }

    /// The color of the column's text in a row: stronger for what names the command, weaker
    /// for what only describes its log.
    fn text_color(self, visuals: &egui::Visuals) -> egui::Color32 {
        match self {
            Col::Command => visuals.strong_text_color(),
            Col::CommandId | Col::Size | Col::StartedIn => visuals.weak_text_color(),
            _ => visuals.text_color(),
        }
    }
}

/// Which column the table is in the order of, and which way round.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Sort {
    column: Col,
    descending: bool,
}

impl Default for Sort {
    /// The newest command first.
    fn default() -> Self {
        Self {
            column: Col::Timestamp,
            descending: true,
        }
    }
}

impl Sort {
    /// The order a click on `column`'s heading asks for: the other way round when the table is
    /// already in that column's order, and otherwise that column's, latest or largest first.
    fn clicked(self, column: Col) -> Self {
        if self.column == column {
            Self {
                descending: !self.descending,
                ..self
            }
        } else {
            Self {
                column,
                descending: true,
            }
        }
    }

    /// The mark beside the heading of the column the table is in the order of.
    fn arrow(self) -> &'static str {
        if self.descending {
            " \u{25be}"
        } else {
            " \u{25b4}"
        }
    }
}

/// What the filter on one heading of the table leaves out.
#[derive(Default)]
struct Filter {
    /// The values whose boxes were unticked. A value that the filter does not name is listed,
    /// so a kind of command that turns up later is too.
    hidden: BTreeSet<String>,
    /// Once no box was left ticked, by "Clear" or one box at a time: the values that were
    /// ticked since. They alone are listed then, so that one tick lists one value alone, and
    /// a kind of command that turns up later is not listed. `None` before that, and after
    /// "Select all".
    only: Option<BTreeSet<String>>,
}

impl Filter {
    /// Whether the commands that have `value` are listed.
    fn lists(&self, value: &str) -> bool {
        match &self.only {
            Some(only) => only.contains(value),
            None => !self.hidden.contains(value),
        }
    }

    /// Whether the filter leaves anything out, of what there is or of what turns up later.
    fn in_force(&self) -> bool {
        self.only.is_some() || !self.hidden.is_empty()
    }

    /// The values that have a box: each of `offered`, and each that was unticked, which
    /// stays on offer while no command has it.
    fn boxes<'a>(&'a self, offered: &'a BTreeMap<String, usize>) -> BTreeSet<&'a String> {
        offered.keys().chain(&self.hidden).collect()
    }

    /// How many of the boxes are not ticked.
    fn left_out(&self, offered: &BTreeMap<String, usize>) -> usize {
        let boxes = self.boxes(offered);
        boxes.into_iter().filter(|value| !self.lists(value)).count()
    }

    /// Ticks every box: nothing is left out, of what there is or of what turns up later.
    fn select_all(&mut self) {
        *self = Self::default();
    }

    /// Unticks the box of each of `offered`: nothing is listed until a box is ticked.
    fn clear<'a>(&mut self, offered: impl Iterator<Item = &'a String>) {
        self.hidden.extend(offered.cloned());
        self.only = Some(BTreeSet::new());
    }

    /// Ticks the box of `value`.
    fn tick(&mut self, value: String) {
        self.hidden.remove(&value);
        if let Some(only) = &mut self.only {
            only.insert(value);
        }
    }

    /// Unticks the box of `value`. Where that leaves no box of `offered` ticked, nothing is
    /// listed until a box is ticked, as after "Clear".
    fn untick<'a>(&mut self, value: String, mut offered: impl Iterator<Item = &'a String>) {
        if let Some(only) = &mut self.only {
            only.remove(&value);
        }
        self.hidden.insert(value);
        if self.only.is_none() && offered.all(|value| self.hidden.contains(value)) {
            self.only = Some(BTreeSet::new());
        }
    }
}

/// What the filters on the table's headings leave out: a filter for each column of
/// [`Col::FILTERED`].
#[derive(Default)]
struct Filters {
    columns: [Filter; Col::FILTERED.len()],
}

impl Filters {
    /// Whether the filters leave `row` in the list.
    fn list(&self, row: &RecentRow) -> bool {
        Col::FILTERED
            .iter()
            .zip(&self.columns)
            .all(|(column, filter)| filter.lists(&row.cells[*column as usize]))
    }
}

/// How many commands each value of each column of [`Col::FILTERED`] is in.
type Offered = [BTreeMap<String, usize>; Col::FILTERED.len()];

/// What a filter calls the commands with nothing in its column.
const BLANK: &str = "(blank)";

/// How wide and how tall the button that opens a heading's filter is.
const FILTER_BUTTON: f32 = 16.0;

/// The space between a heading's title and the button of its filter.
const FILTER_GAP: f32 = 4.0;

/// The space above and below the text of a line of the table.
const LINE_PADDING: f32 = 5.0;

/// The space between the text of an outcome and each end of the pill it is drawn in.
const PILL_PADDING: f32 = 6.0;

/// The geometry the headings and every row share, so that the columns line up.
struct TableLayout {
    /// How wide each column is: as wide as the widest thing in it, its heading included.
    widths: [f32; Col::ALL.len()],
    /// Whether each column is drawn. The user's is not when no command says who ran it: the
    /// logs of a build of buck2 that does not record it would leave the column empty.
    shown: [bool; Col::ALL.len()],
    /// How wide a whole line is: every column, or the space the table is given if that is more.
    width: f32,
}

impl TableLayout {
    /// `users` is whether any command that could be listed says who ran it.
    fn new(ui: &egui::Ui, rows: &[(Opens, RecentRow)], sort: Sort, users: bool) -> Self {
        let shown = Col::ALL.map(|column| column != Col::User || users);
        let widths = Col::ALL.map(|column| {
            if !shown[column as usize] {
                return 0.0;
            }
            let filter = if Col::FILTERED.contains(&column) {
                FILTER_GAP + FILTER_BUTTON
            } else {
                0.0
            };
            let heading = title_width(ui, column, sort) + filter;
            let pill = if column == Col::Outcome {
                2.0 * PILL_PADDING
            } else {
                0.0
            };
            rows.iter()
                .map(|(_, row)| text_width(ui, &row.cells[column as usize]) + pill)
                .fold(heading, f32::max)
        });
        let drawn = shown.iter().filter(|shown| **shown).count();
        let needed = widths.iter().sum::<f32>()
            + Self::gap(ui) * (drawn - 1) as f32
            + 2.0 * ui.spacing().button_padding.x;
        Self {
            widths,
            shown,
            width: needed.max(ui.available_width()),
        }
    }

    /// The space between two columns.
    fn gap(ui: &egui::Ui) -> f32 {
        3.0 * ui.spacing().item_spacing.x
    }

    /// Allocates the next line of the table.
    fn line(&self, ui: &mut egui::Ui, sense: egui::Sense) -> (egui::Rect, egui::Response) {
        let height = ui.text_style_height(&egui::TextStyle::Body) + 2.0 * LINE_PADDING;
        ui.allocate_exact_size(egui::vec2(self.width, height), sense)
    }

    /// Where each column is on the line at `line`. A column that is not drawn takes no room.
    fn cells(&self, ui: &egui::Ui, line: egui::Rect) -> [egui::Rect; Col::ALL.len()] {
        let mut left = line.left() + ui.spacing().button_padding.x;
        Col::ALL.map(|column| {
            let width = self.widths[column as usize];
            let cell = egui::Rect::from_min_max(
                egui::pos2(left, line.top()),
                egui::pos2(left + width, line.bottom()),
            );
            if self.shown[column as usize] {
                left += width + Self::gap(ui);
            }
            cell
        })
    }
}

/// How wide the title of `column`'s heading is, with room for the mark of the order the table
/// is in: there is room under every heading, so that a click on one moves no column.
fn title_width(ui: &egui::Ui, column: Col, sort: Sort) -> f32 {
    text_width(ui, &format!("{}{}", column.title(), sort.arrow()))
}

/// Paints `text` on one line in `cell`, against its left edge or its right one.
fn paint_cell(ui: &egui::Ui, cell: egui::Rect, right: bool, text: &str, color: egui::Color32) {
    let font = egui::TextStyle::Body.resolve(ui.style());
    let (at, align) = if right {
        (cell.right_center(), egui::Align2::RIGHT_CENTER)
    } else {
        (cell.left_center(), egui::Align2::LEFT_CENTER)
    };
    ui.painter().text(at, align, text, font, color);
}

/// Paints how a command ended as a pill at the left of `cell`: green for a success, the failure
/// color for a failure. A command with no recorded end gets none.
fn paint_outcome(ui: &egui::Ui, cell: egui::Rect, text: &str, outcome: Outcome) {
    let fill = match outcome {
        Outcome::Success => config::ui_color(config::UI_SUCCESS),
        Outcome::Failed => widgets::fail_color(),
        Outcome::Unknown => return,
    };
    let font = egui::TextStyle::Body.resolve(ui.style());
    let ink = config::black_or_white_on(fill);
    let text = ui.painter().layout_no_wrap(text.to_owned(), font, ink);
    let size = text.size() + egui::vec2(2.0 * PILL_PADDING, 2.0);
    let pill = egui::Rect::from_min_size(
        egui::pos2(cell.left(), cell.center().y - size.y / 2.0),
        size,
    );
    ui.painter().rect_filled(pill, size.y / 2.0, fill);
    ui.painter()
        .galley(pill.min + egui::vec2(PILL_PADDING, 1.0), text, ink);
}

/// What a click on the recent-commands table asks for.
enum Clicked {
    /// A row: open its command.
    Row(Opens),
    /// A heading: put the table in this column's order.
    Heading(Col),
}

/// Draws the commands `found` lists as a table under a line of headings, and returns what was
/// clicked. The table is as wide as its widest row, and scrolls both ways inside the space it is
/// given. The headings are drawn even when their filters leave out every command, so that the
/// filters can be changed.
fn recent_table(
    ui: &mut egui::Ui,
    found: &Found,
    sort: Sort,
    filters: &mut Filters,
) -> Option<Clicked> {
    let layout = TableLayout::new(ui, &found.rows, sort, found.users);
    let mut clicked = None;
    egui::ScrollArea::both()
        .auto_shrink([false, true])
        .show(ui, |ui| {
            if let Some(column) = headings(ui, &layout, sort, filters, &found.offered) {
                clicked = Some(Clicked::Heading(column));
            }
            for (opens, row) in &found.rows {
                if row.show(ui, &layout).clicked() {
                    clicked = Some(Clicked::Row(opens.clone()));
                }
            }
            if found.rows.is_empty() {
                ui.horizontal(|ui| {
                    // first, at the left edge: an open filter lies over what comes after it
                    if ui.small_button("Clear filters").clicked() {
                        *filters = Filters::default();
                    }
                    ui.weak(all_left_out(found.left_out));
                });
            }
        });
    clicked
}

/// What the table says in place of its rows when the filters on its headings leave out all
/// `commands` of the commands it could list.
fn all_left_out(commands: usize) -> String {
    match commands {
        1 => "the filters on the headings leave out the one invocation".to_owned(),
        commands => format!("the filters on the headings leave out all {commands} invocations"),
    }
}

/// Draws the line of headings, each a button that puts the table in its column's order, and
/// beside the title of a column of [`Col::FILTERED`] the button of its filter. Returns the
/// column whose heading was clicked.
fn headings(
    ui: &mut egui::Ui,
    layout: &TableLayout,
    sort: Sort,
    filters: &mut Filters,
    offered: &Offered,
) -> Option<Col> {
    let (line, _) = layout.line(ui, egui::Sense::hover());
    let mut clicked = None;
    for (column, cell) in Col::ALL.into_iter().zip(layout.cells(ui, line)) {
        if !layout.shown[column as usize] {
            continue;
        }
        // The button of a filter comes after the title, and takes the clicks on it.
        let filter = Col::FILTERED
            .iter()
            .position(|filtered| *filtered == column);
        let button = egui::Rect::from_center_size(
            egui::pos2(
                cell.left() + title_width(ui, column, sort) + FILTER_GAP + FILTER_BUTTON / 2.0,
                cell.center().y,
            ),
            egui::Vec2::splat(FILTER_BUTTON),
        );
        let cell = match filter {
            Some(_) => cell.with_max_x(button.left()),
            None => cell,
        };
        if let Some(filter) = filter {
            filter_button(
                ui,
                button,
                column,
                &mut filters.columns[filter],
                &offered[filter],
            );
        }
        let id = ui.id().with(("recent-heading", column as usize));
        let response = ui
            .interact(cell, id, egui::Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text("click to sort");
        response.widget_info(|| {
            egui::WidgetInfo::labeled(egui::WidgetType::Button, true, column.title())
        });
        if response.clicked() {
            clicked = Some(column);
        }
        let arrow = if sort.column == column {
            sort.arrow()
        } else {
            ""
        };
        paint_cell(
            ui,
            cell,
            column.right_aligned(),
            &format!("{}{arrow}", column.title()),
            ui.visuals().strong_text_color(),
        );
    }
    ui.painter().hline(
        line.x_range(),
        line.bottom(),
        ui.visuals().widgets.noninteractive.bg_stroke,
    );
    clicked
}

/// Draws the button that opens the filter of `column` at `at`, and the filter while it is open:
/// a box to tick for each of `offered`, the values the column has among the commands that could
/// be listed, with how many of them have it. Above the boxes, where they are in view however
/// many values there are, "Select all" ticks every box and "Clear" unticks every one, so that
/// one tick after it lists one value alone. The button is filled in while the filter is in
/// force.
fn filter_button(
    ui: &mut egui::Ui,
    at: egui::Rect,
    column: Col,
    filter: &mut Filter,
    offered: &BTreeMap<String, usize>,
) {
    let id = ui.id().with(("recent-filter", column as usize));
    let left_out = filter.left_out(offered);
    let in_force = filter.in_force();
    let response = ui
        .interact(at, id, egui::Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text("click to choose which of these are listed");
    response.widget_info(|| {
        let label = match left_out {
            // every box is ticked, and what turns up later is still left out
            0 if in_force => format!("Filter {}: only what is ticked", column.title()),
            0 => format!("Filter {}", column.title()),
            left_out => format!("Filter {}: {left_out} left out", column.title()),
        };
        egui::WidgetInfo::labeled(egui::WidgetType::Button, true, label)
    });
    let visuals = ui.visuals();
    let (fill, ink) = if in_force {
        (visuals.selection.bg_fill, visuals.selection.stroke.color)
    } else if response.hovered() {
        (
            visuals.widgets.hovered.weak_bg_fill,
            visuals.strong_text_color(),
        )
    } else {
        (egui::Color32::TRANSPARENT, visuals.weak_text_color())
    };
    ui.painter().rect_filled(at, 3.0, fill);
    // three bars, each shorter than the one above: the mark of a filter
    for (bar, half) in [5.0, 3.5, 2.0].into_iter().enumerate() {
        ui.painter().hline(
            egui::Rangef::new(at.center().x - half, at.center().x + half),
            at.center().y + (bar as f32 - 1.0) * 3.5,
            egui::Stroke::new(1.5, ink),
        );
    }
    egui::Popup::menu(&response)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .show(|ui| {
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(filter.in_force(), egui::Button::new("Select all"))
                    .clicked()
                {
                    filter.select_all();
                }
                ui.separator();
                let any_ticked = offered.keys().any(|value| filter.lists(value));
                if ui
                    .add_enabled(any_ticked, egui::Button::new("Clear"))
                    .clicked()
                {
                    filter.clear(offered.keys());
                }
            });
            ui.separator();
            let mut ticked = Vec::new();
            for value in filter.boxes(offered) {
                let mut listed = filter.lists(value);
                let name = if value.is_empty() { BLANK } else { value };
                let commands = offered.get(value).copied().unwrap_or(0);
                if ui
                    .checkbox(&mut listed, format!("{name} ({commands})"))
                    .changed()
                {
                    ticked.push((value.clone(), listed));
                }
            }
            for (value, listed) in ticked {
                if listed {
                    filter.tick(value);
                } else {
                    filter.untick(value, offered.keys());
                }
            }
        });
}

/// The width `text` takes on one line of the body font.
fn text_width(ui: &egui::Ui, text: &str) -> f32 {
    let font = egui::TextStyle::Body.resolve(ui.style());
    ui.painter()
        .layout_no_wrap(text.to_owned(), font, egui::Color32::PLACEHOLDER)
        .size()
        .x
}

/// One row of the recent-commands table.
struct RecentRow {
    /// The text under each column, by [`Col`]. All but the command, its ID and the size of its
    /// log come out of the log, and are empty until a worker thread has read them.
    cells: [String; Col::ALL.len()],
    /// What a column is put in order by where its text would order wrongly: a time, a duration
    /// or a size. `NaN` where the text orders well enough, and where the row has no number.
    keys: [f64; Col::ALL.len()],
    /// How the command ended, once that has been read.
    outcome: Option<Outcome>,
    /// What the box searches, in lower case: the whole command line, options included, and the
    /// Command ID.
    searched: String,
    /// Whether its time is told as how long ago it was. Such a text goes out of date as the
    /// window sits.
    ages: bool,
}

#[cfg(test)]
thread_local! {
    /// How many rows this thread has made, for a test that counts them.
    static ROWS_MADE: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl RecentRow {
    fn new(
        log: &ingest::RecentLog,
        invoked: Option<&ingest::Invoked>,
        outcome: Option<Outcome>,
        checkout: Option<&Path>,
        clock: &Clock,
    ) -> Self {
        #[cfg(test)]
        ROWS_MADE.with(|made| made.set(made.get() + 1));
        // the log's file name carries the subcommand, so it is there before the header is read
        let command = if log.command.is_empty() {
            log.path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default()
        } else {
            log.command.clone()
        };
        let args = invoked.map_or(&[][..], |invoked| invoked.args.as_slice());
        let command_line = invoked.map_or(command.as_str(), |invoked| &invoked.command_line);
        // a log whose header cannot be read still says when it was last written
        let recorded_start = invoked.and_then(|invoked| invoked.started);
        let started = recorded_start.or(log.modified);
        // from when the command says it started to the last thing it wrote to its log
        let took = recorded_start
            .zip(log.modified)
            .and_then(|(started, modified)| modified.duration_since(started).ok());

        let mut cells: [String; Col::ALL.len()] = Default::default();
        let mut keys = [f64::NAN; Col::ALL.len()];
        let mut set = |column: Col, text: String, key: Option<f64>| {
            cells[column as usize] = text;
            keys[column as usize] = key.unwrap_or(f64::NAN);
        };
        set(
            Col::Timestamp,
            started
                .and_then(|started| clock.when(started))
                .unwrap_or_default(),
            started
                .and_then(|started| started.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|since_epoch| since_epoch.as_secs_f64()),
        );
        set(
            Col::User,
            invoked
                .and_then(|invoked| invoked.user.clone())
                .unwrap_or_default(),
            None,
        );
        set(Col::Command, command.clone(), None);
        let ended = match outcome {
            Some(Outcome::Success) => "Success",
            Some(Outcome::Failed) => "Failed",
            Some(Outcome::Unknown) | None => "",
        };
        set(Col::Outcome, ended.to_owned(), None);
        set(Col::CommandId, short_id(&log.trace_id), None);
        set(Col::Mode, command_line::mode(args), None);
        set(Col::Target, command_line::targets(args), None);
        set(
            Col::Duration,
            took.map_or_else(String::new, |took| humanize::dur(took.as_micros() as f64)),
            took.map(|took| took.as_secs_f64()),
        );
        set(
            Col::Size,
            analyses::fmt_bytes(log.bytes as i64),
            Some(log.bytes as f64),
        );
        set(
            Col::StartedIn,
            invoked.map_or_else(String::new, |invoked| {
                started_in(&invoked.working_dir, checkout)
            }),
            None,
        );

        Self {
            searched: format!("{command_line}\n{}", log.trace_id).to_lowercase(),
            ages: started.is_some_and(|started| clock.told_as_ago(started).is_some()),
            cells,
            keys,
            outcome,
        }
    }

    /// The row of a command that has no log on this machine. Where it was started is the
    /// machine and the checkout there.
    fn elsewhere(command: &remote::Command, clock: &Clock) -> Self {
        let machine = machine_of(&command.host);
        let log = ingest::RecentLog {
            path: PathBuf::new(),
            trace_id: command.id.clone(),
            command: command.command.clone(),
            // what a row takes for the last thing a command wrote to its log
            modified: command
                .started
                .zip(command.took)
                .map(|(started, took)| started + took),
            bytes: command.log_bytes,
        };
        let invoked = ingest::Invoked {
            args: command.args.clone(),
            command_line: command.line(),
            working_dir: format!("{machine}: {}", command.checkout),
            started: command.started,
            user: Some(command.user.clone()).filter(|user| !user.is_empty()),
        };
        Self::new(&log, Some(&invoked), Some(command.outcome), None, clock)
    }

    /// What a screen reader, and a test, calls the row: its cells, without the empty ones.
    fn label(&self) -> String {
        self.cells
            .iter()
            .filter(|cell| !cell.is_empty())
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Whether `filter`, already in lower case, is found in the row's command line or Command
    /// ID. An empty filter is found in every row.
    fn matches(&self, filter: &str) -> bool {
        self.searched.contains(filter)
    }

    /// Draws the row on the next line of the table. The whole row is one click target.
    fn show(&self, ui: &mut egui::Ui, layout: &TableLayout) -> egui::Response {
        let (line, response) = layout.line(ui, egui::Sense::click());
        response.widget_info(|| {
            egui::WidgetInfo::labeled(egui::WidgetType::Button, true, self.label())
        });
        if ui.is_rect_visible(line) {
            // what the row is filled with while the pointer or the keyboard is on it
            let mut lit = None;
            if response.hovered() || response.has_focus() {
                let visuals = ui.style().interact(&response);
                ui.painter()
                    .rect_filled(line, visuals.corner_radius, visuals.weak_bg_fill);
                lit = Some(visuals.weak_bg_fill);
            }
            for (column, cell) in Col::ALL.into_iter().zip(layout.cells(ui, line)) {
                if !layout.shown[column as usize] {
                    continue;
                }
                let text = &self.cells[column as usize];
                match (column, self.outcome) {
                    (Col::Outcome, Some(outcome)) => paint_outcome(ui, cell, text, outcome),
                    _ => {
                        let ink = column.text_color(ui.visuals());
                        // an aside's ink is made for the look's ground, not for this fill
                        let ink = lit.map_or(ink, |fill| {
                            looks::ink_on(fill, ink, ui.visuals().strong_text_color())
                        });
                        paint_cell(ui, cell, column.right_aligned(), text, ink)
                    }
                }
            }
            ui.painter().hline(
                line.x_range(),
                line.bottom(),
                egui::Stroke::new(1.0, ui.visuals().faint_bg_color),
            );
        }
        response.on_hover_cursor(egui::CursorIcon::PointingHand)
    }
}

/// A Command ID cut down to its first group of digits, which is enough to tell the listed
/// commands apart. The box searches the whole ID.
fn short_id(id: &str) -> String {
    match id.split_once('-') {
        Some((first, _)) => format!("{first}\u{2026}"),
        None => id.to_owned(),
    }
}

/// The name the list calls a machine by: its host name up to the first dot.
fn machine_of(host: &str) -> &str {
    host.split('.').next().unwrap_or_default()
}

/// Where a command was started, for the table: relative to `checkout` when it is inside it,
/// spelled out for the checkout's own root, and as recorded otherwise.
fn started_in(working_dir: &str, checkout: Option<&Path>) -> String {
    let inside = checkout.and_then(|checkout| Path::new(working_dir).strip_prefix(checkout).ok());
    match inside {
        Some(relative) if relative.as_os_str().is_empty() => "checkout root".to_owned(),
        Some(relative) => relative.display().to_string(),
        None => working_dir.to_owned(),
    }
}

/// How far back a time is told as how long ago it was: see [`Clock::when`].
const TOLD_AS_AGO: Duration = Duration::from_secs(3600);

/// What time it is, and the time zone that times of day are told in.
#[derive(Clone)]
struct Clock {
    now: SystemTime,
    zone: jiff::tz::TimeZone,
}

impl Clock {
    /// This machine's clock and time zone.
    fn system() -> Self {
        Self {
            now: SystemTime::now(),
            zone: jiff::tz::TimeZone::system(),
        }
    }

    fn zoned(&self, time: SystemTime) -> Option<jiff::ZonedDateTime> {
        let since_epoch = time.duration_since(std::time::UNIX_EPOCH).ok()?;
        let timestamp = jiff::Timestamp::from_second(since_epoch.as_secs() as i64).ok()?;
        Some(timestamp.to_zoned_datetime(self.zone.clone()))
    }

    /// `time` the way a list of recent commands tells it. Someone looking for the command they
    /// have just run goes by how long ago it was, so a time within the last hour is told that
    /// way: `just now`, `7 min ago`. Any other is told by its day and its time of day.
    fn when(&self, time: SystemTime) -> Option<String> {
        match self.told_as_ago(time) {
            Some(ago) => Some(humanize::ago(ago)),
            None => self.day_and_time(time),
        }
    }

    /// How long ago `time` was, when [`Self::when`] tells it that way: it is within the last
    /// hour, and not ahead of this clock.
    fn told_as_ago(&self, time: SystemTime) -> Option<Duration> {
        let ago = self.now.duration_since(time).ok()?;
        (ago < TOLD_AS_AGO).then_some(ago)
    }

    /// How long until [`Self::when`] tells `time` in other words, for a time it tells as how
    /// long ago it was: until the next whole minute of its age. At the last of them the time
    /// is an hour old, and is told by its day and time of day from then on.
    fn retold_in(&self, time: SystemTime) -> Option<Duration> {
        let ago = self.told_as_ago(time)?;
        let into_the_minute = Duration::new(ago.as_secs() % 60, ago.subsec_nanos());
        Some(Duration::from_secs(60) - into_the_minute)
    }

    /// `time` by its day and its time of day: `Today 5:53 PM`, `Yesterday 9:18 PM`,
    /// `Nov 3 2:10 PM` and, for another year, `Nov 3, 2025 2:10 PM`.
    fn day_and_time(&self, time: SystemTime) -> Option<String> {
        let (at, now) = (self.zoned(time)?, self.zoned(self.now)?);
        let day = if at.date() == now.date() {
            "Today".to_owned()
        } else if now.date().yesterday().ok() == Some(at.date()) {
            "Yesterday".to_owned()
        } else if at.year() == now.year() {
            jiff::fmt::strtime::format("%b %-d", &at).ok()?
        } else {
            jiff::fmt::strtime::format("%b %-d, %Y", &at).ok()?
        };
        let time_of_day = jiff::fmt::strtime::format("%-I:%M %p", &at).ok()?;
        Some(format!("{day} {time_of_day}"))
    }
}

/// The last part of the names of the files the dialog offers first: event logs as buck2 names
/// them, and traces.
const PICKED_EXTENSIONS: [&str; 6] = ["zst", "gz", "pb", "proto", "json-lines", "json"];

/// What a file picked in the dialog opens as: an event log when its name is one's, and
/// otherwise a trace. A dependency graph opens the trace it is beside. `root` is the checkout
/// to go by. A file that does not begin as a trace does is neither, and is given back:
/// [`neither`] says so of it.
fn picked_request(path: PathBuf, root: &Path) -> Result<Request, PathBuf> {
    if let Some(ingest::Source::Path(_)) = ingest::classify_source(&path.to_string_lossy()) {
        // the path as it was picked: a name that is not UTF-8 is the file's name all the same
        return Ok(Request::Ingest(ingest::Source::Path(path), root.to_owned()));
    }
    let trace = trace_beside(&path).unwrap_or(path);
    match begins_as_a_trace(&trace) {
        Some(false) => Err(trace),
        // a file that cannot be read is left to the load, which says why
        Some(true) | None => Ok(Request::Trace(trace)),
    }
}

/// The trace beside the dependency graph at `graph`, going by their names: `x-graph.json` and
/// `x-graph.jsonl` are beside `x-trace.json`. `None` when the file is not named as a graph
/// is, or has no trace beside it.
fn trace_beside(graph: &Path) -> Option<PathBuf> {
    let name = graph.file_name()?.to_str()?;
    let command = name
        .strip_suffix("-graph.json")
        .or_else(|| name.strip_suffix("-graph.jsonl"))?;
    let trace = graph.with_file_name(format!("{command}-trace.json"));
    trace.is_file().then_some(trace)
}

/// Whether the file at `path` begins as a trace does: with the `[` that opens its list of
/// events. `None` when the file cannot be read.
fn begins_as_a_trace(path: &Path) -> Option<bool> {
    let mut head = Vec::new();
    let file = std::fs::File::open(path).ok()?;
    file.take(4096).read_to_end(&mut head).ok()?;
    let text = head.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&head);
    let begins = text.iter().find(|byte| !byte.is_ascii_whitespace());
    Some(begins == Some(&b'['))
}

/// What the window says of a picked file that is neither an event log nor a trace.
fn neither(file: &Path) -> String {
    let name = file.file_name().unwrap_or(file.as_os_str());
    format!(
        "{} is neither an event log nor a retrace trace.",
        name.to_string_lossy()
    )
}

/// A file dialog that is up: it yields the picked file, or `None` if it was cancelled.
pub type Dialog = mpsc::Receiver<Option<PathBuf>>;

/// Runs the file dialog, starting in `start` if given.
///
/// On a thread of its own on purpose: the dialog is modal to whatever thread runs it, and the
/// window is to go on painting, including while someone browses for two minutes and then
/// cancels.
fn spawn_picker(start: Option<PathBuf>) -> Dialog {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut d = rfd::FileDialog::new()
            .set_title("Open an event log or a retrace trace")
            .add_filter("event logs and traces", &PICKED_EXTENSIONS)
            .add_filter("any file", &["*"]);
        if let Some(p) = start {
            d = d.set_directory(p);
        }
        drop(tx.send(d.pick_file()));
    });
    rx
}

/// Where the file dialog starts, or `None` to leave that to the dialog. It starts among event
/// logs: in the log directory of the checkout around `root`, or else of the first of `ran_in`
/// that is in a checkout on this machine with logs in it. `ran_in` is where the listed
/// commands ran, on whichever machine. The newest log of the checkout is then the last file
/// that the dialog lists.
fn dialog_start<'a>(root: &'a Path, ran_in: impl IntoIterator<Item = &'a Path>) -> Option<PathBuf> {
    std::iter::once(root)
        .chain(ran_in)
        .filter_map(ingest::project_root)
        .map(|checkout| checkout.join("buck-out/v2/log"))
        .find(|logs| logs.is_dir())
}

/// Shows the file dialog for a chooser, from its start page or from beside its box, starting
/// in `start`: `picking` is then the dialog, or `refused` why none is shown. A window in the
/// hands of a program that drives it shows no dialog: that is a person's to ask for. `shows`
/// is the dialog that a test has the chooser show.
fn pick(
    ctx: &egui::Context,
    shows: Option<fn(Option<PathBuf>) -> Dialog>,
    start: Option<PathBuf>,
    picking: &mut Option<Dialog>,
    refused: &mut Option<Refused>,
) {
    match driver::may(ctx, Outside::ChooseFile) {
        Ok(()) => *picking = Some(shows.unwrap_or(spawn_picker)(start)),
        Err(why) => *refused = Some(why),
    }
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
        Some(Some(p)) => match picked_request(p, &typed_root(app)) {
            Ok(request) => app.open.req = Some(request),
            Err(file) => app.open.err = Some(neither(&file)),
        },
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
pub(super) fn typed_root(app: &Ready) -> PathBuf {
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
    /// Whether the list was last forgotten while the window was in the hands of a program
    /// that drives it: see [`Chooser::forget`].
    forgotten_for_a_program: bool,
    /// What is typed in the box.
    pub(super) text: String,
    /// The file dialog the chooser has up. When a command opens, the dialog goes with the
    /// window, so that what is picked in it still opens.
    pub(super) picking: Option<mpsc::Receiver<Option<PathBuf>>>,
    /// What the chooser says of the file last picked in its dialog, when that was neither an
    /// event log nor a trace. It stands until a dialog of the chooser's next ends.
    not_opened: Option<String>,
    /// What the start page's tile for the latest command would open when it was last drawn.
    latest_shown: Option<Opens>,
    /// Puts the caret in the box on the next frame.
    focus: bool,
    /// The order the table is in.
    sort: Sort,
    /// What the filters on the table's headings leave out.
    filters: Filters,
    /// The time and time zone to go by, for a chooser that has to draw the same thing whenever
    /// and wherever it is drawn. `None` goes by this machine's.
    clock: Option<Clock>,
    /// The record of commands to ask for the commands that have no log on this machine, for a
    /// chooser that a test draws. `None` asks the record this build has, if it has one.
    elsewhere: Option<remote::Source>,
    /// The settings that say how many commands the record is asked for at most, for a chooser
    /// that a test draws: no test changes the settings of its process. `None` goes by the
    /// settings in use.
    settings: Option<fn() -> config::Settings>,
    /// What the chooser last would not do because a program that drives the window asked for
    /// it: a search of everyone's commands, or a file dialog.
    refused: Option<Refused>,
    /// The file dialog to show, given where it starts, for a chooser that a test draws: no
    /// test shows this machine's. `None` shows it.
    dialog: Option<fn(Option<PathBuf>) -> Dialog>,
}

impl Chooser {
    /// A chooser about to open over a command, ready to be typed into.
    pub(super) fn focused() -> Self {
        Self {
            focus: true,
            ..Default::default()
        }
    }

    /// A chooser that takes the time to be `now`, and tells times of day in UTC. For a test
    /// that compares what it draws with a picture: the table names days and tells times of day.
    pub fn at_utc(now: SystemTime) -> Self {
        Self {
            clock: Some(Clock {
                now,
                zone: jiff::tz::TimeZone::UTC,
            }),
            ..Default::default()
        }
    }

    /// Forgets the list, so that it is read again when the chooser is next drawn.
    ///
    /// That can be long after: an Open forgets it, and the chooser is drawn again once the
    /// command has failed to load. A list that is forgotten while the window is in the hands
    /// of a program that drives it is read again without asking the record of commands,
    /// whenever that is: asking it then would be what the program's press led to. It is
    /// asked again once a person has the list forgotten, as Refresh does.
    fn forget(&mut self, ctx: &egui::Context) {
        self.recent = None;
        self.forgotten_for_a_program = driver::in_hands(ctx);
    }

    /// The same chooser, asking `source` for the commands that have no log on this machine.
    pub fn asking(mut self, source: remote::Source) -> Self {
        self.elsewhere = Some(source);
        self
    }

    /// The same chooser, going by what `settings` gives each time the list is read, in place
    /// of the settings in use.
    pub fn going_by(mut self, settings: fn() -> config::Settings) -> Self {
        self.settings = Some(settings);
        self
    }

    /// Takes up a save in the Preferences window. A list that was asked for another number
    /// of commands than the settings now say is forgotten, as Refresh has it forgotten: a
    /// save is a person's, so the record of commands is asked again.
    pub(super) fn take_up(&mut self, ctx: &egui::Context, saved: &super::prefs_ui::Applied) {
        if saved.now.max_listed != saved.before.max_listed {
            self.forget(ctx);
        }
    }

    /// The same chooser with a file dialog up, for a test: `dialog` yields what is picked in
    /// it, or `None` when it is cancelled.
    pub fn with_dialog_up(mut self, dialog: Dialog) -> Self {
        self.picking = Some(dialog);
        self
    }

    /// The same chooser, showing `dialog` where it would show this machine's file dialog, for
    /// a test: `dialog` is given where the dialog starts.
    pub fn showing(mut self, dialog: fn(Option<PathBuf>) -> Dialog) -> Self {
        self.dialog = Some(dialog);
        self
    }
}

/// The commands to list, read the first time they are asked for: see [`Chooser::recent`].
/// `given` is the record of commands a test has the chooser ask, and `settings` the settings a
/// test has it go by: they say how many commands the record is asked for at most, as the
/// settings in use do where no test gives any.
///
/// Asking the record is a person's to cause. A list that is read while the window is in the
/// hands of a program that drives it is of this machine's logs, and says so. So is one that
/// is read `for_a_program`: it was forgotten in a program's hands, whoever has the window now.
fn listed<'a>(
    ctx: &egui::Context,
    recent: &'a mut Option<RecentList>,
    given: Option<remote::Source>,
    settings: Option<fn() -> config::Settings>,
    root: &Path,
    for_a_program: bool,
) -> &'a mut RecentList {
    recent.get_or_insert_with(|| {
        // the record is looked for here, when the list is read: not on every frame
        let record = given.or_else(remote::source);
        let asked = record.map(|record| {
            if for_a_program {
                Err(Refused(Outside::AskRecord))
            } else {
                driver::may(ctx, Outside::AskRecord).map(|()| record)
            }
        });
        let limit =
            settings.map_or_else(config::max_listed, |settings| settings().commands.listed());
        let mut list = RecentList::read(root, asked.and_then(Result::ok), limit);
        list.unasked = asked.and_then(Result::err);
        list
    })
}

/// Takes in what the chooser's file dialog ended with, if it is done: what to load, or what
/// the chooser is to say of a file that is not one to open.
fn take_pick(chooser: &mut Chooser, root: &Path) -> Option<Request> {
    let picked = take_picked(&mut chooser.picking)?;
    chooser.not_opened = None;
    match picked_request(picked?, root) {
        Ok(request) => Some(request),
        Err(file) => {
            chooser.not_opened = Some(neither(&file));
            None
        }
    }
}

/// The newest listed command, as the start page's tile for it has it.
#[derive(Debug, PartialEq)]
struct Latest {
    opens: Opens,
    /// What the tile says of it: when it ran, and on which machine when it has no log on this
    /// one, then what was run. The time is first, where a tile too narrow for all of it still
    /// shows it.
    says: String,
    /// How long until `says` tells its time in other words. `None` when it will not.
    retold_in: Option<Duration>,
}

/// The newest listed command: see [`Latest`].
fn latest(list: &RecentList, clock: &Clock) -> Option<Latest> {
    let (newest, started) = list.newest()?;
    let (opens, row, machine) = match newest {
        Listed::Log(index) => {
            let log = list.logs.as_ref().ok()?.get(index)?;
            let invoked = list.invoked.get(index)?.as_ref();
            let outcome = *list.outcomes.get(index)?;
            let checkout = list.checkout.as_deref();
            let row = RecentRow::new(log, invoked, outcome, checkout, clock);
            (Opens::Log(log.path.clone()), row, "")
        }
        Listed::Elsewhere(command) => {
            let row = RecentRow::elsewhere(command, clock);
            let machine = machine_of(&command.host);
            (Opens::recorded(command), row, machine)
        }
    };
    let cell = |column: Col| row.cells[column as usize].as_str();
    let said = |parts: &[&str], between: &str| {
        let parts: Vec<&str> = parts
            .iter()
            .copied()
            .filter(|part| !part.is_empty())
            .collect();
        parts.join(between)
    };
    let on = if machine.is_empty() {
        String::new()
    } else {
        format!("on {machine}")
    };
    let ran = said(&[cell(Col::Command), cell(Col::Target)], " ");
    let when = said(&[cell(Col::Timestamp), &on], " ");
    Some(Latest {
        opens,
        says: said(&[&when, &ran], " \u{00b7} "),
        retold_in: started.and_then(|started| clock.retold_in(started)),
    })
}

/// What the start page is headed, and the line under that.
const START: &str = "Start";
const START_SAYS: &str = "Open a Buck2 invocation to see where its time went: start with one \
                          of these, or pick one from the list.";

/// The start page's tiles, each by its name and what it says under it. The first says which
/// command it opens, and what [`no_latest`] gives when there is none.
const LATEST: &str = "Latest invocation";
const NO_LATEST: &str = "none listed yet";
const NO_LATEST_HERE: &str = "no Buck checkout here to list the invocations of";
const BY_ID: (&str, &str) = (
    "Invocation by its ID",
    "paste its Command ID, or a link to it",
);
const A_FILE_SAYS: &str = "an event log, or a trace that retrace saved";
const TOUR: (&str, &str) = (
    "New to retrace?",
    "Getting started: how to open an invocation and read the window",
);

/// How wide a tile of the start page is at most and at least, and the room between two of
/// them.
const TILE_WIDEST: f32 = 250.0;
const TILE_NARROWEST: f32 = 180.0;
const TILE_GAP: f32 = 10.0;

/// What the tile for the latest command says when there is none to open. With no checkout to
/// list the commands of, and no record of commands to ask, none will be listed later either.
fn no_latest(list: &RecentList) -> &'static str {
    if list.checkout.is_none() && list.elsewhere.is_none() {
        NO_LATEST_HERE
    } else {
        NO_LATEST
    }
}

/// How wide each of the start page's four tiles is in a row `available` wide: four across
/// where there is room for them, else two rows of two, else one under the other. A whole
/// number, so that the tiles of a row never add up to more than the row by a rounding.
fn tile_width(available: f32) -> f32 {
    let across = |tiles: f32| (available - (tiles - 1.0) * TILE_GAP) / tiles;
    [4.0, 2.0]
        .into_iter()
        .map(across)
        .find(|width| *width >= TILE_NARROWEST)
        .unwrap_or(available)
        .min(TILE_WIDEST)
        .floor()
}

/// The top of the window that has no command in it: what retrace is for, and a tile for each
/// way to open a command. Returns what to load, if a tile chose it this frame.
fn start_page(chooser: &mut Chooser, root: &Path, ui: &mut egui::Ui) -> Option<Request> {
    // Taken in before the tiles are drawn: the tile for the dialog is free again in the frame
    // the dialog is done, and nothing may draw the window again after that one.
    let mut req = take_pick(chooser, root);
    ui.add_space(6.0);
    ui.label(egui::RichText::new(START).size(20.0).strong());
    ui.weak(START_SAYS);
    ui.add_space(8.0);
    let clock = chooser.clock.clone().unwrap_or_else(Clock::system);
    let for_a_program = chooser.forgotten_for_a_program;
    let list = listed(
        ui.ctx(),
        &mut chooser.recent,
        chooser.elsewhere,
        chooser.settings,
        root,
        for_a_program,
    );
    let latest = latest(list, &clock);
    let no_latest = no_latest(list);
    if let Some(retold_in) = latest.as_ref().and_then(|latest| latest.retold_in) {
        // nothing else draws the window again when the tile's words go out of date
        ui.ctx().request_repaint_after(retold_in);
    }
    // A press is for the command the tile had when it was pressed: the one it was last drawn
    // with. What has been read since can make another command the newest.
    let now = latest.as_ref().map(|latest| latest.opens.clone());
    let pressed = std::mem::replace(&mut chooser.latest_shown, now.clone()).or(now);
    let width = tile_width(ui.available_width());
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(TILE_GAP, TILE_GAP);
        let says = latest.as_ref().map_or(no_latest, |latest| &*latest.says);
        if widgets::tile(ui, LATEST, says, latest.is_some(), width).clicked()
            && let Some(opens) = pressed
        {
            req = Some(opens.request(root));
        }
        if widgets::tile(ui, BY_ID.0, BY_ID.1, true, width).clicked() {
            chooser.focus = true;
        }
        // one file dialog at a time
        let free = chooser.picking.is_none();
        let file = widgets::tile(ui, A_FILE, A_FILE_SAYS, free, width);
        if !free {
            file.on_hover_text(DIALOG_UP);
        } else if file.clicked() {
            let start = dialog_start(root, list.ran_in());
            pick(
                ui.ctx(),
                chooser.dialog,
                start,
                &mut chooser.picking,
                &mut chooser.refused,
            );
        }
        if widgets::tile(ui, TOUR.0, TOUR.1, true, width).clicked() {
            super::help_menu::show_start(ui.ctx());
        }
    });
    req
}

/// Where the button for the file dialog is, as the chooser is drawn.
#[derive(Clone, Copy, PartialEq)]
enum FileButton {
    /// On the page around the chooser, which draws it.
    OnThePage,
    /// Beside the chooser's box. It is `free` unless the window around the chooser has a
    /// dialog up.
    BesideTheBox { free: bool },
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
    let ctx = ui.ctx().clone();
    // ⇧Esc closes every popup: the Help window and the Preferences window are the ones this
    // window can have.
    if super::help_menu::close_on_shift_escape(&ctx) {
        super::prefs_ui::close(&ctx);
    }
    egui::Panel::top("bar").show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.menu_button("View", super::prefs_ui::menu_item);
            ui.menu_button("Help", |ui| super::help_menu::menu(ui, None));
            super::help_menu::bar_end(ui);
        });
    });
    egui::CentralPanel::default().show(ui, |ui| {
        let said = match notice {
            Some(Notice::Failed(err)) => Some(format!("retrace: {err}")),
            // The command is named, not pointed at: by the time the list is read, a command
            // run since may be above it.
            Some(Notice::NothingToShow {
                command_id: Some(id),
            }) => Some(format!(
                "The newest invocation, {id}, ran no actions, so it has no timeline to open on. \
                 Choose another invocation below, or paste that Command ID in the box to see its \
                 command profile."
            )),
            Some(Notice::NothingToShow { command_id: None }) => Some(
                "The newest invocation ran no actions, so it has no timeline to open on. Choose \
                 another invocation below."
                    .to_owned(),
            ),
            None => None,
        };
        if let Some(said) = said {
            ui.label(egui::RichText::new(said).size(13.0));
            ui.separator();
        }
        let from_the_page = start_page(chooser, root, ui);
        ui.add_space(6.0);
        ui.separator();
        req = show_chooser(chooser, root, FileButton::OnThePage, ui).or(from_the_page);
        if req.is_some() {
            // as after any Open: coming back to the list reads it again. Not before the list
            // is drawn, which would read it again now.
            chooser.forget(&ctx);
        }
    });
    super::help_menu::window(&ctx, config::native_popups(), None);
    // A save puts the settings in use, and this window keeps none of its own to take them up:
    // only its list, which was asked for as many commands as the settings said then.
    if let Some(saved) = super::prefs_ui::window(&ctx, config::native_popups()) {
        chooser.take_up(&ctx, &saved);
    }
    req
}

/// How wide the chooser's box is.
const BOX_WIDTH: f32 = 520.0;

/// What the chooser's popup over a command is called, in its title bar and among the popups.
/// A row of it is one run of buck2, of any kind. "Command" is the heading of the column that
/// says which kind: a build, a test.
const CHOOSER_KEY: &str = "Buck2 invocations";

/// What opens that popup is called in the Open menu.
const CHOOSER_ITEM: &str = "Buck2 invocations\u{2026}";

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
    /// The commands the text leaves in the list, less the ones the filters on the headings
    /// leave out.
    rows: Vec<(Opens, RecentRow)>,
    /// How many commands the filters on the headings leave out.
    left_out: usize,
    /// What those filters offer: the values of their columns among the commands the text
    /// leaves in the list, with how many commands have each.
    offered: Offered,
    /// Whether any command the text leaves in the list says who ran it.
    users: bool,
    /// What Open takes, and Enter when it opens: what the text names outright, or failing that
    /// the one listed command the text narrows the list to.
    opens: Option<Request>,
    /// Whether the text names what `opens` outright.
    names: bool,
    /// What the list says in place of its rows when the text leaves none.
    no_match: &'static str,
}

/// Works out what `typed`, the text in the box, finds in `list` and opens, given the `filters`
/// on the table's headings. The rows come in the order `sort` asks for, with their times told
/// by `clock`.
fn find(
    list: &RecentList,
    typed: &str,
    root: &Path,
    clock: &Clock,
    sort: Sort,
    filters: &Filters,
) -> Found {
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
    let rows = list.rows(&filter, clock, sort);
    // Someone who types `test` beside a file called `test` is looking for their test command.
    let named = named.or_else(|| {
        let dir = std::env::current_dir().ok()?;
        bare_file(typed, &dir).filter(|_| rows.is_empty())
    });
    let no_match = match &named {
        Some(Request::Ingest(ingest::Source::TraceId(_), _)) => unlisted_id(cfg!(fbcode_build)),
        Some(_) => "not in this list \u{2014} Open loads this file",
        None => "no listed invocation matches",
    };
    let mut offered = Offered::default();
    for (_, row) in &rows {
        for (column, values) in Col::FILTERED.iter().zip(&mut offered) {
            *values
                .entry(row.cells[*column as usize].clone())
                .or_default() += 1;
        }
    }
    let users = rows
        .iter()
        .any(|(_, row)| !row.cells[Col::User as usize].is_empty());
    let unfiltered = rows.len();
    let rows: Vec<(Opens, RecentRow)> = rows
        .into_iter()
        .filter(|(_, row)| filters.list(row))
        .collect();
    let only = match rows.as_slice() {
        [(opens, _)] if !typed.is_empty() => Some(opens.clone()),
        _ => None,
    };
    let names = named.is_some();
    let opens = named.or_else(|| only.map(|opens| opens.request(root)));
    Found {
        left_out: unfiltered - rows.len(),
        rows,
        offered,
        users,
        opens,
        names,
        no_match,
    }
}

/// Draws the chooser into `ui`: the box, then the commands of the checkout around `root`.
/// `file_button` is where the button for the file dialog is. Returns what to load, if anything
/// was chosen this frame.
fn show_chooser(
    chooser: &mut Chooser,
    root: &Path,
    file_button: FileButton,
    ui: &mut egui::Ui,
) -> Option<Request> {
    let mut req = take_pick(chooser, root);
    if chooser.picking.is_some() {
        // nothing else wakes the window when the dialog's thread finishes
        ui.ctx().request_repaint_after(Duration::from_millis(100));
    }
    let for_a_program = chooser.forgotten_for_a_program;
    let list = listed(
        ui.ctx(),
        &mut chooser.recent,
        chooser.elsewhere,
        chooser.settings,
        root,
        for_a_program,
    );
    list.poll(ui.ctx());
    let clock = chooser.clock.clone().unwrap_or_else(Clock::system);
    let sort = chooser.sort;

    let found = ui
        .horizontal(|ui| {
            let hint = match &list.elsewhere {
                Some(_) => "search invocations, or paste a Command ID, a link or a path",
                None => "search these invocations, or paste a Command ID, a link or a path",
            };
            let input = ui.add(
                egui::TextEdit::singleline(&mut chooser.text)
                    .desired_width(BOX_WIDTH)
                    .hint_text(hint),
            );
            if std::mem::take(&mut chooser.focus) {
                input.request_focus();
            }
            let entered = input.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            // Only now, with this frame's keys in the text: a paste and the Enter after it can
            // arrive together, and the Enter is for what was pasted.
            let filters = &chooser.filters;
            let typed = chooser.text.trim();
            let mut found = find(list, typed, root, &clock, sort, filters);
            let searched = list
                .elsewhere
                .as_ref()
                .map(|elsewhere| elsewhere.searched(typed));
            let does = if entered {
                enter(typed, found.names, searched)
            } else {
                Enter::Nothing
            };
            let open = ui
                .add_enabled(found.opens.is_some(), egui::Button::new("Open"))
                .on_disabled_hover_text(
                    "type a Command ID, a link to one, a log or trace path, or enough to leave \
                     one invocation listed",
                )
                .clicked();
            if (open || does == Enter::Open)
                && let Some(request) = found.opens.take()
            {
                req = Some(request);
            }
            if does == Enter::Search
                && let Some(elsewhere) = &mut list.elsewhere
            {
                match driver::may(ui.ctx(), Outside::AskRecord) {
                    Ok(()) => {
                        // as many as the list itself was asked for
                        let limit = elsewhere.mine.query.limit;
                        let everyone = remote::Query::everyone(typed).at_most(limit);
                        elsewhere.search = Some(Asked::start(elsewhere.source, everyone));
                        chooser.refused = None;
                    }
                    Err(refused) => chooser.refused = Some(refused),
                }
            }
            if entered && req.is_none() {
                // Enter takes the keyboard from the box, and whoever searches goes on typing
                input.request_focus();
            }
            if let FileButton::BesideTheBox { free } = file_button
                && ui
                    .add_enabled(free && chooser.picking.is_none(), egui::Button::new(A_FILE))
                    .on_hover_text(A_FILE_OPENS)
                    .clicked()
            {
                let start = dialog_start(root, list.ran_in());
                pick(
                    ui.ctx(),
                    chooser.dialog,
                    start,
                    &mut chooser.picking,
                    &mut chooser.refused,
                );
            }
            found
        })
        .inner;
    if let Some(not_opened) = &chooser.not_opened {
        ui.label(not_opened);
    }
    if found.rows.iter().any(|(_, row)| row.ages) {
        // nothing else draws the window again as the minutes go by
        ui.ctx().request_repaint_after(Duration::from_secs(20));
    }
    if let Some(refused) = &chooser.refused {
        ui.weak(refused.to_string());
    }
    // what the text leaves in the list, whatever the filters on the headings make of it
    let listable = found.rows.len() + found.left_out;
    let nothing_listed = match &list.logs {
        // commands from elsewhere are listed whether or not there are logs here
        _ if listable > 0 => None,
        Err(why) => Some(why.clone()),
        Ok(logs) if logs.is_empty() => {
            Some("no local logs \u{2014} run a Buck command first".to_owned())
        }
        // there are logs, and every one is of a command the list leaves out until it is asked
        Ok(_) if chooser.text.trim().is_empty() => Some(ONLY_HOUSEKEEPING.to_owned()),
        Ok(_) => None,
    };

    let mut refresh = false;
    // wrapped: what the list says of a search can be longer than a narrow window is wide
    ui.horizontal_wrapped(|ui| {
        // first, where it stays put: what the list says changes with every key
        refresh = ui.small_button("Refresh").clicked();
        let typed = chooser.text.trim();
        match &list.elsewhere {
            Some(elsewhere) => {
                let searched = elsewhere.searched(typed);
                let does = enter(typed, found.names, Some(searched));
                let mut says = elsewhere.says(typed);
                if let Some(enter) = enter_says(typed, does, searched, found.opens.is_some()) {
                    says.push_str(" \u{00b7} ");
                    says.push_str(enter);
                }
                ui.weak(says);
                let more = list_says_more(elsewhere.mine.query.limit);
                widgets::info(ui, "what a search finds", &more);
            }
            None if matches!(&list.logs, Ok(logs) if !logs.is_empty()) => {
                ui.weak(THIS_CHECKOUT);
            }
            None => {}
        }
        if let Some(unasked) = &list.unasked {
            ui.weak(only_this_machine(*unasked));
        }
    });
    match nothing_listed {
        Some(why) => {
            ui.weak(why);
        }
        None if listable == 0 => {
            ui.weak(found.no_match);
        }
        None => match recent_table(ui, &found, chooser.sort, &mut chooser.filters) {
            Some(Clicked::Row(opens)) => req = Some(opens.request(root)),
            Some(Clicked::Heading(column)) => chooser.sort = chooser.sort.clicked(column),
            None => {}
        },
    }
    if refresh || req.is_some() {
        chooser.forget(ui.ctx());
    }
    req
}

/// The chooser as a popup over the command on screen, while it is open: a window of its own, or
/// one inside the main window, as the other popups are. Choosing something, closing the popup
/// and Escape all close it.
pub fn chooser_window(app: &mut Ready, ctx: &egui::Context) {
    let root = typed_root(app);
    let native = app.native_popups;
    let file_button = FileButton::BesideTheBox {
        free: !app.open.dialog_up(),
    };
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
            req = show_chooser(chooser, &root, file_button, ui);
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
pub(super) fn typed_request(text: &str, root: &Path) -> Option<Request> {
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
                open.inherit(start_screen, replaced);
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
        open.inherit(Chooser::default(), None);
        assert!(
            open.picking.is_none(),
            "with no dialog up there is none to take over"
        );
    }

    #[test]
    fn the_local_cache_popup_stays_open_over_a_command_that_is_opened() {
        let dir = std::env::temp_dir().join(format!("retrace-open-cache-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let replaced = OpenState {
            cache: Some(super::super::cache_ui::CacheView::open(dir.clone())),
            cache_dir: Some(dir.clone()),
            ..Default::default()
        };
        let mut open = OpenState::default();
        open.inherit(Chooser::default(), Some(replaced));
        assert!(
            open.cache.is_some(),
            "the popup should still be up over the command that replaced the one it was over"
        );
        assert_eq!(open.cache_dir, Some(dir.clone()));

        let mut open = OpenState::default();
        open.inherit(Chooser::default(), Some(OpenState::default()));
        assert!(
            open.cache.is_none(),
            "a popup that was not up does not open"
        );
        let mut open = OpenState::default();
        open.inherit(Chooser::default(), None);
        assert!(open.cache.is_none());
        std::fs::remove_dir_all(&dir).ok();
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

    /// Noon on 2025-09-04, on a clock that tells the time in UTC.
    fn noon() -> Clock {
        Clock {
            now: std::time::UNIX_EPOCH + Duration::from_secs(1_756_987_200),
            zone: jiff::tz::TimeZone::UTC,
        }
    }

    fn log(command: &str, trace_id: &str) -> ingest::RecentLog {
        ingest::RecentLog {
            path: PathBuf::from(format!("/tmp/{command}.pb.zst")),
            trace_id: trace_id.to_owned(),
            command: command.to_owned(),
            modified: None,
            bytes: 0,
        }
    }

    /// A list of `logs` with nothing read from any of them yet.
    fn unread(logs: Vec<ingest::RecentLog>) -> RecentList {
        RecentList {
            invoked: vec![None; logs.len()],
            outcomes: vec![None; logs.len()],
            logs: Ok(logs),
            reading: None,
            checkout: None,
            elsewhere: None,
            unasked: None,
        }
    }

    /// What `list` shows for `filter` in the order `sort` asks for, each row by its name.
    fn shown(list: &RecentList, filter: &str, sort: Sort) -> Vec<String> {
        list.rows(filter, &noon(), sort)
            .into_iter()
            .map(|(_, row)| row.label())
            .collect()
    }

    /// A command that has no log on this machine.
    fn elsewhere(id: &str, user: &str, host: &str) -> remote::Command {
        remote::Command {
            id: id.to_owned(),
            command: "build".to_owned(),
            args: ["build", "//a:b"].map(str::to_owned).to_vec(),
            started: None,
            took: None,
            outcome: Outcome::Success,
            host: host.to_owned(),
            checkout: "/data/checkout".to_owned(),
            user: user.to_owned(),
            log_bytes: 2048,
        }
    }

    /// What a record of commands answered when it was asked `query`.
    fn answered(query: remote::Query, commands: Vec<remote::Command>) -> Asked {
        Asked {
            query,
            found: commands.into(),
            failed: None,
            asking: None,
        }
    }

    /// A list with one local log, the asker's commands from two machines, one of them this
    /// one, and what a search for `//a` found.
    fn with_commands_from_elsewhere() -> RecentList {
        let mut list = unread(vec![log("test", "here")]);
        list.elsewhere = Some(Elsewhere {
            source: |_, _| Ok(remote::Found::default()),
            mine: answered(
                remote::Query::mine(),
                vec![
                    elsewhere("here", "me", "laptop.example.com"),
                    elsewhere("there", "me", "devvm7.example.com"),
                ],
            ),
            search: Some(answered(
                remote::Query::everyone("//a"),
                vec![
                    elsewhere("there", "me", "devvm7.example.com"),
                    elsewhere("theirs", "someone", "devvm9.example.com"),
                ],
            )),
        });
        list
    }

    #[test]
    fn a_command_from_another_machine_is_listed_unless_its_log_is_here() {
        let list = with_commands_from_elsewhere();
        let rows = list.rows("", &noon(), Sort::default());
        let opens: Vec<&Opens> = rows.iter().map(|(opens, _)| opens).collect();
        assert_eq!(rows.len(), 2, "{opens:?}");
        assert!(opens.contains(&&Opens::Log(PathBuf::from("/tmp/test.pb.zst"))));
        let there = Opens::Elsewhere("there".to_owned(), PathBuf::from("/data/checkout"));
        assert!(opens.contains(&&there));
        let (_, there) = rows
            .iter()
            .find(|(opens, _)| matches!(opens, Opens::Elsewhere(..)))
            .unwrap();
        assert_eq!(
            there.label(),
            "me, build, Success, there, //a:b, 2.0 KiB, devvm7: /data/checkout",
            "the row says who ran the command, and on which machine and in which checkout there"
        );
    }

    #[test]
    fn a_listed_command_is_looked_for_in_the_checkout_it_ran_in_if_that_is_here() {
        let here = crate::temp_path("ran-here");
        std::fs::create_dir_all(&here).unwrap();
        let window = Path::new("/the/checkout/of/the/window");
        let looked_in = |ran_in: &Path| {
            let opens = Opens::Elsewhere("an-id".to_owned(), ran_in.to_owned());
            match opens.request(window) {
                Request::Ingest(ingest::Source::TraceId(id), from) if id == "an-id" => from,
                _ => panic!("a command from a record is opened by its Command ID"),
            }
        };
        assert_eq!(looked_in(&here), here);
        // a checkout that this machine does not have, one that the record does not name, and
        // a path that is not whole: its log is looked for in the window's own checkout
        assert_eq!(looked_in(&here.join("not-here")), window);
        assert_eq!(looked_in(Path::new("")), window);
        assert_eq!(looked_in(Path::new(".")), window);
        // a log on this machine is opened by its path, whatever the checkout
        let log = PathBuf::from("/tmp/test.pb.zst");
        assert!(matches!(
            Opens::Log(log.clone()).request(window),
            Request::Ingest(ingest::Source::Path(path), from) if path == log && from == window
        ));
        std::fs::remove_dir_all(&here).unwrap();
    }

    #[test]
    fn what_a_search_found_is_listed_for_the_text_it_was_asked_with() {
        let list = with_commands_from_elsewhere();
        let shown = |filter: &str| -> Vec<String> {
            list.rows(filter, &noon(), Sort::default())
                .into_iter()
                .filter_map(|(opens, row)| match opens {
                    Opens::Elsewhere(id, _) => Some(format!(
                        "{id}: {} on {}",
                        row.cells[Col::User as usize],
                        row.cells[Col::StartedIn as usize]
                    )),
                    Opens::Log(_) => None,
                })
                .collect()
        };
        let mut found = shown("//a");
        found.sort();
        assert_eq!(
            found,
            [
                "theirs: someone on devvm9: /data/checkout",
                "there: me on devvm7: /data/checkout",
            ],
            "a command is listed once, and each says whose it is"
        );
        assert_eq!(
            shown("//a:b"),
            ["there: me on devvm7: /data/checkout"],
            "other text narrows the asker's own commands, and shows nothing of the search"
        );
        assert_eq!(shown("no such thing"), Vec::<String>::new());
    }

    #[test]
    fn the_one_command_left_opens_by_its_command_id_when_its_log_is_elsewhere() {
        let mut list = with_commands_from_elsewhere();
        list.logs = Ok(Vec::new());
        list.invoked.clear();
        list.outcomes.clear();
        // text that names no file, and is found in one command: in its Command ID
        let no_filters = Filters::default();
        let found = find(
            &list,
            "ther",
            &root(),
            &noon(),
            Sort::default(),
            &no_filters,
        );
        assert!(
            !found.names,
            "the text narrows the list to the command: it does not name it"
        );
        let Some(Request::Ingest(ingest::Source::TraceId(id), _)) = found.opens else {
            panic!("the one listed command should open by its Command ID");
        };
        assert_eq!(id, "there");

        let id = "8f1c0e2a-4b77-4a2c-9e31-2d5f0a6c1b83";
        let found = find(&list, id, &root(), &noon(), Sort::default(), &no_filters);
        assert!(found.names, "a Command ID names what to open outright");
        assert!(matches!(
            found.opens,
            Some(Request::Ingest(ingest::Source::TraceId(typed), _)) if typed == id
        ));
    }

    #[test]
    fn an_answer_is_taken_in_when_it_comes_and_a_failure_is_said() {
        let ctx = egui::Context::default();
        let wait = |asked: &mut Asked| {
            for _ in 0..2000 {
                asked.poll(&ctx);
                if asked.asking.is_none() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            panic!("the answer should have come by now");
        };
        let mut asked = Asked::start(
            |query, _| Ok(vec![elsewhere(&query.text, "me", "devvm7.example.com")].into()),
            remote::Query::everyone("x"),
        );
        wait(&mut asked);
        assert_eq!(asked.found.commands.len(), 1);
        assert_eq!(
            asked.found.commands[0].id, "x",
            "the source was asked the query"
        );
        assert_eq!(asked.failed, None);

        let mut failing = Asked::start(
            |_, _| anyhow::bail!("no such record"),
            remote::Query::mine(),
        );
        wait(&mut failing);
        assert!(failing.found.commands.is_empty());
        let said = Elsewhere {
            source: |_, _| Ok(remote::Found::default()),
            mine: failing,
            search: None,
        }
        .says("");
        assert_eq!(
            said,
            "your invocations from elsewhere are not listed: no such record"
        );
    }

    #[test]
    fn a_source_is_told_when_nobody_waits_for_its_answer() {
        use std::sync::atomic::AtomicBool;
        static TOLD: AtomicBool = AtomicBool::new(false);
        // A source that answers only once it is told that nobody waits, or after 10 seconds.
        let asked = Asked::start(
            |_, unwanted| {
                let since = Instant::now();
                while !unwanted.load(Ordering::Relaxed) && since.elapsed() < Duration::from_secs(10)
                {
                    std::thread::sleep(Duration::from_millis(5));
                }
                TOLD.store(unwanted.load(Ordering::Relaxed), Ordering::Relaxed);
                Ok(remote::Found::default())
            },
            remote::Query::everyone("x"),
        );
        std::thread::sleep(Duration::from_millis(50));
        assert!(
            !TOLD.load(Ordering::Relaxed),
            "the answer is still waited for"
        );
        // as a newer search does to the one it replaces, and a refresh to the list's own
        drop(asked);
        let since = Instant::now();
        while !TOLD.load(Ordering::Relaxed) && since.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            TOLD.load(Ordering::Relaxed),
            "the source should have been told that nobody waits for its answer"
        );
    }

    #[test]
    fn the_record_is_looked_for_when_the_list_is_read_and_not_on_every_frame() {
        let looked = || remote::LOOKED_FOR.with(std::cell::Cell::get);
        let ctx = egui::Context::default();
        let mut chooser = Chooser::default();
        let draw = |chooser: &mut Chooser| {
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
                show_chooser(
                    chooser,
                    &root(),
                    FileButton::BesideTheBox { free: true },
                    ui,
                );
            });
            out.textures_delta.clear();
        };
        let before = looked();
        for _ in 0..3 {
            draw(&mut chooser);
        }
        assert_eq!(
            looked() - before,
            1,
            "once, however often the list is drawn"
        );
        // as Refresh does
        chooser.recent = None;
        draw(&mut chooser);
        assert_eq!(
            looked() - before,
            2,
            "and again when the list is read again"
        );
    }

    #[test]
    fn a_search_says_what_it_found_and_how_a_person_is_found() {
        let said = |search: Asked| {
            Elsewhere {
                source: |_, _| Ok(remote::Found::default()),
                mine: answered(remote::Query::mine(), Vec::new()),
                search: Some(search),
            }
            .says("some person")
        };
        let asked = remote::Query::everyone("some person");
        assert_eq!(
            said(answered(
                asked.clone(),
                vec![elsewhere("theirs", "someone", "devvm9.example.com")]
            )),
            "1 of everyone's invocations of the last 7 days"
        );
        assert_eq!(
            said(answered(asked.clone(), Vec::new())),
            "nothing found in everyone's invocations of the last 7 days: a person is found by \
             login name, or by first and last name",
            "the list says how a person is named when nothing is found and no words were a name"
        );
        assert_eq!(
            said(Asked {
                failed: Some("no answer in 45 seconds".to_owned()),
                ..answered(asked, Vec::new())
            }),
            "the search failed: no answer in 45 seconds"
        );
    }

    #[test]
    fn the_list_says_whose_commands_it_shows_and_where_a_search_stands() {
        let asked = remote::Query::everyone("some person");
        let with = |search: Option<Asked>| Elsewhere {
            source: |_, _| Ok(remote::Found::default()),
            mine: answered(remote::Query::mine(), Vec::new()),
            search,
        };
        let none = with(None);
        assert_eq!(
            none.says(""),
            "your invocations of the last 7 days, on every machine"
        );
        assert_eq!(
            none.says("some person"),
            "your invocations that have this text"
        );
        assert_eq!(none.searched("some person"), Searched::No);

        let answer = with(Some(answered(asked.clone(), Vec::new())));
        assert_eq!(answer.searched("some person"), Searched::Answered);
        assert_eq!(
            answer.searched("some"),
            Searched::No,
            "what was searched for is not what is in the box now"
        );
        assert_eq!(answer.says("some"), "your invocations that have this text");

        let failed = with(Some(Asked {
            failed: Some("no answer in 45 seconds".to_owned()),
            ..answered(asked.clone(), Vec::new())
        }));
        assert_eq!(failed.searched("some person"), Searched::Failed);

        // the answer is not taken in until the list is drawn
        let asking = with(Some(Asked::start(
            |_, _| Ok(remote::Found::default()),
            asked,
        )));
        assert_eq!(asking.searched("some person"), Searched::Asking);
        assert_eq!(
            asking.says("some person"),
            "searching everyone's invocations\u{2026}"
        );
    }

    #[test]
    fn enter_opens_what_the_text_names_and_searches_before_it_opens_what_is_left() {
        use Searched::Answered;
        use Searched::Asking;
        use Searched::Failed;
        use Searched::No;
        // What the text names opens, however a search stands.
        for searched in [None, Some(No), Some(Failed), Some(Asking), Some(Answered)] {
            assert_eq!(enter("an id", true, searched), Enter::Open, "{searched:?}");
        }
        // With no record of commands to ask, Enter opens the one command the text leaves.
        assert_eq!(enter("lib", false, None), Enter::Open);
        assert_eq!(enter("", false, None), Enter::Open);
        // With one, the text is searched for first, and again when the search failed.
        assert_eq!(enter("lib", false, Some(No)), Enter::Search);
        assert_eq!(enter("lib", false, Some(Failed)), Enter::Search);
        assert_eq!(
            enter("lib", false, Some(Asking)),
            Enter::Nothing,
            "the answer can change what the text leaves in the list"
        );
        assert_eq!(enter("lib", false, Some(Answered)), Enter::Open);
        assert_eq!(
            enter("", false, Some(No)),
            Enter::Nothing,
            "there is nothing to search for"
        );

        let says = |typed: &str, names: bool, searched: Searched, opens: bool| {
            enter_says(typed, enter(typed, names, Some(searched)), searched, opens)
        };
        assert_eq!(
            says("", false, No, false),
            Some("type to narrow the list, Enter to search everyone's invocations")
        );
        assert_eq!(
            says("lib", false, No, true),
            Some("Enter searches everyone's invocations"),
            "even when the text leaves one command: the Open button takes that one"
        );
        assert_eq!(says("lib", false, Failed, false), Some("Enter asks again"));
        assert_eq!(says("lib", false, Asking, true), None);
        assert_eq!(says("lib", false, Answered, true), Some("Enter opens it"));
        assert_eq!(
            says("lib", false, Answered, false),
            None,
            "more than one command is left, or none"
        );
        assert_eq!(says("an id", true, No, true), Some("Enter opens it"));
    }

    /// A record answers with as many commands as it is asked for at most, the newest first.
    /// A list that got that many has only the newest of what there is, and says so: nobody is
    /// to look in it for a command that it cannot have.
    #[test]
    fn a_list_that_has_only_the_newest_commands_says_so() {
        let commands = |n: usize| -> Vec<remote::Command> {
            (0..n)
                .map(|i| elsewhere(&format!("id-{i}"), "me", "devvm7.example.com"))
                .collect()
        };
        let with = |mine: Asked, search: Option<Asked>| Elsewhere {
            source: |_, _| Ok(remote::Found::default()),
            mine,
            search,
        };
        let mine = |limit: usize, answered_with: usize| {
            answered(
                remote::Query::mine().at_most(limit),
                commands(answered_with),
            )
        };
        // fewer than were asked for: that is all of them
        let all = with(mine(3, 2), None);
        assert_eq!(
            all.says(""),
            "your invocations of the last 7 days, on every machine"
        );
        assert_eq!(all.says("x"), "your invocations that have this text");
        // as many as were asked for: the record has more
        let newest = with(mine(3, 3), None);
        assert_eq!(
            newest.says(""),
            "your newest 3 invocations of the last 7 days, on every machine"
        );
        assert_eq!(
            newest.says("x"),
            "those of your newest 3 invocations that have this text"
        );
        // a number of four digits is written as people write it
        assert_eq!(
            with(mine(1000, 1000), None).says(""),
            "your newest 1,000 invocations of the last 7 days, on every machine"
        );
        // while the answer is on its way the list has none of them, and says that instead
        let asking = with(
            Asked::start(
                |_, _| Ok(remote::Found::default()),
                remote::Query::mine().at_most(0),
            ),
            None,
        );
        assert_eq!(
            asking.says(""),
            "asking for your invocations on every machine\u{2026}"
        );

        // what a search found, the same way
        let search = |limit: usize, answered_with: usize| {
            answered(
                remote::Query::everyone("x").at_most(limit),
                commands(answered_with),
            )
        };
        assert_eq!(
            with(mine(3, 0), Some(search(3, 2))).says("x"),
            "2 of everyone's invocations of the last 7 days"
        );
        assert_eq!(
            with(mine(3, 0), Some(search(3, 3))).says("x"),
            "the newest 3 found in everyone's invocations of the last 7 days"
        );
    }

    /// The list asks the record for as many commands as it is told to, of the asker's own and
    /// of what a search finds; and its "i" says how many that is, and where it is set.
    #[test]
    fn the_list_asks_the_record_for_as_many_commands_as_it_is_told() {
        let nowhere = crate::temp_path("no-checkout-to-list");
        std::fs::create_dir_all(&nowhere).unwrap();
        let record: remote::Source = |_, _| Ok(remote::Found::default());
        let list = RecentList::read(&nowhere, Some(record), 250);
        std::fs::remove_dir_all(&nowhere).unwrap();
        let mine = &list.elsewhere.as_ref().expect("the record is asked").mine;
        assert_eq!(
            mine.query,
            remote::Query::mine().at_most(250),
            "the asker's own commands, and no more of them than the list was told"
        );

        assert_eq!(
            list_says_more(1000),
            format!(
                "{SEARCHED_BY} The list asks for 1,000 invocations at most, the newest first: \
                 View \u{2192} Preferences sets how many."
            )
        );
        assert!(list_says_more(250).contains("asks for 250 invocations at most"));
    }

    #[test]
    fn a_search_says_who_its_words_were_read_as() {
        let person = |login: &str, name: &str| remote::Person {
            login: login.to_owned(),
            name: name.to_owned(),
        };
        let named = |people: Vec<remote::Person>| remote::Named {
            words: "some person".to_owned(),
            people,
        };
        let one = named(vec![person("sperson", "Some Person")]);
        let theirs = || vec![elsewhere("theirs", "sperson", "devvm9.example.com")];
        let found_says = |found: remote::Found| {
            found_says(&Asked {
                found,
                ..answered(remote::Query::everyone("some person"), Vec::new())
            })
        };
        assert_eq!(
            found_says(remote::Found {
                commands: theirs(),
                named: vec![one.clone()],
                names_unread: None,
            }),
            "1 of everyone's invocations of the last 7 days; \"some person\" was read as Some \
             Person (sperson)"
        );
        assert_eq!(
            found_says(remote::Found {
                commands: Vec::new(),
                named: vec![one],
                names_unread: None,
            }),
            "nothing found in everyone's invocations of the last 7 days; \"some person\" was read \
             as Some Person (sperson)",
            "the name was understood: it is the person who ran nothing"
        );

        let people: Vec<remote::Person> = ["a", "b", "c", "d", "e"]
            .iter()
            .map(|login| person(login, &login.to_uppercase()))
            .collect();
        assert_eq!(
            read_as(&named(people[..2].to_vec())),
            "\"some person\" was read as A (a) and B (b)"
        );
        assert_eq!(
            read_as(&named(people[..3].to_vec())),
            "\"some person\" was read as A (a), B (b) and C (c)"
        );
        assert_eq!(
            read_as(&named(people)),
            "\"some person\" was read as A (a), B (b), C (c) and 2 more",
            "the first three are named, and the rest are counted"
        );

        assert_eq!(
            found_says(remote::Found {
                commands: theirs(),
                named: Vec::new(),
                names_unread: Some("no answer in 15 seconds".to_owned()),
            }),
            "1 of everyone's invocations of the last 7 days; names were not looked up: no answer \
             in 15 seconds",
            "the words were still looked for as text, and the list says what was not done"
        );
    }

    #[test]
    fn typing_narrows_the_list_by_command_line_or_command_id() {
        let mut list = unread(vec![
            log("build", "8f1c0e2a-4b77-4a2c-9e31-2d5f0a6c1b83"),
            log("test", "9a2d1f3b-5c88-4b3d-8f42-3e6a1b7d2c94"),
        ]);
        list.invoked[0] = Some(ingest::Invoked {
            args: ["build", "fbcode//demo:lib", "--show-output"]
                .map(str::to_owned)
                .to_vec(),
            command_line: "build fbcode//demo:lib --show-output".to_owned(),
            working_dir: "/repo".to_owned(),
            started: None,
            user: None,
        });
        let shown = |filter: &str| shown(&list, filter, Sort::default());
        let build = "build, 8f1c0e2a\u{2026}, fbcode//demo:lib, 0 B, /repo";
        let test = "test, 9a2d1f3b\u{2026}, 0 B";
        assert_eq!(shown(""), [build, test]);
        assert_eq!(
            shown("DEMO:lib"),
            [build],
            "the case of what is typed does not matter"
        );
        assert_eq!(
            shown("show-output"),
            [build],
            "an option is searched though the table does not show it"
        );
        assert_eq!(
            shown("9A2D1F3B-5c88"),
            [test],
            "a Command ID finds its command, by more of it than the table shows"
        );
        assert!(shown("no such thing").is_empty());
    }

    #[test]
    fn buck2s_own_housekeeping_is_listed_only_when_the_box_asks_for_it() {
        let list = unread(vec![
            log("build", "8f1c0e2a-4b77-4a2c-9e31-2d5f0a6c1b83"),
            log("clean-stale", "9a2d1f3b-5c88-4b3d-8f42-3e6a1b7d2c94"),
        ]);
        let shown = |filter: &str| shown(&list, filter, Sort::default());
        assert_eq!(shown(""), ["build, 8f1c0e2a\u{2026}, 0 B"]);
        assert_eq!(shown("clean"), ["clean-stale, 9a2d1f3b\u{2026}, 0 B"]);
        assert!(
            HOUSEKEEPING
                .iter()
                .all(|command| ONLY_HOUSEKEEPING.contains(command)),
            "the line shown when nothing else is listed should say what to search for"
        );
    }

    #[test]
    fn a_heading_puts_the_table_in_its_columns_order() {
        let now = noon().now;
        let list = unread(vec![
            ingest::RecentLog {
                modified: Some(now - Duration::from_secs(3600)),
                bytes: 5 << 20,
                ..log("build", "")
            },
            ingest::RecentLog {
                modified: Some(now - Duration::from_secs(300)),
                bytes: 300 << 10,
                ..log("test", "")
            },
            log("query", ""),
        ]);
        let commands = |sort: Sort| -> Vec<String> {
            list.rows("", &noon(), sort)
                .into_iter()
                .map(|(_, row)| row.cells[Col::Command as usize].clone())
                .collect()
        };
        let newest_first = Sort::default();
        assert_eq!(commands(newest_first), ["test", "build", "query"]);
        let oldest_first = newest_first.clicked(Col::Timestamp);
        assert_eq!(
            commands(oldest_first),
            ["build", "test", "query"],
            "a command with no time to go by is last either way"
        );
        let largest_first = newest_first.clicked(Col::Size);
        assert_eq!(commands(largest_first), ["build", "test", "query"]);
        assert_eq!(
            commands(largest_first.clicked(Col::Size)),
            ["query", "test", "build"],
            "a second click turns the order round"
        );
        assert_eq!(
            commands(largest_first.clicked(Col::Command)),
            ["test", "query", "build"],
            "a column with no number is in the order of its text"
        );
    }

    #[test]
    fn the_columns_are_numbered_in_the_order_they_are_drawn() {
        for (drawn, column) in Col::ALL.into_iter().enumerate() {
            assert_eq!(
                column as usize, drawn,
                "a row's cells are kept by {column:?}'s number, and drawn in the order of `ALL`"
            );
        }
        let order = |before: Col, after: Col| (before as usize) + 1 == after as usize;
        assert!(
            order(Col::Timestamp, Col::User),
            "who ran it is beside when"
        );
        assert!(
            order(Col::Outcome, Col::Duration),
            "how long it took is beside how it ended"
        );
        assert!(order(Col::Target, Col::Mode), "the mode follows the target");
    }

    #[test]
    fn a_filter_leaves_out_the_commands_that_have_its_values() {
        let list = unread(vec![
            log("build", "8f1c0e2a-4b77-4a2c-9e31-2d5f0a6c1b83"),
            log("test", "9a2d1f3b-5c88-4b3d-8f42-3e6a1b7d2c94"),
            log("build", "7b3e2c1d-6a99-4c4e-9a53-4f7b2c8e3da5"),
        ]);
        let found = |typed: &str, filters: &Filters| {
            find(&list, typed, &root(), &noon(), Sort::default(), filters)
        };
        let commands = |found: &Found| -> Vec<String> {
            found
                .rows
                .iter()
                .map(|(_, row)| row.cells[Col::Command as usize].clone())
                .collect()
        };
        let command = Col::FILTERED
            .iter()
            .position(|column| *column == Col::Command)
            .expect("the commands have a filter");
        let outcome = Col::FILTERED
            .iter()
            .position(|column| *column == Col::Outcome)
            .expect("the outcomes have a filter");

        let all = found("", &Filters::default());
        assert_eq!(commands(&all), ["build", "test", "build"]);
        assert_eq!(all.left_out, 0);
        let offered = |found: &Found, filter: usize| -> Vec<(String, usize)> {
            found.offered[filter]
                .iter()
                .map(|(value, commands)| (value.clone(), *commands))
                .collect()
        };
        assert_eq!(
            offered(&all, command),
            [("build".to_owned(), 2), ("test".to_owned(), 1)]
        );
        assert_eq!(
            offered(&all, outcome),
            [(String::new(), 3)],
            "nothing has been read from the logs, so no command has an outcome"
        );

        let mut filters = Filters::default();
        filters.columns[command].hidden.insert("build".to_owned());
        let tests = found("", &filters);
        assert_eq!(commands(&tests), ["test"]);
        assert_eq!(tests.left_out, 2);
        assert_eq!(
            offered(&tests, command),
            offered(&all, command),
            "a value that is left out is still on offer, to be ticked again"
        );
        assert!(
            tests.opens.is_none(),
            "with nothing typed, the one command the filters leave is not opened by Enter"
        );
        let typed = found("events", &filters);
        assert_eq!(commands(&typed), Vec::<String>::new());
        assert_eq!(
            typed.left_out, 0,
            "what the text leaves out is not what the filters leave out"
        );
        let Some(Request::Ingest(ingest::Source::Path(log), _)) = found("9a2d", &filters).opens
        else {
            panic!("the one command the text and the filters leave should open");
        };
        assert_eq!(log, PathBuf::from("/tmp/test.pb.zst"));

        filters.columns[outcome].hidden.insert(String::new());
        let none = found("", &filters);
        assert!(none.rows.is_empty());
        assert_eq!(none.left_out, 3, "the two filters leave out every command");
        assert_eq!(
            all_left_out(none.left_out),
            "the filters on the headings leave out all 3 invocations"
        );
        assert_eq!(
            all_left_out(1),
            "the filters on the headings leave out the one invocation"
        );
    }

    /// A filter lists whatever it does not name, so a kind of command that turns up later is
    /// listed. Once no box is left ticked, by "Clear" or one box at a time, what is ticked
    /// after that is listed alone: a kind that turns up later is not. "Select all" lists
    /// everything again, now and later.
    #[test]
    fn what_is_ticked_once_no_box_was_left_ticked_is_listed_alone() {
        let offered: BTreeMap<String, usize> = [("build".to_owned(), 2), ("test".to_owned(), 1)]
            .into_iter()
            .collect();
        let build = || "build".to_owned();
        let test = || "test".to_owned();

        // One box unticked: the rest is listed, and so is what turns up later.
        let mut filter = Filter::default();
        assert!(!filter.in_force());
        filter.untick(test(), offered.keys());
        assert!(filter.in_force());
        assert!(filter.lists("build") && !filter.lists("test"));
        assert!(
            filter.lists("audit"),
            "a kind that turns up later is listed"
        );
        assert_eq!(filter.left_out(&offered), 1);

        // "Clear": nothing is listed, and one tick lists one value alone, now and later.
        let mut filter = Filter::default();
        filter.clear(offered.keys());
        assert!(!filter.lists("build") && !filter.lists("test"));
        assert_eq!(filter.left_out(&offered), 2);
        filter.tick(build());
        assert!(filter.lists("build") && !filter.lists("test"));
        assert!(
            !filter.lists("audit"),
            "a kind that turns up later is not listed"
        );
        let mut later = offered.clone();
        later.insert("audit".to_owned(), 1);
        assert_eq!(
            filter.left_out(&later),
            2,
            "its box is there, and not ticked"
        );
        // Ticked beside the rest, it is listed.
        filter.tick("audit".to_owned());
        assert!(filter.lists("audit"));

        // Unticking the boxes one at a time comes to the same as "Clear".
        let mut by_hand = Filter::default();
        by_hand.untick(test(), offered.keys());
        by_hand.untick(build(), offered.keys());
        by_hand.tick(build());
        assert!(by_hand.lists("build") && !by_hand.lists("test"));
        assert!(!by_hand.lists("audit"));

        // With every box ticked again by hand, what is ticked is still listed alone.
        let mut all = Filter::default();
        all.clear(offered.keys());
        all.tick(build());
        all.tick(test());
        assert_eq!(all.left_out(&offered), 0);
        assert!(all.in_force(), "what turns up later is still left out");
        assert!(!all.lists("audit"));

        // "Select all" lists everything again, now and later.
        all.select_all();
        assert!(!all.in_force());
        assert!(all.lists("build") && all.lists("test") && all.lists("audit"));
    }

    #[test]
    fn the_users_column_is_for_commands_that_say_who_ran_them() {
        let mut list = unread(vec![log("build", "8f1c0e2a-4b77-4a2c-9e31-2d5f0a6c1b83")]);
        let users = |list: &RecentList| {
            find(
                list,
                "",
                &root(),
                &noon(),
                Sort::default(),
                &Filters::default(),
            )
            .users
        };
        assert!(
            !users(&list),
            "a log that does not say who ran its command leaves the column empty"
        );
        list.invoked[0] = Some(ingest::Invoked {
            args: vec!["build".to_owned()],
            command_line: "build".to_owned(),
            working_dir: "/repo".to_owned(),
            started: None,
            user: Some("someone".to_owned()),
        });
        assert!(users(&list));
    }

    #[test]
    fn a_command_of_the_last_hour_is_told_by_how_long_ago_it_ran() {
        let clock = noon();
        let ago = |secs: u64| clock.when(clock.now - Duration::from_secs(secs));
        assert_eq!(ago(20).as_deref(), Some("just now"));
        assert_eq!(ago(7 * 60 + 30).as_deref(), Some("7 min ago"));
        assert_eq!(ago(59 * 60 + 59).as_deref(), Some("59 min ago"));
        // from an hour on, by its day and its time of day
        assert_eq!(ago(3600).as_deref(), Some("Today 11:00 AM"));
        // A clock that runs ahead of this one gives a time that is yet to come: not "ago".
        let ahead = clock.now + Duration::from_secs(90);
        assert_eq!(clock.when(ahead).as_deref(), Some("Today 12:01 PM"));

        // A row knows whether its time is told that way, which is what has the window drawn
        // again as the minutes go by.
        let mut ran = log("test", "a");
        let row = |ran: &ingest::RecentLog| RecentRow::new(ran, None, None, None, &clock);
        assert!(!row(&ran).ages, "a log that says nothing of when");
        ran.modified = Some(clock.now - Duration::from_secs(300));
        assert!(row(&ran).ages);
        assert_eq!(row(&ran).cells[Col::Timestamp as usize], "5 min ago");
        ran.modified = Some(clock.now - Duration::from_secs(3600));
        assert!(!row(&ran).ages);
        ran.modified = Some(ahead);
        assert!(!row(&ran).ages);
    }

    #[test]
    fn the_latest_command_is_the_newest_listed_one_and_says_what_was_run() {
        let clock = noon();
        let ago = |secs: u64| Some(clock.now - Duration::from_secs(secs));
        // what the tile opens, and what it says
        let tile =
            |list: &RecentList| latest(list, &clock).map(|latest| (latest.opens, latest.says));
        assert_eq!(tile(&unread(Vec::new())), None);

        let mut older = log("build", "a");
        older.modified = ago(2 * 3600);
        let mut newer = log("test", "b");
        newer.modified = ago(300);
        // buck2's own housekeeping is newer still, and is not what anyone means by their
        // latest command
        let mut housekeeping = log("clean-stale", "c");
        housekeeping.modified = ago(60);
        let mut list = unread(vec![older, newer, housekeeping]);
        assert_eq!(
            tile(&list),
            Some((
                Opens::Log(PathBuf::from("/tmp/test.pb.zst")),
                "5 min ago \u{00b7} test".to_owned()
            )),
            "before its log is read, a command says what its file's name does"
        );
        list.invoked[1] = Some(ingest::Invoked {
            args: ["test", "//demo:lib-unittest"].map(str::to_owned).to_vec(),
            command_line: "test //demo:lib-unittest".to_owned(),
            working_dir: String::new(),
            started: ago(360),
            user: None,
        });
        assert_eq!(
            tile(&list).map(|(_, says)| says).as_deref(),
            Some("6 min ago \u{00b7} test //demo:lib-unittest")
        );

        // The asker's own command on another machine counts, when it is the newest. The tile
        // says which machine, by the name the table has for it: opening it fetches its log.
        let mut list = with_commands_from_elsewhere();
        let Some(elsewhere) = &mut list.elsewhere else {
            panic!("the list has commands from elsewhere");
        };
        elsewhere.mine.found.commands[1].started = ago(120);
        assert_eq!(
            tile(&list),
            Some((
                Opens::Elsewhere("there".to_owned(), PathBuf::from("/data/checkout")),
                "2 min ago on devvm7 \u{00b7} build //a:b".to_owned()
            ))
        );
        let table = list.rows("", &clock, Sort::default());
        assert!(
            table[0].1.cells[Col::StartedIn as usize].starts_with("devvm7: "),
            "the table's name for the machine"
        );
    }

    #[test]
    fn finding_the_latest_command_makes_a_row_for_that_command_alone() {
        let clock = noon();
        let ago = |secs: u64| Some(clock.now - Duration::from_secs(secs));
        let made = || ROWS_MADE.with(std::cell::Cell::get);
        // The command the tile opens is the one the table has first, in the order it starts in.
        let agrees = |list: &RecentList| {
            let before = made();
            let latest = latest(list, &clock).map(|latest| latest.opens);
            let rows_made = made() - before;
            let table = list.rows("", &clock, Sort::default());
            assert_eq!(latest, table.into_iter().next().map(|(opens, _)| opens));
            rows_made
        };

        let logs = (0..40).map(|n| {
            let mut ran = log("build", &format!("here-{n}"));
            ran.path = PathBuf::from(format!("/tmp/{n}.pb.zst"));
            ran.modified = ago(1800 + 60 * n);
            ran
        });
        let mut list = unread(logs.collect());
        let commands = (0..400).map(|n| {
            let mut command = elsewhere(&format!("there-{n}"), "me", "devvm7.example.com");
            command.started = ago(600 + 60 * n);
            command
        });
        // The record has a command that has a log here too, and says it started later than
        // the log's header does: the command is listed once, by its log.
        let mut also_here = elsewhere("here-3", "me", "laptop.example.com");
        also_here.started = ago(10);
        list.elsewhere = Some(Elsewhere {
            source: |_, _| Ok(remote::Found::default()),
            mine: answered(remote::Query::mine(), commands.chain([also_here]).collect()),
            search: None,
        });
        assert_eq!(
            agrees(&list),
            1,
            "one row, for the newest of 440 listed commands"
        );
        assert_eq!(
            latest(&list, &clock).map(|latest| latest.opens),
            Some(Opens::Elsewhere(
                "there-0".to_owned(),
                PathBuf::from("/data/checkout")
            ))
        );

        // Of two commands that started together the table has the first above the other, and
        // so it does where neither says when it started.
        let mut one = log("build", "a");
        one.path = PathBuf::from("/tmp/one.pb.zst");
        let mut other = log("test", "b");
        let neither_says = unread(vec![one.clone(), other.clone()]);
        assert_eq!(agrees(&neither_says), 1);
        (one.modified, other.modified) = (ago(300), ago(300));
        assert_eq!(agrees(&unread(vec![one.clone(), other.clone()])), 1);
        // a command that says when is newer than one that does not
        one.modified = None;
        let list = unread(vec![one, other]);
        assert_eq!(agrees(&list), 1);
        assert_eq!(
            latest(&list, &clock).map(|latest| latest.opens),
            Some(Opens::Log(PathBuf::from("/tmp/test.pb.zst")))
        );
    }

    #[test]
    fn the_start_page_is_drawn_again_when_the_words_of_its_tile_go_out_of_date() {
        let clock = noon();
        let retold =
            |secs: u64, nanos: u32| clock.retold_in(clock.now - Duration::new(secs, nanos));
        assert_eq!(retold(0, 0), Some(Duration::from_secs(60)), "just now");
        assert_eq!(retold(340, 0), Some(Duration::from_secs(20)));
        assert_eq!(retold(59, 750_000_000), Some(Duration::from_millis(250)));
        // an hour old, it is told by its day and time of day: those are other words too
        assert_eq!(retold(3599, 0), Some(Duration::from_secs(1)));
        assert_eq!(retold(3600, 0), None);
        assert_eq!(clock.retold_in(clock.now + Duration::from_secs(90)), None);

        // How long the start page waits before it is drawn again, with nobody touching it.
        let waits = |age: u64| {
            let mut ran = log("test", "a");
            ran.modified = Some(clock.now - Duration::from_secs(age));
            let mut chooser = Chooser {
                recent: Some(unread(vec![ran])),
                clock: Some(clock.clone()),
                ..Default::default()
            };
            let ctx = egui::Context::default();
            let mut delay = Duration::ZERO;
            // the first frames lay the page out, and each asks for the next at once
            for _ in 0..4 {
                let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
                    start_page(&mut chooser, &root(), ui);
                });
                out.textures_delta.clear();
                delay = out.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
            }
            delay
        };
        // egui asks for the frame a little early, by the time it takes to draw one
        let waits_about = |age: u64, secs: u64| {
            let (waits, wanted) = (waits(age), Duration::from_secs(secs));
            assert!(
                wanted - Duration::from_millis(100) < waits && waits <= wanted,
                "{waits:?} for a command {age} s old"
            );
        };
        // "5 min ago" until the command is six minutes old
        waits_about(340, 20);
        waits_about(59 * 60 + 50, 10);
        let settled = waits(2 * 3600);
        assert!(settled > Duration::from_secs(3600), "{settled:?}");
    }

    #[test]
    fn the_latest_tile_says_why_it_has_no_command() {
        let nowhere = crate::temp_path("no-checkout-for-a-tile");
        std::fs::create_dir_all(&nowhere).unwrap();
        let mut list = RecentList::read(&nowhere, None, config::BUILTIN_LISTED);
        std::fs::remove_dir_all(&nowhere).unwrap();
        assert_eq!(no_latest(&list), NO_LATEST_HERE);
        // a record of commands can still answer with commands to list
        list.elsewhere = with_commands_from_elsewhere().elsewhere;
        assert_eq!(no_latest(&list), NO_LATEST);
        // and a checkout can have a command run in it
        let mut list = unread(Vec::new());
        list.checkout = Some(root());
        assert_eq!(no_latest(&list), NO_LATEST);
    }

    #[test]
    fn the_start_pages_tiles_are_four_across_or_two_by_two_or_one_under_the_other() {
        // four across, each as wide as a tile gets
        assert_eq!(tile_width(1084.0), TILE_WIDEST);
        // four across, sharing the row
        assert_eq!(tile_width(790.0), 190.0);
        // a whole number, so that four tiles and their gaps add up to no more than the row
        assert_eq!(tile_width(791.5), 190.0);
        assert_eq!(tile_width(750.0), TILE_NARROWEST);
        // too narrow for four: two rows of two, and a third never fits beside them
        let two_by_two = tile_width(749.0);
        assert_eq!(two_by_two, TILE_WIDEST);
        assert!(3.0 * two_by_two + 2.0 * TILE_GAP > 749.0);
        assert_eq!(tile_width(400.0), 195.0);
        // too narrow for two
        assert_eq!(tile_width(300.0), TILE_WIDEST);
        assert_eq!(tile_width(200.0), 200.0);
    }

    #[test]
    fn a_picked_file_opens_as_an_event_log_when_its_name_is_ones() {
        let root = root();
        let log = PathBuf::from(
            "/logs/20261120-100000_test_9a2d1f3b-5c88-4b3d-8f42-3e6a1b7d2c94_events.pb.zst",
        );
        assert!(matches!(
            picked_request(log.clone(), &root),
            Ok(Request::Ingest(ingest::Source::Path(path), from)) if path == log && from == root
        ));
        let trace = PathBuf::from("/traces/9a2d1f3b-5c88-4b3d-8f42-3e6a1b7d2c94-trace.json");
        assert!(matches!(
            picked_request(trace.clone(), &root),
            Ok(Request::Trace(path)) if path == trace
        ));
        // A file is a file, whatever its name reads as: one named as a Command ID is loaded,
        // and no command of that ID is looked for.
        let named_as_an_id = PathBuf::from("9a2d1f3b-5c88-4b3d-8f42-3e6a1b7d2c94");
        assert!(matches!(
            picked_request(named_as_an_id.clone(), &root),
            Ok(Request::Trace(path)) if path == named_as_an_id
        ));
    }

    /// A log's name that is not UTF-8 is still the name of the file to open.
    #[cfg(unix)]
    #[test]
    fn a_picked_log_is_opened_by_its_own_name_when_that_is_not_utf_8() {
        use std::os::unix::ffi::OsStringExt;

        let name = b"/logs/caf\xe9_events.pb.zst".to_vec();
        let log = PathBuf::from(std::ffi::OsString::from_vec(name));
        assert!(log.to_str().is_none());
        assert!(matches!(
            picked_request(log.clone(), &root()),
            Ok(Request::Ingest(ingest::Source::Path(path), _)) if path == log
        ));
    }

    /// The files of a directory made for a test of what a picked file opens as.
    fn picked_files(dir: &Path) -> impl Fn(&str, &[u8]) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let dir = dir.to_owned();
        move |name, contents| {
            let file = dir.join(name);
            std::fs::write(&file, contents).unwrap();
            file
        }
    }

    #[test]
    fn a_picked_dependency_graph_opens_the_trace_beside_it() {
        let dir = crate::temp_path("picked-graph");
        let file = picked_files(&dir);
        let trace = file("x-trace.json", b"[\n]\n");
        let opens = |picked: PathBuf| match picked_request(picked, &root()) {
            Ok(Request::Trace(trace)) => Ok(trace),
            Ok(other) => panic!("{} is no event log", other.label()),
            Err(neither) => Err(neither),
        };
        assert_eq!(opens(trace.clone()), Ok(trace.clone()));
        assert_eq!(opens(file("x-graph.json", b"{}")), Ok(trace.clone()));
        assert_eq!(opens(file("x-graph.jsonl", b"{}")), Ok(trace));
        // a graph with no trace beside it is not a trace itself
        let alone = file("y-graph.json", b"{\"graph\": {}}");
        assert_eq!(opens(alone.clone()), Err(alone));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_picked_file_that_is_neither_a_log_nor_a_trace_is_not_opened() {
        let dir = crate::temp_path("picked-neither");
        let file = picked_files(&dir);
        let opens = |picked: &Path| picked_request(picked.to_owned(), &root()).is_ok();
        for (name, contents) in [
            ("notes.txt", &b"a list of things to do\n"[..]),
            ("logs.tar.gz", &[0x1f, 0x8b, 0x08, 0x00]),
            ("one-object.json", b"  {\"header\": 1}"),
            ("empty.json", b""),
        ] {
            assert!(!opens(&file(name, contents)), "{name}");
        }
        // a trace is told by how it begins, whatever it is called
        assert!(opens(&file("saved", b"[\n]\n")));
        assert!(opens(&file("with-a-mark.json", b"\xef\xbb\xbf\n [\n]\n")));
        // a file that is not there is left to the load, which says so
        assert!(opens(&dir.join("gone.json")));

        let said = neither(&dir.join("notes.txt"));
        assert_eq!(
            said,
            "notes.txt is neither an event log nor a retrace trace."
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_file_picked_in_the_popups_dialog_that_is_neither_is_said_and_not_opened() {
        let dir = crate::temp_path("picked-in-the-popup");
        let notes = picked_files(&dir)("notes.txt", b"a list of things to do\n");
        let mut chooser = Chooser::default();
        let mut picks = |picked: Option<PathBuf>| {
            let (dialog, picking) = mpsc::channel();
            dialog.send(picked).unwrap();
            chooser.picking = Some(picking);
            let ctx = egui::Context::default();
            let mut req = None;
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
                let beside = FileButton::BesideTheBox { free: true };
                req = show_chooser(&mut chooser, &root(), beside, ui);
            });
            out.textures_delta.clear();
            assert!(chooser.picking.is_none(), "the dialog is done");
            (req.map(|req| req.label()), chooser.not_opened.clone())
        };
        let said = "notes.txt is neither an event log nor a retrace trace.";
        assert_eq!(picks(Some(notes)), (None, Some(said.to_owned())));
        // it stands until a dialog next ends, here with nothing picked
        assert_eq!(picks(None), (None, None));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_log_picked_in_the_popups_dialog_opens_as_a_log() {
        let log = PathBuf::from(
            "/logs/20261120-100000_test_9a2d1f3b-5c88-4b3d-8f42-3e6a1b7d2c94_events.pb.zst",
        );
        let (dialog, picking) = mpsc::channel();
        dialog.send(Some(log.clone())).unwrap();
        let mut chooser = Chooser {
            picking: Some(picking),
            ..Default::default()
        };
        let ctx = egui::Context::default();
        let mut req = None;
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            let beside = FileButton::BesideTheBox { free: true };
            req = show_chooser(&mut chooser, &root(), beside, ui);
        });
        out.textures_delta.clear();
        assert!(
            matches!(&req, Some(Request::Ingest(ingest::Source::Path(path), _)) if *path == log),
            "{:?}",
            req.map(|req| req.label())
        );
        assert!(chooser.picking.is_none(), "the dialog is done");
    }

    #[test]
    fn the_file_dialog_offers_every_kind_of_file_it_opens() {
        let logs = [
            "a.pb.zst",
            "a.pb.gz",
            "a.pb",
            "a.proto",
            "a.json-lines.zst",
            "a.json-lines.gz",
            "a.json-lines",
        ];
        for name in logs {
            assert!(
                matches!(ingest::classify_source(name), Some(ingest::Source::Path(_))),
                "{name} is an event log's name"
            );
        }
        for name in logs.into_iter().chain(["a-trace.json"]) {
            let last = name.rsplit('.').next().unwrap();
            assert!(PICKED_EXTENSIONS.contains(&last), "{name}");
        }
    }

    #[test]
    fn a_list_that_tells_a_time_as_ago_is_drawn_again_before_it_goes_out_of_date() {
        let clock = noon();
        let listing = |age: u64| {
            let mut ran = log("test", "a");
            ran.modified = Some(clock.now - Duration::from_secs(age));
            Chooser {
                recent: Some(unread(vec![ran])),
                clock: Some(clock.clone()),
                ..Default::default()
            }
        };
        // How long the window waits before it draws itself again, with nobody touching it.
        let waits = |mut chooser: Chooser| {
            let ctx = egui::Context::default();
            let mut delay = Duration::ZERO;
            // the first frames lay the table out, and each asks for the next at once
            for _ in 0..4 {
                let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
                    show_chooser(&mut chooser, &root(), FileButton::OnThePage, ui);
                });
                out.textures_delta.clear();
                delay = out.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
            }
            delay
        };
        let aging = waits(listing(300));
        assert!(aging <= Duration::from_secs(20), "{aging:?}");
        let settled = waits(listing(2 * 3600));
        assert!(
            settled > Duration::from_secs(3600),
            "nothing on screen goes out of date: {settled:?}"
        );
    }

    #[test]
    fn the_start_page_reads_the_list_once_for_its_tile_and_its_table() {
        let looked = || remote::LOOKED_FOR.with(std::cell::Cell::get);
        let ctx = egui::Context::default();
        let mut chooser = Chooser::default();
        let before = looked();
        for _ in 0..3 {
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
                empty_screen(&mut chooser, None, &root(), ui);
            });
            out.textures_delta.clear();
        }
        assert_eq!(
            looked() - before,
            1,
            "once, though the tile and the table both go by the list"
        );
    }

    #[test]
    fn a_time_is_told_by_its_day_and_its_time_of_day() {
        let clock = noon();
        let ago = |secs: u64| clock.day_and_time(clock.now - Duration::from_secs(secs));
        assert_eq!(ago(5 * 60).as_deref(), Some("Today 11:55 AM"));
        assert_eq!(
            ago(12 * 3600).as_deref(),
            Some("Today 12:00 AM"),
            "midnight belongs to the day it starts"
        );
        assert_eq!(ago(12 * 3600 + 1).as_deref(), Some("Yesterday 11:59 PM"));
        assert_eq!(ago(36 * 3600 + 60).as_deref(), Some("Sep 2 11:59 PM"));
        assert_eq!(
            ago(300 * 86_400).as_deref(),
            Some("Nov 8, 2024 12:00 PM"),
            "a day in another year is told with its year"
        );

        // the same instant is another time of day, and can be another day, in another zone
        let west = Clock {
            zone: jiff::tz::TimeZone::fixed(jiff::tz::offset(-8)),
            ..clock
        };
        assert_eq!(
            west.day_and_time(west.now).as_deref(),
            Some("Today 4:00 AM")
        );
        assert_eq!(
            west.day_and_time(west.now - Duration::from_secs(5 * 3600))
                .as_deref(),
            Some("Yesterday 11:00 PM")
        );
    }

    #[test]
    fn outside_a_checkout_the_list_says_what_to_do_instead() {
        let nowhere = crate::temp_path("not-a-checkout");
        std::fs::create_dir_all(&nowhere).unwrap();
        let list = RecentList::read(&nowhere, None, config::BUILTIN_LISTED);
        std::fs::remove_dir_all(&nowhere).unwrap();
        assert_eq!(list.logs.err().as_deref(), Some(NO_CHECKOUT));
    }

    /// The start page and the chooser both have the list read here: read while the window is
    /// in a program's hands, it is of this machine's logs and says so, whichever asked.
    #[test]
    fn a_list_that_is_read_in_a_programs_hands_asks_no_record() {
        use crate::gui::driver::Driver;

        let nowhere = crate::temp_path("no-checkout-here");
        let record: remote::Source = |_, _| Ok(remote::Found::default());
        let ctx = egui::Context::default();
        let driver = Driver::holding(&ctx);

        let mut recent = None;
        let list = listed(&ctx, &mut recent, Some(record), None, &nowhere, false);
        assert_eq!(list.unasked, Some(Refused(Outside::AskRecord)));
        assert!(list.elsewhere.is_none(), "the record was not asked");

        // Read again out of the program's hands, as a person's Refresh has it read.
        driver.let_go();
        let mut recent = None;
        let list = listed(&ctx, &mut recent, Some(record), None, &nowhere, false);
        assert_eq!(list.unasked, None);
        assert!(list.elsewhere.is_some(), "the record is asked for a person");
    }

    /// An Open forgets the list, and the list is read again when the chooser is next drawn:
    /// once the command has failed to load, which can be long after the press that opened
    /// it. A list that a program's press had forgotten is read again without the record all
    /// the same, though the window is the person's again by then.
    #[test]
    fn a_list_that_is_forgotten_in_a_programs_hands_is_read_again_without_the_record() {
        use crate::gui::driver::Driver;

        let nowhere = crate::temp_path("forgotten-here");
        let record: remote::Source = |_, _| Ok(remote::Found::default());
        let ctx = egui::Context::default();
        let mut chooser = Chooser {
            // a Command ID: what Enter opens outright
            text: "0f0e0d0c-0b0a-4000-8000-00000000000a".to_owned(),
            focus: true,
            ..Chooser::default().asking(record)
        };
        let frame = |chooser: &mut Chooser, events: Vec<egui::Event>| {
            let mut req = None;
            let input = egui::RawInput {
                events,
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| {
                req = empty_screen(chooser, None, &nowhere, ui);
            });
            out.textures_delta.clear();
            req
        };
        let asked = |chooser: &Chooser| {
            let list = chooser.recent.as_ref().expect("the list is read");
            (list.elsewhere.is_some(), list.unasked)
        };

        // The person's own window reads the list: the record is asked.
        assert!(frame(&mut chooser, Vec::new()).is_none());
        assert_eq!(asked(&chooser), (true, None));

        // A program's Enter in the box opens what the box names, and the list is forgotten.
        let driver = Driver::holding(&ctx);
        let enter = egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let opened = frame(&mut chooser, vec![enter]);
        assert!(
            opened.is_some(),
            "Enter opens the command that the box names"
        );
        assert!(chooser.recent.is_none(), "the list is forgotten");

        // The command fails to load, however long that takes. The window is the person's
        // again, and draws the list again.
        driver.let_go();
        assert!(frame(&mut chooser, Vec::new()).is_none());
        assert_eq!(
            asked(&chooser),
            (false, Some(Refused(Outside::AskRecord))),
            "the record is not asked for what a program's press led to"
        );

        // Once the person has the list forgotten, as Refresh does, the record is asked.
        chooser.forget(&ctx);
        assert!(frame(&mut chooser, Vec::new()).is_none());
        assert_eq!(asked(&chooser), (true, None));
    }

    /// A save in the Preferences window that changes how many commands the list asks for has
    /// the list forgotten as a person's Refresh does: a program is refused a save. A list that
    /// a program's press had forgotten asks the record again after it. A save of another
    /// setting leaves the list as it is.
    #[test]
    fn a_saved_number_of_commands_has_the_list_forgotten_as_a_persons_refresh_does() {
        use crate::gui::driver::Driver;
        use crate::gui::prefs_ui::Applied;
        use crate::prefs::Prefs;

        let nowhere = crate::temp_path("saved-number-here");
        let record: remote::Source = |_, _| Ok(remote::Found::default());
        let ctx = egui::Context::default();
        let mut chooser = Chooser::default().asking(record);
        let frame = |chooser: &mut Chooser| {
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
                empty_screen(chooser, None, &nowhere, ui);
            });
            out.textures_delta.clear();
        };
        let asked = |chooser: &Chooser| {
            let list = chooser.recent.as_ref().expect("the list is read");
            (list.elsewhere.is_some(), list.unasked)
        };

        // Forgotten in a program's hands, and read again once the window is the person's.
        let driver = Driver::holding(&ctx);
        chooser.forget(&ctx);
        driver.let_go();
        frame(&mut chooser);
        assert_eq!(asked(&chooser), (false, Some(Refused(Outside::AskRecord))));

        let before = Prefs::of(&config::Settings::builtin());
        let saved = |now: Prefs| Applied {
            before,
            now,
            recolored: false,
        };
        chooser.take_up(
            &ctx,
            &saved(Prefs {
                cache_max_gb: 5.0,
                ..before
            }),
        );
        assert!(
            chooser.recent.is_some(),
            "another setting is saved, and the list is left as it is"
        );
        chooser.take_up(
            &ctx,
            &saved(Prefs {
                max_listed: 20,
                ..before
            }),
        );
        assert!(chooser.recent.is_none(), "the list is forgotten");
        frame(&mut chooser);
        assert_eq!(
            asked(&chooser),
            (true, None),
            "the person's save has the record asked, as the person's Refresh does"
        );
    }

    thread_local! {
        /// The dialogs that a test on this thread had shown: where each was to start, and
        /// what keeps it up.
        static SHOWN: std::cell::RefCell<Vec<(Option<PathBuf>, mpsc::Sender<Option<PathBuf>>)>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }

    /// A file dialog for a test: nothing is shown, and it stays up.
    fn no_dialog(start: Option<PathBuf>) -> Dialog {
        let (up, dialog) = mpsc::channel();
        SHOWN.with(|shown| shown.borrow_mut().push((start, up)));
        dialog
    }

    /// Where the dialogs that this test had shown were to start.
    fn dialogs_started_in() -> Vec<Option<PathBuf>> {
        SHOWN.with(|shown| {
            shown
                .borrow()
                .iter()
                .map(|(start, _)| start.clone())
                .collect()
        })
    }

    /// The start page's tile and the button beside the box both ask for the file dialog
    /// here. A person is shown it, where it is to start. In a program's hands none is
    /// shown, and the chooser keeps why.
    #[test]
    fn a_file_dialog_is_shown_to_a_person_and_not_to_a_program() {
        use crate::gui::driver::Driver;

        let ctx = egui::Context::default();
        let start = Some(PathBuf::from("/checkout/buck-out/v2/log"));
        let mut chooser = Chooser::default().showing(no_dialog);
        pick(
            &ctx,
            chooser.dialog,
            start.clone(),
            &mut chooser.picking,
            &mut chooser.refused,
        );
        assert!(chooser.picking.is_some(), "the dialog is up");
        assert_eq!(chooser.refused, None);
        assert_eq!(
            dialogs_started_in().as_slice(),
            std::slice::from_ref(&start)
        );

        let _driver = Driver::holding(&ctx);
        let mut chooser = Chooser::default().showing(no_dialog);
        pick(
            &ctx,
            chooser.dialog,
            start,
            &mut chooser.picking,
            &mut chooser.refused,
        );
        assert!(chooser.picking.is_none(), "no dialog is up");
        assert_eq!(chooser.refused, Some(Refused(Outside::ChooseFile)));
        assert_eq!(
            dialogs_started_in().len(),
            1,
            "none was shown to the program"
        );
    }

    /// The file dialog starts among event logs: in the log directory of the checkout that
    /// the window was started in, or else of the newest listed command's checkout that is on
    /// this machine and has logs.
    #[test]
    fn the_file_dialog_starts_in_the_log_directory_of_a_checkout() {
        let base = crate::temp_path("dialog-start");
        let [here, other, unbuilt, outside] =
            ["here", "other", "unbuilt", "outside"].map(|name| base.join(name));
        for built in [&here, &other] {
            std::fs::create_dir_all(built.join("buck-out/v2/log")).unwrap();
        }
        std::fs::create_dir_all(here.join("cell/deep")).unwrap();
        std::fs::create_dir_all(&unbuilt).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        for checkout in [&here, &other, &unbuilt] {
            ingest::testlog::checkout(checkout);
        }
        std::fs::write(here.join("cell/.buckconfig"), b"").unwrap();
        // in no checkout, wherever the temporary directory is
        std::fs::write(outside.join(".buckroot"), b"").unwrap();
        let logs = |checkout: &Path| Some(checkout.join("buck-out/v2/log"));
        let cell = here.join("cell/deep");
        let gone = base.join("on-another-machine");

        // the checkout the window was started in, from anywhere inside it
        assert_eq!(dialog_start(&here, []), logs(&here));
        assert_eq!(dialog_start(&cell, [other.as_path()]), logs(&here));
        // started in no checkout, or in one where nothing was built: where the newest of
        // the listed commands that ran in a checkout here with logs ran
        let ran_in = [
            gone.as_path(),
            Path::new(""),
            Path::new("a/part/of/a/path"),
            unbuilt.as_path(),
            other.as_path(),
            here.as_path(),
        ];
        assert_eq!(dialog_start(&outside, ran_in), logs(&other));
        assert_eq!(dialog_start(&unbuilt, ran_in), logs(&other));
        // a command that ran in a cell ran in the checkout that the cell is of
        assert_eq!(dialog_start(&outside, [cell.as_path()]), logs(&here));
        // nowhere to start: that is left to the dialog
        assert_eq!(
            dialog_start(&outside, [gone.as_path(), unbuilt.as_path()]),
            None
        );
        assert_eq!(dialog_start(&outside, []), None);
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// The checkouts of the asker's own commands are told the newest command's first, as the
    /// record gave them. A list with no record of commands has none.
    #[test]
    fn the_checkouts_that_listed_commands_ran_in_are_the_newest_commands_first() {
        let ran_in = |id: &str, checkout: &str| remote::Command {
            checkout: checkout.to_owned(),
            ..elsewhere(id, "me", "devvm7.example.com")
        };
        let mut list = unread(vec![log("test", "here")]);
        assert_eq!(list.ran_in().count(), 0);
        list.elsewhere = Some(Elsewhere {
            source: |_, _| Ok(remote::Found::default()),
            mine: answered(
                remote::Query::mine(),
                vec![ran_in("newest", "/data/b"), ran_in("older", "/data/a")],
            ),
            // what a search of everyone's commands found is not the asker's own
            search: Some(answered(
                remote::Query::everyone("//a"),
                vec![ran_in("theirs", "/data/theirs")],
            )),
        });
        let checkouts: Vec<&Path> = list.ran_in().collect();
        assert_eq!(checkouts, [Path::new("/data/b"), Path::new("/data/a")]);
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
        ingest::testlog::checkout(&checkout);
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

    /// A window that is started in a cell of a checkout lists the checkout's logs: buck2
    /// keeps them at the top of the checkout, and not in the cell.
    #[test]
    fn a_window_started_in_a_cell_lists_the_logs_of_its_checkout() {
        let checkout = crate::temp_path("cell-window-checkout");
        let logs = checkout.join("buck-out/v2/log");
        let started_in = checkout.join("cell/some/where");
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::create_dir_all(&started_in).unwrap();
        ingest::testlog::checkout(&checkout);
        std::fs::write(checkout.join("cell/.buckconfig"), b"").unwrap();
        let name = "20261120-090000_build_8f1c0e2a-4b77-4a2c-9e31-2d5f0a6c1b83_events.pb.zst";
        std::fs::write(logs.join(name), b"").unwrap();

        let list = RecentList::read(&started_in, None, 10);
        std::fs::remove_dir_all(&checkout).unwrap();
        assert_eq!(list.checkout.as_deref(), Some(checkout.as_path()));
        let listed: Vec<PathBuf> = list
            .logs
            .expect("the checkout has a log directory")
            .into_iter()
            .map(|log| log.path)
            .collect();
        assert_eq!(listed, [logs.join(name)]);
    }

    #[test]
    fn a_recent_row_names_itself_even_with_nothing_to_go_on() {
        let clock = noon();
        let bare = ingest::RecentLog {
            path: PathBuf::from("/tmp/odd-name.pb.zst"),
            trace_id: String::new(),
            command: String::new(),
            modified: None,
            bytes: 0,
        };
        assert_eq!(
            RecentRow::new(&bare, None, None, None, &clock).label(),
            "odd-name.pb.zst, 0 B"
        );

        let full = ingest::RecentLog {
            command: "build".to_owned(),
            trace_id: "8f1c0e2a-4b77-4a2c-9e31-2d5f0a6c1b83".to_owned(),
            modified: Some(clock.now - Duration::from_secs(5 * 60 + 30)),
            bytes: 5 << 20,
            ..bare
        };
        let row = RecentRow::new(&full, None, None, None, &clock);
        assert_eq!(
            row.label(),
            "5 min ago, build, 8f1c0e2a\u{2026}, 5.0 MiB",
            "before anything is read from it, a log still has what its name and file say, and \
             the time it was last written stands in for the time its command started"
        );
    }

    #[test]
    fn a_row_shows_what_its_log_says_of_the_command_but_none_of_its_options() {
        let clock = noon();
        let log = ingest::RecentLog {
            path: PathBuf::from("/repo/buck-out/v2/log/demo_events.pb.zst"),
            trace_id: "8f1c0e2a-4b77-4a2c-9e31-2d5f0a6c1b83".to_owned(),
            command: "build".to_owned(),
            modified: Some(clock.now - Duration::from_secs(2 * 3600)),
            bytes: 5 << 20,
        };
        let invoked = ingest::Invoked {
            args: [
                "build",
                "--show-output",
                "@fbcode//mode/opt",
                "fbcode//demo:lib",
            ]
            .map(str::to_owned)
            .to_vec(),
            command_line: "build --show-output @fbcode//mode/opt fbcode//demo:lib".to_owned(),
            working_dir: "/repo/fbcode".to_owned(),
            started: Some(clock.now - Duration::from_secs(2 * 3600 + 90)),
            user: Some("someone".to_owned()),
        };
        let checkout = Some(Path::new("/repo"));
        let row = RecentRow::new(
            &log,
            Some(&invoked),
            Some(Outcome::Failed),
            checkout,
            &clock,
        );
        assert_eq!(
            row.label(),
            "Today 9:58 AM, someone, build, Failed, 1.5 minutes, 8f1c0e2a\u{2026}, \
             fbcode//demo:lib, opt, 5.0 MiB, fbcode",
            "it started at 9:58:30 and wrote the last of its log 90 seconds later"
        );

        let ended = |outcome| {
            RecentRow::new(&log, Some(&invoked), outcome, checkout, &clock).cells
                [Col::Outcome as usize]
                .clone()
        };
        assert_eq!(ended(Some(Outcome::Success)), "Success");
        assert_eq!(
            [ended(Some(Outcome::Unknown)), ended(None)],
            ["", ""],
            "a command with no recorded end, and one whose log is not read yet, say nothing"
        );
    }

    #[test]
    fn where_a_command_started_is_shown_relative_to_the_checkout() {
        let checkout = Some(Path::new("/repo"));
        assert_eq!(started_in("/repo/fbcode/demo", checkout), "fbcode/demo");
        assert_eq!(started_in("/repo", checkout), "checkout root");
        assert_eq!(
            started_in("/elsewhere/dir", checkout),
            "/elsewhere/dir",
            "a directory outside the checkout is shown as recorded"
        );
        assert_eq!(started_in("/repo/fbcode", None), "/repo/fbcode");
    }

    #[test]
    fn a_row_fills_in_as_its_log_is_read() {
        let checkout = crate::temp_path("recent-logs-read");
        let logs = checkout.join("buck-out/v2/log");
        std::fs::create_dir_all(&logs).unwrap();
        ingest::testlog::checkout(&checkout);
        ingest::testlog::finished_log(
            &logs.join("20261120-090000_build_8f1c0e2a-4b77-4a2c-9e31-2d5f0a6c1b83_events.pb"),
            "8f1c0e2a-4b77-4a2c-9e31-2d5f0a6c1b83",
            &ingest::testlog::Start {
                args: &["buck2", "build", "fbcode//demo:lib", "--show-output"],
                working_dir: &checkout.join("fbcode").to_string_lossy(),
                at: SystemTime::now(),
                user: Some("someone"),
            },
            &ingest::testlog::End {
                succeeded: true,
                bytes: 4096,
            },
        );
        // too short to hold a header, so it keeps only what its file gives it
        std::fs::write(
            logs.join("20261120-100000_test_9a2d1f3b-5c88-4b3d-8f42-3e6a1b7d2c94_events.pb"),
            b"",
        )
        .unwrap();

        let mut list = RecentList::read(&checkout, None, config::BUILTIN_LISTED);
        let ctx = egui::Context::default();
        let deadline = Instant::now() + Duration::from_secs(60);
        while list.reading.is_some() {
            assert!(Instant::now() < deadline, "the logs were never read");
            list.poll(&ctx);
            std::thread::yield_now();
        }
        std::fs::remove_dir_all(&checkout).unwrap();

        let rows = list.rows("", &Clock::system(), Sort::default());
        let read = |command: &str| -> [String; 4] {
            let (_, row) = rows
                .iter()
                .find(|(_, row)| row.cells[Col::Command as usize] == command)
                .expect("should list the command");
            [Col::User, Col::Outcome, Col::Target, Col::StartedIn]
                .map(|column| row.cells[column as usize].clone())
        };
        assert_eq!(
            read("build"),
            ["someone", "Success", "fbcode//demo:lib", "fbcode"]
        );
        assert_eq!(read("test"), ["", "", "", ""]);
    }
}
