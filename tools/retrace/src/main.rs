/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! CLI entry. Exit codes (docs/contract.md): 0 = a result was emitted;
//! 2 = refusal or usage error, with the reason on stderr. A failed
//! BUILD in the trace is data, not a tool failure.

use retrace::analyses;
use retrace::config;
use retrace::export;
use retrace::graph;
use retrace::parse;
use retrace::types::F_NOT_RECIPE;
use retrace::types::Trace;

fn stdout_write(args: std::fmt::Arguments<'_>, newline: bool) {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    let result = out.write_fmt(args).and_then(|()| {
        if newline {
            out.write_all(b"\n")
        } else {
            Ok(())
        }
    });
    if let Err(error) = result {
        if error.kind() == std::io::ErrorKind::BrokenPipe {
            std::process::exit(0);
        }
        refuse(&format!("write stdout: {error}"));
    }
}

macro_rules! println { ($($arg:tt)*) => { stdout_write(format_args!($($arg)*), true) }; }
macro_rules! print { ($($arg:tt)*) => { stdout_write(format_args!($($arg)*), false) }; }

/// Prints the help: the `--help` form when `long`, the `-h` summary otherwise. It goes to stdout
/// when asked for, and to stderr alongside a usage error.
fn print_help(long: bool, to_stdout: bool) {
    use std::io::IsTerminal;
    let terminal = if to_stdout {
        std::io::stdout().is_terminal()
    } else {
        std::io::stderr().is_terminal()
    };
    let text = retrace::help::render(long, terminal && std::env::var_os("NO_COLOR").is_none());
    if to_stdout {
        print!("{text}");
    } else {
        eprint!("{text}");
    }
}

/// A usage error: the `-h` summary on stderr, exit 2.
fn usage_error() -> ! {
    print_help(false, false);
    std::process::exit(2);
}

/// Whether a bare `retrace` opens the window instead of printing usage: someone is at a terminal,
/// with a display to put the window on. Scripts and pipes still get the usage error.
fn can_open_window() -> bool {
    use std::io::IsTerminal;
    let at_terminal = std::io::stdout().is_terminal() && std::io::stderr().is_terminal();
    let has_display = if cfg!(target_os = "macos") {
        // a window opened from an SSH session would appear on the remote screen, if anywhere
        std::env::var_os("SSH_CONNECTION").is_none()
    } else if cfg!(windows) {
        true
    } else {
        std::env::var_os("DISPLAY").is_some() || std::env::var_os("WAYLAND_DISPLAY").is_some()
    };
    at_terminal && has_display
}

/// A bare `retrace` at a terminal: the window, offering the checkout's recent commands.
fn open_empty_window() -> ! {
    if let Err(e) =
        retrace::gui::run_request(None, None, &parse::LoadOpts::default(), None, None, false)
    {
        eprintln!("retrace: {e:#}");
        usage_error();
    }
    std::process::exit(0);
}

/// `retrace ctl …`: asks a window that a program can drive for one thing, and prints what it
/// answers. It exits with 0 when that was done, with 1 when it was not, with 3 when it was done
/// and the window would not do something on the way because a program asked, and with 2 when
/// the command line was not understood.
///
/// What was not done is said in one way, whoever found that it could not be: the window, or
/// this program before or after it asked. See [`ctl_print`].
fn ctl_main(args: &[String]) -> ! {
    use retrace::drive::Ctl;

    let ctl = retrace::drive::ctl_from_args(args).unwrap_or_else(|why| {
        eprintln!("retrace ctl: {why}\n{}", retrace::drive::CTL_USAGE);
        std::process::exit(2);
    });
    let code = match ctl {
        Ctl::Manual => {
            print!("{}", retrace::drive::MANUAL);
            0
        }
        Ctl::Windows => ctl_windows(),
        Ctl::Ask {
            window,
            json,
            request,
        } => ctl_ask(window, json, request),
        Ctl::Shot { window, json, file } => ctl_shot(window, json, &file),
    };
    std::process::exit(code);
}

