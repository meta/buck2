/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! The command line of the `retrace` binary: its options and subcommands, as clap reads them
//! and prints their help. `--help` gives each option a paragraph, `-h` a one-line summary.

use std::ffi::OsString;
use std::num::NonZeroUsize;
use std::path::PathBuf;

use clap::ArgAction;
use clap::CommandFactory;
use clap::Parser;
use clap::builder::NonEmptyStringValueParser;
use clap::builder::RangedU64ValueParser;
use clap::builder::Styles;
use clap::builder::TypedValueParser;

use crate::export::DEFAULT_TOPK;
use crate::export::TOPICS;
use crate::sim::DEFAULT_CASCADE_STEPS;
use crate::sim::MAX_CASCADE_STEPS;

const USAGE: &str = "retrace [OPTIONS] <INPUT>
       retrace [OPTIONS] --last
       retrace ingest [--out=<DIR>] [--phases] <INPUT|--last>
       retrace ctl [--window=<PID>] [--json] <COMMAND> [ARGS]";

/// What `--help` ends with: examples, under a heading in the style of clap's own.
fn examples() -> String {
    let styles = Styles::default();
    let header = styles.get_header();
    format!(
        "{header}Examples:{header:#}
  retrace                                             From a terminal: pick a recent build
  retrace <command-id>                                Open a build in the timeline window
  retrace --last                                      Open the newest local build
  retrace <log> --json=critical-path --compact        Print the critical path as JSON
  retrace <log> --json=cp-cascade --cascade-steps=10  Take the top 10 items off the critical path
  retrace ingest --last --out=/tmp/rt                 Convert without opening the window

Cascade steps are capped at {MAX_CASCADE_STEPS}. Commands without completed actions open a \
         command profile; the action graph and simulations don't apply."
    )
}

/// One topic of `--json`, with or without spaces around it: `all`, or one of [`TOPICS`].
fn topic(word: &str) -> Result<String, String> {
    let word = word.trim();
    if word == "all" || TOPICS.contains(&word) {
        Ok(word.to_owned())
    } else {
        Err(format!("the topics are all, {}", TOPICS.join(", ")))
    }
}

/// The factor of `--scale`. What is not a number, or is one that no duration can be multiplied
/// by to give a what-if, is refused.
fn factor(word: &str) -> Result<f64, String> {
    match word.parse::<f64>() {
        Ok(factor) if (0.0..=1000.0).contains(&factor) => Ok(factor),
        _ => Err("not a finite factor between 0 and 1000".to_owned()),
    }
}

/// The directory of `--out`. One whose name is not text is refused here, before anything is
/// read or written: the names of the files that go in it are kept as text.
fn directory() -> impl TypedValueParser<Value = PathBuf> {
    NonEmptyStringValueParser::new().map(PathBuf::from)
}

/// Explore a recorded buck2 build: its timeline, critical path, cascades, what-if replays and
/// per-action timing
///
/// With none of the output options, retrace opens the timeline window: choose at most one of
/// them. Each analysis option needs --json with the topic it names.
#[derive(Debug, Parser)]
#[command(
    name = "retrace",
    bin_name = "retrace",
    override_usage = USAGE,
    after_long_help = examples(),
    max_term_width = 100,
    disable_version_flag = true,
    disable_help_subcommand = true,
    // `ingest` and `ctl` are subcommands only as the first word: after an option, such a word
    // is the input.
    args_conflicts_with_subcommands = true
)]
pub struct Args {
    #[command(subcommand)]
    pub verb: Option<Verb>,

