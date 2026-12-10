/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! Running a command again with its action graph recorded.
//!
//! A command that was run without `--log-action-graph` leaves no dependency graph to replay.
//! Its log still says what was typed, in which directory, and at which commit, and that is what
//! it takes to run it again with recording on. This module turns those into the commands to
//! run. A build of retrace that has a way to run them on a machine of its own offers that as
//! well ([`runner`]); the open-source build has none, and shows the commands to copy.
//!
//! A run records the actions it runs or looks up itself. A daemon that has built the command
//! before answers from what it kept, and one that is building it for another command lets that
//! command do the work: either way the run records nothing. So the commands stop the daemon
//! the run would use before they run it ([`Again::stop`]).

use std::fmt;
use std::sync::atomic::AtomicBool;

use crate::analyses::shlex_join;
use crate::command_line;
use crate::types::RunInfo;

/// The option that records the action graph.
pub const RECORD: &str = "--log-action-graph";

/// The option that names the directory buck2 keeps a daemon's state and outputs in.
const ISOLATION: &str = "--isolation-dir";

/// The option that says which agent runs a command and why. What it said was said of the first
/// run, and is not true of another.
const AGENT_CONTEXT: &str = "--agent-context";

/// The option that tells buck2 which tool wrote a command line, and what retrace says with it.
/// buck2 records it with the command, so a command that retrace wrote can be told from one that
/// a person typed.
const CLIENT_METADATA: &str = "--client-metadata";
const WRITTEN_BY: &str = "id=retrace";

/// What that option's value starts with when it names the tool that wrote the command line.
const TOOL: &str = "id=";

/// The subcommand that stops a daemon.
const STOP: &str = "kill";

/// What the commands say of stopping the daemon, on the line before they do.
const STOPS: &str = "# A Buck2 daemon that has built this before leaves a run nothing to record. \
                     This stops it, and with it any other command it is running.";

/// The most characters a commit's hash has.
const HASH_CHARS: usize = 64;

/// The subcommands that are run again: the ones that build, and whose second run does nothing
/// beyond building and testing.
const RUN_AGAIN: [&str; 2] = ["build", "test"];

/// A commit, by the kind of checkout it is a commit of.
#[derive(Clone, Debug, PartialEq)]
pub enum Commit {
    /// A Sapling or Mercurial commit.
    Sapling(String),
    Git(String),
}

impl Commit {
    /// The commit of the kind `vcs` names, when `hash` reads as a hash. A log is not trusted
    /// to hold one: the hash goes into commands.
    fn read(vcs: Option<&str>, hash: &str) -> Option<Self> {
        let reads_as_one = !hash.is_empty()
            && hash.len() <= HASH_CHARS
            && hash.chars().all(|c| c.is_ascii_hexdigit());
        reads_as_one.then(|| match vcs {
            Some("git") => Commit::Git(hash.to_owned()),
            _ => Commit::Sapling(hash.to_owned()),
        })
    }

    pub fn hash(&self) -> &str {
        match self {
            Commit::Sapling(hash) | Commit::Git(hash) => hash,
        }
    }

    /// The command that checks the commit out.
    fn checkout(&self) -> Vec<String> {
        let words: [&str; 2] = match self {
            Commit::Sapling(_) => ["sl", "goto"],
            Commit::Git(_) => ["git", "checkout"],
        };
        words
            .into_iter()
            .chain([self.hash()])
            .map(str::to_owned)
            .collect()
    }
}

/// What a capture's run header says that running its command again takes. Each part is there
/// only where the log said it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Recorded {
    /// The command line as it was typed, program name first. Where an argument file names the
    /// isolation directory, the line as buck2 expanded it: the line as typed would hide which
    /// daemon the command used.
    pub line: Vec<String>,
    pub commit: Option<Commit>,
    /// Whether files were changed and not committed when the command ran.
    pub local_changes: Option<bool>,
    /// The root of the checkout it ran in.
    pub project_root: Option<String>,
}

impl Recorded {
    /// Reads the arguments of a `run_start` record.
    pub fn read(args: &serde_json::Value) -> Self {
        let text = |key: &str| {
            args.get(key)
                .and_then(|value| value.as_str())
                .filter(|text| !text.is_empty())
        };
        let words = |key: &str| -> Option<Vec<String>> {
            let words = args.get(key)?.as_array()?;
            let words = words.iter().map(|word| word.as_str().unwrap_or_default());
            Some(words.map(str::to_owned).collect())
        };
        let names_isolation =
            |line: &[String]| isolation(line.get(1..).unwrap_or_default()).is_some();
        let line = match (words("typed"), words("argv")) {
            (Some(typed), Some(expanded))
                if !names_isolation(&typed) && names_isolation(&expanded) =>
            {
                expanded
            }
            (Some(typed), _) => typed,
            (None, expanded) => expanded.unwrap_or_default(),
        };
        let commit = text("commit").and_then(|hash| Commit::read(text("vcs"), hash));
        Self {
            line,
            commit,
            local_changes: args.get("local_changes").and_then(|value| value.as_bool()),
            project_root: text("project_root").map(str::to_owned),
        }
    }

