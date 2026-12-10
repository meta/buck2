/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! The parts of a buck2 command line that a list of commands shows in columns.
//!
//! This is not buck2's argument parser: it does not know which options take a value. It goes by
//! what a mode and a target pattern look like, which is enough for a column in a list.

/// Options whose value can look like a target pattern without being one of the command's
/// targets: the ones buck2 itself picks out of the raw arguments, and `--flagfile`.
const TARGET_SHAPED_VALUE_FOLLOWS: [&str; 9] = [
    "-c",
    "--config",
    "--config-file",
    "--flagfile",
    "-m",
    "--modifier",
    "--target-platforms",
    "-u",
    "--target-universe",
];

/// buck2's subcommands.
const SUBCOMMANDS: &[&str] = &[
    "aquery",
    "audit",
    "build",
    "bxl",
    "clean",
    "cleanall",
    "complete",
    "completion",
    "cquery",
    "ctargets",
    "debug",
    "docs",
    "expand-external-cell",
    "explain",
    "help-env",
    "init",
    "install",
    "kill",
    "killall",
    "log",
    "lsp",
    "profile",
    "query",
    "rage",
    "root",
    "run",
    "server",
    "starlark",
    "status",
    "subscribe",
    "targets",
    "test",
    "uquery",
    "utargets",
];

/// The arguments buck2 reads itself: those before a lone `--`, which hands the rest to the
/// program being run or tested.
pub fn own(args: &[String]) -> &[String] {
    let end = args
        .iter()
        .position(|arg| arg == "--")
        .unwrap_or(args.len());
    &args[..end]
}

/// Each argument with the one before it.
fn with_previous(args: &[String]) -> impl Iterator<Item = (&str, Option<&str>)> {
    let previous = std::iter::once(None).chain(args.iter().map(|arg| Some(arg.as_str())));
    args.iter().map(String::as_str).zip(previous)
}