    /// An event log, a Command ID or a trace JSON (see more with '--help')
    #[arg(
        value_name = "INPUT",
        long_help = "A buck2 event log (.pb.zst, .pb.gz, .pb, .proto, .json-lines[.zst|.gz]), a \
                     Command ID (the UUID buck2 prints), or a trace JSON retrace wrote earlier. \
                     Event logs and Command IDs are converted first, and an unchanged conversion \
                     is reused. Record the action graph with `buck2 build --log-action-graph`."
    )]
    pub input: Option<String>,

    /// Inputs after the first, which are too many: they are read so that `main` can say how
    /// a graph is named.
    #[arg(hide = true)]
    pub extra: Vec<String>,

    /// Print which build of retrace this is
    #[arg(short = 'V', long)]
    pub version: bool,

    #[command(flatten)]
    pub output: Output,

    #[command(flatten)]
    pub source: Source,

    #[command(flatten)]
    pub window: Window,

    #[command(flatten)]
    pub analysis: Analysis,
}

#[derive(Debug, clap::Subcommand)]
pub enum Verb {
    /// Convert an event log into retrace's files without opening the window
    #[command(override_usage = "retrace ingest [--out=<DIR>] [--phases] <INPUT|--last>")]
    Ingest(Ingest),

    /// Look at a window that was started with --control, and drive it: see 'retrace ctl help'
    #[command(disable_help_flag = true)]
    Ctl {
        /// What follows `ctl`, as it was typed: `drive::ctl_from_args` reads it.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        words: Vec<String>,
    },
}

/// What `retrace ingest` takes: it reaches none of the analysis or window options.
#[derive(Debug, clap::Args)]
pub struct Ingest {
    /// An event log, or a Command ID
    #[arg(
        value_name = "INPUT",
        required_unless_present = "last",
        conflicts_with = "last"
    )]
    pub input: Option<String>,

    /// Convert the newest local buck2 log instead of <INPUT>
    #[arg(long)]
    pub last: bool,

    /// Where converted files go [default: the current directory]
    #[arg(long, require_equals = true, value_name = "DIR", value_parser = directory())]
    pub out: Option<PathBuf>,

    /// Print how long each conversion phase took
    #[arg(long)]
    pub phases: bool,
}

#[derive(Debug, clap::Args)]
#[command(next_help_heading = "Output Options")]
pub struct Output {
    /// Print analyses as JSON: the named topics, or all of them
    #[arg(
        long,
        group = "mode",
        action = ArgAction::Set,
        num_args = 0..=1,
        require_equals = true,
        value_delimiter = ',',
        value_name = "TOPIC,...",
        value_parser = topic,
        long_help = format!(
            "Print analyses as JSON: the named topics, or all of them. Topics: {}",
            TOPICS.join(", ")
        )
    )]
    pub json: Option<Vec<String>>,

    /// Print what was loaded and the critical path length
    #[arg(long, group = "mode")]
    pub summary: bool,

    /// Print a build report: when, where, what, and the machine
    #[arg(long, group = "mode")]
    pub stats: bool,

    /// With --json: print compact JSON
    #[arg(long)]
    pub compact: bool,

    /// With --summary: add load and analysis timings
    #[arg(long)]
    pub bench: bool,
}

#[derive(Debug, clap::Args)]
#[command(next_help_heading = "Input Options")]
pub struct Source {
    /// Open the newest local buck2 log instead of <INPUT>
    #[arg(long, conflicts_with = "input")]
    pub last: bool,