    /// The commit and whether anything was left uncommitted, in a line. `None` without a commit.
    pub fn commit_says(&self) -> Option<String> {
        let commit = self.commit.as_ref()?;
        let changes = match self.local_changes {
            Some(true) => " \u{2014} with uncommitted changes, which no log holds",
            Some(false) => " \u{2014} nothing uncommitted",
            None => "",
        };
        Some(format!("{}{changes}", commit.hash()))
    }
}

/// Why a command is not run again.
#[derive(Clone, Debug, PartialEq)]
pub enum NotAgain {
    /// The capture does not say what was run.
    Unsaid,
    /// It was neither a build nor a test, but the subcommand named here.
    Not(String),
}

impl fmt::Display for NotAgain {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NotAgain::Unsaid => f.write_str("the capture does not say what was run"),
            NotAgain::Not(command) => write!(
                f,
                "only a build or a test is run again, and this was `buck2 {command}`"
            ),
        }
    }
}

impl std::error::Error for NotAgain {}

/// Why nothing is sent for a command: something its log says could pass for words of the
/// request, or the log does not say where to run it. The commands can still be copied.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Unsendable {
    /// A word of the command line holds a space, a backquote, or a character that is not
    /// printable ASCII.
    CommandLine,
    /// The directory it ran in has a name that is more than a path's usual characters.
    Directory,
    /// The log does not say which directory it ran in.
    NoDirectory,
    /// The Command ID is not one.
    CommandId,
}

impl fmt::Display for Unsendable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let why = match self {
            Unsendable::CommandLine => {
                "A word of the command line holds a space, a backquote or a character outside \
                 printable ASCII, which a request cannot hold safely."
            }
            Unsendable::Directory => {
                "The directory it ran in has an unusual name, which a request cannot hold safely."
            }
            Unsendable::NoDirectory => {
                "The log does not say which directory it ran in, and a request has to say where \
                 to run it."
            }
            Unsendable::CommandId => {
                "The capture's Command ID does not read as one, which a request cannot hold \
                 safely."
            }
        };
        write!(f, "{why} Copy the commands and run them yourself.")
    }
}

impl std::error::Error for Unsendable {}

/// Where a command ran, as far as its log says.
#[derive(Clone, Debug, PartialEq)]
pub enum Place {
    /// At the root of its checkout.
    Root,
    /// In this directory of its checkout.
    Within(String),
    /// In this directory of the machine it ran on. The log does not say where the root of the
    /// checkout was, so where in the checkout that is is not known.
    OnItsMachine(String),
    /// In a directory whose name holds a control character. The name is not kept: it would be
    /// shown in a comment among the commands, which a line break in it would end.
    Unshowable,
    /// The log does not say.
    Unsaid,
}

impl Place {
    /// Where a command ran that its log places in `cwd`, in a checkout whose root is `root`.
    fn read(cwd: Option<&str>, root: Option<&str>) -> Self {
        let Some(cwd) = cwd.filter(|cwd| !cwd.is_empty()) else {
            return Place::Unsaid;
        };
        if cwd.chars().any(char::is_control) {
            return Place::Unshowable;
        }
        match root.and_then(|root| within(cwd, root)) {
            Some(dir) if dir.is_empty() => Place::Root,
            Some(dir) => Place::Within(dir),
            None => Place::OnItsMachine(cwd.to_owned()),
        }
    }
}

/// What it takes to run one command again.
#[derive(Clone, Debug, PartialEq)]
pub struct Again {
    /// The Command ID of the command to run again.
    pub id: String,
    /// The arguments as they were typed, without the program's name.
    pub args: Vec<String>,
    pub commit: Option<Commit>,
    pub local_changes: Option<bool>,
    pub place: Place,
    pub user: Option<String>,
    pub host: Option<String>,
}

