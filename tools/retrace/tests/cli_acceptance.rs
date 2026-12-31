/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! End-to-end acceptance over the built binary: the exit-code contract
//! (docs/contract.md) and the shape of the headless surfaces.

use std::process::Command;
use std::process::Output;

use retrace::testdata as fixture;

/// The binary under test; the buck test target passes it in
/// `RETRACE_BIN`.
fn bin() -> String {
    std::env::var("RETRACE_BIN")
        .ok()
        .or_else(|| option_env!("CARGO_BIN_EXE_retrace").map(str::to_owned))
        .expect("Buck supplies RETRACE_BIN; Cargo supplies CARGO_BIN_EXE_retrace")
}

#[test]
fn cli_syntax_is_validated_before_conversion() {
    for args in [vec![""], vec!["ingest", ""]] {
        let output = run(&args).exited(2);
        assert!(stderr(&output).contains("--last"), "{}", stderr(&output));
    }
    for args in [
        vec!["missing.pb.zst", "extra"],
        vec!["missing.pb.zst", "-run=2"],
        vec!["missing.pb.zst", "--last"],
        vec!["missing.pb.zst", "--threads=1", "--threads=2"],
        vec!["missing.pb.zst", "--threads=no"],
        vec!["missing.pb.zst", "--json=typo"],
        vec!["missing.pb.zst", "--json=cp-rank", "--simulate="],
        vec!["missing.pb.zst", "--json=cp-rank", "--simulate-config=typo"],
        vec!["missing.pb.zst", "--json=cp-rank", "--scale=0.5"],
        vec!["missing.pb.zst", "--repair-cycles"],
        vec!["ingest", "missing.pb.zst", "extra"],
    ] {
        let output = run(&args);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{args:?}: {}",
            stderr(&output)
        );
        assert!(
            !stderr(&output).contains("No such file"),
            "validation performed I/O: {args:?}"
        );
    }
    // inputs too many are told in retrace's own words, however many there are
    for args in [
        vec!["missing.pb.zst", "extra"],
        vec!["missing.pb.zst", "extra", "more"],
    ] {
        let output = run(&args).exited(2);
        assert!(
            stderr(&output).contains("expected one input"),
            "{args:?}: {}",
            stderr(&output)
        );
    }
    assert!(run(&["--help"]).status.success());
    assert!(run(&["-h"]).status.success());
    assert!(run(&["ingest", "--help"]).status.success());
}

/// A directory for `--out` whose name is not text is refused before the log is read: nothing
/// is converted, and nothing is written.
#[cfg(unix)]
#[test]
fn an_out_directory_that_is_not_text_is_refused_before_anything_is_written() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::ffi::OsStringExt as _;

    let dir = tempfile::tempdir().unwrap();
    let log = retrace::ingest::testlog::demo_log(dir.path(), Some(1), true, true);
    let mut out = b"--out=".to_vec();
    out.extend(dir.path().join("caf").as_os_str().as_bytes());
    out.push(0xe9);
    let out = OsString::from_vec(out);
    for line in [
        vec![
            log.clone().into_os_string(),
            out.clone(),
            "--summary".into(),
        ],
        vec!["ingest".into(), log.clone().into_os_string(), out.clone()],
    ] {
        let output = Command::new(bin())
            .args(&line)
            .env("XDG_CACHE_HOME", dir.path().join("cache"))
            .output()
            .expect("binary runs")
            .exited(2);
        assert!(stderr(&output).contains("--out"), "{}", stderr(&output));
    }
    let left: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(left, [log], "nothing but the log is there");
}

/// What follows `retrace ctl` is read as it was typed. After a `--` every word is a word, and
/// that holds for a `--` that comes first.
#[test]
fn ctl_reads_a_double_dash_that_comes_first_as_it_reads_one_that_comes_later() {
    for (line, why) in [
        (&["ctl", "--", "--"][..], "-- is not a command"),
        (
            &["ctl", "--", "--json", "windows"],
            "--json is not a command",
        ),
        (&["ctl", "--", "look", "--all"], "look takes no argument"),
    ] {
        let output = run(line).exited(2);
        assert!(
            stderr(&output).contains(why),
            "{line:?}: {}",
            stderr(&output)
        );
        assert!(stdout(&output).is_empty(), "{line:?}: {}", stdout(&output));
    }
}

#[test]
fn output_modes_refuse_conflicts_but_bench_can_extend_the_summary() {
    for (left, right, diagnostic) in [
        ("--json", "--stats", "cannot be used with"),
        ("--json=overview", "--summary", "cannot be used with"),
        ("--stats", "--summary", "cannot be used with"),
        ("--json", "--bench", "--bench adds timing"),
        ("--stats", "--bench", "--bench adds timing"),
    ] {
        for flags in [[left, right], [right, left]] {
            let output = run(&["missing.pb.zst", flags[0], flags[1]]);
            assert_eq!(
                output.status.code(),
                Some(2),
                "{flags:?}: {}",
                stderr(&output)
            );
            assert!(
                stderr(&output).contains(diagnostic),
                "{flags:?}: {}",
                stderr(&output)
            );
            assert!(output.stdout.is_empty(), "{flags:?}: {}", stdout(&output));
            assert!(
                !stderr(&output).contains("No such file"),
                "must refuse before input I/O"
            );
        }
    }
    let (trace, _kept) = smoke();
    for flags in [vec!["--bench"], vec!["--summary", "--bench"]] {
        let mut args = vec![trace.as_str()];
        args.extend(flags);
        let output = run(&args).exited(0);
        assert!(stdout(&output).contains("actions ("), "{}", stdout(&output));
        assert!(
            stdout(&output).contains("fit-all-lanes"),
            "{}",
            stdout(&output)
        );
    }
}

fn run(args: &[&str]) -> Output {
    Command::new(bin())
        .args(args)
        .output()
        .expect("binary runs")
}

fn run_env(args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut c = Command::new(bin());
    c.args(args);
    for (k, v) in env {
        c.env(k, v);
    }
    c.output().expect("binary runs")
}
fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

/// The conversion file, in `dir`, of the build whose trace JSON is at `trace` and whose graph
/// JSON, where it has one, is at `graph`. The program opens conversions; the builds of these
/// tests are written as the fixtures are, as JSON.
fn converted(dir: &std::path::Path, trace: &str, graph: Option<&str>) -> String {
    let name = std::path::Path::new(trace).with_extension("retrace");
    let to = dir.join(name.file_name().expect("the trace is a file"));
    retrace::ingest::testlog::conversion_of(trace.as_ref(), graph.map(AsRef::as_ref), None, &to)
        .display()
        .to_string()
}

/// The conversion file of the smoke fixture, with its graph, and the directory that keeps it.
fn smoke() -> (String, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let graph = fixture("smoke-graph.jsonl");
    let file = converted(dir.path(), &fixture("smoke-trace.json"), Some(&graph));
    (file, dir)
}

/// What a test asks of a run of the binary that has ended.
trait Ended {
    /// The run, held to its exit code: 0 says that what was asked for was printed, 2 that the
    /// run was refused (docs/contract.md).
    fn exited(self, code: i32) -> Self;

    /// The JSON that the run printed. The run is held to exit code 0: only then is there a
    /// result.
    fn json(&self) -> serde_json::Value;
}

impl Ended for Output {
    #[track_caller]
    fn exited(self, code: i32) -> Output {
        assert_eq!(self.status.code(), Some(code), "stderr: {}", stderr(&self));
        self
    }

    #[track_caller]
    fn json(&self) -> serde_json::Value {
        assert_eq!(self.status.code(), Some(0), "stderr: {}", stderr(self));
        match serde_json::from_slice(&self.stdout) {
            Ok(json) => json,
            Err(error) => panic!("stdout should be JSON ({error}): {}", stdout(self)),
        }
    }
}

/// The rows of a trace, as the text of a trace file.
fn trace_text(rows: &[serde_json::Value]) -> String {
    let lines: Vec<String> = rows.iter().map(|row| row.to_string()).collect();
    format!("[\n{}\n]\n", lines.join(",\n"))
}

/// The first line of `--summary` counts the most actions that were there at one time. It
/// is a figure of the build: a test that keeps an action out of the first lane puts the two
/// actions in two lanes, and one was there at a time.
#[test]
fn the_summary_line_counts_the_most_actions_at_one_time() {
    use serde_json::json;
    const S: i64 = 1_000_000;
    let dir = tempfile::tempdir().unwrap();
    let bar = |cat: &str, name: &str, s: i64, lasts: i64| json!({"ph":"X","cat":cat,"name":name,"ts":s * S,"dur":lasts * S,"args":{"run":"r"}});
    let rows = [
        json!({"ph":"M","cat":"run","name":"run_start","ts":S,"args":{"run":"r","v":1}}),
        bar("recipe", "first", 1, 10),
        bar("recipe", "second", 21, 10),
        bar("test", "a_test (test)", 6, 3),
        json!({"ph":"M","cat":"run","name":"run_end","ts":31 * S,"args":{"run":"r","v":1,"outcome":"success","exit":0}}),
    ];
    let trace = dir.path().join("at-once-trace.json");
    std::fs::write(&trace, trace_text(&rows)).unwrap();
    let conversion = converted(dir.path(), trace.to_str().unwrap(), None);
    let summary = stdout(&run(&[&conversion, "--summary"]).exited(0));
    assert!(
        summary.contains(": 2 actions (0 cache hits, 0 failed) | span 30.0s | 1 lanes | run r\n"),
        "{summary}"
    );
    // the timeline has the two in two lanes: the first lane is the test's while the first
    // action is there
    let overview = run(&[&conversion, "--json=overview", "--compact"]).json();
    assert_eq!(overview["trace"]["file_layout_lanes"], 2, "{overview}");
}

/// `--json=action-detail` says what it tells the start of a row from, as the window does:
/// the selected run where the trace has several, and the first bar where the trace does not
/// say when its command started.
#[test]
fn action_detail_says_what_it_tells_the_start_of_a_row_from() {
    use serde_json::json;
    const S: i64 = 1_000_000;
    let dir = tempfile::tempdir().unwrap();
    let start = |run: &str, s: i64| json!({"ph":"M","cat":"run","name":"run_start","ts":s * S,"args":{"run":run,"v":1}});
    let end = |run: &str, s: i64| json!({"ph":"M","cat":"run","name":"run_end","ts":s * S,"args":{"run":run,"v":1,"outcome":"success","exit":0}});
    let bar = |run: &str, name: &str, us: i64, lasts: i64| json!({"ph":"X","cat":"recipe","name":name,"ts":us,"dur":lasts,"args":{"run":run}});
    let started = |name: &str, rows: &[serde_json::Value], args: &[&str]| {
        let trace = dir.path().join(format!("{name}-trace.json"));
        std::fs::write(&trace, trace_text(rows)).unwrap();
        let conversion = converted(dir.path(), trace.to_str().unwrap(), None);
        let detail = run(&[
            &[conversion.as_str(), "--json=action-detail", "--compact"],
            args,
        ]
        .concat());
        let detail = detail.json();
        let rows = detail["action_detail"]["data"]["rows"].as_array().cloned();
        let rows = rows.unwrap_or_else(|| panic!("{detail}"));
        let row = rows.iter().find(|row| row["key"] == "Started");
        row.unwrap_or_else(|| panic!("{detail}"))["value"].clone()
    };
    // Two runs. The second starts at 110 s, and its action 6.8 s after that.
    let several = [
        start("a", 100),
        bar("a", "first of a", 101 * S, S),
        end("a", 104),
        start("b", 110),
        bar("b", "first of b", 116_800_000, 2 * S),
        end("b", 120),
    ];
    assert_eq!(
        started("several", &several, &["--run=b", "--action=first of b"]),
        "+6.80s from selected run origin"
    );
    assert_eq!(
        started("several", &several, &["--run=a", "--action=first of a"]),
        "+1.00s from selected run origin"
    );
    // One run with an end and no start: an action, and one 6.8 s after it.
    let no_start = [
        bar("a", "first of a", 100 * S, 5 * S),
        bar("a", "second of a", 106_800_000, 2 * S),
        end("a", 110),
    ];
    assert_eq!(
        started("no-start", &no_start, &["--action=second of a"]),
        "6.80s after the first bar"
    );
    assert_eq!(
        started("no-start", &no_start, &["--action=first of a"]),
        "at the start of the first bar"
    );
    // and one run that says its start, 2 s before its action
    let whole = [
        start("a", 98),
        bar("a", "first of a", 100 * S, 5 * S),
        end("a", 110),
    ];
    assert_eq!(
        started("whole", &whole, &["--action=first of a"]),
        "2.00s into the command"
    );
}