    /// Where converted files go
    #[arg(
        long,
        require_equals = true,
        value_name = "DIR",
        value_parser = directory(),
        long_help = "Where converted files go [default: ~/.cache/retrace; for `retrace ingest`: \
                     the current directory]"
    )]
    pub out: Option<PathBuf>,

    /// Print how long each conversion phase took
    #[arg(long)]
    pub phases: bool,

    /// Read an event log in one pass and write nothing
    #[arg(
        long,
        long_help = "Read an event log or a Command ID in one pass and write nothing: no \
                     converted files are made, and the cache is neither read nor added to. For \
                     --json, --stats and --summary, which print what they print without it. Not \
                     with a trace JSON, --out, --graph or --action=action:N"
    )]
    pub no_cache: bool,

    /// The dependency graph for a trace JSON
    #[arg(
        long,
        require_equals = true,
        value_name = "PATH",
        value_parser = NonEmptyStringValueParser::new(),
        long_help = "The dependency graph for a trace JSON [default: the <id>-graph.json beside it]"
    )]
    pub graph: Option<String>,

    /// Which run to analyze, by ID or position
    #[arg(
        long,
        require_equals = true,
        value_name = "ID|N",
        value_parser = NonEmptyStringValueParser::new(),
        long_help = "Which run to analyze when the trace holds several: its ID, or its position"
    )]
    pub run: Option<String>,

    /// Break dependency cycles instead of refusing the graph
    #[arg(long)]
    pub repair_cycles: bool,

    /// Refuse inputs larger than N bytes
    #[arg(
        long,
        require_equals = true,
        value_name = "N",
        long_help = "Refuse inputs larger than N bytes [default: 34359738368, 32 GiB]"
    )]
    pub max_input_bytes: Option<u64>,

    /// Trace-JSON parser workers
    #[arg(
        long,
        require_equals = true,
        value_name = "N",
        long_help = "Trace-JSON parser workers: 0 picks up to 16 within the available cores, 1 \
                     parses inline. Converting an event log sizes its own pools. With --no-cache \
                     there is no trace JSON: N is then the most threads that make and read the \
                     trace's rows (twelve at most; 1 leaves them to the main thread), and the \
                     threads that decode the event log are not counted. [default: 0]"
    )]
    pub threads: Option<usize>,
}

#[derive(Debug, clap::Args)]
#[command(next_help_heading = "Window Options")]
pub struct Window {
    /// Let a program on this machine look at the window and drive it
    #[arg(
        long,
        long_help = "Let a program that runs as you on this machine look at the window and drive \
                     it, with `retrace ctl`. The window says that it can be driven, and has a \
                     button that stops it. A program can do nothing through it that acts outside \
                     the window. `retrace ctl help` prints the manual."
    )]
    pub control: bool,
}

#[derive(Debug, clap::Args)]
#[command(next_help_heading = "Analysis Options")]
pub struct Analysis {
    /// Rows per table
    #[arg(
        long,
        require_equals = true,
        value_name = "N",
        long_help = format!("Rows per table [default: {DEFAULT_TOPK}]")
    )]
    pub topk: Option<NonZeroUsize>,

    /// With --json=blast: the target whose downstream reach to show
    #[arg(
        long,
        require_equals = true,
        value_name = "LABEL",
        value_parser = NonEmptyStringValueParser::new()
    )]
    pub target: Option<String>,

    /// With --json=action-detail: the action by name or index
    #[arg(
        long,
        require_equals = true,
        value_name = "NAME|action:N",
        value_parser = NonEmptyStringValueParser::new(),
        long_help = "With --json=action-detail: the action to describe, by exact name or by index"
    )]
    pub action: Option<String>,

    /// With --json=cp-cascade: how many steps to take
    #[arg(
        long,
        require_equals = true,
        value_name = "N",
        value_parser = RangedU64ValueParser::<usize>::new().range(1..=MAX_CASCADE_STEPS as u64),
        long_help = format!(
            "With --json=cp-cascade: how many steps to take, 1 to {MAX_CASCADE_STEPS}. Each step \
             removes the longest action on the current critical path and recomputes it, in a \
             pass over the whole graph. [default: {DEFAULT_CASCADE_STEPS}]"
        )
    )]
    pub cascade_steps: Option<usize>,

    /// With --json=cp-rank: replay with one action changed
    #[arg(
        long,
        require_equals = true,
        value_name = "NAME|node:N",
        value_parser = NonEmptyStringValueParser::new(),
        conflicts_with = "simulate_config",
        long_help = "With --json=cp-rank: replay the build with one action changed. An exact \
                     name wins; otherwise a unique substring is accepted; node:N picks a graph \
                     node."
    )]
    pub simulate: Option<String>,

    /// With --simulate: multiply that action's duration by F
    #[arg(
        long,
        require_equals = true,
        value_name = "F",
        value_parser = factor,
        long_help = "With --simulate: multiply that action's duration by F, from 0 to 1000 \
                     [default: 0, which removes it]"
    )]
    pub scale: Option<f64>,

    /// With --json=cp-rank: replay without admission waits
    #[arg(
        long,
        require_equals = true,
        value_name = "CONFIG",
        value_parser = ["free-admission"],
        long_help = "With --json=cp-rank: replay the build with every execution-admission wait \
                     removed"
    )]
    pub simulate_config: Option<String>,
}

