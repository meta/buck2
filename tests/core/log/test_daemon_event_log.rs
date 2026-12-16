/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::path::Path;

use buck2_e2e::prelude::*;
use buck2_e2e::utils::filter_events;
use buck2_e2e::utils::json_get;
use serde_json::Value;

const WRITTEN_BY_DAEMON: &str = "--setting=event_log.written_by_daemon=true";

/// The events of the last command's event log, or none while there is no log to read.
async fn events(buck: &Buck) -> Vec<Value> {
    let Ok(shown) = buck.log(&["show"]).await else {
        return Vec::new();
    };
    shown
        .stdout
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// The last command's event log. It is whole when the command returns: the daemon finishes it
/// after it has sent the command's result, and the client waits for that.
async fn finished_log(buck: &Buck) -> Vec<Value> {
    let log = events(buck).await;
    assert!(
        log.last().is_some_and(|e| e.get("Result").is_some()),
        "The event log does not end with the command's result"
    );
    log
}

/// A command that asks the daemon for the event log has one log, where the client's would be,
/// and it holds the command from its start to its result.
#[buck_test(write_invocation_record = true)]
async fn test_daemon_writes_the_event_log(buck: &Buck) -> anyhow::Result<()> {
    let built = buck.build(&[WRITTEN_BY_DAEMON]).await?;

    let log = finished_log(buck).await;
    let has = |path: &[&str]| log.iter().any(|e| json_get(e, path).is_some());
    assert!(has(&["Event", "data", "SpanStart", "data", "Command"]));
    assert!(has(&["Event", "data", "SpanEnd", "data", "Command"]));
    // What the client sends the daemon about itself is in the log too.
    assert!(has(&["Event", "data", "Instant", "data", "ClientSnapshot"]));

    let path = log
        .iter()
        .find_map(|e| {
            let path = ["Event", "data", "Instant", "data", "DaemonEventLog", "path"];
            json_get(e, &path)?.as_str()
        })
        .expect("the log says where the daemon writes it");
    let logs: Vec<_> = std::fs::read_dir(Path::new(path).parent().unwrap())?
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| path.to_string_lossy().ends_with("_events.pb.zst"))
        .collect();
    assert_eq!(logs, [Path::new(path)]);

    // The daemon says how much of the log it had written when it sent the result, which is
    // not all of it, and the client records that.
    let said = log.last().unwrap()["Result"]["event_log_size_bytes"].as_u64();
    let file_bytes = std::fs::metadata(path)?.len();
    assert!(said.is_some_and(|said| 0 < said && said <= file_bytes));
    let record = built.invocation_record()?;
    assert_eq!(record["compressed_event_log_size_bytes"].as_u64(), said);

    // And the most that waited to be written to the log, which is at least an event.
    let peak = log.last().unwrap()["Result"]["event_log_peak_queued_bytes"].as_u64();
    assert!(peak.is_some_and(|peak| peak > 0));
    assert_eq!(record["event_log_peak_queued_bytes"].as_u64(), peak);
    Ok(())
}

/// The size of the window of the zstd stream that the last command's event log is, as its
/// power of two. A stream has a smaller window the lower the level it is compressed at.
async fn zstd_window_log(buck: &Buck) -> anyhow::Result<u8> {
    let path = buck.log(&["path"]).await?;
    let log = std::fs::read(path.stdout.trim())?;
    // After the magic number and the frame header descriptor.
    Ok(10 + (log[5] >> 3))
}

/// The daemon writes its log at a lower level of compression than the client writes one at,
/// and says that it does, for the client to have the log compressed again when it is uploaded.
#[buck_test]
async fn test_daemon_says_that_its_log_is_recompressed(buck: &Buck) -> anyhow::Result<()> {
    buck.build(&[]).await?;
    let client_window = zstd_window_log(buck).await?;

    buck.build(&[WRITTEN_BY_DAEMON]).await?;
    let said = filter_events(
        buck,
        &[
            "Event",
            "data",
            "Instant",
            "data",
            "DaemonEventLog",
            "recompressed_for_upload",
        ],
    )
    .await?;
    assert_eq!(said, [Value::Bool(true)]);
    let daemon_window = zstd_window_log(buck).await?;
    assert!(
        daemon_window < client_window,
        "the daemon's log has a window of 2^{daemon_window}, the client's of 2^{client_window}"
    );
    Ok(())
}