impl Again {
    /// What it takes to run `run` again, or why it is not run again.
    pub fn of(run: &RunInfo) -> Result<Self, NotAgain> {
        let typed: Vec<String> = run.recorded.line.iter().skip(1).cloned().collect();
        let args = without_agent_context(&typed);
        match command_line::subcommand(&args) {
            Some(command) if RUN_AGAIN.contains(&command) => {}
            Some(command) => return Err(NotAgain::Not(command.to_owned())),
            None => return Err(NotAgain::Unsaid),
        }
        Ok(Self {
            id: run.run.clone(),
            args,
            commit: run.recorded.commit.clone(),
            local_changes: run.recorded.local_changes,
            place: Place::read(run.cwd.as_deref(), run.recorded.project_root.as_deref()),
            user: run.user.clone(),
            host: run.hostname.clone(),
        })
    }

    /// The isolation directory a run that builds everything again uses: one of its own, so
    /// that no earlier build's outputs are there to reuse.
    pub fn fresh_dir(&self) -> String {
        let id: String = self
            .id
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .take(8)
            .collect();
        format!("retrace-{id}")
    }

    /// The command line that runs it again with the graph recorded, and that says retrace
    /// wrote it. With `fresh`, in an isolation directory of its own.
    pub fn line(&self, fresh: bool) -> Vec<String> {
        let mut args = self.args.clone();
        if fresh {
            isolate(&mut args, &self.fresh_dir());
        }
        // buck2 reads its options up to a lone `--`. The end of those is a place where an
        // option can always go: an option's value never comes last.
        let own = command_line::own(&args).len();
        if !args[..own].iter().any(|arg| arg == RECORD) {
            args.insert(own, RECORD.to_owned());
        }
        sign(&mut args);
        std::iter::once("buck2".to_owned()).chain(args).collect()
    }

    /// The command that stops the daemon the run would use: the one of the isolation
    /// directory that [`Self::line`] names, or of the one buck2 uses when none is named.
    pub fn stop(&self, fresh: bool) -> Vec<String> {
        let line = self.line(fresh);
        let dir = isolation(&line[1..]).map(str::to_owned);
        ["buck2", CLIENT_METADATA, WRITTEN_BY]
            .into_iter()
            .map(str::to_owned)
            .chain(dir.into_iter().flat_map(|dir| [ISOLATION.to_owned(), dir]))
            .chain([STOP.to_owned()])
            .collect()
    }

    /// The commands that run it again, one to a line, with what they leave out said in comments.
    pub fn script(&self, fresh: bool) -> String {
        let mut lines = Vec::new();
        match &self.commit {
            Some(commit) => {
                if self.local_changes == Some(true) {
                    lines.push(
                        "# It ran with uncommitted changes. No log holds those: this runs the \
                         commit alone."
                            .to_owned(),
                    );
                }
                lines.push(shlex_join(&commit.checkout()));
            }
            None => lines.push(
                "# The log does not say which commit it ran at: check that commit out first."
                    .to_owned(),
            ),
        }
        lines.push(match &self.place {
            Place::Root => "# Run from the root of the checkout.".to_owned(),
            Place::Within(dir) => shlex_join(&["cd".to_owned(), dir.clone()]),
            Place::OnItsMachine(cwd) => {
                format!("# It ran in {cwd}: run from the same directory of your checkout.")
            }
            Place::Unshowable => "# It ran in a directory whose name cannot be shown here: run \
                                  from the same directory of your checkout."
                .to_owned(),
            Place::Unsaid => "# The log does not say which directory it ran in.".to_owned(),
        });
        lines.push(STOPS.to_owned());
        lines.push(shlex_join(&self.stop(fresh)));
        lines.push(shlex_join(&self.line(fresh)));
        lines.join("\n")
    }
}

/// `cwd` as a path inside `root`: empty when they are the same directory, and `None` when
/// `cwd` is not in `root`.
fn within(cwd: &str, root: &str) -> Option<String> {
    let root = root.trim_end_matches(['/', '\\']);
    let rest = cwd.strip_prefix(root)?;
    if rest.is_empty() {
        return Some(String::new());
    }
    let inside = rest.strip_prefix(['/', '\\'])?;
    Some(inside.trim_end_matches(['/', '\\']).to_owned())
}

/// Whether `arg` is `option` with its value joined on: `--option=value`.
fn joined(arg: &str, option: &str) -> bool {
    arg.strip_prefix(option)
        .is_some_and(|rest| rest.starts_with('='))
}