/// The build mode a command line asks for: its argument files, by file name, and its modifiers.
/// An argument file is given as `@file` or as `--flagfile file`; buck2 does not read
/// `--flagfile=file` as one, so neither does this.
/// `@fbcode//mode/opt-mac-arm64 -m asan` gives `opt-mac-arm64 asan`. Empty when the command line
/// names neither.
pub fn mode(args: &[String]) -> String {
    with_previous(own(args))
        .filter_map(|(arg, before)| {
            if let Some(file) = arg.strip_prefix('@') {
                return mode_of(file);
            }
            if before == Some("--flagfile") {
                return mode_of(arg);
            }
            if let Some(modifier) = joined_modifier(arg) {
                return Some(modifier);
            }
            matches!(before, Some("-m" | "--modifier")).then_some(arg)
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The modifier in an argument that carries its own: `--modifier=asan`, `-m=asan` or `-masan`.
fn joined_modifier(arg: &str) -> Option<&str> {
    ["--modifier=", "-m=", "-m"]
        .into_iter()
        .find_map(|option| arg.strip_prefix(option))
        .map(str::trim)
        .filter(|modifier| !modifier.is_empty())
}

/// The mode an argument file names: the last part of its path, which is what tells one mode
/// from another. `fbcode//mode/opt` names `opt`. `-` names none: it has buck2 read the
/// arguments from standard input.
fn mode_of(file: &str) -> Option<&str> {
    (file != "-").then(|| file.rsplit('/').next().unwrap_or(file))
}

/// The target patterns on a command line, in the order given. For a query, the query.
pub fn targets(args: &[String]) -> String {
    with_previous(own(args))
        .filter(|(arg, before)| {
            looks_like_a_target(arg)
                && !before.is_some_and(|before| TARGET_SHAPED_VALUE_FOLLOWS.contains(&before))
        })
        .map(|(arg, _)| arg)
        .collect::<Vec<_>>()
        .join(" ")
}

/// The subcommand on a command line that is given without the program's name: `build` in
/// `--isolation-dir v2 build //foo:bar`. buck2's own options and their values can come before
/// the subcommand, so it is the first argument that is one of buck2's subcommands, not the
/// first argument. This takes an option's value that spells a subcommand for one, and finds
/// none when the subcommand is newer than the list here.
pub fn subcommand(args: &[String]) -> Option<&str> {
    own(args)
        .iter()
        .map(String::as_str)
        .find(|arg| SUBCOMMANDS.contains(arg))
}

/// Whether `arg` reads as a target pattern: `cell//path:name`, `//path/...`, `:name` or
/// `path:name`. An option, an argument file, a web address and a `key=value` do not, whatever
/// the value holds.
fn looks_like_a_target(arg: &str) -> bool {
    if arg.starts_with('-') || arg.starts_with('@') {
        return false;
    }
    // a target's name can hold `=`, but only after the `//` or `:` that makes it a target
    let name = arg.split('=').next().unwrap_or(arg);
    let pattern = name.contains("//")
        || name.ends_with("...")
        // prose has colons too, and spaces around them
        || (name.contains(':') && !arg.contains(char::is_whitespace));
    pattern && !name.contains("://")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(line: &[&str]) -> Vec<String> {
        line.iter().map(|arg| (*arg).to_owned()).collect()
    }

    #[test]
    fn a_build_gives_its_mode_and_its_targets_and_none_of_its_options() {
        let line = args(&[
            "build",
            "--log-action-graph",
            "@fbcode//mode/opt-mac-arm64",
            "fbcode//eden/fs/cli:edenfsctl",
            "fbcode//eden/fs/service:edenfs",
            "--show-output",
        ]);
        assert_eq!(mode(&line), "opt-mac-arm64");
        assert_eq!(
            targets(&line),
            "fbcode//eden/fs/cli:edenfsctl fbcode//eden/fs/service:edenfs"
        );
    }

    #[test]
    fn an_options_value_is_not_a_target_even_when_it_mentions_one() {
        let line = args(&[
            "build",
            "--agent-context",
            "direct_call=true",
            "--agent-context",
            "reason=rebuild fbcode//demo:lib after a change",
            "--target-platforms",
            "fbcode//platform:linux",
            "-c",
            "demo.root=//elsewhere",
            // a setting can name the cell it is for, as a target does
            "-c",
            "fbcode//demo.style=inplace",
            "--config",
            "fbcode//demo.root=elsewhere",
            "-u",
            "fbcode//demo:universe,fbcode//demo:other",
            "--build-report",
            "https://example.com/reports:latest",
            "fbcode//demo:lib",
        ]);
        assert_eq!(targets(&line), "fbcode//demo:lib");
        assert_eq!(mode(&line), "");
    }

    #[test]
    fn what_follows_a_lone_double_dash_belongs_to_the_program_being_run() {
        let line = args(&[
            "run",
            "@fbcode//mode/opt",
            "fbcode//demo:tool",
            "--",
            "--input",
            "fbcode//not:a-target",
            "@not-a-mode",
        ]);
        assert_eq!(mode(&line), "opt");
        assert_eq!(targets(&line), "fbcode//demo:tool");
    }

    #[test]
    fn modifiers_are_part_of_the_mode() {
        let line = args(&[
            "build",
            "-m",
            "config//os:linux",
            "--modifier=asan",
            "--modifier",
            "release",
            "-m=tsan",
            "-mdebug",
            "//demo:lib",
        ]);
        assert_eq!(mode(&line), "config//os:linux asan release tsan debug");
        assert_eq!(targets(&line), "//demo:lib");
    }

    #[test]
    fn a_flagfile_is_an_argument_file_given_the_long_way() {
        let line = args(&[
            "build",
            "--flagfile",
            "fbcode//mode/opt",
            "fbcode//demo:lib",
        ]);
        assert_eq!(mode(&line), "opt");
        assert_eq!(
            targets(&line),
            "fbcode//demo:lib",
            "the mode file is not one of the targets"
        );

        let joined = args(&["build", "--flagfile=fbcode//mode/opt", "fbcode//demo:lib"]);
        assert_eq!(
            mode(&joined),
            "",
            "buck2 takes the file only as an argument of its own"
        );
        assert_eq!(targets(&joined), "fbcode//demo:lib");
    }

    #[test]
    fn arguments_read_from_standard_input_name_no_mode() {
        let line = args(&[
            "build",
            "--skip-incompatible-targets",
            "--build-report=-",
            "@-",
        ]);
        assert_eq!(mode(&line), "");
        assert_eq!(targets(&line), "");
        assert_eq!(mode(&args(&["build", "--flagfile", "-"])), "");
    }

    #[test]
    fn every_way_of_writing_a_pattern_is_a_target() {
        let line = args(&[
            "test",
            ":lib",
            "sub/dir:name",
            "sub/...",
            "//...",
            "cell//path:name=with-equals",
        ]);
        assert_eq!(
            targets(&line),
            ":lib sub/dir:name sub/... //... cell//path:name=with-equals"
        );
    }

    #[test]
    fn a_query_is_shown_as_what_the_command_is_about() {
        let line = args(&["uquery", "deps(fbcode//demo:lib, 1)", "--json"]);
        assert_eq!(targets(&line), "deps(fbcode//demo:lib, 1)");
    }

    #[test]
    fn the_subcommand_is_found_after_the_options_that_come_before_it() {
        // the shape of a command line recorded from a real command: buck2's own options and
        // their values, then the subcommand
        let line = args(&[
            "--agent-context",
            "reason=fresh baseline and before-after measurement",
            "--isolation-dir",
            "v2",
            "build",
            "--modifier=opt",
            "fbcode//demo:lib",
        ]);
        assert_eq!(subcommand(&line), Some("build"));
        assert_eq!(targets(&line), "fbcode//demo:lib");
        assert_eq!(
            subcommand(&args(&["test", "--agent-context", "reason=x", ":lib"])),
            Some("test")
        );
        assert_eq!(
            subcommand(&args(&["run", ":tool", "--", "build"])),
            Some("run"),
            "what follows a lone `--` is the program's, not buck2's"
        );
        assert_eq!(
            subcommand(&args(&["--verbose", "2"])),
            None,
            "a command line with no subcommand"
        );
        assert_eq!(
            subcommand(&args(&["frobnicate", ":lib"])),
            None,
            "a subcommand that is not in the list"
        );
        assert_eq!(subcommand(&[]), None);
    }

    #[test]
    fn a_command_with_neither_has_neither() {
        let line = args(&["log", "last", "--message", "note: nothing here"]);
        assert_eq!(mode(&line), "");
        assert_eq!(targets(&line), "");
        assert_eq!(targets(&[]), "");
    }
}
