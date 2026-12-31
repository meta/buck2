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
use retrace::cli::Verb;
use retrace::config;
use retrace::conversion;
use retrace::export;
use retrace::loading;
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

/// A usage error: the `-h` summary on stderr, exit 2.
fn usage_error() -> ! {
    use std::io::IsTerminal;
    let styled = std::io::stderr().is_terminal() && std::env::var_os("NO_COLOR").is_none();
    eprint!("{}", retrace::cli::Args::summary(styled));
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
    if let Err(e) = retrace::gui::run_request(None, None, &parse::LoadOpts::default(), None, false)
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
/// on stdout. An explicit `retrace ingest` exports where it is invoked, and always
/// converts. Opening an event log goes through `loading::load`, which
/// reuses a completed conversion.
fn ingest_main(args: &retrace::cli::Ingest) -> ! {
    let source = match args.input.as_deref() {
        None => retrace::ingest::Source::Last,
        Some("") => refuse("input must not be empty; use --last to open the latest command"),
        Some(arg) => retrace::ingest::classify_source(arg).unwrap_or_else(|| {
            refuse(&format!(
                "{arg}: not an event log (known extensions: .pb.zst, .pb.gz, .pb, \
                 .proto, .json-lines[.zst|.gz]) or a Command ID"
            ))
        }),
    };
    let out_dir = args.out.as_deref().unwrap_or(std::path::Path::new("."));
    // a command line names the checkout by being run inside it, so the
    // working directory is the right place to start looking for its logs
    let from = std::env::current_dir().unwrap_or_else(|e| refuse(&format!("{e}")));
    let out = match retrace::ingest::run(&source, out_dir, &from, args.phases) {
        Ok(out) => out,
        Err(e) => refuse(&format!("{e:#}")),
    };
    for w in &out.warnings {
        eprintln!("warning: {w}");
    }
    for line in &out.status_lines {
        println!("{line}");
    }
    std::process::exit(0);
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

fn main() {
    let retrace::cli::Args {
        verb,
        input,
        extra,
        version,
        output,
        source,
        window,
        analysis,
    } = retrace::cli::Args::of_this_process();
    // `retrace ctl` reads its own words: what follows it is for a window, whatever it looks like.
    if let Some(Verb::Ctl { words }) = &verb {
        ctl_main(words);
    }
    if version {
        println!("retrace {}", retrace::build_id::identify());
        std::process::exit(0);
    }
    // The binary is the only caller: tests and the snapshot suite read
    // the built-in palette, so a developer's config file cannot move a
    // baseline render.
    for w in config::install_from_disk() {
        eprintln!("retrace: {w}");
    }

    // the ingest verb owns its own small argument world
    if let Some(Verb::Ingest(ingest)) = &verb {
        ingest_main(ingest);
    }
    let control = window.control;
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        if control {
            refuse(&format!("--control: {}", retrace::drive::UNAVAILABLE));
        }
    }
    if !extra.is_empty() {
        refuse("expected one input");
    }
    let given = std::env::args_os().len() - 1;
    let path = match input {
        Some(p) if p.is_empty() => {
            refuse("input must not be empty; use --last to open the latest command")
        }
        Some(p) => p,
        None if source.last => String::new(),
        None if given == 0 && can_open_window() => open_empty_window(),
        // A window for a program to drive opens wherever it is asked for: what starts it is a
        // program as a rule, at no terminal.
        None if control && given == 1 => {
            retrace::drive::ask_for_control();
            open_empty_window()
        }
        None => usage_error(),
    };
    // A positional that names a log (or a build id, or --last) gets
    // converted first, unless its conversion is found; the build then
    // flows through the normal pipeline.  Status goes to stderr so
    // --json stdout stays machine-readable.
    let ingest_source = if path.is_empty() {
        Some(retrace::ingest::Source::Last)
    } else {
        retrace::ingest::classify_source(&path)
    };
    // What names no log is a build that is converted already: a conversion file, by its
    // name. Nothing else is opened.
    if ingest_source.is_none() && !conversion::is_named(std::path::Path::new(&path)) {
        refuse(&loading::not_opened(&path));
    }
    if ingest_source.is_none() && (source.phases || source.out.is_some()) {
        refuse("--out and --phases apply to event logs / Command IDs, not a conversion");
    }
    let mut opts = parse::LoadOpts::default();
    if let Some(bytes) = source.max_input_bytes {
        opts.max_input_bytes = bytes;
    }
    if let Some(threads) = source.threads {
        opts.threads = threads;
    }
    // an empty "available" table would look like data, so the number of rows is not zero
    let topk = analysis.topk.map_or(export::DEFAULT_TOPK, |n| n.get());

    // no headless verb: open the window (the GUI parses on its own
    // worker thread so it opens instantly)
    let json_want = output.json;
    let headless = json_want.is_some() || output.stats || output.bench || output.summary;
    if output.bench && (json_want.is_some() || output.stats) {
        refuse("--bench adds timing to the summary; it cannot accompany --json or --stats");
    }
    if control && headless {
        refuse("--control is for the window; it cannot accompany --json, --stats or --summary");
    }
    if !headless
        && (source.repair_cycles
            || analysis.topk.is_some()
            || analysis.target.is_some()
            || analysis.simulate.is_some()
            || analysis.scale.is_some()
            || analysis.simulate_config.is_some()
            || analysis.cascade_steps.is_some()
            || output.compact
            || analysis.action.is_some())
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
    if output.compact && json_want.is_none() {
        refuse("--compact requires --json");
    }
    if analysis.scale.is_some() && analysis.simulate.is_none() {
        refuse("--scale requires --simulate");
    }
    if (analysis.simulate.is_some() || analysis.simulate_config.is_some())
        && !topic_requested("cp-rank")
    {
        refuse("simulation options require --json=cp-rank (or all)");
    }
    if analysis.target.is_some() && !topic_requested("blast") {
        refuse("--target requires --json=blast (or all)");
    }
    if analysis.action.is_some() && !topic_requested("action-detail") {
        refuse("--action requires --json=action-detail (or all)");
    }
    if analysis.cascade_steps.is_some() && !topic_requested("cp-cascade") {
        refuse("--cascade-steps requires --json=cp-cascade (or all)");
    }
    if source.no_cache {
        if ingest_source.is_none() {
            refuse(
                "--no-cache applies to event logs and Command IDs; a conversion is read as it is",
            );
        }
        if !headless {
            refuse(
                "--no-cache needs --json, --stats or --summary; the window opens converted files",
            );
        }
        if source.out.is_some() {
            refuse("--no-cache writes no files, so --out has nothing to name; choose one of them");
        }
        if analysis
            .action
            .as_deref()
            .is_some_and(|action| action.starts_with("action:"))
        {
            refuse(
                "--no-cache finds an action by its exact name (--action=<name>); action:N is a row number in a converted trace",
            );
        }
    }
    let no_extras = json_want.as_ref().is_some_and(|w| {
        !w.is_empty()
            && w.iter()
                .all(|t| matches!(t.as_str(), "command-profile" | "action-detail"))
    });
    if !headless {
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
        if let Err(e) =
            retrace::gui::run_request(Some(request), source.run, &opts, source.out, source.phases)
        {
            refuse(&format!("{e:#}"));
        }
        return;
    }

    // Headless output remains synchronous. The GUI sends the unresolved
    // request to its cancellable loader before doing any conversion or I/O.
    let cache = source.out.unwrap_or_else(retrace::ingest::default_out_dir);
    // a command line names the checkout by being run inside it, so the
    // working directory is the right place to start looking for its logs
    let from = match &ingest_source {
        Some(_) => std::env::current_dir().unwrap_or_else(|e| refuse(&format!("{e}"))),
        None => std::path::PathBuf::new(),
    };
    if source.no_cache {
        eprintln!(
            "retrace: reading the event log in one pass (--no-cache): nothing is written, and nothing is kept for the next time"
        );
    }
    let request = loading::Request {
        input: match &ingest_source {
            Some(log) if source.no_cache => loading::Input::LogInOnePass {
                source: log,
                from: &from,
                phases: source.phases,
                keep: analysis.action.as_deref(),
            },
            Some(log) => loading::Input::Log {
                source: log,
                from: &from,
                cache: &cache,
                phases: source.phases,
                cache_limit: config::cache_limit(),
                fetch: retrace::ingest::Fetch::Allowed,
            },
            None => loading::Input::Trace(&path),
        },
        graph: if no_extras {
            loading::GraphFrom::Nowhere
        } else {
            loading::GraphFrom::Beside
        },
        extras: (json_want.is_some() && !no_extras) || output.stats,
        run: source.run.as_deref(),
        repair_cycles: source.repair_cycles,
        limits: &opts,
        cancel: None,
        found: None,
    };
    // Status goes to stderr so that stdout stays what was asked for.
    let loaded = loading::load(&request, &mut |note| match note {
        loading::Note::Status(line) => eprintln!("{line}"),
        loading::Note::Warning(warning) => eprintln!("warning: {warning}"),
    });
    // `loaded` also holds the command in the local cache until this process is done with it.
    let loaded = match loaded {
        Ok(loaded) => loaded,
        Err(refusal) => refuse(&refusal.to_string()),
    };
    let (tr, x) = (&loaded.trace, &loaded.extras);
    let g = loaded.graph.as_ref();
    let run_id = loaded.run.as_deref();

    if let Some(want) = json_want {
        let f = match analyses::Facts::for_run(tr, x, run_id) {
            Ok(f) => f,
            Err(e) => refuse(&format!("{e:#}")),
        };
        let ta = export::TopicArgs {
            cascade_steps: analysis
                .cascade_steps
                .unwrap_or(retrace::sim::DEFAULT_CASCADE_STEPS),
            target: analysis.target.as_deref(),
            action: analysis.action.as_deref(),
            cprank: export::CpRankOpts {
                simulate: analysis.simulate,
                scale: analysis.scale,
                config: analysis.simulate_config,
            },
        };
        let v = export::export(tr, &f, g, run_id, &want, topk, &ta);
        println!(
            "{}",
            if output.compact {
                serde_json::to_string(&v).expect("a serde_json::Value always serializes")
            } else {
                serde_json::to_string_pretty(&v).expect("a serde_json::Value always serializes")
            }
        );
        return;
    }

    if output.stats {
        let f = match analyses::Facts::for_run(tr, x, run_id) {
            Ok(f) => f,
            Err(e) => refuse(&format!("{e:#}")),
        };
        print!("{}", export::stats_text(tr, &f, g, run_id));
        return;
    }

    // Load summary; the GUI lands with its diffs.
    let selected = tr.selected_summary(run_id);
    println!(
        "{}: {} actions ({} cache hits, {} failed) | span {:.1}s | {} lanes{}",
        tr.path,
        retrace::humanize::count(selected.actions as u64),
        retrace::humanize::count(selected.cache_hits as u64),
        retrace::humanize::count(selected.failed as u64),
        selected.span_us as f64 / 1e6,
        selected.at_once,
        match run_id {
            Some(r) => format!(" | run {r}"),
            None => String::new(),
        }
    );
    let run = tr.run_named(run_id);
    let tests = run
        .and_then(|run| analyses::tests_overview(run.tests.as_ref(), run.clock(tr.t0_abs), None));
    if let Some(tests) = tests {
        println!(
            "{}: {}{}",
            tr.path,
            tests.ran,
            match tests.window {
                Some((window, us)) => format!(" | {window} {:.1}s", us as f64 / 1e6),
                None => String::new(),
            }
        );
    }
    let held = run.and_then(|run| analyses::guard_overview(run.guard.as_ref()));
    if let Some(held) = &held
        && let Some(did) = &held.did
    {
        println!(
            "{}: {did} | held {:.1}s | {:.1}s of running discarded",
            tr.path,
            held.held_us as f64 / 1e6,
            held.discarded_us as f64 / 1e6
        );
    }
    for w in &tr.health.warnings {
        println!("warning: {w}");
    }
    if let Some(g) = g {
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
        match retrace::dag::build_full(tr, g, run_id) {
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
    if output.bench {
        bench(tr);
    }
}