/// `args` without what they say of the agent that ran them. Only buck2's own options are
/// looked at: what follows a lone `--` belongs to the program that is run or tested.
fn without_agent_context(args: &[String]) -> Vec<String> {
    let own = command_line::own(args).len();
    let said_of_the_agent = |at: usize| {
        at < own
            && (args[at] == AGENT_CONTEXT
                || joined(&args[at], AGENT_CONTEXT)
                || (at > 0 && args[at - 1] == AGENT_CONTEXT))
    };
    args.iter()
        .enumerate()
        .filter(|(at, _)| !said_of_the_agent(*at))
        .map(|(_, arg)| arg.clone())
        .collect()
}

/// Makes `args` say that retrace wrote them, as the first of buck2's own options, and that no
/// other tool did. buck2 records the last tool a command line names, so the name of the tool
/// that first wrote the line is taken out: left in, it would be recorded in place of retrace.
/// What else the line tells buck2 of its client is kept, and so is what follows a lone `--`.
fn sign(args: &mut Vec<String>) {
    let own = command_line::own(args).len();
    let names_a_tool = |at: usize| {
        let apart = |option: usize, value: usize| {
            value < own && args[option] == CLIENT_METADATA && args[value].starts_with(TOOL)
        };
        let in_one_word = args[at]
            .strip_prefix(CLIENT_METADATA)
            .and_then(|rest| rest.strip_prefix('='))
            .is_some_and(|value| value.starts_with(TOOL));
        at < own && (in_one_word || apart(at, at + 1) || (at > 0 && apart(at - 1, at)))
    };
    let signed = [CLIENT_METADATA, WRITTEN_BY]
        .into_iter()
        .map(str::to_owned)
        .chain(
            args.iter()
                .enumerate()
                .filter(|(at, _)| !names_a_tool(*at))
                .map(|(_, arg)| arg.clone()),
        )
        .collect();
    *args = signed;
}

/// The isolation directory `args` name, when they name one among buck2's own options.
fn isolation(args: &[String]) -> Option<&str> {
    let own = &args[..command_line::own(args).len()];
    own.iter().enumerate().find_map(|(at, arg)| {
        if arg == ISOLATION {
            return own.get(at + 1).map(String::as_str);
        }
        arg.strip_prefix(ISOLATION)?.strip_prefix('=')
    })
}

/// Makes `args` use the isolation directory `dir`: in place of the one they name, or as the
/// first of buck2's own options when they name none.
fn isolate(args: &mut Vec<String>, dir: &str) {
    let own = command_line::own(args).len();
    let named_apart = args[..own]
        .iter()
        .position(|arg| arg == ISOLATION)
        .filter(|at| at + 1 < own);
    if let Some(at) = args[..own].iter().position(|arg| joined(arg, ISOLATION)) {
        args[at] = format!("{ISOLATION}={dir}");
    } else if let Some(at) = named_apart {
        args[at + 1] = dir.to_owned();
    } else {
        args.splice(0..0, [ISOLATION.to_owned(), dir.to_owned()]);
    }
}

/// How a start went.
#[derive(Clone, Debug, PartialEq)]
pub struct Started {
    /// What was started, in a few words.
    pub says: String,
    /// Where to follow it, when there is a page for it.
    pub link: Option<String>,
}

/// A way to run a command again on a machine of its own.
#[derive(Clone, Copy)]
pub struct Runner {
    /// What the button that starts it says.
    pub label: &'static str,
    /// What starting it does, for the person who is about to press that button.
    pub about: &'static str,
    /// What is sent, word for word: the window shows it before it is sent. An error says why
    /// nothing is sent for this command.
    pub request: fn(&Again, bool) -> Result<String, Unsendable>,
    /// Sends it. The flag is set once nobody waits for the answer any more.
    pub start: fn(&Again, bool, &AtomicBool) -> anyhow::Result<Started>,
}

/// The way this build of retrace runs a command again: `None` unless it has one and
/// [`crate::remote::allow`] was called. A window that a test draws starts nothing it was not
/// given.
pub fn runner() -> Option<Runner> {
    if !crate::remote::allowed() {
        return None;
    }
    session()
}

// The file is not part of the open-source tree, so the lines that name it are not either.
// @oss-disable: #[cfg(fbcode_build)]
// @oss-disable: #[path = "facebook/rerun.rs"]
// @oss-disable: mod session;

#[cfg(fbcode_build)]
fn session() -> Option<Runner> {
    session::runner()
}