/// Run selection applies to the recorded command model, including a
/// measured zero, without reconstructing it from the selected actions.
#[test]
fn command_profile_json_exports_only_the_selected_runs_recorded_model() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("retrace-command-profile-cli.json");
    let mut body = String::from("[\n");
    for (run, wall) in [("first", 20), ("second", 0)] {
        for row in [
            serde_json::json!({"ph":"M","cat":"run","name":"run_start","ts":0,"args":{"run":run,"v":1}}),
            serde_json::json!({"ph":"X","cat":"recipe","name":run,"ts":0,"dur":10,"args":{"run":run}}),
            serde_json::json!({"ph":"M","cat":"command-profile","name":"command_profile","ts":0,
                "args":{"run":run,"profile":{"schema_version":1,"origin_us":0,"run":run,
                    "command_kind":"install","client_wall_us":wall,
                    "lifecycle":[{"kind":"command","start_offset_us":0,"duration_us":wall}]}}}),
            serde_json::json!({"ph":"M","cat":"run","name":"run_end","ts":20,"args":{"run":run,"v":1,"outcome":"success","exit":0}}),
        ] {
            if run == "second" && row["cat"] == "recipe" {
                continue; // Metadata-only run selection must not need an action.
            }
            body.push_str(&serde_json::to_string(&row).unwrap());
            body.push_str(",\n");
        }
    }
    body.push_str("]\n");
    std::fs::write(&path, body).unwrap();
    let conversion = converted(dir.path(), path.to_str().unwrap(), None);
    let output = run(&[
        &conversion,
        "--run=second",
        "--json=command-profile",
        "--compact",
    ]);
    let value = output.json();
    let profile = &value["command_profile"];
    assert_eq!(profile["status"], "available", "{profile}");
    assert_eq!(profile["data"]["run"], "second");
    assert_eq!(profile["data"]["command_kind"], "install");
    assert_eq!(profile["data"]["client_wall_us"], 0);
    assert_eq!(profile["data"]["lifecycle"][0]["duration_us"], 0);
    assert!(profile.get("bound").is_none());
}

#[test]
fn help_prints_to_stdout_and_succeeds() {
    let long = run(&["--help"]).exited(0);
    let text = String::from_utf8_lossy(&long.stdout).into_owned();
    for heading in [
        "Usage:",
        "Commands:",
        "Arguments:",
        "Output Options:",
        "Examples:",
    ] {
        assert!(text.contains(heading), "--help has {heading}");
    }
    assert!(text.contains("--cascade-steps=<N>") && text.contains("cp-cascade"));
    assert!(text.contains("-V, --version"));
    // what `--topk` is of the two tables that rank each kind of row by itself
    let words = text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        words.contains(
            "Rows per table [default: 20]. The list of what took longest has up to N rows of \
             each kind: actions, tests, and parts of the command's own work. Top memory has 10 \
             of each kind, whatever N is."
        ),
        "{text}"
    );
    assert!(
        !text.contains('\x1b'),
        "no styling when stdout is not a terminal"
    );

    let short = run(&["-h"]).exited(0);
    let summary = String::from_utf8_lossy(&short.stdout).into_owned();
    assert!(summary.contains("see more with '--help'"));
    assert!(
        summary.lines().count() < text.lines().count(),
        "-h is the shorter form"
    );
}

/// `--version` says which build the program is. A build that was given no revision is known
/// by the first digits of the SHA-1 of the file that holds its code.
#[test]
fn version_says_which_build_the_program_is() {
    let long = run(&["--version"]).exited(0);
    let said = stdout(&long);
    let build = said
        .trim_end()
        .strip_prefix("retrace ")
        .unwrap_or_else(|| panic!("--version should start with the program's name: {said}"));
    assert!(!build.is_empty(), "{said}");
    if let Some(digits) = build.strip_prefix("build ") {
        // The file that holds retrace's code is the program file, or the shared library a
        // build keeps the code in. This test is built against the same library, so in such a
        // build it is known by the same file.
        let of_the_program =
            retrace::build_id::digits_of(std::fs::File::open(bin()).unwrap()).unwrap();
        let of_a_shared_library = retrace::build_id::identify();
        assert!(
            digits == of_the_program || format!("build {digits}") == of_a_shared_library,
            "{said} should be known by the program file ({of_the_program}) or by the library \
             this test shares with it ({of_a_shared_library})"
        );
    }
    assert_eq!(stdout(&run(&["-V"])), said, "-V is the short form");
    assert!(stderr(&long).is_empty(), "{}", stderr(&long));
}

#[test]
fn usage_and_unknown_topic_refuse_with_2() {
    let o = run(&[]).exited(2);
    assert!(
        stderr(&o).contains("Usage: retrace"),
        "a usage error shows the summary"
    );
    // a bare run opens the window only for someone at a terminal, so a
    // script with a display to hand still gets the usage error
    let o = run_env(&[], &[("DISPLAY", ":0"), ("WAYLAND_DISPLAY", "wayland-0")]).exited(2);
    assert!(stderr(&o).contains("Usage: retrace"));

    let (f, _kept) = smoke();
    let o = run(&[&f, "--json=nope"]).exited(2);
    assert!(stderr(&o).contains("invalid value 'nope' for '--json"));
    assert!(stderr(&o).contains("critical-path"), "lists the known set");
    assert!(
        stderr(&o).contains("command-profile"),
        "lists the known set"
    );

    for retired in ["--json=serial-chain", "--json=levers"] {
        let o = run(&[&f, retired]).exited(2);
        assert!(stderr(&o).contains("invalid value"), "{}", stderr(&o));
    }
    assert!(stderr(&o).contains("cp-rank"), "lists the known set");

    // a mistyped flag must refuse, not silently fall through to the
    // default output as if it had worked
    let o = run(&[&f, "--stets"]).exited(2);
    assert!(
        stderr(&o).contains("unexpected argument '--stets'"),
        "{}",
        stderr(&o)
    );

    let o = run(&[&f, "--json=cp-rank", "--simulate=x", "--scale=nan"]).exited(2);
    assert!(stderr(&o).contains("finite factor"), "{}", stderr(&o));
    run(&[&f, "--json=cp-rank", "--simulate=x", "--scale=-1"]).exited(2);
}