/// Prints `reply` as `retrace ctl` prints an answer: as one line of JSON when that was asked
/// for, and else as `said`, the words for it.
fn ctl_print(json: bool, reply: &retrace::drive::Reply, said: &str) {
    if json {
        match serde_json::to_string(reply) {
            Ok(line) => println!("{line}"),
            Err(why) => refuse(&format!("the reply cannot be printed: {why}")),
        }
    } else {
        print!("{said}");
    }
}

/// Says that what was asked was not done, and `why`, as it is said when a window answers
/// so: a line that starts with `not done:`, or the JSON of such an answer. This is for what
/// `retrace ctl` finds itself: there is no window to ask, the window did not answer, or a
/// file cannot be written. Returns the exit code of what was not done.
fn ctl_not_done(json: bool, why: &str) -> i32 {
    let reply = retrace::drive::Reply::failed(why);
    // which request it was does not change how a failure is put into words
    let said = retrace::drive::rendered(&retrace::drive::Request::Hello, &reply);
    ctl_print(json, &reply, &said);
    1
}

/// Prints the windows that can be driven, each with the process to name it by.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn ctl_windows() -> i32 {
    use retrace::drive::socket;

    let found = socket::directory().and_then(|dir| Ok((socket::windows()?, dir)));
    match found {
        Ok((windows, dir)) => {
            // No window is listed, and that is the answer. Why none is found is said beside
            // it, for whoever reads along.
            if windows.is_empty() {
                eprintln!("{}", retrace::drive::no_window(&dir));
            }
            for window in windows {
                println!("{}", window.listed());
            }
            0
        }
        Err(why) => ctl_not_done(false, &format!("{why:#}")),
    }
}