#[buck_test]
async fn test_client_writes_the_event_log_unasked(buck: &Buck) -> anyhow::Result<()> {
    buck.build(&[]).await?;

    let daemon_event_log = filter_events(
        buck,
        &["Event", "data", "Instant", "data", "DaemonEventLog"],
    )
    .await?;
    assert!(daemon_event_log.is_empty());
    assert!(!events(buck).await.is_empty());
    Ok(())
}

/// A command that is told to write no event log does not ask the daemon for one either.
#[buck_test]
async fn test_no_event_log(buck: &Buck) -> anyhow::Result<()> {
    buck.build(&["--no-event-log", WRITTEN_BY_DAEMON]).await?;

    let log_dir = buck.cwd().join("buck-out").join("v2").join("log");
    let logs = std::fs::read_dir(log_dir)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| name.ends_with("_events.pb.zst"))
        .count();
    assert_eq!(logs, 0);
    Ok(())
}

/// A daemon that cannot open the log reports that to the command the log is of, under that
/// command's soft error policy, and the command goes on without an event log. The daemon here
/// was started by a command with another policy.
#[buck_test(allow_soft_errors = true)]
async fn test_daemon_reports_a_log_it_cannot_open(buck: &Buck) -> anyhow::Result<()> {
    // A file where the log directory goes.
    let buck_out = buck.cwd().join("buck-out").join("v2");
    std::fs::create_dir_all(&buck_out)?;
    std::fs::write(buck_out.join("log"), "")?;
    buck.build(&["--no-event-log"]).await?;

    let built = buck
        .build(&[WRITTEN_BY_DAEMON])
        .env("BUCK2_SHOW_SOFT_ERRORS", "true")
        .await?;

    assert!(
        built.stderr.contains("Error creating event log directory"),
        "{}",
        built.stderr
    );
    assert!(buck_out.join("log").is_file());
    Ok(())
}

/// `debug allocative` is not run by the daemon like other commands. The daemon writes its log
/// too.
#[buck_test]
async fn test_daemon_writes_the_event_log_of_debug_allocative(
    buck: &Buck,
    tmp_path: &Path,
) -> anyhow::Result<()> {
    std::fs::write(
        buck.cwd().join(".bucksettings.local.toml"),
        "[event_log]\nwritten_by_daemon = true\n",
    )?;
    // The command needs a daemon that is running.
    buck.build(&[]).await?;
    finished_log(buck).await;
    let output = tmp_path.join("allocative");
    buck.debug(&["allocative", "--output", output.to_str().unwrap()])
        .await?;

    let log = finished_log(buck).await;
    let args = log[0]["command_line_args"].as_array().unwrap();
    assert!(args.iter().any(|arg| arg == "allocative"), "{args:?}");
    Ok(())
}

/// The header of the daemon's log has the command line, as it was given and with its
/// argfiles expanded, and a start time that is no later than the command's first event.
#[buck_test]
async fn test_daemon_event_log_header(buck: &Buck) -> anyhow::Result<()> {
    std::fs::write(buck.cwd().join("args"), "--config=foo.bar=1\n")?;
    buck.build(&["@args", WRITTEN_BY_DAEMON]).await?;

    let log = finished_log(buck).await;
    let args = |key: &str| -> Vec<&str> {
        let args = log[0][key].as_array().unwrap();
        args.iter().filter_map(Value::as_str).collect()
    };
    assert!(args("command_line_args").contains(&"@args"));
    assert!(args("expanded_command_line_args").contains(&"--config=foo.bar=1"));

    let time = |value: &Value| (value[0].as_u64().unwrap(), value[1].as_u64().unwrap());
    assert!(time(&log[0]["start_time"]) <= time(&log[1]["Event"]["timestamp"]));
    Ok(())
}