impl Args {
    /// Reads the command line of this process. A command line that asks for the help or for
    /// the version, or that clap does not read, ends the process here: with what was asked
    /// for on stdout, or with what is wrong on stderr and exit code 2.
    pub fn of_this_process() -> Self {
        Self::of(std::env::args_os().skip(1).collect()).unwrap_or_else(|said| said.exit())
    }

    /// Reads the words of a command line. What follows a first word `ctl` is given as it was
    /// typed: clap takes a `--` that comes first there for its own.
    fn of(typed: Vec<OsString>) -> Result<Self, clap::Error> {
        let line = std::iter::once(OsString::from("retrace")).chain(typed.iter().cloned());
        let mut args = Self::try_parse_from(line)?;
        if let Some(Verb::Ctl { words }) = &mut args.verb
            && typed.first().is_some_and(|first| first == "ctl")
        {
            *words = typed[1..]
                .iter()
                .map(|word| word.to_string_lossy().into_owned())
                .collect();
        }
        Ok(args)
    }

    /// The `-h` summary, for beside a usage error. `styled` adds bold and underline for a
    /// terminal.
    pub fn summary(styled: bool) -> String {
        let help = Self::command().render_help();
        if styled {
            help.ansi().to_string()
        } else {
            help.to_string()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(line: &[&str]) -> Result<Args, clap::Error> {
        Args::of(line.iter().map(OsString::from).collect())
    }

    /// What clap says of a command line that it does not read.
    fn refused(line: &[&str]) -> String {
        match read(line) {
            Ok(args) => panic!("{line:?} is read: {args:?}"),
            Err(error) => error.to_string(),
        }
    }

    #[test]
    fn the_command_is_one_that_clap_can_build() {
        Args::command().debug_assert();
    }

    #[test]
    fn every_option_is_in_both_forms_of_the_help() {
        let mut command = Args::command();
        let long = command.render_long_help().to_string();
        let short = command.render_help().to_string();
        let options: Vec<String> = command
            .get_arguments()
            .filter_map(|option| option.get_long())
            .map(|name| format!("--{name}"))
            .collect();
        // the 22 of retrace, and clap's own for the help
        assert_eq!(options.len(), 24, "{options:?}");
        for option in options {
            assert!(long.contains(&option), "{option} missing from --help");
            assert!(short.contains(&option), "{option} missing from -h");
        }
        for topic in TOPICS {
            assert!(long.contains(topic), "topic {topic} missing from --help");
        }
        for heading in [
            "Commands:",
            "Arguments:",
            "Options:",
            "Output Options:",
            "Input Options:",
            "Window Options:",
            "Analysis Options:",
        ] {
            assert!(long.contains(heading), "{heading} missing from --help");
            assert!(short.contains(heading), "{heading} missing from -h");
        }
        assert!(long.contains("Examples:") && !short.contains("Examples:"));
        assert!(
            short.lines().count() < long.lines().count(),
            "-h is the shorter form"
        );
    }

    #[test]
    fn lines_fit_the_width_and_carry_no_styling_when_plain() {
        let mut command = Args::command();
        for text in [command.render_long_help().to_string(), Args::summary(false)] {
            for line in text.lines() {
                assert!(line.len() <= 100, "too wide: {line}");
            }
            assert!(!text.contains('\x1b'), "plain output has no escape codes");
        }
        assert!(Args::summary(true).contains("\x1b[1m\x1b[4mUsage:"));
    }

    #[test]
    fn an_option_takes_its_value_after_an_equals_sign_and_json_may_have_none() {
        let args = read(&["a.json", "--json"]).unwrap();
        assert_eq!(args.output.json, Some(vec![]), "all topics");
        let args = read(&["--json=overview, health,all", "a.json", "--out=dir"]).unwrap();
        assert_eq!(
            args.output.json,
            Some(vec![
                "overview".to_owned(),
                "health".to_owned(),
                "all".to_owned()
            ])
        );
        assert_eq!(args.input.as_deref(), Some("a.json"));
        assert_eq!(args.source.out, Some(PathBuf::from("dir")));
        assert_eq!(read(&["a.json"]).unwrap().output.json, None);

        // a value is not the next word: that is the input, or one input too many
        assert!(refused(&["--out", "dir"]).contains("equal sign is needed"));
        let args = read(&["--json", "overview"]).unwrap();
        assert_eq!(args.input.as_deref(), Some("overview"));
        for line in [
            &["a.json", "--out="][..],
            &["a.json", "--json="],
            &["a.json", "--json=overview,"],
            &["a.json", "--json=cp-rank", "--simulate="],
            &["a.json", "--threads="],
        ] {
            let error = refused(line);
            assert!(
                error.contains("a value is required") || error.contains("invalid value ''"),
                "{line:?}: {error}"
            );
        }
        assert!(refused(&["a.json", "--stats=yes"]).contains("unexpected value 'yes'"));
    }

    #[test]
    fn what_clap_refuses_it_says() {
        for (line, why) in [
            (&["a.json", "--stets"][..], "unexpected argument '--stets'"),
            (&["a.json", "-run=2"], "unexpected argument '-r'"),
            (&["a.json", "--threads=1", "--threads=2"], "multiple times"),
            (&["a.json", "--stats", "--stats"], "multiple times"),
            (&["a.json", "--json", "--json=overview"], "multiple times"),
            (&["a.json", "--last"], "cannot be used with"),
            (&["a.json", "--json", "--stats"], "cannot be used with"),
            (&["a.json", "--stats", "--summary"], "cannot be used with"),
            (
                &["a.json", "--summary", "--json=overview"],
                "cannot be used with",
            ),
            (&["a.json", "--json=nope"], "the topics are all, overview,"),
            (&["a.json", "--json", "--topk=0"], "invalid value '0'"),
            (&["a.json", "--threads=no"], "invalid value 'no'"),
            (&["a.json", "--max-input-bytes=-1"], "invalid value '-1'"),
            (
                &["a.json", "--json=cp-cascade", "--cascade-steps=1001"],
                "1001 is not in 1..=1000",
            ),
            (
                &["a.json", "--json=cp-cascade", "--cascade-steps=0"],
                "0 is not in 1..=1000",
            ),
            (
                &["a.json", "--json=cp-rank", "--simulate=x", "--scale=nan"],
                "finite factor between 0 and 1000",
            ),
            (
                &["a.json", "--json=cp-rank", "--simulate=x", "--scale=1000.5"],
                "finite factor between 0 and 1000",
            ),
            (
                &["a.json", "--json=cp-rank", "--simulate-config=typo"],
                "[possible values: free-admission]",
            ),
            (
                &[
                    "a.json",
                    "--json=cp-rank",
                    "--simulate=x",
                    "--simulate-config=free-admission",
                ],
                "cannot be used with",
            ),
            (&["ingest"], "<INPUT|--last>"),
            (&["ingest", "a.pb.zst", "--last"], "cannot be used with"),
            (
                &["ingest", "a.pb.zst", "b.pb.zst"],
                "unexpected argument 'b.pb.zst'",
            ),
            (
                &["ingest", "a.pb.zst", "--stats"],
                "unexpected argument '--stats'",
            ),
            (
                &["ingest", "a.pb.zst", "--no-cache"],
                "unexpected argument '--no-cache'",
            ),
        ] {
            let error = refused(line);
            assert!(error.contains(why), "{line:?}: {error}");
        }
        let args = read(&["a.json", "--json=cp-rank", "--simulate=x", "--scale=1000"]).unwrap();
        assert_eq!(args.analysis.scale, Some(1000.0));
    }

    #[test]
    fn ingest_and_ctl_are_subcommands_as_the_first_word_only() {
        let args = read(&["ingest", "--last", "--out=dir", "--phases"]).unwrap();
        let Some(Verb::Ingest(ingest)) = args.verb else {
            panic!("ingest is a subcommand: {args:?}");
        };
        assert!(ingest.last && ingest.phases && ingest.input.is_none());
        assert_eq!(ingest.out, Some(PathBuf::from("dir")));

        // What follows `ctl` is for a window, whatever it looks like: a `--` that comes first
        // is one of its words too, and makes a word of every option after it.
        for words in [
            &["--window=41", "type", "--enter", "--", "--help", "-V"][..],
            &["--", "type", "--verbose"],
            &["--", "--json", "windows"],
            &["--", "--"],
        ] {
            let args = read(&[&["ctl"][..], words].concat()).unwrap();
            let Some(Verb::Ctl { words: read_as }) = args.verb else {
                panic!("ctl is a subcommand: {args:?}");
            };
            assert_eq!(read_as, words);
        }
        for line in [&["ctl"][..], &["ctl", "--help"], &["ctl", "-h"]] {
            let args = read(line).unwrap();
            assert!(
                matches!(&args.verb, Some(Verb::Ctl { words }) if *words == line[1..]),
                "{args:?}"
            );
        }

        let args = read(&["--stats", "ingest", "ctl"]).unwrap();
        assert!(args.verb.is_none(), "{args:?}");
        assert_eq!(args.input.as_deref(), Some("ingest"));
        assert_eq!(args.extra, ["ctl"]);
    }

    /// Which build this is takes reading the whole program file, so nothing but `--version`
    /// works it out: clap is given no version, and the option is a flag like another.
    #[test]
    fn reading_a_command_line_does_not_work_out_which_build_this_is() {
        assert_eq!(Args::command().get_version(), None);
        assert_eq!(Args::command().get_long_version(), None);
        for line in [
            &["--version"][..],
            &["-V"],
            &["a.pb.zst", "--summary", "-V"],
        ] {
            assert!(read(line).unwrap().version, "{line:?}");
        }
        assert!(!read(&["a.pb.zst", "--summary"]).unwrap().version);
    }

    /// Inputs too many are read, however many, for `main` to say what is wrong with them.
    #[test]
    fn every_input_after_the_first_is_one_too_many() {
        let args = read(&["a", "b", "c"]).unwrap();
        assert_eq!(args.input.as_deref(), Some("a"));
        assert_eq!(args.extra, ["b", "c"]);
        assert!(read(&["a"]).unwrap().extra.is_empty());
    }

    /// A directory for `--out` is text that is not empty.
    #[cfg(unix)]
    #[test]
    fn a_directory_whose_name_is_not_text_is_refused() {
        use std::os::unix::ffi::OsStringExt as _;

        let not_text = |before: &str| {
            let mut word = before.as_bytes().to_vec();
            word.extend([b'c', b'a', b'f', 0xe9]);
            OsString::from_vec(word)
        };
        for line in [
            vec![OsString::from("a.pb.zst"), not_text("--out=")],
            vec![
                OsString::from("ingest"),
                "a.pb.zst".into(),
                not_text("--out="),
            ],
            vec![OsString::from("a.pb.zst"), "--out=".into()],
        ] {
            let said = Args::of(line.clone()).unwrap_err().to_string();
            assert!(said.contains("--out"), "{line:?}: {said}");
        }
        let args = read(&["a.pb.zst", "--out=dir"]).unwrap();
        assert_eq!(args.source.out, Some(PathBuf::from("dir")));
    }
}