#[cfg(not(fbcode_build))]
fn session() -> Option<Runner> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(line: &[&str]) -> Vec<String> {
        line.iter().map(|word| (*word).to_owned()).collect()
    }

    /// The two lines that stop the daemon of a command that names no isolation directory.
    const STOPPED: &str = "# A Buck2 daemon that has built this before leaves a run nothing to \
                           record. This stops it, and with it any other command it is running.\n\
                           buck2 --client-metadata id=retrace kill\n";

    /// A run whose header says `line` was typed in `/repo/fbcode`, in the checkout `/repo`.
    fn run(line: &[&str]) -> RunInfo {
        RunInfo {
            run: "8f1c0e2a-4b77-4a2c-9e31-2d5f0a6c1b83".to_owned(),
            cwd: Some("/repo/fbcode".to_owned()),
            user: Some("pexample".to_owned()),
            hostname: Some("devvm7.example.com".to_owned()),
            recorded: Recorded {
                line: words(line),
                commit: Some(Commit::Sapling("0123456789abcdef".to_owned())),
                local_changes: Some(false),
                project_root: Some("/repo".to_owned()),
            },
            ..RunInfo::default()
        }
    }

    #[test]
    fn the_run_header_is_read_for_what_was_typed_the_commit_and_the_root() {
        let recorded = Recorded::read(&serde_json::json!({
            "argv": ["buck2", "build", "--modifier=opt", "//demo:lib"],
            "typed": ["buck2", "build", "@mode/opt", "//demo:lib"],
            "vcs": "git",
            "commit": "0123456789abcdef",
            "local_changes": true,
            "project_root": "/repo",
        }));
        assert_eq!(
            recorded,
            Recorded {
                line: words(&["buck2", "build", "@mode/opt", "//demo:lib"]),
                commit: Some(Commit::Git("0123456789abcdef".to_owned())),
                local_changes: Some(true),
                project_root: Some("/repo".to_owned()),
            },
            "what was typed is taken before what it expanded to"
        );
        assert_eq!(
            recorded.commit_says().as_deref(),
            Some("0123456789abcdef \u{2014} with uncommitted changes, which no log holds")
        );

        // A header that says less: what it has is read, and nothing is made up.
        let less = Recorded::read(&serde_json::json!({"argv": ["buck2", "test", "//demo:t"]}));
        assert_eq!(
            less,
            Recorded {
                line: words(&["buck2", "test", "//demo:t"]),
                ..Recorded::default()
            }
        );
        assert_eq!(less.commit_says(), None);
        assert_eq!(
            Recorded::read(&serde_json::Value::Null),
            Recorded::default()
        );
    }

    #[test]
    fn a_commit_is_taken_from_a_log_only_when_it_reads_as_a_hash() {
        let commit =
            |hash: &str| Recorded::read(&serde_json::json!({"vcs": "hg", "commit": hash})).commit;
        assert_eq!(
            commit("0123456789abcdefABCDEF"),
            Some(Commit::Sapling("0123456789abcdefABCDEF".to_owned()))
        );
        // The hash goes into commands, so text that is more than a hash is no commit.
        for not_a_hash in [
            "",
            "0123; echo gone",
            "0123`echo gone`",
            "0123\necho gone",
            "tip",
            &"0".repeat(65),
        ] {
            assert_eq!(commit(not_a_hash), None, "{not_a_hash:?}");
        }
    }

    #[test]
    fn a_build_is_run_again_at_its_commit_in_its_directory_with_the_graph_recorded() {
        let again = Again::of(&run(&["buck2", "build", "@mode/opt", "//demo:lib"])).unwrap();
        assert_eq!(again.place, Place::Within("fbcode".to_owned()));
        assert_eq!(
            again.script(false),
            "sl goto 0123456789abcdef\n\
             cd fbcode\n\
             # A Buck2 daemon that has built this before leaves a run nothing to record. This \
             stops it, and with it any other command it is running.\n\
             buck2 --client-metadata id=retrace kill\n\
             buck2 --client-metadata id=retrace build @mode/opt //demo:lib --log-action-graph"
        );
    }

    #[test]
    fn the_daemon_the_run_would_use_is_stopped_first() {
        let stop = |typed: &[&str], fresh: bool| Again::of(&run(typed)).unwrap().stop(fresh);
        assert_eq!(
            stop(&["buck2", "build", "//demo:lib"], false),
            words(&["buck2", "--client-metadata", "id=retrace", "kill"]),
            "with no isolation directory named, the daemon is the one buck2 uses by itself"
        );
        // the daemon of the isolation directory the command names, however it names it
        let of_mine = words(&[
            "buck2",
            "--client-metadata",
            "id=retrace",
            "--isolation-dir",
            "mine",
            "kill",
        ]);
        assert_eq!(
            stop(
                &["buck2", "--isolation-dir", "mine", "build", "//demo:lib"],
                false
            ),
            of_mine
        );
        assert_eq!(
            stop(
                &["buck2", "--isolation-dir=mine", "build", "//demo:lib"],
                false
            ),
            of_mine
        );
        // and of the run's own isolation directory, when everything is built again
        assert_eq!(
            stop(
                &["buck2", "--isolation-dir", "mine", "build", "//demo:lib"],
                true
            ),
            words(&[
                "buck2",
                "--client-metadata",
                "id=retrace",
                "--isolation-dir",
                "retrace-8f1c0e2a",
                "kill",
            ])
        );
        // what is handed to the tests names no daemon
        assert_eq!(
            stop(
                &[
                    "buck2",
                    "test",
                    "//demo:t",
                    "--",
                    "--isolation-dir",
                    "theirs"
                ],
                false
            ),
            words(&["buck2", "--client-metadata", "id=retrace", "kill"])
        );
        // the commands stop the daemon they then use
        let again = Again::of(&run(&[
            "buck2",
            "--isolation-dir",
            "mine",
            "build",
            "//x:y",
        ]));
        let script = again.unwrap().script(true);
        assert!(
            script.ends_with(
                "\nbuck2 --client-metadata id=retrace --isolation-dir retrace-8f1c0e2a kill\n\
                 buck2 --client-metadata id=retrace --isolation-dir retrace-8f1c0e2a build //x:y \
                 --log-action-graph"
            ),
            "{script}"
        );
    }

    #[test]
    fn what_the_log_does_not_say_is_said_and_not_made_up() {
        let mut run = run(&["buck2", "test", "//demo:t", "--", "--regex", "a b"]);
        run.recorded.commit = Some(Commit::Git("fedcba".to_owned()));
        run.recorded.local_changes = Some(true);
        run.recorded.project_root = None;
        let again = Again::of(&run).unwrap();
        assert_eq!(
            again.place,
            Place::OnItsMachine("/repo/fbcode".to_owned()),
            "without the root, where in the checkout is not known"
        );
        assert_eq!(
            again.script(false),
            format!(
                "# It ran with uncommitted changes. No log holds those: this runs the commit \
                 alone.\n\
                 git checkout fedcba\n\
                 # It ran in /repo/fbcode: run from the same directory of your checkout.\n\
                 {STOPPED}\
                 buck2 --client-metadata id=retrace test //demo:t --log-action-graph -- --regex \
                 'a b'"
            ),
            "the option goes before what is handed to the tests, and a word with a space is quoted"
        );

        run.recorded.commit = None;
        run.recorded.project_root = Some("/repo/fbcode".to_owned());
        let again = Again::of(&run).unwrap();
        assert_eq!(again.place, Place::Root);
        assert_eq!(
            again.script(false),
            format!(
                "# The log does not say which commit it ran at: check that commit out first.\n\
                 # Run from the root of the checkout.\n\
                 {STOPPED}\
                 buck2 --client-metadata id=retrace test //demo:t --log-action-graph -- --regex \
                 'a b'"
            )
        );

        // A log that does not say where it ran: no directory is made up for it.
        for unsaid in [None, Some(String::new())] {
            run.cwd = unsaid;
            let again = Again::of(&run).unwrap();
            assert_eq!(again.place, Place::Unsaid);
            assert_eq!(
                again.script(false),
                format!(
                    "# The log does not say which commit it ran at: check that commit out \
                     first.\n\
                     # The log does not say which directory it ran in.\n\
                     {STOPPED}\
                     buck2 --client-metadata id=retrace test //demo:t --log-action-graph -- \
                     --regex 'a b'"
                )
            );
        }
    }

    #[test]
    fn a_directory_is_in_a_root_only_when_the_root_is_its_start() {
        assert_eq!(within("/repo", "/repo").as_deref(), Some(""));
        assert_eq!(within("/repo/", "/repo").as_deref(), Some(""));
        assert_eq!(within("/repo/a/b", "/repo/").as_deref(), Some("a/b"));
        assert_eq!(within("/repository/a", "/repo"), None);
        assert_eq!(within("/elsewhere", "/repo"), None);
    }

    #[test]
    fn a_directory_with_a_line_break_in_its_name_is_not_named_among_the_commands() {
        let mut run = run(&["buck2", "build", "//demo:lib"]);
        run.cwd = Some("/repo\nrm -rf ~".to_owned());
        run.recorded.project_root = None;
        let again = Again::of(&run).unwrap();
        assert_eq!(again.place, Place::Unshowable);
        assert_eq!(
            again.script(false),
            format!(
                "sl goto 0123456789abcdef\n\
                 # It ran in a directory whose name cannot be shown here: run from the same \
                 directory of your checkout.\n\
                 {STOPPED}\
                 buck2 --client-metadata id=retrace build //demo:lib --log-action-graph"
            ),
            "every line is a command the log's commit and command line give, or a comment"
        );
        // in a checkout or not: the name is not shown
        run.recorded.project_root = Some("/repo".to_owned());
        assert_eq!(Again::of(&run).unwrap().place, Place::Unshowable);
    }

    #[test]
    fn the_command_line_says_once_that_retrace_wrote_it() {
        let line = |typed: &[&str]| Again::of(&run(typed)).unwrap().line(false);
        let signed = words(&[
            "buck2",
            "--client-metadata",
            "id=retrace",
            "build",
            "//demo:lib",
            "--log-action-graph",
        ]);
        assert_eq!(
            line(&["buck2", "build", "//demo:lib"]),
            signed,
            "buck2 reads the option before its subcommand"
        );
        // A command that retrace wrote, run again: it says so once, in either spelling.
        assert_eq!(
            line(&[
                "buck2",
                "--client-metadata",
                "id=retrace",
                "build",
                "//demo:lib"
            ]),
            signed
        );
        assert_eq!(
            line(&[
                "buck2",
                "build",
                "--client-metadata=id=retrace",
                "//demo:lib"
            ]),
            signed
        );
    }

    #[test]
    fn the_tool_that_first_wrote_the_command_line_is_no_longer_named() {
        let line = |typed: &[&str]| Again::of(&run(typed)).unwrap().line(false);
        // buck2 records the last tool a line names: another tool's name, left in after
        // retrace's, would be recorded in its place. It can stand on either side of the
        // subcommand, in either spelling.
        assert_eq!(
            line(&[
                "buck2",
                "--client-metadata",
                "id=another_tool",
                "build",
                "--client-metadata=id=a_third_tool",
                "//demo:lib",
            ]),
            words(&[
                "buck2",
                "--client-metadata",
                "id=retrace",
                "build",
                "//demo:lib",
                "--log-action-graph",
            ])
        );
        // What else the line tells buck2 of its client is kept, and what is handed to the
        // tests is theirs.
        assert_eq!(
            line(&[
                "buck2",
                "--client-metadata",
                "session=abc",
                "test",
                "--client-metadata=reason=why",
                "//demo:t",
                "--",
                "--client-metadata",
                "id=theirs",
                "--client-metadata=id=theirs",
            ]),
            words(&[
                "buck2",
                "--client-metadata",
                "id=retrace",
                "--client-metadata",
                "session=abc",
                "test",
                "--client-metadata=reason=why",
                "//demo:t",
                "--log-action-graph",
                "--",
                "--client-metadata",
                "id=theirs",
                "--client-metadata=id=theirs",
            ])
        );
        // an option that only starts like this one is another option
        assert_eq!(
            line(&[
                "buck2",
                "build",
                "--client-metadata-file=id=x",
                "//demo:lib"
            ]),
            words(&[
                "buck2",
                "--client-metadata",
                "id=retrace",
                "build",
                "--client-metadata-file=id=x",
                "//demo:lib",
                "--log-action-graph",
            ])
        );
    }

    #[test]
    fn what_was_said_of_the_agent_that_first_ran_it_is_left_out() {
        let again = Again::of(&run(&[
            "buck2",
            "build",
            "--agent-context",
            "direct_call=true",
            "--agent-context=reason=a build for something else",
            "//demo:lib",
            "--",
            "--agent-context",
            "theirs",
        ]));
        assert_eq!(
            again.unwrap().line(false),
            words(&[
                "buck2",
                "--client-metadata",
                "id=retrace",
                "build",
                "//demo:lib",
                "--log-action-graph",
                "--",
                "--agent-context",
                "theirs",
            ]),
            "what is handed to the program that is run is theirs"
        );
    }

    #[test]
    fn recording_is_asked_for_once() {
        let again = Again::of(&run(&[
            "buck2",
            "build",
            "--log-action-graph",
            "//demo:lib",
        ]));
        assert_eq!(
            again.unwrap().line(false),
            words(&[
                "buck2",
                "--client-metadata",
                "id=retrace",
                "build",
                "--log-action-graph",
                "//demo:lib",
            ])
        );
    }

    #[test]
    fn building_everything_again_uses_an_isolation_directory_of_its_own() {
        let fresh = |line: &[&str]| Again::of(&run(line)).unwrap().line(true);
        assert_eq!(
            fresh(&["buck2", "build", "//demo:lib"]),
            words(&[
                "buck2",
                "--client-metadata",
                "id=retrace",
                "--isolation-dir",
                "retrace-8f1c0e2a",
                "build",
                "//demo:lib",
                "--log-action-graph",
            ]),
            "buck2 reads the option before its subcommand"
        );
        assert_eq!(
            fresh(&["buck2", "--isolation-dir", "mine", "build", "//demo:lib"]),
            words(&[
                "buck2",
                "--client-metadata",
                "id=retrace",
                "--isolation-dir",
                "retrace-8f1c0e2a",
                "build",
                "//demo:lib",
                "--log-action-graph",
            ]),
            "the one the command named is replaced: buck2 takes the option once"
        );
        assert_eq!(
            fresh(&["buck2", "build", "--isolation-dir=mine", "//demo:lib"]),
            words(&[
                "buck2",
                "--client-metadata",
                "id=retrace",
                "build",
                "--isolation-dir=retrace-8f1c0e2a",
                "//demo:lib",
                "--log-action-graph",
            ])
        );
        assert_eq!(
            fresh(&[
                "buck2",
                "test",
                "//demo:t",
                "--",
                "--isolation-dir",
                "theirs"
            ]),
            words(&[
                "buck2",
                "--client-metadata",
                "id=retrace",
                "--isolation-dir",
                "retrace-8f1c0e2a",
                "test",
                "//demo:t",
                "--log-action-graph",
                "--",
                "--isolation-dir",
                "theirs",
            ]),
            "what is handed to the tests is theirs"
        );
    }

    /// An argument file can name the isolation directory. The line as typed then says
    /// nothing of it: the daemon to stop would be the wrong one, and a run that builds
    /// everything again would name a second isolation directory, which buck2 refuses.
    #[test]
    fn an_isolation_directory_that_an_argument_file_names_is_not_hidden() {
        let read = |typed: &[&str], expanded: &[&str]| {
            Recorded::read(&serde_json::json!({"argv": expanded, "typed": typed}))
        };
        let expanded = ["buck2", "--isolation-dir", "apart", "build", "//demo:lib"];
        let recorded = read(&["buck2", "@isolated", "build", "//demo:lib"], &expanded);
        assert_eq!(recorded.line, words(&expanded));
        let again = Again::of(&RunInfo {
            recorded,
            ..run(&[])
        })
        .unwrap();
        assert_eq!(
            again.stop(false).join(" "),
            "buck2 --client-metadata id=retrace --isolation-dir apart kill"
        );
        assert_eq!(
            again.line(true).join(" "),
            "buck2 --client-metadata id=retrace --isolation-dir retrace-8f1c0e2a build \
             //demo:lib --log-action-graph"
        );

        // A line that names it as typed is kept as typed, argument files and all.
        let typed = [
            "buck2",
            "--isolation-dir=apart",
            "build",
            "@mode/opt",
            "//demo:lib",
        ];
        let expanded = [
            "buck2",
            "--isolation-dir=apart",
            "build",
            "-c",
            "x.y=z",
            "//demo:lib",
        ];
        assert_eq!(read(&typed, &expanded).line, words(&typed));
        // So is one whose argument files name none.
        let typed = ["buck2", "build", "@mode/opt", "//demo:lib"];
        let expanded = ["buck2", "build", "-c", "x.y=z", "//demo:lib"];
        assert_eq!(read(&typed, &expanded).line, words(&typed));
    }

    #[test]
    fn only_a_build_or_a_test_is_run_again() {
        let not_again = |line: &[&str]| Again::of(&run(line)).unwrap_err();
        assert_eq!(
            not_again(&["buck2", "run", "//demo:tool"]),
            NotAgain::Not("run".to_owned())
        );
        assert_eq!(
            not_again(&["buck2", "install", "//demo:app"]).to_string(),
            "only a build or a test is run again, and this was `buck2 install`"
        );
        let unsaid = Again::of(&RunInfo::default()).unwrap_err();
        assert_eq!(unsaid, NotAgain::Unsaid);
        assert_eq!(unsaid.to_string(), "the capture does not say what was run");
        // an agent's reason that names a subcommand is not the subcommand
        assert_eq!(
            not_again(&["buck2", "--agent-context", "build", "run", "//demo:tool"]),
            NotAgain::Not("run".to_owned())
        );
    }

    #[test]
    fn nothing_is_started_until_the_window_allows_it() {
        // No test calls `remote::allow`, so a window drawn in a test starts nothing it was not
        // given.
        assert!(runner().is_none());
    }
}