#[test]
fn command_only_logs_open_and_export_without_synthetic_actions() {
    use retrace::ingest::testlog::CommandOnlyResult as R;
    use retrace::ingest::testlog::command_only_log;
    for (result, phases, outcome, kind) in [
        (R::Success, true, "success", "aquery"),
        (R::Error, false, "failed", "uquery"),
        (R::TestFailure, false, "failed", "test"),
        (R::Missing, false, "unknown", "aquery"),
        (R::Unrecognized, false, "unknown", "aquery"),
        (R::Truncated, true, "unknown", "aquery"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let log = command_only_log(dir.path(), result, phases);
        let out_arg = format!("--out={}", dir.path().display());
        let value = run(&[log.to_str().unwrap(), &out_arg, "--json=all", "--compact"]).json();
        assert_eq!(value["trace"]["actions"], 0);
        assert_eq!(value["trace"]["outcome"], outcome);
        assert!(value["trace"]["graph"].is_null());
        assert_eq!(value["command_profile"]["data"]["command_kind"], kind);
        assert!(
            value["command_profile"]["data"]["snapshots"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        for topic in [
            "critical_path",
            "cp_cascade",
            "whatif",
            "longest",
            "top_memory",
        ] {
            assert_eq!(value[topic]["status"], "refused", "{value}");
            assert!(
                value[topic]["limitations"][0]
                    .as_str()
                    .unwrap()
                    .contains("Not applicable")
            );
        }
        if result == R::Error {
            assert!(
                value["command_profile"]["data"]["result_error"]
                    .as_str()
                    .unwrap()
                    .contains("`%s` placeholder")
            );
        }
        if phases {
            assert_eq!(
                value["command_profile"]["data"]["phases"][0]["completed"],
                1
            );
        }
        let trace = dir
            .path()
            .join(format!("{}.retrace", retrace::ingest::testlog::RUN_ID));
        run(&[
            trace.to_str().unwrap(),
            "--run=1",
            "--json=command-profile",
            "--compact",
        ])
        .exited(0);
        run(&[
            trace.to_str().unwrap(),
            "--run=wrong",
            "--json=command-profile",
        ])
        .exited(2);
        let cached = run(&[log.to_str().unwrap(), &out_arg, "--json=all", "--compact"]).exited(0);
        let mut cached_value = cached.json();
        let mut fresh_value = value.clone();
        for v in [&mut cached_value, &mut fresh_value] {
            v["health"]["data"]
                .as_object_mut()
                .unwrap()
                .remove("parse_ms");
            v["health"]["data"]
                .as_object_mut()
                .unwrap()
                .remove("index_ms");
        }
        assert_eq!(cached_value, fresh_value);
        if matches!(result, R::Success | R::Error | R::TestFailure) {
            assert!(stderr(&cached).contains("reusing cached conversion"));
        }
        let stats = run(&[trace.to_str().unwrap(), "--stats"]).exited(0);
        assert!(stdout(&stats).contains("not applicable: no completed actions"));
    }
}

#[test]
fn cp_cascade_json_recomputes_the_chain_and_honors_the_step_limit() {
    let (f, _kept) = smoke();
    let one = run(&[&f, "--json=cp-cascade", "--cascade-steps=1", "--compact"]).json();
    let d = &one["cp_cascade"]["data"];
    assert_eq!(d["steps_completed"], 1);
    assert_eq!(d["rows"][0]["marginal_saved_us"], 500);
    let all = run(&[
        &f,
        "--json=cp-cascade",
        "--cascade-steps=20",
        "--topk=999",
        "--compact",
    ])
    .json();
    let d = &all["cp_cascade"]["data"];
    assert_eq!(d["step_limit"], 20);
    assert_eq!(d["total_saved_us"], 1300);
    assert_eq!(d["rows"][0], one["cp_cascade"]["data"]["rows"][0]);
    // unasked, the experiment is twenty removals long; asked, it is up to a thousand
    let unasked = run(&[&f, "--json=cp-cascade", "--compact"]).json();
    assert_eq!(unasked["cp_cascade"]["data"]["step_limit"], 20);
    let longer = run(&[&f, "--json=cp-cascade", "--cascade-steps=1000", "--compact"]).json();
    assert_eq!(longer["cp_cascade"]["data"]["step_limit"], 1000);
    let excessive = run(&[&f, "--json=cp-cascade", "--cascade-steps=1001"]).exited(2);
    assert!(stderr(&excessive).contains("1001 is not in 1..=1000"));
}

#[test]
fn cp_cascade_json_refuses_simulation_flags_instead_of_ignoring_them() {
    let (f, _kept) = smoke();
    for option in [
        "--simulate=z",
        "--scale=0.5",
        "--simulate-config=free-admission",
    ] {
        // Mode errors are rejected before any source is read or converted.
        let o = run(&[&f, "--json=cp-cascade", option, "--compact"]).exited(2);
        assert!(stdout(&o).is_empty());
    }
}

#[test]
fn missing_file_and_cap_refuse_with_2() {
    run(&["/nonexistent/build.retrace", "--stats"]).exited(2);

    let (f, _kept) = smoke();
    let o = run(&[&f, "--stats", "--max-input-bytes=10"]).exited(2);
    assert!(
        stderr(&o).contains("--max-input-bytes"),
        "refusal names the flag"
    );
}

#[test]
fn stats_renders_the_overview_with_cp() {
    let (f, _kept) = smoke();
    let o = run(&[&f, "--stats"]).exited(0);
    let s = stdout(&o);
    // a failed BUILD is data, not a tool failure (exit stays 0)
    assert!(s.contains("exit 1 — FAILED"), "{s}");
    // the graph that the build came with was stitched
    assert!(s.contains("1.3ms over 2 steps"), "{s}");
    assert!(s.contains("Action model CP"), "{s}");
    assert!(!s.contains("Serial chain"), "{s}");
    assert!(!s.contains("Parallelism bound"), "{s}");
    assert!(s.contains("work by type:"), "{s}");
    assert!(
        s.contains("RE queue: 1 of 3 actions have measurements"),
        "{s}"
    );
    let value = run(&[&f, "--json=overview", "--compact"]).json();
    for row in value["overview"]["data"].as_array().unwrap() {
        assert!(s.contains(row["key"].as_str().unwrap()), "{row}: {s}");
        assert!(s.contains(row["value"].as_str().unwrap()), "{row}: {s}");
    }
}

#[test]
fn json_all_topics_carry_the_envelope() {
    let (f, _kept) = smoke();
    let v = run(&[&f, "--json", "--compact"]).json();
    let obj = v.as_object().unwrap();
    // every topic except the trace header carries the envelope
    for (k, t) in obj {
        if k == "trace" {
            continue;
        }
        let status = t.get("status").and_then(|s| s.as_str());
        assert!(
            matches!(status, Some("available" | "partial" | "refused")),
            "{k} lacks an envelope status: {t}"
        );
        assert!(t.get("limitations").is_some(), "{k} lacks limitations");
    }
    // spot-check honesty: queue coverage is 1 of 3 -> partial
    assert_eq!(v["re_queue"]["status"], "partial");
    assert_eq!(v["critical_path"]["status"], "available");
    assert_eq!(v["critical_path"]["data"]["steps"], 2);
    assert!(v.get("levers").is_none());
    assert!(v.get("serial_chain").is_none());
}

/// The program opens an event log, a Command ID or a conversion file. Anything else is
/// refused in one sentence that says what to give, whatever was asked of it and before a
/// window is opened: a trace JSON is such a file, and no graph can be named for a build.
#[test]
fn a_trace_json_is_refused_with_what_to_give_instead_and_no_graph_is_named() {
    let trace = fixture("smoke-trace.json");
    let said = |what: &str| {
        format!(
            "retrace: {what} is not an event log, a Command ID or a .retrace file: give \
             retrace one of those (it does not open a trace JSON)"
        )
    };
    for flags in [
        &[][..],
        &["--summary"],
        &["--stats"],
        &["--json=overview"],
        &["--summary", "--no-cache"],
        &["--summary", "--phases"],
    ] {
        let mut args = vec![trace.as_str()];
        args.extend(flags);
        let o = run(&args).exited(2);
        assert_eq!(stderr(&o).trim_end(), said(&trace), "{flags:?}");
        assert_eq!(stdout(&o), "", "{flags:?}");
    }
    // a file of any other kind, and one that is not there, are told the same
    for what in [
        fixture("smoke-graph.jsonl").as_str(),
        "/nonexistent/trace.json",
    ] {
        let o = run(&[what, "--summary"]).exited(2);
        assert_eq!(stderr(&o).trim_end(), said(what));
    }

    // a build has the graph that its conversion holds: none is named for it
    let (kept, _dir) = smoke();
    let graph = fixture("smoke-graph.jsonl");
    let o = run(&[&kept, "--summary", &format!("--graph={graph}")]).exited(2);
    assert!(
        stderr(&o).contains("unexpected argument '--graph"),
        "{}",
        stderr(&o)
    );
    let o = run(&[&kept, &graph, "--summary"]).exited(2);
    assert_eq!(stderr(&o).trim_end(), "retrace: expected one input");
    let help = stdout(&run(&["--help"]));
    assert!(!help.contains("--graph"), "{help}");
    assert!(!help.contains("trace JSON"), "{help}");
}

/// What the reader of a graph found torn off its end is kept in the conversion file, and the
/// summary says it.
#[test]
fn the_summary_says_what_was_torn_off_the_graph_that_a_conversion_keeps() {
    let dir = tempfile::tempdir().unwrap();
    let torn = dir.path().join("torn-graph.json");
    let text = std::fs::read_to_string(fixture("smoke-graph.jsonl")).unwrap();
    std::fs::write(&torn, format!("{text}{{\"t\":\"torn")).unwrap();
    let t = converted(dir.path(), &fixture("smoke-trace.json"), torn.to_str());
    let o = run(&[&t, "--summary"]).exited(0);
    assert!(
        stdout(&o).contains("4 nodes (1 joins) | 4 edges"),
        "{}",
        stdout(&o)
    );
    assert!(stdout(&o).contains("1 torn line(s)"), "{}", stdout(&o));
}

#[test]
fn run_selection_contract_at_the_cli() {
    // two appended runs: no selector refuses listing candidates; either
    // an id or a 1-based ordinal selects
    let dir = tempfile::tempdir().unwrap();
    let t = dir.path().join("two-trace.json");
    std::fs::write(
        &t,
        concat!(
            "[\n",
            "{\"ph\":\"M\",\"cat\":\"run\",\"name\":\"run_start\",\"ts\":0,\"args\":{\"run\":\"r1\",\"tool\":\"buck2\",\"host\":\"buck2\"}},\n",
            "{\"ph\":\"X\",\"cat\":\"recipe\",\"name\":\"a\",\"ts\":1,\"dur\":5,\"args\":{\"run\":\"r1\"}},\n",
            "{\"ph\":\"M\",\"cat\":\"run\",\"name\":\"run_end\",\"ts\":10,\"args\":{\"run\":\"r1\",\"exit\":0}},\n",
            "{\"ph\":\"M\",\"cat\":\"run\",\"name\":\"run_start\",\"ts\":100,\"args\":{\"run\":\"r2\",\"tool\":\"buck2\",\"host\":\"buck2\"}},\n",
            "{\"ph\":\"X\",\"cat\":\"recipe\",\"name\":\"b\",\"ts\":101,\"dur\":7,\"args\":{\"run\":\"r2\"}},\n",
            "{\"ph\":\"M\",\"cat\":\"run\",\"name\":\"run_end\",\"ts\":110,\"args\":{\"run\":\"r2\",\"exit\":0}},\n",
        ),
    )
    .unwrap();
    let two = converted(dir.path(), t.to_str().unwrap(), None);
    let o = run(&[&two, "--stats"]).exited(2);
    assert!(
        stderr(&o).contains("r2"),
        "candidates listed: {}",
        stderr(&o)
    );

    let o = run(&[&two, "--stats", "--run=r2"]).exited(0);
    let o2 = run(&[&two, "--stats", "--run=2"]).exited(0);
    assert_eq!(
        stdout(&o),
        stdout(&o2),
        "id and ordinal select the same run"
    );
    // A selected run must not inherit the file-wide action count or
    // the first run's origin. All exported action timestamps share the
    // absolute client clock, including graph-based topics.
    let graph = dir.path().join("two-graph.json");
    std::fs::write(
        &graph,
        concat!(
            "{\"graph\":{\"kind\":\"full\",\"enc\":2,\"run\":\"r2\",\"coverage\":{\"nodes\":1,\"edges\":0,\"dangling_deps\":0,\"dangling_tsets\":0}}}\n",
            "{\"t\":\"b\",\"d\":[]}\n",
        ),
    )
    .unwrap();
    let two = converted(dir.path(), t.to_str().unwrap(), graph.to_str());
    let value = run(&[
        &two,
        "--run=r2",
        "--json=longest,critical-path,cp-cascade,admission,top-memory",
        "--compact",
    ])
    .json();
    assert_eq!(value["trace"]["actions"], 1);
    assert_eq!(value["trace"]["span_us"], 7);
    assert_eq!(value["trace"]["t0_abs_us"], 100);
    for row in [
        &value["longest"]["data"][0],
        &value["critical_path"]["data"]["path"][0],
        &value["cp_cascade"]["data"]["rows"][0],
    ] {
        assert_eq!(row["target"], "b", "{value}");
        assert_eq!(row["start_us"], 101, "{value}");
    }
    let args = value["longest"]["coverage"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["scope"] == "actions-with-args")
        .unwrap();
    assert_eq!(args["numerator"], 1);
    assert_eq!(args["denominator"], 1);
    assert_eq!(value["admission"]["status"], "refused");
    assert_eq!(value["top_memory"]["status"], "refused");
}

#[test]
fn cached_result_stages_and_nested_timings_reach_cli_without_extending_the_path() {
    use serde_json::json;

    let dir = tempfile::tempdir().unwrap();
    let trace = dir.path().join("cache-trace.json");
    let rows = [
        json!({"ph":"M", "cat":"run", "name":"run_start", "ts":0,
            "args":{"run":"cached", "tool":"buck2"}}),
        json!({"ph":"X", "cat":"recipe", "name":"cached action", "ts":0, "dur":100,
        "args":{"run":"cached", "cache":{"hit":true},
            "stages":{"prepare_us":5, "cache_query_us":30, "cache_hit_us":60, "daemon_us":5},
            "activity":{"version":1, "spans":[
                ["Prepare",0,5,false], ["CacheQuery",5,30,false], ["CacheHit",35,60,false]
            ]},
            "re":{
                "cache_query":{"permit_wait_us":20, "sdk_us":10},
                "cache_hit":{"tree_admission_us":0, "tree_fetch_us":10,
                    "local_bookkeeping_us":25, "declare_us":25, "tree_count":1}
            }
        }}),
        json!({"ph":"M", "cat":"run", "name":"run_end", "ts":100,
            "args":{"run":"cached", "exit":0}}),
    ];
    let body = rows
        .iter()
        .map(serde_json::to_string)
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
        .join(",\n");
    std::fs::write(&trace, format!("[\n{body}\n]\n")).unwrap();
    let graph = dir.path().join("cache-graph.json");
    std::fs::write(
        &graph,
        concat!(
            "{\"graph\":{\"kind\":\"full\",\"enc\":2,\"run\":\"cached\",\"coverage\":{\"nodes\":1,\"edges\":0,\"dangling_deps\":0,\"dangling_tsets\":0}}}\n",
            "{\"t\":\"cached action\",\"d\":[]}\n",
        ),
    )
    .unwrap();
    let conversion = converted(dir.path(), trace.to_str().unwrap(), graph.to_str());
    let value = run(&[
        &conversion,
        "--json=critical-path,action-detail,stall",
        "--action=cached action",
        "--compact",
    ])
    .json();
    assert_eq!(value["critical_path"]["data"]["cp_us"], 100);
    assert_eq!(value["stall"]["data"]["staged_us"], 95);
    let detail = &value["action_detail"]["data"];
    assert_eq!(detail["activity"]["covered_us"], 95);
    assert_eq!(detail["activity"]["uncovered_us"], 5);
    let lines = detail["stage_lines"].as_array().unwrap();
    for key in ["prepare_us", "cache_query_us", "cache_hit_us"] {
        assert!(lines.iter().any(|line| line["stage"] == key), "{detail}");
    }
    for key in ["cache_query_us", "cache_hit_us"] {
        assert!(
            lines.iter().any(|line| line["parent_stage"] == key),
            "missing nested measurements: {detail}"
        );
    }
    assert!(
        lines.iter().any(|line| line["text"]
            .as_str()
            .is_some_and(|t| t.contains("output metadata construction and ownership claim"))),
        "the cache-hit bookkeeping phase is read: {detail}"
    );
}

#[test]
fn ingest_verb_makes_the_conversion_file_and_the_file_feeds_the_pipeline() {
    let d = tempfile::tempdir().unwrap();
    let log = retrace::ingest::testlog::demo_log(d.path(), Some(1), true, true);
    let out_flag = format!("--out={}", d.path().display());

    let o = run(&["ingest", &log.display().to_string(), &out_flag]).exited(0);
    assert!(stdout(&o).contains("actions ("), "stdout: {}", stdout(&o));
    assert!(
        stdout(&o).contains("full dependency graph"),
        "{}",
        stdout(&o)
    );

    // One file, and the lock it was written under: nothing else is made of the log.
    let id = retrace::ingest::testlog::RUN_ID;
    let conversion = d.path().join(format!("{id}.retrace"));
    let mut made: Vec<String> = std::fs::read_dir(d.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.starts_with(id))
        .collect();
    made.sort();
    assert_eq!(made, [format!("{id}-ingest.lock"), format!("{id}.retrace")]);

    // The file drives the ordinary headless pipeline, with the graph that it holds, and
    // needs no log to do it.
    std::fs::remove_file(&log).unwrap();
    let v = run(&[
        &conversion.display().to_string(),
        "--json=overview,critical-path",
    ])
    .json();
    assert!(v["overview"]["status"].is_string());
    assert_eq!(v["critical_path"]["status"], "available");
    assert_eq!(v["trace"]["path"], conversion.display().to_string());
    assert_eq!(
        v["trace"]["graph"]["path"],
        conversion.display().to_string()
    );

    // it is converted already: there is nothing to convert it into, or to convert again
    let conversion = conversion.display().to_string();
    for option in [out_flag.as_str(), "--phases"] {
        let o = run(&[&conversion, "--summary", option]).exited(2);
        assert_eq!(
            stderr(&o).trim_end(),
            "retrace: --out and --phases apply to event logs / Command IDs, not a conversion"
        );
    }
}
/// Declared counts and the rows actually loaded remain visible together.
#[test]
fn the_summary_line_reconciles_declared_counts() {
    let (t, g) = (
        fixture("review-trace.json"),
        fixture("review-declared-missing-graph.jsonl"),
    );
    let dir = tempfile::tempdir().unwrap();
    let o = run(&[&converted(dir.path(), &t, Some(&g)), "--summary"]).exited(0);
    let s = stdout(&o);
    assert!(
        s.contains("declared 200 nodes / 100 edges — PARTIAL"),
        "{s}"
    );
}

/// A graph that names another run is dropped with a warning: the graph
/// topics refuse, and the rest run.
#[test]
fn a_graph_for_another_run_is_dropped_with_a_warning() {
    let g = fixture("review-mismatched-run-graph.jsonl");
    let d = tempfile::tempdir().unwrap();
    let t = d.path().join("x-trace.json");
    std::fs::write(
        &t,
        concat!(
            "[\n",
            r#"{"ph":"M","cat":"run","name":"run_start","ts":0,"pid":1,"args":{"v":1,"run":"trace-run"}},"#,
            "\n",
            r#"{"ph":"X","cat":"recipe","name":"a","ts":0,"dur":10,"args":{"run":"trace-run"}},"#,
            "\n",
            r#"{"ph":"X","cat":"recipe","name":"b","ts":10,"dur":5,"args":{"run":"trace-run"}},"#,
            "\n",
            r#"{"ph":"M","cat":"run","name":"run_end","ts":20,"pid":1,"args":{"v":1,"run":"trace-run","exit":0}}"#,
            "\n]\n"
        ),
    )
    .unwrap();
    let o = run(&[
        &converted(d.path(), t.to_str().unwrap(), Some(&g)),
        "--json=critical-path,overview",
        "--compact",
    ])
    .exited(0);
    assert!(
        stderr(&o).contains("warning: ignoring the graph beside this trace: "),
        "{}",
        stderr(&o)
    );
    assert!(
        stderr(&o).contains("another-run") && stderr(&o).contains("trace-run"),
        "{}",
        stderr(&o)
    );
    let v = o.json();
    assert_eq!(v["critical_path"]["status"], "refused");
    assert_eq!(v["overview"]["status"], "available");
}

/// A cyclic graph is left out unless repaired, and a repaired or
/// malformed graph never yields an `available` critical path.
#[test]
fn cyclic_and_malformed_graphs_never_report_available() {
    let (t, cyc, mal) = (
        fixture("review-trace.json"),
        fixture("review-cycle-graph.jsonl"),
        fixture("review-malformed-graph.jsonl"),
    );
    let topics = "--json=critical-path";
    let dir = tempfile::tempdir().unwrap();
    // the graph is left out, with a warning that says how to have it repaired
    let cyclic = converted(dir.path(), &t, Some(&cyc));
    let o = run(&[&cyclic, topics, "--compact"]).exited(0);
    assert!(
        stderr(&o).contains("dependency cycle") && stderr(&o).contains("--repair-cycles"),
        "{}",
        stderr(&o)
    );
    assert_eq!(o.json()["critical_path"]["status"], "refused");

    let v = run(&[&cyclic, "--repair-cycles", topics, "--compact"]).json();
    let cp = &v["critical_path"];
    assert_eq!(cp["status"], "partial", "{cp}");
    assert!(cp.get("bound").is_none(), "{cp}");
    assert!(
        cp["limitations"].as_array().unwrap().iter().any(|l| {
            let l = l.as_str().unwrap();
            l.contains("repaired graph") && l.contains("not a bound")
        }),
        "{cp}"
    );
    assert!(
        cp["coverage"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["scope"] == "dependency-edges-kept"),
        "{cp}"
    );
    assert_eq!(cp["data"]["cp_us"], 15);

    // the malformed row for `a` is dropped and leaves no name behind,
    // so `a` is an event without a graph node
    let malformed = converted(dir.path(), &t, Some(&mal));
    let v = run(&[&malformed, topics, "--compact"]).json();
    let cp = &v["critical_path"];
    assert_ne!(cp["status"], "available", "{cp}");
    let cov = cp["coverage"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["scope"] == "actions-with-graph-nodes")
        .unwrap();
    assert_eq!(
        (cov["numerator"].as_u64(), cov["denominator"].as_u64()),
        (Some(1), Some(2))
    );

    // the flag against a clean graph changes nothing
    {
        let (f, _kept) = smoke();
        let v = run(&[&f, "--repair-cycles", topics, "--compact"]).json();
        assert_eq!(v["critical_path"]["status"], "available");
    }
}

/// A complete log with an undefined projection is refused: the run exits
/// with 2, says why, and leaves nothing of a conversion where one would go.
#[test]
fn a_graph_refusal_exits_2_and_publishes_nothing() {
    let d = tempfile::tempdir().unwrap();
    let log = retrace::ingest::testlog::demo_log(d.path(), Some(1), false, true);
    let out_flag = format!("--out={}", d.path().display());
    let o = run(&["ingest", &log.display().to_string(), &out_flag]).exited(2);
    assert!(
        stderr(&o).contains("refusing to emit a silently-holed graph"),
        "{}",
        stderr(&o)
    );
    // the log, and the locks that the run took
    for entry in std::fs::read_dir(d.path()).unwrap() {
        let left = entry.unwrap().path();
        assert!(
            left == log || left.extension().is_some_and(|kind| kind == "lock"),
            "{} is left",
            left.display()
        );
    }
}

#[test]
fn viewing_a_log_defaults_its_artifacts_to_the_cache_dir_not_cwd() {
    let d = tempfile::tempdir().unwrap();
    let log = retrace::ingest::testlog::demo_log(d.path(), Some(1), true, true);
    let cache = d.path().join("xdg-cache");

    // No --out: the auto-route must not write into the working
    // directory — a `retrace --last` runs from inside a repo.
    run_env(
        &[&log.display().to_string(), "--json=critical-path"],
        &[("XDG_CACHE_HOME", &cache.display().to_string())],
    )
    .exited(0);
    let conversion = cache
        .join("retrace")
        .join(format!("{}.retrace", retrace::ingest::testlog::RUN_ID));
    assert!(conversion.exists(), "expected {}", conversion.display());
}

/// Opening a command into the local cache is when the cache is brought back under its limit:
/// the least recently used commands go, the one just opened stays, and stdout stays clean.
#[test]
fn opening_a_log_into_the_cache_trims_the_cache_to_its_limit() {
    let d = tempfile::tempdir().unwrap();
    let log = retrace::ingest::testlog::demo_log(d.path(), Some(1), true, true);
    let cache = d.path().join("xdg-cache");
    let dir = cache.join("retrace");
    std::fs::create_dir_all(&dir).unwrap();
    // two commands opened before: a big one a month ago, and a small one an hour ago
    let old = "3d4e5f60-7182-493a-a4b5-c6d7e8f9012a";
    let recent = "9a2d1f3b-5c88-4b3d-8f42-3e6a1b7d2c94";
    for (id, bytes, age) in [(old, 2 << 20, 30 * 24 * 3600), (recent, 1 << 10, 3600)] {
        let conversion = dir.join(format!("{id}.retrace"));
        std::fs::write(&conversion, vec![b' '; bytes]).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&conversion)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(age))
            .unwrap();
    }
    let config = d.path().join("config.toml");
    let open = |max_gb: &str| {
        std::fs::write(&config, format!("[cache]\nmax_gb = {max_gb}\n")).unwrap();
        run_env(
            &[&log.display().to_string(), "--json=critical-path"],
            &[
                ("XDG_CACHE_HOME", &cache.display().to_string()),
                ("RETRACE_CONFIG", &config.display().to_string()),
            ],
        )
    };
    let cached = |id: &str| dir.join(format!("{id}.retrace")).exists();

    // with no limit nothing goes, whatever the cache holds
    let o = open("0").exited(0);
    assert!(cached(old) && cached(recent));
    assert!(
        dir.join(format!("{}-view.lock", retrace::ingest::testlog::RUN_ID))
            .exists(),
        "opening a command into the cache should take a hold on it"
    );
    assert!(
        !stderr(&o).contains("local cache:"),
        "stderr: {}",
        stderr(&o)
    );

    // a limit of about 1 MiB, which the month-old command alone is over
    let o = open("0.001").exited(0);
    assert!(!cached(old), "the least recently used command should go");
    assert!(
        cached(recent),
        "a command that fits under the limit should stay"
    );
    assert!(
        cached(retrace::ingest::testlog::RUN_ID),
        "the command just opened should stay"
    );
    assert!(
        stderr(&o).contains(
            "local cache: removed 1 command (2.0 MiB) to stay under 1.0 MiB, least recently used \
             first"
        ),
        "stderr: {}",
        stderr(&o)
    );
    // the report of it went to stderr: stdout is still nothing but the JSON asked for
    let v = o.json();
    assert!(v["critical_path"]["status"].is_string());

    // a conversion of the cache that is opened by a relative path is held like any other
    let lock = dir.join(format!("{}-view.lock", retrace::ingest::testlog::RUN_ID));
    std::fs::remove_file(&lock).unwrap();
    let relative = format!("./{}.retrace", retrace::ingest::testlog::RUN_ID);
    // Buck may supply a path to the binary that is relative to the checkout: resolve it before
    // the child is started somewhere else.
    Command::new(std::fs::canonicalize(bin()).unwrap())
        .current_dir(&dir)
        .env("XDG_CACHE_HOME", &cache)
        .env("RETRACE_CONFIG", &config)
        .args([relative.as_str(), "--json=critical-path"])
        .output()
        .unwrap()
        .exited(0);
    assert!(
        lock.exists(),
        "opening a conversion of the cache by a relative path should take a hold on its command"
    );
}

/// The four files that an earlier retrace kept a conversion in are removed from the local
/// cache, and said to be once, the first time a command is opened into it: those of other
/// commands, and those of the command that is opened. A directory that was named with
/// `--out=` is left as it is.
#[test]
fn what_an_earlier_retrace_kept_goes_from_the_local_cache_and_stays_in_an_out_directory() {
    let d = tempfile::tempdir().unwrap();
    let log = retrace::ingest::testlog::demo_log(d.path(), Some(1), true, true);
    let cache = d.path().join("xdg-cache");
    let local = cache.join("retrace");
    let named = d.path().join("named-with-out");
    let commands = [
        "3d4e5f60-7182-493a-a4b5-c6d7e8f9012a",
        retrace::ingest::testlog::RUN_ID,
    ];
    let files = |dir: &std::path::Path| {
        let earlier = [
            "-trace.json",
            "-graph.json",
            "-execution.bin",
            "-ingest-cache.json",
        ];
        commands
            .iter()
            .flat_map(|id| earlier.map(|name| dir.join(format!("{id}{name}"))))
            .collect::<Vec<_>>()
    };
    for dir in [&local, &named] {
        std::fs::create_dir_all(dir).unwrap();
        for file in files(dir) {
            std::fs::write(file, vec![b' '; 1 << 20]).unwrap();
        }
    }
    let left = |dir: &std::path::Path| files(dir).iter().filter(|file| file.exists()).count();
    // the limit that retrace comes with, so that an open looks at the cache
    let config = d.path().join("config.toml");
    std::fs::write(&config, "").unwrap();
    let open = |out: Option<&std::path::Path>| {
        let out_flag = out.map(|out| format!("--out={}", out.display()));
        let mut args = vec![log.to_str().unwrap(), "--json=critical-path"];
        args.extend(out_flag.as_deref());
        run_env(
            &args,
            &[
                ("XDG_CACHE_HOME", &cache.display().to_string()),
                ("RETRACE_CONFIG", &config.display().to_string()),
            ],
        )
        .exited(0)
    };
    let said = "that an earlier retrace kept conversions in";

    let o = open(Some(&named));
    assert!(!stderr(&o).contains(said), "stderr: {}", stderr(&o));
    assert_eq!((left(&named), left(&local)), (8, 8));
    assert!(
        !named.join("retrace-cache.lock").exists(),
        "a directory of somebody's own gets no lock of a cache"
    );

    let o = open(None);
    assert!(
        stderr(&o).contains(
            "retrace: local cache: removed 8 file(s) (8.0 MiB) that an earlier retrace kept \
             conversions in; a log is converted again the next time it is opened"
        ),
        "stderr: {}",
        stderr(&o)
    );
    assert_eq!((left(&named), left(&local)), (8, 0));
    // stdout is still nothing but the JSON asked for
    assert!(o.json()["critical_path"]["status"].is_string());

    let o = open(None);
    assert!(!stderr(&o).contains(said), "stderr: {}", stderr(&o));
}

#[test]
fn a_log_positional_ingests_then_analyzes_with_clean_stdout() {
    let d = tempfile::tempdir().unwrap();
    let log = retrace::ingest::testlog::demo_log(d.path(), Some(1), true, true);
    let out_flag = format!("--out={}", d.path().display());

    let o = run(&[
        &log.display().to_string(),
        "--json=critical-path",
        &out_flag,
    ])
    .exited(0);
    // stdout is pure JSON; the ingest status went to stderr.
    let v = o.json();
    assert!(v["critical_path"]["status"].is_string());
    assert!(stderr(&o).contains("actions ("), "stderr: {}", stderr(&o));
}

#[test]
fn json_says_which_conversion_it_is_of_by_the_stamp_in_the_traces_header() {
    let d = tempfile::tempdir().unwrap();
    let log = retrace::ingest::testlog::demo_log(d.path(), Some(1), true, true);
    let log_arg = log.display().to_string();
    let capture_of = |out: &str, more: &[&str]| {
        let out_dir = d.path().join(out);
        let out_flag = format!("--out={}", out_dir.display());
        let mut args = vec![&*log_arg, "--json=overview", &*out_flag];
        args.extend_from_slice(more);
        let v = run(&args).json();
        let capture = v["trace"]["capture"]
            .as_str()
            .unwrap_or_else(|| panic!("no stamp in {}", v["trace"]))
            .to_owned();
        // It is the one the converted trace carries.
        let trace = retrace::ingest::testlog::rows_text(
            &out_dir.join(format!("{}.retrace", retrace::ingest::testlog::RUN_ID)),
        );
        let header = trace.lines().nth(1).unwrap();
        assert!(
            header.contains(&format!("\"capture\":\"{capture}\"")),
            "{header}"
        );
        capture
    };
    let first = capture_of("first", &[]);
    assert!(
        first.starts_with("retrace-v2-") && first.len() == 75,
        "{first}"
    );
    assert_eq!(capture_of("again", &[]), first, "the same log again");
    assert_ne!(capture_of("phases", &["--phases"]), first);

    // A trace that carries no stamp says so.
    let (unstamped, _kept) = smoke();
    let v = run(&[&unstamped, "--json=overview"]).json();
    assert!(v["trace"]["capture"].is_null(), "{}", v["trace"]);
    assert!(v["trace"].as_object().unwrap().contains_key("capture"));
}

#[test]
#[cfg(unix)]
fn reopening_a_log_reuses_the_conversion_and_explicit_ingest_refreshes_it() {
    use std::os::unix::fs::MetadataExt;
    let d = tempfile::tempdir().unwrap();
    let log = retrace::ingest::testlog::demo_log(d.path(), Some(1), true, true);
    let log_arg = log.display().to_string();
    let out_flag = format!("--out={}", d.path().display());
    let args = [&*log_arg, "--json=critical-path", &*out_flag];
    let first = run(&args).exited(0);
    assert!(stderr(&first).contains("converting"));
    let conversion = d
        .path()
        .join(format!("{}.retrace", retrace::ingest::testlog::RUN_ID));
    let stamp = || {
        let m = std::fs::metadata(&conversion).unwrap();
        (m.modified().unwrap(), m.ino(), m.ctime(), m.ctime_nsec())
    };
    let written = stamp();
    let second = run(&args).exited(0);
    assert!(stderr(&second).contains("reusing cached conversion"));
    assert!(!stderr(&second).contains("retrace: converting"));
    assert_eq!(
        stamp(),
        written,
        "a cache hit does not write the conversion again"
    );
    let a = first.json();
    let b = second.json();
    assert_eq!(a["critical_path"]["data"], b["critical_path"]["data"]);
    let forced = run(&["ingest", &log_arg, &out_flag]).exited(0);
    assert!(!stdout(&forced).contains("reusing cached conversion"));
    assert_ne!(stamp(), written, "an explicit ingest writes it again");
    let phases = run(&[&log_arg, "--json=critical-path", &out_flag, "--phases"]).exited(0);
    assert!(stderr(&phases).contains("converting"));
}

#[test]
fn ingest_refuses_a_source_it_cannot_classify() {
    let o = run(&["ingest", "not-a-log.txt"]).exited(2);
    assert!(stderr(&o).contains("not an event log"), "{}", stderr(&o));

    let o2 = run(&["ingest"]).exited(2);
    assert!(stderr(&o2).contains("--last"), "{}", stderr(&o2));
}

#[test]
fn ingest_refuses_flags_outside_its_own_set() {
    let d = tempfile::tempdir().unwrap();
    let log = retrace::ingest::testlog::demo_log(d.path(), Some(1), true, true);
    let out_flag = format!("--out={}", d.path().display());
    let log_arg = log.display().to_string();

    // Analysis flags belong to the viewer, not to the verb: accepting
    // one silently would export the pair and drop the flag on the
    // floor, which reads as if it had been honoured.
    for (bad, option) in [
        ("--json=overview", "--json"),
        ("--stats", "--stats"),
        ("--stets", "--stets"),
    ] {
        let o = run(&["ingest", &log_arg, &out_flag, bad]);
        assert_eq!(o.status.code(), Some(2), "{bad}: {}", stderr(&o));
        assert!(
            stderr(&o).contains(&format!("unexpected argument '{option}'")),
            "{bad}: {}",
            stderr(&o)
        );
    }

    // ... while its own three still work.
    run(&["ingest", &log_arg, &out_flag, "--phases"]).exited(0);
}

#[test]
fn cp_rank_prices_an_exact_action_and_refuses_unmeasured_inputs() {
    let (trace, _kept) = smoke();
    let value = run(&[
        &trace,
        "--json=cp-rank",
        "--simulate=z (cxx_link)",
        "--scale=0.5",
        "--compact",
    ])
    .json();
    assert_eq!(value["cp_rank"]["status"], "available");
    let result = &value["cp_rank"]["data"]["simulate"];
    assert_eq!(result["target"], "z (cxx_link)");
    assert_eq!(result["cp_us"], 900);
    assert_eq!(result["saved_us"], 400);

    // a topic that is refused is an answer too: the run exits with 0, and the topic says why
    let value = run(&[
        &trace,
        "--json=cp-rank",
        "--simulate-config=free-admission",
        "--compact",
    ])
    .json();
    let topic = &value["cp_rank"];
    assert_eq!(topic["status"], "refused", "{value}");
    assert!(topic["data"].is_null());
    assert!(
        topic["limitations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l.as_str().unwrap().contains("no action node carries")),
        "{value}"
    );
}

#[test]
fn blast_target_is_resolved_and_missing_targets_are_explicit_refusals() {
    let (trace, _kept) = smoke();
    for target in ["fbcode//x:y", "x:y"] {
        let value = run(&[
            &trace,
            "--json=blast",
            &format!("--target={target}"),
            "--compact",
        ])
        .json();
        assert_ne!(value["blast"]["status"], "refused", "{value}");
        let scoped = &value["blast"]["data"]["target"];
        assert_eq!(scoped["descendant_path_us"], 1300, "{value}");
        assert_eq!(scoped["downstream_cache_hits"], 1);
        assert!(scoped.get("warm_wall_us").is_none());
    }
    let value = run(&[&trace, "--json=blast", "--target=not-present", "--compact"]).json();
    assert_eq!(value["blast"]["status"], "refused");
    assert!(value["blast"]["data"].is_null());
}

#[test]
fn action_detail_reads_one_record_without_loading_the_graph_or_all_extras() {
    // A request that needs no graph must not read the one that the build comes with. This
    // one has a cycle, which a request that reads it is warned of.
    let dir = tempfile::tempdir().unwrap();
    let graph = fixture("review-cycle-graph.jsonl");
    let trace = converted(dir.path(), &fixture("activity-trace.json"), Some(&graph));
    let output = run(&[
        &trace,
        "--json=action-detail",
        "--action=fallback (rustc)",
        "--compact",
    ])
    .exited(0);
    assert!(!stderr(&output).contains("ignoring the dependency graph"));
    let value = output.json();
    assert!(value["trace"]["graph"].is_null());
    let detail = &value["action_detail"]["data"];
    assert_eq!(detail["target"], "fallback (rustc)", "{value}");
    assert_eq!(detail["duration_us"], 600_000_000);

    let index = detail["action_index"].as_u64().unwrap();
    let by_index = run(&[
        &trace,
        "--json=action-detail",
        &format!("--action=action:{index}"),
        "--compact",
    ])
    .json();
    assert_eq!(by_index["action_detail"], value["action_detail"]);
    // with no action named the topic is refused, and the run is not
    let unnamed = run(&[&trace, "--json=action-detail", "--compact"]).json();
    assert_eq!(unnamed["action_detail"]["status"], "refused");
    let with_the_graph = run(&[&trace, "--json=critical-path"]).exited(0);
    assert!(
        stderr(&with_the_graph).contains("ignoring the dependency graph"),
        "{}",
        stderr(&with_the_graph)
    );
}

#[test]
fn last_and_command_id_resolve_a_local_log_from_inside_the_checkout() {
    use retrace::ingest::testlog::CommandOnlyResult;
    use retrace::ingest::testlog::RUN_ID;
    use retrace::ingest::testlog::command_only_log;

    let dir = tempfile::tempdir().unwrap();
    retrace::ingest::testlog::checkout(dir.path());
    let logs = dir.path().join("buck-out/v2/log");
    std::fs::create_dir_all(&logs).unwrap();
    let source = command_only_log(dir.path(), CommandOnlyResult::Success, true);
    let log = logs.join(format!("20260918-000000_aquery_{RUN_ID}_events.pb"));
    std::fs::rename(source, log).unwrap();
    let cwd = dir.path().join("nested/working-directory");
    std::fs::create_dir_all(&cwd).unwrap();
    // `nested` is a cell of the checkout: it has a `.buckconfig` of its own, and the logs
    // are not under it.
    std::fs::write(dir.path().join("nested/.buckconfig"), "[project]\n").unwrap();
    // Buck may supply a checkout-relative artifact path. Resolve it before
    // changing the child's working directory to the fixture checkout.
    let executable = std::fs::canonicalize(bin()).unwrap();
    for (selector, suffix) in [("--last", "last"), (RUN_ID, "id")] {
        // Separate outputs prevent the UUID path from reusing the --last
        // receipt, so both local resolution routes are exercised.
        let out = dir.path().join(suffix);
        let output = Command::new(&executable)
            .current_dir(&cwd)
            // A regression cannot silently fall back to a real download.
            .env("PATH", dir.path().join("no-helper-binaries"))
            .args([
                selector,
                "--json=command-profile",
                "--compact",
                &format!("--out={}", out.display()),
            ])
            .output()
            .unwrap()
            .exited(0);
        let value = output.json();
        assert_eq!(value["command_profile"]["data"]["run"], RUN_ID);
        assert_eq!(value["command_profile"]["data"]["command_kind"], "aquery");
        assert!(out.join(format!("{RUN_ID}.retrace")).is_file());
        assert!(!stderr(&output).contains("downloading"));
    }
}

#[test]
fn admission_distinguishes_recorded_zero_from_an_unmeasured_action() {
    let dir = tempfile::tempdir().unwrap();
    let trace = dir.path().join("zero-trace.json");
    std::fs::write(
        &trace,
        concat!(
            "[\n",
            "{\"ph\":\"X\",\"cat\":\"recipe\",\"name\":\"measured\",\"ts\":100,\"dur\":5,\"args\":{\"re\":{\"rs_exec_sem_wait_us\":0}}},\n",
            "{\"ph\":\"X\",\"cat\":\"recipe\",\"name\":\"unmeasured\",\"ts\":106,\"dur\":7,\"args\":{}}\n",
            "]\n",
        ),
    )
    .unwrap();
    let trace = converted(dir.path(), trace.to_str().unwrap(), None);
    let value = run(&[&trace, "--json=admission", "--compact"]).json();
    let topic = &value["admission"];
    assert_eq!(topic["status"], "partial", "{value}");
    assert_eq!(topic["data"]["actions"], 1);
    assert_eq!(topic["data"]["exec_slot_wait_us"], 0);
    let coverage = topic["coverage"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["scope"] == "actions-with-admission-measurements")
        .unwrap();
    assert_eq!(coverage["numerator"], 1);
    assert_eq!(coverage["denominator"], 2);
}

#[test]
#[cfg(unix)]
fn non_utf8_arguments_refuse_without_panicking() {
    use std::os::unix::ffi::OsStringExt as _;

    let output = Command::new(bin())
        .arg(std::ffi::OsString::from_vec(b"bad-\xff.json".to_vec()))
        .arg("--stats")
        .output()
        .unwrap()
        .exited(2);
    assert!(stderr(&output).contains("UTF-8"), "{}", stderr(&output));
    assert!(!stderr(&output).contains("panicked"));
    assert!(output.stdout.is_empty());
}

#[test]
fn findings_without_a_graph_keep_replay_unavailability_visible() {
    let dir = tempfile::tempdir().unwrap();
    let trace = converted(dir.path(), &fixture("activity-trace.json"), None);
    let value = run(&[&trace, "--json=findings", "--compact"]).json();
    assert_eq!(value["findings"]["status"], "partial", "{value}");
    assert!(value["findings"]["data"]["base_cp_us"].is_null());
    assert!(
        value["findings"]["limitations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str().unwrap().contains("no dependency graph"))
    );
}

#[test]
#[cfg(unix)]
fn a_closed_stdout_exits_successfully_without_panicking() {
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::process::Stdio;

    let (trace, _kept) = smoke();
    // Close the reader before spawning to avoid racing a short JSON
    // write. The real child sees EPIPE on its stdout descriptor.
    let (reader, writer) = UnixStream::pair().unwrap();
    drop(reader);
    let output = Command::new(bin())
        .args([&trace, "--json=longest", "--compact"])
        .stdout(Stdio::from(OwnedFd::from(writer)))
        .stderr(Stdio::piped())
        .output()
        .unwrap()
        .exited(0);
    assert!(!stderr(&output).contains("panicked"));
}

/// `retrace ctl` end to end, against a window that answers by rote: the binary finds the
/// window's socket, asks what its command line says, prints the answer, and exits by it.
/// What is not done is said in one way, whether the window says so or `retrace ctl` finds
/// it itself: `not done:` on standard output, or the JSON of such an answer.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn ctl_asks_the_window_and_exits_by_what_it_answered() {
    use std::os::unix::fs::PermissionsExt as _;
    use std::sync::Arc;
    use std::sync::Mutex;

    use retrace::drive;
    use retrace::drive::Reply;
    use retrace::drive::Request;

    // Straight in the temporary directory: the path of a socket has to fit in about a hundred
    // bytes.
    let dir = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let refused = drive::Refused(drive::Outside::Copy).to_string();
    let asked = Arc::new(Mutex::new(Vec::new()));
    let heard = asked.clone();
    let would_not = refused.clone();
    // Three pixels by two: red, green, blue over white, gray, black.
    #[rustfmt::skip]
    let picture = retrace::picture::Picture::new(3, 2, vec![
        255, 0, 0,       0, 255, 0,       0, 0, 255,
        255, 255, 255,   128, 128, 128,   0, 0, 0,
    ])
    .unwrap();
    let shown = picture.clone();
    let listening = drive::socket::listen_in(dir.path(), move |request, _| {
        let shots = heard
            .lock()
            .unwrap()
            .iter()
            .filter(|earlier| **earlier == Request::Shot)
            .count();
        heard.lock().unwrap().push(request.clone());
        match request {
            // the fifth time and the sixth, as a window that has no picture to give answers
            Request::Shot if shots == 4 || shots == 5 => Reply::failed("the window is covered"),
            // then twice as a window that would not do something on the way
            Request::Shot if shots >= 6 => Reply {
                refused: vec![would_not.clone()],
                ..drive::Shot::reply(&shown)
            },
            Request::Shot => drive::Shot::reply(&shown),
            Request::Hello => Reply::with(serde_json::json!({
                "program": "retrace",
                "protocol": drive::PROTOCOL,
                "pid": std::process::id(),
                "title": "retrace: a window by rote",
            })),
            Request::Look { .. } => Reply::with(serde_json::json!({
                "windows": [{
                    "title": "retrace: a window by rote",
                    "main": true,
                    "size": [800.0, 600.0],
                    "parts": [{
                        "ref": 4,
                        "depth": 0,
                        "role": "button",
                        "text": "Critical path",
                        "rect": [10.0, 20.0, 80.0, 18.0],
                        "pressable": true,
                    }],
                }],
                "left_out": 0,
            })),
            Request::Click { target, .. } if target.text.as_deref() == Some("Copy command") => {
                Reply {
                    refused: vec![would_not.clone()],
                    ..Reply::said("pressed button \u{201c}Copy command\u{201d}")
                }
            }
            Request::Click { .. } => Reply::said("pressed button \u{201c}Critical path\u{201d}"),
            Request::Select { action } => Reply::failed(format!(
                "no action has \u{201c}{action}\u{201d} in its name"
            )),
            Request::State => Reply::with(serde_json::json!({ "showing": "nothing" })),
            _ => Reply::done(),
        }
    })
    .unwrap();
    let ctl = |args: &[&str]| {
        let args = [&["ctl"], args].concat();
        run_env(
            &args,
            &[(
                drive::socket::DIRECTORY_VARIABLE,
                dir.path().to_str().unwrap(),
            )],
        )
    };
    let last_asked = || asked.lock().unwrap().last().cloned().unwrap();
    let pid = std::process::id();

    let listed = ctl(&["windows"]).exited(0);
    assert_eq!(
        stdout(&listed),
        format!("{pid}  retrace: a window by rote\n")
    );

    let pressed = ctl(&["click", "Critical path"]).exited(0);
    assert_eq!(
        stdout(&pressed),
        "pressed button \u{201c}Critical path\u{201d}\n"
    );
    assert_eq!(
        last_asked(),
        Request::Click {
            target: drive::Target::from_word("Critical path").unwrap(),
            how: drive::Press::Part,
        }
    );

    // Done, and the window would not do something on the way: that has an exit code of its own.
    let copied = ctl(&["click", "--in=Details", "Copy command"]).exited(3);
    assert_eq!(
        stdout(&copied),
        format!("pressed button \u{201c}Copy command\u{201d}\nrefused: {refused}\n")
    );
    assert!(matches!(
        last_asked(),
        Request::Click { target, .. } if target.within.as_deref() == Some("Details")
    ));

    let selected = ctl(&["select", "clang"]).exited(1);
    assert_eq!(
        stdout(&selected),
        "not done: no action has \u{201c}clang\u{201d} in its name\n"
    );

    let looked = ctl(&["look"]).exited(0);
    let outline = stdout(&looked);
    assert!(
        outline.contains("@4 button \u{201c}Critical path\u{201d}"),
        "{outline}"
    );

    // The answer as it came, for a program to read.
    let state = ctl(&["--json", "state"]).exited(0);
    let reply: Reply = serde_json::from_str(stdout(&state).trim()).unwrap();
    assert_eq!(reply.result["showing"], "nothing");

    // A window is named by its process. The only one there is needs no naming.
    ctl(&[&format!("--window={pid}"), "state"]).exited(0);
    let no_such = "no window of process 1 can be driven: 'retrace ctl windows' lists the ones \
                   that can";
    let other = ctl(&["--window=1", "state"]).exited(1);
    assert_eq!(stdout(&other), format!("not done: {no_such}\n"));
    let other = ctl(&["--json", "--window=1", "state"]).exited(1);
    let reply: Reply = serde_json::from_str(stdout(&other).trim()).unwrap();
    assert_eq!(reply, Reply::failed(no_such));

    // Two windows, and none is named. The second listens and never answers: it is a window
    // all the same.
    let silent_socket = dir.path().join(format!("{}.sock", u32::MAX));
    let silent = std::os::unix::net::UnixListener::bind(&silent_socket).unwrap();
    let several = ctl(&["state"]).exited(1);
    assert_eq!(
        stdout(&several),
        format!(
            "not done: 2 windows can be driven: name one with --window=PID\n  \
             {pid}  retrace: a window by rote\n  \
             {}  (does not answer: it is busy, or it is stopped)\n",
            u32::MAX
        )
    );
    drop(silent);
    std::fs::remove_file(&silent_socket).unwrap();

    // What follows `ctl` is for the window, whatever it looks like to retrace itself.
    ctl(&["type", "--", "--help"]).exited(0);
    assert!(matches!(last_asked(), Request::Type { text, .. } if text == "--help"));

    // A file is named from where the program runs: the window is told where that is.
    let trace = fixture("smoke-trace.json");
    let (folder, name) = trace.rsplit_once('/').unwrap();
    Command::new(std::path::absolute(bin()).unwrap())
        .args(["ctl", "open", name])
        .env(drive::socket::DIRECTORY_VARIABLE, dir.path())
        .current_dir(folder)
        .output()
        .expect("binary runs")
        .exited(0);
    match last_asked() {
        Request::Open { what } => {
            assert!(std::path::Path::new(&what).is_absolute(), "{what}");
            assert!(what.ends_with(name), "{what}");
        }
        other => panic!("{other:?}"),
    }
    // What names no file is passed on as it is: a Command ID, say.
    ctl(&["open", "0f0e0d0c-0b0a-4000-8000-00000000000a"]);
    assert_eq!(
        last_asked(),
        Request::Open {
            what: "0f0e0d0c-0b0a-4000-8000-00000000000a".to_owned()
        }
    );

    // A picture of the window: the window hands it over, and this program writes the file.
    let out = tempfile::tempdir().unwrap();
    let file = out.path().join("window.png");
    let shot = ctl(&["shot", file.to_str().unwrap()]).exited(0);
    assert_eq!(
        stdout(&shot),
        format!("wrote {}: a picture of the window, 3x2\n", file.display())
    );
    assert_eq!(last_asked(), Request::Shot);
    assert_eq!(std::fs::read(&file).unwrap(), picture.png());

    let other_file = out.path().join("again.png");
    let shot = ctl(&["--json", "shot", other_file.to_str().unwrap()]).exited(0);
    let said: serde_json::Value = serde_json::from_str(stdout(&shot).trim()).unwrap();
    assert_eq!(
        said,
        serde_json::json!({
            "ok": true,
            "result": { "file": other_file, "width": 3, "height": 2 },
        })
    );
    assert_eq!(std::fs::read(&other_file).unwrap(), picture.png());

    // A file that cannot be written is said, with its name, as what is not done is said.
    let nowhere = out.path().join("no-such-folder").join("window.png");
    let not_written = format!(
        "the picture was not written to {}: ",
        nowhere.to_str().unwrap()
    );
    let shot = ctl(&["shot", nowhere.to_str().unwrap()]).exited(1);
    assert!(
        stdout(&shot).starts_with(&format!("not done: {not_written}")),
        "{}",
        stdout(&shot)
    );
    let shot = ctl(&["--json", "shot", nowhere.to_str().unwrap()]).exited(1);
    let reply: Reply = serde_json::from_str(stdout(&shot).trim()).unwrap();
    assert!(!reply.ok);
    let why = reply.error.as_deref().unwrap_or_default();
    assert!(why.starts_with(&not_written), "{why}");

    // A window that gives no picture: said as the window said it, and no file is written.
    let none = out.path().join("none.png");
    let shot = ctl(&["shot", none.to_str().unwrap()]).exited(1);
    assert_eq!(stdout(&shot), "not done: the window is covered\n");
    assert!(!none.exists());
    // For a program to read, it is the answer as it came, as for any other request.
    let shot = ctl(&["--json", "shot", none.to_str().unwrap()]).exited(1);
    let reply: Reply = serde_json::from_str(stdout(&shot).trim()).unwrap();
    assert_eq!(reply, Reply::failed("the window is covered"));
    assert!(!none.exists());

    // A picture, and the window would not do something on the way: what was refused is
    // said, and the exit code is that of any other request that was done so.
    //
    // The picture takes the place of the file that was there. It is written beside it and
    // moved over it, not written into it: under a second name of its own, the file that was
    // there is as it was. Nothing is left beside the files.
    std::fs::write(&file, "what was there").unwrap();
    let second_name = out.path().join("before.png");
    std::fs::hard_link(&file, &second_name).unwrap();
    let shot = ctl(&["shot", file.to_str().unwrap()]).exited(3);
    assert_eq!(
        stdout(&shot),
        format!(
            "wrote {}: a picture of the window, 3x2\nrefused: {refused}\n",
            file.display()
        )
    );
    assert_eq!(std::fs::read(&file).unwrap(), picture.png());
    assert_eq!(std::fs::read(&second_name).unwrap(), b"what was there");
    let shot = ctl(&["--json", "shot", other_file.to_str().unwrap()]).exited(3);
    let said: serde_json::Value = serde_json::from_str(stdout(&shot).trim()).unwrap();
    assert_eq!(
        said,
        serde_json::json!({
            "ok": true,
            "result": { "file": other_file, "width": 3, "height": 2 },
            "refused": [refused],
        })
    );
    let mut written: Vec<_> = std::fs::read_dir(out.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    written.sort();
    assert_eq!(written, ["again.png", "before.png", "window.png"]);

    let unknown = ctl(&["frobnicate"]).exited(2);
    assert!(
        stderr(&unknown).contains("frobnicate is not a command of retrace ctl")
            && stderr(&unknown).contains(drive::CTL_USAGE),
        "{}",
        stderr(&unknown)
    );

    // An option that is not one is a mistake, with or without a command: it is said, and no
    // manual is printed.
    let mistyped = ctl(&["--jsno"]).exited(2);
    assert_eq!(stdout(&mistyped), "");
    assert!(
        stderr(&mistyped).contains("--jsno is not an option of retrace ctl")
            && stderr(&mistyped).contains(drive::CTL_USAGE),
        "{}",
        stderr(&mistyped)
    );

    // The manual needs no window.
    let before = asked.lock().unwrap().len();
    for args in [&["help"][..], &[]] {
        let manual = ctl(args).exited(0);
        assert_eq!(stdout(&manual), drive::MANUAL);
    }
    assert_eq!(asked.lock().unwrap().len(), before);

    // With no window to ask, it says where it looked for one, and how to start one.
    drop(listening);
    let no_window = drive::no_window(dir.path());
    assert!(
        no_window.ends_with("Start one with: retrace --control [LOG | COMMAND ID]")
            && no_window.contains(dir.path().to_str().unwrap()),
        "{no_window}"
    );
    let nobody = ctl(&["state"]).exited(1);
    assert_eq!(stdout(&nobody), format!("not done: {no_window}\n"));
    let nobody = ctl(&["--json", "shot", "window.png"]).exited(1);
    let reply: Reply = serde_json::from_str(stdout(&nobody).trim()).unwrap();
    assert_eq!(reply, Reply::failed(no_window.as_str()));
    // A list of no windows is a list: nothing is listed, and why is said beside it.
    let listed = ctl(&["windows"]).exited(0);
    assert_eq!(stdout(&listed), "");
    assert!(stderr(&listed).contains(&no_window), "{}", stderr(&listed));
}

/// `--control` is for the window: with an output that opens none, it is a mistake.
#[test]
fn control_is_refused_where_no_window_opens() {
    let (trace, _kept) = smoke();
    let output = run(&[&trace, "--control", "--summary"]).exited(2);
    // where no window can be driven at all, that is what it says
    let why = if cfg!(any(target_os = "linux", target_os = "macos")) {
        "--control is for the window"
    } else {
        "a window can be driven on Linux and macOS only"
    };
    assert!(stderr(&output).contains(why), "{}", stderr(&output));
    let help = stdout(&run(&["--help"]));
    assert!(help.contains("--control") && help.contains("retrace ctl help"));
}

/// Runs the binary with a cache and a settings file of its own under `dir`, so that no run
/// can reach the cache or the settings of whoever runs the tests, whatever its arguments.
fn run_apart(dir: &std::path::Path, args: &[&str]) -> Output {
    let settings = dir.join("settings-of-the-test.toml");
    std::fs::write(&settings, "").unwrap();
    run_env(
        args,
        &[
            (
                "XDG_CACHE_HOME",
                &dir.join("xdg-cache").display().to_string(),
            ),
            ("RETRACE_CONFIG", &settings.display().to_string()),
        ],
    )
}

/// What a run printed, with what may differ between a build read in one pass and one read
/// by way of converted files put aside: the names of the files or of the log, how long
/// things took, and the lines that speak of the conversion itself.
fn build_printed(o: &Output, places: &[String]) -> (Option<i32>, String, String) {
    let plain = |text: String| {
        let text = places.iter().fold(text, |text, place| {
            // also as JSON writes it, with each `\` of a Windows path doubled
            let quoted = format!("{place:?}");
            text.replace(&quoted[1..quoted.len() - 1], "<the build>")
                .replace(place, "<the build>")
        });
        text.lines()
            .filter(|line| {
                !line.starts_with("retrace: converting ")
                    && !line.starts_with("retrace: reusing cached conversion ")
                    && !line.starts_with("retrace: reading the event log in one pass")
                    && !line.contains("recorded command/output evidence")
            })
            .map(|line| {
                // the summary's `load 0.05s`, `stitch 0.03s` and `chain  0.00s`
                line.split(" | ")
                    .map(|part| {
                        let timed = ["load ", "stitch ", "chain "].iter().any(|what| {
                            part.strip_prefix(what)
                                .and_then(|rest| rest.trim_start().strip_suffix('s'))
                                .is_some_and(|number| number.parse::<f64>().is_ok())
                        });
                        if timed { "<a time>" } else { part }
                    })
                    .collect::<Vec<_>>()
                    .join(" | ")
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let out = stdout(o);
    let out = match serde_json::from_str::<serde_json::Value>(&out) {
        Ok(mut json) => {
            json["health"]["data"]["parse_ms"].take();
            json["health"]["data"]["index_ms"].take();
            serde_json::to_string_pretty(&json).unwrap()
        }
        Err(_) => out,
    };
    (o.status.code(), plain(out), plain(stderr(o)))
}

/// The `buck2 test` command of the fixtures that built two actions before it ran its tests.
const BUILT_AND_TESTED: retrace::ingest::testlog::TestCommand =
    retrace::ingest::testlog::TestCommand {
        actions: true,
        torn: false,
    };

/// A query that waited for another command and ran no action has the report of a command, and
/// its trace says how many rows the command's own steps have. An install has them beside its
/// actions, and what is said of its actions is what is said with no step.
#[test]
fn the_steps_of_a_command_are_counted_in_the_json_and_are_no_actions() {
    use retrace::ingest::testlog;
    use serde_json::json;
    let d = tempfile::tempdir().unwrap();
    let out_flag = format!("--out={}", d.path().join("converted").display());
    let printed = |log: &str, mode: &[&str]| {
        let mut args = vec![log, out_flag.as_str()];
        args.extend_from_slice(mode);
        run_apart(d.path(), &args).exited(0)
    };
    let row_of = |stats: &str, key: &str| {
        stats
            .lines()
            .find_map(|line| line.strip_prefix(key)?.strip_prefix("  "))
            .map(|said| said.trim_start().to_owned())
    };

    let waited = d.path().join("waited");
    std::fs::create_dir(&waited).unwrap();
    let log = testlog::command_steps_log(&waited, testlog::CommandSteps::Waited)
        .display()
        .to_string();
    let json = printed(&log, &["--json=overview", "--compact"]).json();
    let trace = &json["trace"];
    // the wait and the build of the query's universe
    assert_eq!(trace["steps"], json!({"rows": 2, "left_out": 0}));
    assert_eq!(
        (&trace["actions"], &trace["span_us"], &trace["failed"]),
        (&json!(0), &json!(0), &json!(0))
    );
    let stats = stdout(&printed(&log, &["--stats"]));
    assert_eq!(
        row_of(&stats, "Command"),
        Some("cquery".to_owned()),
        "{stats}"
    );
    assert_eq!(
        row_of(&stats, "Command span"),
        Some("240.00s".to_owned()),
        "{stats}"
    );
    assert!(
        stats.contains("\nAction analyses    not applicable: "),
        "{stats}"
    );
    // each part of the command's own work has its row: the report has nothing to say of
    // rows that are left out
    assert_eq!(row_of(&stats, "Command's own work"), None, "{stats}");
    let summary = stdout(&printed(&log, &["--summary"]));
    assert!(
        summary.contains(": 0 actions (0 cache hits, 0 failed) | span 0.0s | 0 lanes | run "),
        "{summary}"
    );

    let installed = d.path().join("installed");
    std::fs::create_dir(&installed).unwrap();
    let log = testlog::command_steps_log(&installed, testlog::CommandSteps::Installed)
        .display()
        .to_string();
    let json = printed(&log, &["--json=overview", "--compact"]).json();
    let trace = &json["trace"];
    assert_eq!(trace["steps"], json!({"rows": 5, "left_out": 0}));
    // the two actions, from the start of the first to the end of the second
    assert_eq!(
        (&trace["actions"], &trace["span_us"]),
        (&json!(2), &json!(9_000_000))
    );
    let stats = stdout(&printed(&log, &["--stats"]));
    assert_eq!(
        row_of(&stats, "Actions run"),
        Some("2 actions (one buck2 daemon)".to_owned()),
        "{stats}"
    );
    assert_eq!(row_of(&stats, "Command's own work"), None, "{stats}");
    let summary = stdout(&printed(&log, &["--summary"]));
    assert!(
        summary.contains(": 2 actions (0 cache hits, 0 failed) | span 9.0s | 1 lanes | run "),
        "{summary}"
    );
}

/// What buck2's memory-pressure scheduler did to the commands of a build is in the report,
/// the summary and the JSON: see `testlog::memory_pressure_log` for what the log has. A log
/// with no event of the scheduler has none of it.
#[test]
fn what_the_memory_pressure_scheduler_did_is_in_the_stats_the_summary_and_the_json() {
    use retrace::ingest::testlog;
    use serde_json::json;
    const S: i64 = 1_000_000;
    const GIB: u64 = 1 << 30;
    let d = tempfile::tempdir().unwrap();
    let log = testlog::memory_pressure_log(d.path()).display().to_string();
    let out_flag = format!("--out={}", d.path().join("converted").display());
    let printed = |log: &str, mode: &[&str]| {
        let mut args = vec![log, out_flag.as_str()];
        args.extend_from_slice(mode);
        run_apart(d.path(), &args).exited(0)
    };
    let row_of = |stats: &str, key: &str| {
        stats
            .lines()
            .find_map(|line| line.strip_prefix(key)?.strip_prefix("  "))
            .map(|said| said.trim_start().to_owned())
    };
    let did = "buck2 held back 1 command before it started, killed 1 that was running, to \
               run it again, and froze 1 for 12.0s (memory pressure)";
    let held = format!(
        "{did}. They were held for 40.2s in all; 8.0s of running was discarded. 2 more \
         decisions are about commands that this log has no row for: another command of the \
         same daemon, or one with no recorded end. 1 more decision names a command that \
         several rows ran at that time, and was given to none. 1 decision has no \
         counterpart in the log, and made no hold. 1 event was of another command, and was \
         not read. 1 event was of a kind that is not known here. The most memory charged to \
         buck2 and what it ran was 48.0 GiB, of which 12.0 GiB was file cache that the \
         kernel can drop (the highest in 13 events of the scheduler)."
    );

    let stats = stdout(&printed(&log, &["--stats"]));
    assert_eq!(
        row_of(&stats, "Memory holds"),
        Some(held.clone()),
        "{stats}"
    );
    // after what the report says of the tests
    let keys: Vec<&str> = stats
        .lines()
        .filter_map(|line| line.split_once("  ").map(|(key, _)| key))
        .collect();
    let at = keys.iter().position(|key| *key == "Tests").unwrap();
    assert_eq!(keys[at + 1], "Memory holds", "{stats}");

    let summary = stdout(&printed(&log, &["--summary"]));
    let lines: Vec<&str> = summary
        .lines()
        .map(|line| line.split_once(".retrace: ").map_or(line, |(_, said)| said))
        .collect();
    assert!(
        lines.contains(&format!("{did} | held 40.2s | 8.0s of running discarded").as_str()),
        "{summary}"
    );

    let json = printed(&log, &["--json=overview", "--compact"]).json();
    assert_eq!(
        json["trace"]["guard"],
        json!({
            "version": 1, "readings": 3, "decisions": 9, "unmatched": 3, "ambiguous": 1,
            "unpaired": 1, "other_command": 1, "unknown": 1, "delayed_start": 1, "killed": 1,
            "frozen": 1, "actions": 2, "tests": 1, "held_us": 40 * S + S / 5,
            "frozen_us": 12 * S, "discarded_us": 8 * S, "peak_memory": 48 * GIB,
            "peak_memory_cache": 12 * GIB, "peak_memory_of": 13,
        })
    );
    let rows = json["overview"]["data"].as_array().unwrap();
    let said = rows.iter().find(|row| row["key"] == "Memory holds");
    assert_eq!(said.map(|row| &row["value"]), Some(&json!(held)));

    // the detail of the action that was held back before it started
    let detail = printed(
        &log,
        &[
            "--json=action-detail",
            "--action=t1 (cxx_compile)",
            "--compact",
        ],
    )
    .json();
    let data = &detail["action_detail"]["data"];
    let rows = data["rows"].as_array().unwrap();
    let said = rows.iter().find(|row| row["key"] == "Memory hold");
    assert_eq!(
        said.map(|row| &row["value"]),
        Some(&json!(
            "held for 8.0s before it started, until 11.0s into the command"
        ))
    );
    let lines = data["stage_lines"].as_array().unwrap();
    let hold = lines.iter().find(|line| line["stage"] == "memory_hold_us");
    assert_eq!(
        hold.map(|line| &line["provenance"]),
        Some(&json!(
            "from the recorded decisions of buck2's memory-pressure scheduler"
        ))
    );
    let spans = data["activity"]["spans"].as_array().unwrap();
    let held_span = json!({
        "name": "Guard.DelayedStart", "label": "held for memory (before start)",
        "lane": "Held by buck2", "start_offset_us": 2 * S, "end_offset_us": 10 * S,
        "cancelled": false,
    });
    assert!(spans.contains(&held_span), "{spans:?}");
    // the hold is time that is accounted for: all that is left is the last second
    assert_eq!(data["activity"]["uncovered_us"], S);

    // A log with no event of the scheduler does not say that nothing was held: there is no
    // row, no line and no key.
    let silent = d.path().join("silent");
    std::fs::create_dir(&silent).unwrap();
    let log = testlog::test_command_log(&silent, BUILT_AND_TESTED)
        .display()
        .to_string();
    let stats = stdout(&printed(&log, &["--stats"]));
    assert_eq!(row_of(&stats, "Memory holds"), None, "{stats}");
    assert!(row_of(&stats, "Tests").is_some(), "{stats}");
    let summary = stdout(&printed(&log, &["--summary"]));
    assert!(!summary.contains("buck2 held"), "{summary}");
    let json = printed(&log, &["--json=overview", "--compact"]).json();
    assert!(json["trace"]["guard"].is_null());
    assert!(json["trace"]["tests"].is_object());
}

/// What a `buck2 test` command's tests were is in the report, the summary and the JSON, and
/// what those say of its actions is what they say with no test.
#[test]
fn the_tests_of_a_test_command_are_in_the_stats_the_summary_and_the_json() {
    use retrace::ingest::testlog;
    use serde_json::json;
    let d = tempfile::tempdir().unwrap();
    let log = testlog::test_command_log(d.path(), BUILT_AND_TESTED)
        .display()
        .to_string();
    let out_flag = format!("--out={}", d.path().join("converted").display());
    let printed = |mode: &[&str]| {
        let mut args = vec![log.as_str(), out_flag.as_str()];
        args.extend_from_slice(mode);
        run_apart(d.path(), &args).exited(0)
    };
    let ran = "4 test processes ran 6 test cases (3 passed, 1 failed, 1 skipped, 1 with no \
               result); 1 test listing";
    let figure = retrace::analyses::TEST_MEMORY_IS;
    let tests = format!(
        "{ran}. Processes ran from 35.0s into the command to 79.0s into it, up to 3 at once. \
         They ran for 46.0s together; their test cases took 25.0s. They waited 13.0s for a \
         local slot. Of the 3 test processes whose memory the log has, the largest took 20.0 \
         MiB and half of them 10.0 MiB or more. {figure} 1 more test result (omitted) matched \
         no test process. 2 results (1 passed, 1 listing succeeded) are of a whole process or \
         listing, and are not among the test cases above."
    );
    let total = "100.00s  (first-to-last action: 4.00s; first test listing to last test process: \
                 70.0s; remaining time is outside both)";

    let stats = stdout(&printed(&["--stats"]));
    let row = |key: &str| {
        stats
            .lines()
            .find_map(|line| line.strip_prefix(key)?.strip_prefix("  "))
            .map(str::trim_start)
            .unwrap_or_else(|| panic!("--stats has no row {key}: {stats}"))
    };
    assert_eq!(row("Tests"), tests);
    assert_eq!(row("Test session"), "https://example.com/tests/7");
    assert_eq!(row("Total time"), total);
    assert_eq!(row("Actions run"), "2 actions (one buck2 daemon)");
    assert!(
        row("Result").ends_with("; 1 failed test case(s)"),
        "{stats}"
    );

    let summary = stdout(&printed(&["--summary"]));
    let lines: Vec<&str> = summary
        .lines()
        .map(|line| line.split_once(".retrace: ").map_or(line, |(_, said)| said))
        .collect();
    assert_eq!(
        lines[0],
        format!(
            "2 actions (1 cache hits, 0 failed) | span 4.0s | 2 lanes | run {}",
            testlog::RUN_ID
        )
    );
    assert_eq!(
        lines.get(1).copied(),
        Some(format!("{ran} | first test listing to last test process 70.0s").as_str())
    );

    let json = printed(&["--json=overview", "--compact"]).json();
    let trace = &json["trace"];
    assert_eq!(
        (&trace["actions"], &trace["cache_hits"], &trace["failed"]),
        (&json!(2), &json!(1), &json!(0))
    );
    assert_eq!(trace["span_us"], 4_000_000);
    let t0 = trace["t0_abs_us"].as_i64().unwrap();
    assert_eq!(
        trace["tests"],
        json!({
            "processes": 4, "listings": 1, "cases": 6,
            "statuses": {"fail": 1, "pass": 3, "skip": 1},
            "case_us": 25_000_000, "unattributed": 1, "whole": 2,
            "whole_statuses": {"listing_success": 1, "pass": 1},
            "unattributed_statuses": {"omitted": 1},
            "start_us": t0 + 10_000_000, "end_us": t0 + 80_000_000,
            "process_start_us": t0 + 30_000_000, "process_end_us": t0 + 80_000_000,
            "ran_start_us": t0 + 35_000_000, "ran_end_us": t0 + 79_000_000,
            "at_once": 3, "process_us": 46_000_000, "local_queue_us": 13_000_000,
            "session": "https://example.com/tests/7", "session_id": "7", "exit": 32,
        })
    );
    let rows = json["overview"]["data"].as_array().unwrap();
    let value = |key: &str| {
        rows.iter()
            .find(|row| row["key"] == key)
            .and_then(|row| row["value"].as_str())
    };
    assert_eq!(value("Tests"), Some(tests.as_str()));
    assert_eq!(value("Total time"), Some(total));

    // A command that ran tests and built nothing has no action to report on: its report
    // is of the command, and says what its tests were.
    let tests_only = d.path().join("tests-only");
    std::fs::create_dir(&tests_only).unwrap();
    let log = testlog::test_command_log(&tests_only, testlog::TestCommand::default())
        .display()
        .to_string();
    let stats = stdout(&run_apart(&tests_only, &[&log, &out_flag, "--stats"]).exited(0));
    assert!(
        stats.contains(&format!(
            "\nTests              {ran}. Processes ran from 35.0s into the command "
        )),
        "{stats}"
    );
    assert!(
        stats.contains("\nAction analyses    not applicable: "),
        "{stats}"
    );
    // The report of a command has rows of its own, and none of the rows that the overview
    // of a command with actions has for its time and its result: `docs/contract.md` says so.
    let has = |key: &str| {
        stats
            .lines()
            .any(|line| line.starts_with(&format!("{key}  ")))
    };
    for key in [
        "Command ID",
        "Invocation",
        "Outcome",
        "Command span",
        "Tests",
        "Test session",
    ] {
        assert!(has(key), "{key}: {stats}");
    }
    for key in ["Total time", "Result", "Actions run", "Action wall sum"] {
        assert!(!has(key), "{key}: {stats}");
    }
    let json = run_apart(&tests_only, &[&log, &out_flag, "--json=overview"]).json();
    assert_eq!(json["trace"]["actions"], 0);
    assert_eq!(json["trace"]["tests"]["processes"], 4);
    let keys: Vec<&str> = json["overview"]["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["key"].as_str())
        .collect();
    assert!(
        keys.contains(&"Tests") && keys.contains(&"Command span"),
        "{keys:?}"
    );
    assert!(
        !keys.contains(&"Total time") && !keys.contains(&"Result"),
        "{keys:?}"
    );

    // a command that ran no test says nothing of tests
    let plain = d.path().join("plain");
    std::fs::create_dir(&plain).unwrap();
    let log = testlog::demo_log(&plain, Some(1), true, true)
        .display()
        .to_string();
    let stats = stdout(&run_apart(&plain, &[&log, &out_flag, "--stats"]).exited(0));
    assert!(
        !stats.contains("\nTests ") && !stats.contains("test case"),
        "{stats}"
    );
    assert!(
        stats.contains("; remaining time is outside that action window)"),
        "{stats}"
    );
    let summary = stdout(&run_apart(&plain, &[&log, &out_flag, "--summary"]).exited(0));
    assert!(
        !summary.contains("test process") && !summary.contains("test listing"),
        "{summary}"
    );
    let json = run_apart(&plain, &[&log, &out_flag, "--json=overview"]).json();
    assert!(json["trace"].get("tests").is_none());
}

#[test]
fn no_cache_prints_what_the_converted_files_print_and_writes_nothing() {
    use retrace::ingest::testlog;
    let d = tempfile::tempdir().unwrap();
    let room = |name: &str| {
        let room = d.path().join(name);
        std::fs::create_dir_all(&room).unwrap();
        room
    };
    // a plain build, one of cache hits, one whose log is torn, one with no graph recorded,
    // a command that ran no action, with its phases and without, and a command that ran
    // tests, after it built and with nothing to build
    let logs = [
        testlog::demo_log(&room("plain"), Some(1), true, true),
        testlog::cache_hit_log(&room("cache-hits")),
        testlog::torn_log_with_start_stamp(&room("torn"), 1),
        testlog::demo_log(&room("no-graph"), None, false, true),
        testlog::command_only_log(&room("command"), testlog::CommandOnlyResult::Success, true),
        testlog::command_only_log(&room("failed"), testlog::CommandOnlyResult::Error, false),
        testlog::test_command_log(&room("tests"), BUILT_AND_TESTED),
        testlog::test_command_log(&room("tests-only"), testlog::TestCommand::default()),
    ];
    for log in &logs {
        let room = log.parent().unwrap();
        let log_arg = log.display().to_string();
        let out = room.join("converted");
        let out_flag = format!("--out={}", out.display());
        // the cache is this test's own, and --no-cache has to leave it alone
        std::fs::write(room.join("settings-of-the-test.toml"), "").unwrap();
        let before: Vec<_> = std::fs::read_dir(room)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        for mode in [
            &["--summary"][..],
            &["--stats"],
            &["--json", "--compact"],
            &["--json=overview,critical-path", "--phases"],
        ] {
            let mut args = vec![log_arg.as_str(), "--no-cache"];
            args.extend_from_slice(mode);
            let once = run_apart(room, &args);
            assert!(
                stderr(&once).starts_with("retrace: reading the event log in one pass"),
                "{}",
                stderr(&once)
            );
            let after: Vec<_> = std::fs::read_dir(room)
                .unwrap()
                .map(|e| e.unwrap().path())
                .collect();
            assert_eq!(
                after, before,
                "{log_arg} {mode:?}: --no-cache wrote something"
            );

            let mut args = vec![log_arg.as_str(), out_flag.as_str()];
            args.extend_from_slice(mode);
            let cached = run_apart(room, &args);
            let mut places: Vec<String> = std::fs::read_dir(&out)
                .unwrap()
                .map(|e| e.unwrap().path().display().to_string())
                .collect();
            places.sort_by_key(|place| std::cmp::Reverse(place.len()));
            places.push(log_arg.clone());
            let (once, cached) = (
                build_printed(&once, &places),
                build_printed(&cached, &places),
            );
            assert_eq!(once.0, Some(0), "{log_arg} {mode:?}: {}", once.2);
            assert!(once.1.len() > 40, "{log_arg} {mode:?} printed: {}", once.1);
            assert_eq!(once, cached, "{log_arg} {mode:?}");
            std::fs::remove_dir_all(&out).unwrap();
        }
    }

    // A log that cannot be converted is refused with the same words and the same exit code.
    let only_started = room("only-started");
    let id = testlog::RUN_ID;
    let log = only_started.join(format!("20261120-090000_build_{id}_events.pb"));
    let start = testlog::Start {
        args: &["buck2", "build", "//demo:lib"],
        working_dir: "/repo",
        at: std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000),
        user: None,
    };
    testlog::invocation_only_log(&log, id, &start);
    let log_arg = log.display().to_string();
    let out = only_started.join("converted");
    let out_flag = format!("--out={}", out.display());
    let places = [
        out.join(format!("{id}.retrace")).display().to_string(),
        log_arg.clone(),
    ];
    let once = run_apart(&only_started, &[&log_arg, "--summary", "--no-cache"]);
    let cached = run_apart(&only_started, &[&log_arg, "--summary", &out_flag]);
    let (once, cached) = (
        build_printed(&once, &places),
        build_printed(&cached, &places),
    );
    assert_eq!(once.0, Some(2), "{}", once.2);
    assert!(
        once.2.contains("<the build>: no completed actions"),
        "{}",
        once.2
    );
    assert_eq!(once, cached);

    // A limit on the input that the log is under and its converted trace is over refuses
    // the converted trace. One pass holds the limit against the log alone: it reads the
    // build, until the limit is under the log.
    let over = room("over-the-limit");
    let log = testlog::many_actions_log(&over);
    let log_arg = log.display().to_string();
    let out_flag = format!("--out={}", over.join("converted").display());
    let log_bytes = std::fs::metadata(&log).unwrap().len();
    for (way, limit, refused) in [
        ("--no-cache", log_bytes + 1, false),
        ("--no-cache", log_bytes - 1, true),
        (out_flag.as_str(), log_bytes + 1, true),
    ] {
        let limit_flag = format!("--max-input-bytes={limit}");
        let o = run_apart(&over, &[&log_arg, "--summary", &limit_flag, way]);
        let said = format!("bytes, over the {limit} byte input cap");
        assert_eq!(stderr(&o).contains(&said), refused, "{way}: {}", stderr(&o));
        assert_eq!(o.status.code(), Some(if refused { 2 } else { 0 }), "{way}");
        assert_eq!(stdout(&o).is_empty(), refused, "{way}");
        // and without the limit, the same build is read
        let o = run_apart(&over, &[&log_arg, "--summary", way]);
        assert_eq!(o.status.code(), Some(0), "{way}: {}", stderr(&o));
    }
}

#[test]
fn a_log_prints_the_same_the_first_time_it_is_opened_and_every_time_after() {
    use retrace::ingest::testlog;
    let d = tempfile::tempdir().unwrap();
    let room = |name: &str| {
        let room = d.path().join(name);
        std::fs::create_dir_all(&room).unwrap();
        room
    };
    // A plain build, one of more actions than a thread makes rows of at a time, one
    // whose log is torn: its conversion is not kept, so it is converted each time. And a
    // command that built and then ran tests.
    let logs = [
        (testlog::demo_log(&room("plain"), Some(1), true, true), true),
        (testlog::many_actions_log(&room("many")), true),
        (testlog::torn_log_with_start_stamp(&room("torn"), 1), false),
        (
            testlog::test_command_log(&room("tests"), BUILT_AND_TESTED),
            true,
        ),
    ];
    for (log, kept) in &logs {
        let room = log.parent().unwrap();
        let log_arg = log.display().to_string();
        let out = room.join("converted");
        let out_flag = format!("--out={}", out.display());
        for mode in [
            &["--summary"][..],
            &["--stats"],
            &["--json", "--compact"],
            // one action's whole row, which is read from the trace file by its place
            &["--json=action-detail", "--action=action:2", "--compact"],
        ] {
            let mut args = vec![log_arg.as_str(), out_flag.as_str()];
            args.extend_from_slice(mode);
            // The first open converts the log, and prints what the conversion hands over
            // as it has it in memory. The second reads the files of the conversion.
            let first = run_apart(room, &args);
            assert!(
                stderr(&first).contains("retrace: converting "),
                "{log_arg} {mode:?}: {}",
                stderr(&first)
            );
            let again = run_apart(room, &args);
            assert_eq!(
                stderr(&again).contains("retrace: reusing cached conversion "),
                *kept,
                "{log_arg} {mode:?}: {}",
                stderr(&again)
            );
            let mut places: Vec<String> = std::fs::read_dir(&out)
                .unwrap()
                .map(|e| e.unwrap().path().display().to_string())
                .collect();
            places.sort_by_key(|place| std::cmp::Reverse(place.len()));
            places.push(log_arg.clone());
            let (first, again) = (
                build_printed(&first, &places),
                build_printed(&again, &places),
            );
            assert_eq!(first.0, Some(0), "{log_arg} {mode:?}: {}", first.2);
            assert!(
                first.1.len() > 40,
                "{log_arg} {mode:?} printed: {}",
                first.1
            );
            assert_eq!(first, again, "{log_arg} {mode:?}");
            std::fs::remove_dir_all(&out).unwrap();
        }
    }
}

#[test]
fn no_cache_prints_the_stamp_and_the_action_that_a_conversion_does() {
    let d = tempfile::tempdir().unwrap();
    let log = retrace::ingest::testlog::demo_log(d.path(), Some(1), true, true);
    let log_arg = log.display().to_string();
    let out_flag = format!("--out={}", d.path().join("converted").display());
    let json = |args: &[&str]| {
        let o = run_apart(d.path(), args);
        assert_eq!(o.status.code(), Some(0), "{args:?}: {}", stderr(&o));
        serde_json::from_str::<serde_json::Value>(&stdout(&o)).unwrap()
    };
    // the stamp is of the log and of how it is converted, so it is the same one
    let cached = json(&[&log_arg, "--json=overview", &out_flag]);
    let once = json(&[&log_arg, "--json=overview", "--no-cache"]);
    let stamp = once["trace"]["capture"].as_str().unwrap();
    assert!(stamp.starts_with("retrace-v2-"), "{stamp}");
    assert_eq!(once["trace"]["capture"], cached["trace"]["capture"]);
    let with_phases = json(&[&log_arg, "--json=overview", "--no-cache", "--phases"]);
    assert_ne!(with_phases["trace"]["capture"], once["trace"]["capture"]);
    // what stands for a path is the log, as it was named
    assert_eq!(once["trace"]["path"], log_arg.as_str());
    assert_eq!(once["trace"]["graph"]["path"], log_arg.as_str());

    // one action's detail, asked for by its name
    let name = cached["trace"]["path"].as_str().unwrap();
    let trace = retrace::ingest::testlog::rows_text(std::path::Path::new(name));
    let row: serde_json::Value = trace
        .lines()
        .filter_map(|line| serde_json::from_str(line.trim_end_matches(',')).ok())
        .find(|row: &serde_json::Value| row["ph"] == "X" && row["cat"] != "phase")
        .expect("the trace has an action");
    let action = format!("--action={}", row["name"].as_str().unwrap());
    let cached = json(&[&log_arg, "--json=action-detail", &action, &out_flag]);
    let once = json(&[&log_arg, "--json=action-detail", &action, "--no-cache"]);
    assert_eq!(once["action_detail"]["status"], "available", "{once}");
    assert_eq!(once["action_detail"], cached["action_detail"]);
}

#[test]
fn no_cache_refuses_what_it_cannot_do_and_says_why() {
    let d = tempfile::tempdir().unwrap();
    let log = retrace::ingest::testlog::demo_log(d.path(), Some(1), true, true);
    let log_arg = log.display().to_string();
    let out_flag = format!("--out={}", d.path().join("converted").display());
    // made before the listing, so that the two listings can be held equal
    run_apart(d.path(), &["--version"]);
    let before: Vec<_> = std::fs::read_dir(d.path())
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    for (args, why) in [
        (
            &["a-kept.retrace", "--summary", "--no-cache"][..],
            "--no-cache applies to event logs and Command IDs; a conversion is read as it is",
        ),
        (
            &[&log_arg, "--no-cache"],
            "--no-cache needs --json, --stats or --summary; the window opens converted files",
        ),
        (
            &[&log_arg, "--summary", "--no-cache", &out_flag],
            "--no-cache writes no files, so --out has nothing to name; choose one of them",
        ),
        (
            &[
                &log_arg,
                "--json=action-detail",
                "--action=action:0",
                "--no-cache",
            ],
            "--no-cache finds an action by its exact name (--action=<name>); action:N is a row number in a converted trace",
        ),
    ] {
        let o = run_apart(d.path(), args);
        assert_eq!(o.status.code(), Some(2), "{args:?}: {}", stderr(&o));
        assert_eq!(stderr(&o).trim_end(), format!("retrace: {why}"), "{args:?}");
        assert_eq!(stdout(&o), "", "{args:?}");
    }
    // `retrace ingest` writes files: it has no such option
    let o = run_apart(d.path(), &["ingest", &log_arg, "--no-cache"]);
    assert_eq!(o.status.code(), Some(2), "{}", stderr(&o));
    assert!(
        stderr(&o).contains("unexpected argument '--no-cache'"),
        "{}",
        stderr(&o)
    );
    assert_eq!(stdout(&o), "");
    let after: Vec<_> = std::fs::read_dir(d.path())
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(after, before, "a refusal converts nothing");

    // every one of them is in --help
    let help = stdout(&run_apart(d.path(), &["--help"]));
    let said = help.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        said.contains("Not with a conversion, --out or --action=action:N"),
        "{said}"
    );
    assert!(said.contains("For --json, --stats and --summary"), "{said}");
}