/// Asks the window of process `window`, or the only one there is, for `request`.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn ctl_ask(window: Option<u32>, json: bool, request: retrace::drive::Request) -> i32 {
    use retrace::drive::Request;
    use retrace::drive::socket;

    // A file is named from where this program runs, and the window may run somewhere else.
    let request = match request {
        Request::Open { what } => Request::Open {
            what: match std::path::absolute(&what) {
                Ok(path) if path.exists() => path.to_string_lossy().into_owned(),
                _ => what,
            },
        },
        other => other,
    };
    let asked = socket::window(window)
        .and_then(|window| socket::ask(&window.path, &request, request.patience()));
    let reply = match asked {
        Ok(reply) => reply,
        Err(why) => return ctl_not_done(json, &format!("{why:#}")),
    };
    ctl_print(json, &reply, &retrace::drive::rendered(&request, &reply));
    match (reply.ok, reply.refused.is_empty()) {
        (false, _) => 1,
        (true, true) => 0,
        (true, false) => 3,
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn ctl_windows() -> i32 {
    ctl_not_done(false, retrace::drive::UNAVAILABLE)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn ctl_ask(_: Option<u32>, json: bool, _: retrace::drive::Request) -> i32 {
    ctl_not_done(json, retrace::drive::UNAVAILABLE)
}

/// Asks the window of process `window`, or the only one there is, for a picture of itself,
/// and writes it to `file`. The window hands the picture over and writes nothing: the file is
/// written here, by the program that asked for it.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn ctl_shot(window: Option<u32>, json: bool, file: &std::path::Path) -> i32 {
    use retrace::drive::Reply;
    use retrace::drive::Request;
    use retrace::drive::Shot;
    use retrace::drive::socket;

    let request = Request::Shot;
    let asked = socket::window(window)
        .and_then(|window| socket::ask(&window.path, &request, request.patience()));
    let reply = match asked {
        Ok(reply) => reply,
        Err(why) => return ctl_not_done(json, &format!("{why:#}")),
    };
    // What the window answered is printed as for any other request. All but the picture:
    // that is for the file.
    if !reply.ok {
        ctl_print(json, &reply, &retrace::drive::rendered(&request, &reply));
        return 1;
    }
    let Some(shot) = Shot::of(&reply) else {
        return ctl_not_done(json, "the window's answer had no picture in it");
    };
    if let Err(why) = retrace::picture::put_in(file, &shot.png) {
        let why = format!("the picture was not written to {}: {why}", file.display());
        return ctl_not_done(json, &why);
    }
    let refused = reply
        .refused
        .iter()
        .map(|refused| format!("refused: {refused}"));
    let said: String = std::iter::once(shot.said(file))
        .chain(refused)
        .map(|line| line + "\n")
        .collect();
    let written = Reply {
        result: serde_json::json!({
            "file": file.display().to_string(),
            "width": shot.width,
            "height": shot.height,
        }),
        ..reply
    };
    ctl_print(json, &written, &said);
    if written.refused.is_empty() { 0 } else { 3 }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn ctl_shot(_: Option<u32>, json: bool, _: &std::path::Path) -> i32 {
    ctl_not_done(json, retrace::drive::UNAVAILABLE)
}

/// `retrace ingest …`: headless export, converter-style status lines
/// on stdout.
fn ingest_main(args: &[String]) -> ! {
    let positional = validate_args(args, retrace::help::INGEST_FLAGS);
    let source = if args.iter().any(|a| a == "--last") {
        retrace::ingest::Source::Last
    } else {
        match positional {
            Some(arg) => retrace::ingest::classify_source(arg).unwrap_or_else(|| {
                refuse(&format!(
                    "{arg}: not an event log (known extensions: .pb.zst, .pb.gz, .pb, \
                     .proto, .json-lines[.zst|.gz]) or a Command ID"
                ))
            }),
            None => refuse("ingest wants an event-log path, a Command ID, or --last"),
        }
    };
    let out = run_ingest(&source, args, std::path::Path::new("."), false);
    for line in &out.status_lines {
        println!("{line}");
    }
    std::process::exit(0);
}

/// Shared ingest driver: resolves `--out=`/`--phases`, refuses on
/// error, and reports warnings on stderr.  `default_out` is the verb's
/// own: an explicit `retrace ingest` exports where it is invoked, the
/// viewer auto-route does not (see `ingest::default_out_dir`).
/// Only the viewer auto-route reuses completed conversions.
fn run_ingest(
    source: &retrace::ingest::Source,
    args: &[String],
    default_out: &std::path::Path,
    reuse: bool,
) -> retrace::ingest::IngestOutput {
    let out_dir = args
        .iter()
        .find_map(|a| a.strip_prefix("--out="))
        .map_or_else(|| default_out.to_owned(), std::path::PathBuf::from);
    let phases = args.iter().any(|a| a == "--phases");
    // a command line names the checkout by being run inside it, so the
    // working directory is the right place to start looking for its logs
    let from = std::env::current_dir().unwrap_or_else(|e| refuse(&format!("{e}")));
    let ingest = if reuse {
        retrace::ingest::run_cached
    } else {
        retrace::ingest::run
    };
    let out = match ingest(source, &out_dir, &from, phases) {
        Ok(out) => out,
        Err(e) => refuse(&format!("{e:#}")),
    };
    for w in &out.warnings {
        eprintln!("warning: {w}");
    }
    out
}

fn refuse(msg: &str) -> ! {
    eprintln!("retrace: {msg}");
    std::process::exit(2);
}

fn bench(tr: &Trace) {
    println!(
        "parse {} ms | index {} ms | {} acts | {} lanes | span {:.1}s",
        tr.parse_ms,
        tr.index_ms,
        tr.acts
            .iter()
            .filter(|a| a.flags & F_NOT_RECIPE == 0)
            .count(),
        tr.lanes.len(),
        tr.span as f64 / 1e6
    );
    let width = 1600.0f32;
    for (label, upp, rows) in [
        (
            "fit-all-lanes",
            tr.span as f64 / width as f64,
            tr.lanes.len(),
        ),
        ("zoom-100x", tr.span as f64 / width as f64 / 100.0, 90),
        ("zoom-10000x", tr.span as f64 / width as f64 / 10000.0, 90),
    ] {
        let t = std::time::Instant::now();
        let mut n = (0, 0);
        let reps = 20;
        for _ in 0..reps {
            n = parse::cull(
                tr,
                tr.span as f64 * 0.3,
                upp,
                0,
                rows,
                width,
                |_, _, _, _| {},
            );
        }
        println!(
            "{label:14} rows={rows:6} painted={:7} merged={:8} cull_ms={:.2}",
            n.0,
            n.1,
            t.elapsed().as_secs_f64() * 1000.0 / reps as f64
        );
    }
}

/// Refuses the first argument that looks like an option and is not in
/// `known`.  Every entry path validates through here, so a verb that
/// owns its own flag world cannot forget to.
fn refuse_unknown_flags(args: &[String], known: &[impl AsRef<str>]) {
    let Some(bad) = args.iter().find(|a| {
        a.starts_with('-')
            && !known
                .iter()
                .map(AsRef::as_ref)
                .any(|k| match k.strip_suffix('=') {
                    Some(_) => a.starts_with(k),
                    None => a.as_str() == k,
                })
    }) else {
        return;
    };
    refuse(&format!("unknown option {bad} (see 'retrace --help')"));
}

/// Resolve syntax before opening a source or creating any artifacts.
fn validate_args<'a>(args: &'a [String], known: &[impl AsRef<str>]) -> Option<&'a String> {
    refuse_unknown_flags(args, known);
    let mut keys = std::collections::HashSet::new();
    let mut positional = None;
    for arg in args {
        if arg.starts_with('-') {
            let key = arg.split('=').next().unwrap_or(arg);
            if !keys.insert(key) {
                refuse(&format!("duplicate option {key}"));
            }
            if arg.ends_with('=') {
                refuse(&format!("{key} requires a non-empty value"));
            }
        } else if positional.replace(arg).is_some() {
            refuse("expected one input; name a graph with --graph=PATH");
        }
    }
    if positional.is_some_and(|p| p.is_empty()) {
        refuse("input must not be empty; use --last to open the latest command");
    }
    if positional.is_some() && keys.contains("--last") {
        refuse("choose either --last or an input path / Command ID, not both");
    }
    positional
}

