/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! Commands that were run elsewhere: on another machine, or by someone else.
//!
//! The list of recent commands is read from the logs of one checkout. A build of retrace that
//! has a record of commands to ask can list more: what the same person ran in other checkouts
//! and on other machines, and what anyone ran, searched by what they ran or by who ran it. Such
//! a command is opened by its Command ID: its log is looked for in this checkout, and fetched
//! when it is not there.
//!
//! The open-source build has no such record to ask, and lists local logs only.

use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::SystemTime;

use crate::config;
use crate::types::Outcome;

/// A command as a record of commands knows it.
#[derive(Clone, Debug, PartialEq)]
pub struct Command {
    /// Its Command ID.
    pub id: String,
    /// The buck2 subcommand: `build`, `test`.
    pub command: String,
    /// The arguments as typed, without the program name.
    pub args: Vec<String>,
    pub started: Option<SystemTime>,
    pub took: Option<Duration>,
    pub outcome: Outcome,
    /// The machine it ran on.
    pub host: String,
    /// The checkout it ran in, on that machine.
    pub checkout: String,
    /// Who ran it.
    pub user: String,
    /// The size of its event log as it is kept, compressed.
    pub log_bytes: u64,
}

impl Command {
    /// The arguments as one line: an argument with a space in it is quoted.
    pub fn line(&self) -> String {
        self.args
            .iter()
            .map(|arg| {
                if arg.contains(' ') {
                    format!("'{arg}'")
                } else {
                    arg.clone()
                }
            })
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// Someone a record of commands knows by name as well as by login name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Person {
    pub login: String,
    /// The name as it is written.
    pub name: String,
}

/// Words of a search that a record of commands took for the name of people.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Named {
    /// The words, as they were typed.
    pub words: String,
    /// Who they name. Never empty.
    pub people: Vec<Person>,
}

/// What to ask a record of commands for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Query {
    /// Words to look for, each of them in a command's line, or as its user, its machine or its
    /// Command ID. A record that knows people by name also takes words in a row for the name of
    /// who ran a command. Empty asks for the asker's own commands. Anything else is looked for
    /// in everyone's.
    pub text: String,
    /// How many days back to look.
    pub days: u32,
    /// The most commands to answer with, newest first.
    pub limit: usize,
}

impl Query {
    /// The asker's own commands of the last week: as many as the list asks for where the
    /// settings do not say.
    pub fn mine() -> Self {
        Self {
            text: String::new(),
            days: 7,
            limit: config::BUILTIN_LISTED,
        }
    }

    /// The same, for `limit` commands at most.
    pub fn at_most(mut self, limit: usize) -> Self {
        self.limit = limit;
        self
    }

    /// Everyone's commands of the last week that `text` is found in.
    pub fn everyone(text: &str) -> Self {
        Self {
            text: text.to_owned(),
            ..Self::mine()
        }
    }
}

/// What a record of commands found.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Found {
    /// Newest first.
    pub commands: Vec<Command>,
    /// The words of the search that were taken for names. What the people they name ran is
    /// among `commands`.
    pub named: Vec<Named>,
    /// Why no words of the search were looked up as names, when they could not be. The commands
    /// are then the ones that the words are found in as text.
    pub names_unread: Option<String>,
}

impl From<Vec<Command>> for Found {
    fn from(commands: Vec<Command>) -> Self {
        Self {
            commands,
            ..Self::default()
        }
    }
}

/// What a record of commands answers. An error says why there is no answer.
pub type Answer = anyhow::Result<Found>;

/// Asks a record of commands. The flag is set once nobody waits for the answer any more: a
/// source that takes long looks at it while it waits, and stops what it started.
pub type Source = fn(&Query, &AtomicBool) -> Answer;

/// Whether [`allow`] was called.
static ALLOWED: AtomicBool = AtomicBool::new(false);

/// Lets this process ask the record of commands, where this build has one. The window's entry
/// point calls it. A list that a test draws asks only the source the test gave it.
pub fn allow() {
    ALLOWED.store(true, Ordering::Relaxed);
}

#[cfg(test)]
thread_local! {
    /// How often this thread looked for the record, for a test of when a list does.
    pub(crate) static LOOKED_FOR: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Whether [`allow`] was called: whether this process may reach outside itself.
pub(crate) fn allowed() -> bool {
    ALLOWED.load(Ordering::Relaxed)
}

/// The record of commands to ask: `None` unless this build has one and [`allow`] was called.
/// Where there is one, looking for it reads directories: once for a list, not once a frame.
pub fn source() -> Option<Source> {
    #[cfg(test)]
    LOOKED_FOR.with(|looked| looked.set(looked.get() + 1));
    if !allowed() {
        return None;
    }
    record()
}

// The file is not part of the open-source tree, so the lines that name it are not either.
// @oss-disable: #[cfg(fbcode_build)]
// @oss-disable: #[path = "facebook/builds.rs"]
// @oss-disable: pub(crate) mod builds;

#[cfg(fbcode_build)]
fn record() -> Option<Source> {
    builds::source()
}

#[cfg(not(fbcode_build))]
fn record() -> Option<Source> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_line_quotes_an_argument_with_a_space() {
        let command = Command {
            id: "id".to_owned(),
            command: "build".to_owned(),
            args: ["build", "--config", "a b", "//x:y"]
                .map(str::to_owned)
                .to_vec(),
            started: None,
            took: None,
            outcome: Outcome::Unknown,
            host: String::new(),
            checkout: String::new(),
            user: String::new(),
            log_bytes: 0,
        };
        assert_eq!(command.line(), "build --config 'a b' //x:y");
    }

    #[test]
    fn nothing_is_asked_until_the_window_allows_it() {
        // No test calls `allow`, so a list drawn in a test asks nothing it was not given.
        assert!(source().is_none());
        assert_eq!(Query::everyone("x").days, Query::mine().days);
        assert!(Query::mine().text.is_empty());
    }

    #[test]
    fn a_question_is_for_a_thousand_commands_or_for_as_many_as_it_is_told() {
        assert_eq!(Query::mine().limit, 1000);
        assert_eq!(Query::everyone("x").limit, 1000);
        let few = Query::everyone("x").at_most(250);
        assert_eq!(few.limit, 250);
        assert_eq!(
            (few.text.as_str(), few.days),
            ("x", 7),
            "the rest of it is as it was"
        );
    }
}