/// The daemon also writes the copy of the log that `--event-log` asks for.
#[buck_test]
async fn test_daemon_writes_a_copy_of_the_event_log(
    buck: &Buck,
    tmp_path: &Path,
) -> anyhow::Result<()> {
    let copy = tmp_path.join("copy.json-lines");
    buck.build(&["--event-log", copy.to_str().unwrap(), WRITTEN_BY_DAEMON])
        .await?;
    // The command returns once the daemon has ended the log, which it does after the copy.

    let copy = std::fs::read_to_string(&copy)?;
    let lines: Vec<Value> = copy
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    assert!(lines[0].get("command_line_args").is_some());
    assert!(lines.last().unwrap().get("Result").is_some());
    Ok(())
}

/// A copy of the log can be in the log directory, where the daemon removes old logs to make
/// room for the command's log. Here it keeps none of them.
#[buck_test]
async fn test_daemon_writes_a_copy_of_the_event_log_in_the_log_directory(
    buck: &Buck,
) -> anyhow::Result<()> {
    let log_dir = buck.cwd().join("buck-out").join("v2").join("log");
    let copy = log_dir.join("copy.json-lines");
    let copy_arg = copy.to_string_lossy();
    buck.build(&[
        "--setting=event_log.retained_logs=1",
        "--event-log",
        &copy_arg,
        WRITTEN_BY_DAEMON,
    ])
    .await?;

    // The daemon ends the copy before the log.
    finished_log(buck).await;

    assert!(copy.exists(), "The copy is where it was asked for");
    let copy = std::fs::read_to_string(&copy)?;
    let last: Value = serde_json::from_str(copy.lines().last().unwrap())?;
    assert!(
        last.get("Result").is_some(),
        "The copy ends with the result"
    );
    Ok(())
}

/// A command whose copy of the log cannot be opened fails, where one whose log cannot be
/// opened runs without a log.
#[buck_test]
async fn test_copy_of_the_event_log_that_cannot_be_opened(
    buck: &Buck,
    tmp_path: &Path,
) -> anyhow::Result<()> {
    let file = tmp_path.join("file");
    std::fs::write(&file, "")?;
    let copy = file.join("copy.json-lines");

    buck.build(&["--event-log", copy.to_str().unwrap(), WRITTEN_BY_DAEMON])
        .await
        .expect_failure();
    Ok(())
}

/// `/dev/stdout` is here the pipe that this test reads the command's output from. The daemon
/// has no path to open it by, and would write the copy to its own standard output. The
/// client refuses it.
#[buck_test(skip_for_os = ["darwin", "windows"])]
async fn test_copy_of_the_event_log_to_a_pipe_of_the_clients(buck: &Buck) -> anyhow::Result<()> {
    let failed = buck
        .build(&["--event-log", "/dev/stdout", WRITTEN_BY_DAEMON])
        .await
        .expect_failure();

    assert!(
        failed.stderr.contains("only the buck2 client has open"),
        "{}",
        failed.stderr
    );
    Ok(())
}

/// A copy that cannot be written is ended on its own, and reported: the command's log goes on
/// to the command's result.
#[buck_test(skip_for_os = ["darwin", "windows"])]
async fn test_copy_of_the_event_log_that_cannot_be_written(buck: &Buck) -> anyhow::Result<()> {
    // Writes to it fail, as to a disk that is full.
    let built = buck
        .build(&["--event-log", "/dev/full", WRITTEN_BY_DAEMON])
        .env("BUCK2_SHOW_SOFT_ERRORS", "true")
        .await?;

    let log = finished_log(buck).await;
    let has = |path: &[&str]| log.iter().any(|e| json_get(e, path).is_some());
    assert!(has(&["Event", "data", "SpanEnd", "data", "Command"]));
    let reported = [
        "Error flushing log file at /dev/full",
        "Failed to write event",
    ];
    assert!(
        reported.iter().any(|error| built.stderr.contains(error)),
        "{}",
        built.stderr
    );
    Ok(())
}