fn main() {
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|arg| {
            arg.into_string()
                .unwrap_or_else(|_| refuse("arguments must be valid UTF-8"))
        })
        .collect();
    // `retrace ctl` reads its own words: what follows it is for a window, whatever it looks like.
    if args.first().map(String::as_str) == Some("ctl") {
        ctl_main(&args[1..]);
    }
    if args.iter().any(|a| a == "--help") {
        print_help(true, true);
        std::process::exit(0);
    }
    if args.iter().any(|a| a == "-h") {
        print_help(false, true);
        std::process::exit(0);
    }
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("retrace {}", retrace::build_id::identify());
        std::process::exit(0);
    }
    // The binary is the only caller: tests and the snapshot suite read
    // the built-in palette, so a developer's config file cannot move a
    // baseline render.
    for w in config::install_from_disk() {
        eprintln!("retrace: {w}");
    }

    // options may appear in any position
    // the ingest verb owns its own small argument world
    if args.first().map(String::as_str) == Some("ingest") {
        ingest_main(&args[1..]);
    }
    let control = args.iter().any(|a| a == "--control");
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        if control {
            refuse(&format!("--control: {}", retrace::drive::UNAVAILABLE));
        }
    }
    let path = match validate_args(&args, &retrace::help::known_flags()) {
        Some(p) => p.clone(),
        None if args.iter().any(|a| a == "--last") => String::new(),
        None if args.is_empty() && can_open_window() => open_empty_window(),
        // A window for a program to drive opens wherever it is asked for: what starts it is a
        // program as a rule, at no terminal.
        None if control && args.len() == 1 => {
            retrace::drive::ask_for_control();
            open_empty_window()
        }
        None => usage_error(),
    };
    // A positional that names a log (or a build id, or --last) gets
    // ingested first; the produced trace then flows through the
    // normal pipeline.  Status goes to stderr so --json stdout stays
    // machine-readable.
    let ingest_source = if path.is_empty() {
        Some(retrace::ingest::Source::Last)
    } else {
        retrace::ingest::classify_source(&path)
    };
    if ingest_source.is_none()
        && args
            .iter()
            .any(|a| a == "--phases" || a.starts_with("--out="))
    {
        refuse("--out and --phases apply to event logs / Command IDs, not trace JSON");
    }
    let mut opts = parse::LoadOpts::default();
    if let Some(v) = args
        .iter()
        .find_map(|a| a.strip_prefix("--max-input-bytes="))
    {
        opts.max_input_bytes = v
            .parse()
            .unwrap_or_else(|_| refuse("--max-input-bytes wants an integer byte count"));
    }
    if let Some(v) = args.iter().find_map(|a| a.strip_prefix("--threads=")) {
        opts.threads = v
            .parse()
            .unwrap_or_else(|_| refuse("--threads wants an integer"));
    }
    let topk: usize = args
        .iter()
        .find_map(|a| a.strip_prefix("--topk="))
        .map(|v| {
            let n: usize = v
                .parse()
                .unwrap_or_else(|_| refuse("--topk wants a positive integer"));
            if n == 0 {
                // an empty "available" table would look like data
                refuse("--topk wants a positive integer");
            }
            n
        })
        .unwrap_or(export::DEFAULT_TOPK);

    // validate --json topics BEFORE the (possibly long) parse
    let json_spec = args
        .iter()
        .find(|a| *a == "--json" || a.starts_with("--json="));
    let json_want: Option<Vec<String>> = json_spec.map(|spec| {
        spec.strip_prefix("--json=")
            .map(|v| v.split(',').map(|s| s.trim().to_owned()).collect())
            .unwrap_or_default()
    });
    if let Some(want) = &json_want {
        let unknown: Vec<&String> = want
            .iter()
            .filter(|w| *w != "all" && !export::TOPICS.contains(&w.as_str()))
            .collect();
        if !unknown.is_empty() {
            refuse(&format!(
                "unknown --json topic(s): {}\nknown: all, {}",
                unknown
                    .iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
                export::TOPICS.join(", ")
            ));
        }
    }

    // no headless verb: open the window (the GUI parses on its own
    // worker thread so it opens instantly)
    let headless = json_want.is_some()
        || args
            .iter()
            .any(|a| a == "--stats" || a == "--bench" || a == "--summary");
    let has = |key: &str| {
        args.iter()
            .any(|a| a == key || a.starts_with(&format!("{key}=")))
    };
    let value = |key: &str| args.iter().find_map(|a| a.strip_prefix(key));
    let output_modes = usize::from(json_want.is_some())
        + usize::from(has("--stats"))
        + usize::from(has("--summary"));
    if output_modes > 1 {
        refuse("choose one output mode: --json, --stats or --summary");
    }
    if has("--bench") && (json_want.is_some() || has("--stats")) {
        refuse("--bench adds timing to the summary; it cannot accompany --json or --stats");
    }
    if control && headless {
        refuse("--control is for the window; it cannot accompany --json, --stats or --summary");
    }
    if !headless
        && args.iter().any(|a| {
            [
                "--repair-cycles",
                "--topk",
                "--target",
                "--simulate",
                "--scale",
                "--simulate-config",
                "--cascade-steps",
                "--compact",
                "--action",
            ]
            .iter()
            .any(|k| a == k || a.starts_with(&format!("{k}=")))
        })
    {
        refuse(
            "analysis options (including --repair-cycles) require --json, --stats or --summary; they do not alter the window",
        );
    }
    let topic_requested = |topic: &str| {
        json_want
            .as_ref()
            .is_some_and(|w| w.is_empty() || w.iter().any(|s| s == "all" || s == topic))
    };
    if has("--compact") && json_want.is_none() {
        refuse("--compact requires --json");
    }
    if has("--scale") && !has("--simulate") {
        refuse("--scale requires --simulate");
    }
    if (has("--simulate") || has("--simulate-config")) && !topic_requested("cp-rank") {
        refuse("simulation options require --json=cp-rank (or all)");
    }
    if has("--simulate") && has("--simulate-config") {
        refuse("choose one of --simulate and --simulate-config");
    }
    if value("--simulate-config=").is_some_and(|v| v != "free-admission") {
        refuse("unknown simulation configuration; expected free-admission");
    }
    if let Some(v) = value("--scale=") {
        let f = v
            .parse::<f64>()
            .unwrap_or_else(|_| refuse("--scale wants a number"));
        if !f.is_finite() || !(0.0..=1000.0).contains(&f) {
            refuse("--scale wants a finite factor between 0 and 1000");
        }
    }
    if has("--target") && !topic_requested("blast") {
        refuse("--target requires --json=blast (or all)");
    }
    if has("--action") && !topic_requested("action-detail") {
        refuse("--action requires --json=action-detail (or all)");
    }
    if has("--cascade-steps") && !topic_requested("cp-cascade") {
        refuse("--cascade-steps requires --json=cp-cascade (or all)");
    }
    let cascade_steps: usize = value("--cascade-steps=")
        .map(|v| {
            v.parse::<usize>()
                .ok()
                .filter(|n| (1..=retrace::sim::MAX_CASCADE_STEPS).contains(n))
                .unwrap_or_else(|| {
                    refuse(&format!(
                        "--cascade-steps wants an integer from 1 to {}",
                        retrace::sim::MAX_CASCADE_STEPS
                    ))
                })
        })
        .unwrap_or(retrace::sim::MAX_CASCADE_STEPS);
    let no_extras = json_want.as_ref().is_some_and(|w| {
        !w.is_empty()
            && w.iter()
                .all(|t| matches!(t.as_str(), "command-profile" | "action-detail"))
    });
    if !headless {
        let run_sel = args
            .iter()
            .find_map(|a| a.strip_prefix("--run=").map(|s| s.to_owned()));
        let graph_path = args
            .iter()
            .find_map(|a| a.strip_prefix("--graph=").map(str::to_owned));
        let ingest_out = value("--out=").map(std::path::PathBuf::from);
        let request = match ingest_source {
            Some(source) => retrace::gui::open::Request::Ingest(
                source,
                std::env::current_dir().unwrap_or_else(|e| refuse(&format!("{e}"))),
            ),
            None => retrace::gui::open::Request::Trace(path.into()),
        };
        if control {
            retrace::drive::ask_for_control();
        }
        if let Err(e) = retrace::gui::run_request(
            Some(request),
            run_sel,
            &opts,
            graph_path,
            ingest_out,
            has("--phases"),
        ) {
            refuse(&format!("{e:#}"));
        }
        return;
    }

    // Headless output remains synchronous. The GUI sends the unresolved
    // request to its cancellable loader before doing any conversion or I/O.
    // `_viewing` holds the command in the local cache until this process is done with it.
    let (path, _viewing) = match ingest_source {
        Some(source) => {
            let out = run_ingest(&source, &args, &retrace::ingest::default_out_dir(), true);
            for line in &out.status_lines {
                eprintln!("{line}");
            }
            if let Some(limit) = config::cache_limit()
                && let Some(removed) = retrace::ingest::store::keep_under(limit, &out.trace_path)
            {
                eprintln!(
                    "retrace: {}",
                    retrace::ingest::store::trimmed_note(removed, limit)
                );
            }
            // the conversion took the hold before it let go of its own lock
            (out.trace_path.to_string_lossy().into_owned(), out.viewing)
        }
        // a trace of the local cache that is opened by its path is held too
        None => {
            let viewing = retrace::ingest::store::Viewing::of_trace(std::path::Path::new(&path));
            (path, viewing)
        }
    };

    let explicit = args
        .iter()
        .find_map(|a| a.strip_prefix("--graph=").map(|s| s.to_owned()));
    let discovered = explicit.is_none();
    let gp = explicit.or_else(|| {
        (!no_extras)
            .then(|| graph::sibling_graph_path(&path))
            .flatten()
    });
    // The graph is read for the trace, and beside it where that is sooner. It is taken, and
    // says what it has to say, only once the trace and the run are settled.
    let run_sel = args.iter().find_map(|a| a.strip_prefix("--run="));
    let (settled, graph_read) = retrace::pair::read(
        &path,
        &opts,
        run_sel,
        gp.as_deref(),
        graph::GraphLoadOpts {
            max_input_bytes: opts.max_input_bytes,
            repair_cycles: args.iter().any(|a| a == "--repair-cycles"),
            ..Default::default()
        },
    );
    let (mut tr, run_id) = match settled {
        Ok(settled) => settled,
        // {:#} renders the whole context chain on one line
        Err(e) => refuse(&format!("{e:#}")),
    };

    let g = match graph_read.map(retrace::pair::GraphRead::into_graph) {
        // an AUTO-DISCOVERED sidecar must not take down analyses that
        // never asked for a graph; an explicitly named one is the
        // user's input and refuses loudly (docs/contract.md). The pair
        // check follows the same policy.
        Some(Ok(g)) => {
            let pairing = graph::check_trace_pair(&tr, run_id.as_deref(), &g.meta);
            match pairing {
                Ok(()) => Some(g),
                Err(e) if discovered => {
                    eprintln!("warning: ignoring the graph beside this trace: {e:#}");
                    tr.health.graph_warning =
                        Some(format!("auto-discovered graph rejected: {e:#}"));
                    None
                }
                Err(e) => refuse(&format!("{e:#}")),
            }
        }
        Some(Err(e)) if discovered => {
            eprintln!("warning: ignoring auto-discovered graph sidecar: {e:#}");
            tr.health.graph_warning = Some(format!("auto-discovered graph rejected: {e:#}"));
            None
        }
        Some(Err(e)) => refuse(&format!("{e:#}")),
        None => None,
    };

    if let Some(want) = json_want {
        let x = if no_extras {
            analyses::Extras::default()
        } else {
            analyses::load_extras(&tr)
        };
        if let Some(e) = &x.source_error {
            refuse(e);
        }
        let f = match analyses::Facts::for_run(&tr, &x, run_id.as_deref()) {
            Ok(f) => f,
            Err(e) => refuse(&format!("{e:#}")),
        };
        let cprank = export::CpRankOpts {
            simulate: args
                .iter()
                .find_map(|a| a.strip_prefix("--simulate=").map(|s| s.to_owned())),
            scale: args
                .iter()
                .find_map(|a| a.strip_prefix("--scale="))
                .map(|v| {
                    let f: f64 = v
                        .parse()
                        .unwrap_or_else(|_| refuse("--scale wants a number (e.g. 0.5)"));
                    // NaN/negative/huge factors are not what-ifs, they
                    // are garbage that would replay into garbage CPs
                    if !f.is_finite() || !(0.0..=1000.0).contains(&f) {
                        refuse("--scale wants a finite factor between 0 and 1000");
                    }
                    f
                }),
            config: args
                .iter()
                .find_map(|a| a.strip_prefix("--simulate-config=").map(|s| s.to_owned())),
        };
        let ta = export::TopicArgs {
            cascade_steps,
            target: args.iter().find_map(|a| a.strip_prefix("--target=")),
            action: args.iter().find_map(|a| a.strip_prefix("--action=")),
            cprank,
        };
        let v = export::export(&tr, &f, g.as_ref(), run_id.as_deref(), &want, topk, &ta);
        let pretty = !args.iter().any(|a| a == "--compact");
        println!(
            "{}",
            if pretty {
                serde_json::to_string_pretty(&v).expect("a serde_json::Value always serializes")
            } else {
                serde_json::to_string(&v).expect("a serde_json::Value always serializes")
            }
        );
        return;
    }

    if args.iter().any(|a| a == "--stats") {
        let x = analyses::load_extras(&tr);
        if let Some(e) = &x.source_error {
            refuse(e);
        }
        let f = match analyses::Facts::for_run(&tr, &x, run_id.as_deref()) {
            Ok(f) => f,
            Err(e) => refuse(&format!("{e:#}")),
        };
        print!(
            "{}",
            export::stats_text(&tr, &f, g.as_ref(), run_id.as_deref())
        );
        return;
    }

    // Load summary; the GUI lands with its diffs.
    let selected = tr.selected_summary(run_id.as_deref());
    println!(
        "{}: {} actions ({} cache hits, {} failed) | span {:.1}s | {} lanes{}",
        tr.path,
        retrace::humanize::count(selected.actions as u64),
        retrace::humanize::count(selected.cache_hits as u64),
        retrace::humanize::count(selected.failed as u64),
        selected.span_us as f64 / 1e6,
        selected.lanes,
        match &run_id {
            Some(r) => format!(" | run {r}"),
            None => String::new(),
        }
    );
    for w in &tr.health.warnings {
        println!("warning: {w}");
    }
    if let Some(g) = &g {
        println!(
            "{}: {} nodes ({} joins) | {} edges | load {:.2}s{}{}{}{}{}",
            g.path,
            retrace::humanize::count(g.n_rows as u64),
            retrace::humanize::count(g.is_join.iter().filter(|&&b| b).count() as u64),
            retrace::humanize::count(g.n_edges as u64),
            g.load_ms as f64 / 1e3,
            // the header's own accounting, reconciled against what loaded
            match g.meta.coverage.as_ref().and_then(|c| c.nodes.zip(c.edges)) {
                Some((n, e)) => format!(
                    " | declared {} nodes / {} edges{}",
                    retrace::humanize::count(n.max(0) as u64),
                    retrace::humanize::count(e.max(0) as u64),
                    if n != g.n_rows as i64 || e != g.n_edges as i64 {
                        " — PARTIAL"
                    } else {
                        ""
                    }
                ),
                None => String::new(),
            },
            if g.dropped_lines > g.dropped_interior {
                format!(" | {} torn line(s)", g.dropped_lines - g.dropped_interior)
            } else {
                String::new()
            },
            if g.dropped_interior > 0 {
                format!(
                    " | {} malformed line(s) inside the file",
                    g.dropped_interior
                )
            } else {
                String::new()
            },
            if g.undefined_joins + g.undefined_deps > 0 {
                format!(
                    " | {} undefined ref(s) — PARTIAL",
                    g.undefined_joins + g.undefined_deps
                )
            } else {
                String::new()
            },
            if g.targets_in_cycles > 0 {
                format!(
                    " | {} target(s) on a cycle — REPAIRED, not a bound",
                    g.targets_in_cycles
                )
            } else {
                String::new()
            },
        );
        let t = std::time::Instant::now();
        match retrace::dag::build_full(&tr, g, run_id.as_deref()) {
            Some((b, st)) => {
                println!(
                    "stitch {:.2}s | {} nodes | {} edges | T1 {:.1}s | CP {:.6}s | \
                     matched (defined rows) {}/{}{}{}{}",
                    t.elapsed().as_secs_f64(),
                    retrace::humanize::count(b.dag.weight_us.len() as u64),
                    retrace::humanize::count(b.dag.preds.len() as u64),
                    b.dag.t1 as f64 / 1e6,
                    b.dag.cp as f64 / 1e6,
                    retrace::humanize::count(st.n_matched as u64),
                    retrace::humanize::count(st.n_events as u64),
                    if st.n_unattributed > 0 {
                        format!(
                            " | {} event(s) dropped: no run id among several runs",
                            st.n_unattributed
                        )
                    } else {
                        String::new()
                    },
                    if st.n_cycle_edges > 0 {
                        format!(
                            " | {} cycle edge(s) dropped — REPAIRED, not a bound",
                            st.n_cycle_edges
                        )
                    } else {
                        String::new()
                    },
                    if st.n_named_only > 0 {
                        format!(" | {} named only (defining row missing)", st.n_named_only)
                    } else {
                        String::new()
                    },
                );
                let t2 = std::time::Instant::now();
                {
                    let c = retrace::dag::chain_from_bundle(&b, &st);
                    println!(
                        "chain  {:.2}s | CP {:.6}s over {} steps",
                        t2.elapsed().as_secs_f64(),
                        c.cp_us as f64 / 1e6,
                        c.entries.len()
                    );
                }
            }
            None => println!("stitch: nothing to stitch (no events for this run)"),
        }
    }
    if args.iter().any(|a| a == "--bench") {
        bench(&tr);
    }
}
