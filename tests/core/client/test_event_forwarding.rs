/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::time::Duration;

use buck2_e2e::prelude::*;
use serde_json::Value;

/// The file name and script of a helper that adds a line to `started.txt`, then saves what it
/// reads to `forwarded.pb.zst`, renamed into place once its input closes.
#[cfg(unix)]
const HELPER: (&str, &str) = (
    "helper.sh",
    r#"#!/bin/sh
echo started >> started.txt
cat > forwarded.pb.zst.part
mv forwarded.pb.zst.part forwarded.pb.zst
"#,
);
#[cfg(windows)]
const HELPER: (&str, &str) = (
    "helper.bat",
    concat!(
        r#"@"%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -NonInteractive"#,
        r#" -Command "Add-Content -LiteralPath 'started.txt' -Value 'started';"#,
        r#" $file = [IO.File]::Create('forwarded.pb.zst.part');"#,
        r#" [Console]::OpenStandardInput().CopyTo($file); $file.Close();"#,
        r#" Move-Item -Force -LiteralPath 'forwarded.pb.zst.part' -Destination 'forwarded.pb.zst'""#,
        "\r\n",
    ),
);

/// Waits for the helper to save what it read, and returns the records of that event log as
/// `buck2 log show` prints them.
async fn forwarded(buck: &Buck) -> anyhow::Result<Vec<Value>> {
    let path = buck.cwd().join("forwarded.pb.zst");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
    while !path.exists() {
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "the helper saved nothing"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let shown = buck
        .log(&["show", path.to_str().expect("the path is UTF-8")])
        .await?;
    shown
        .stdout
        .lines()
        .map(|line| Ok(serde_json::from_str(line)?))
        .collect()
}

/// Turns event forwarding on for the project of `buck`, with [`HELPER`] as its helper, for
/// the commands that are run with `TEST_FORWARDING_SESSION` set.
fn forward_events(buck: &mut Buck) -> anyhow::Result<()> {
    let (helper, script) = HELPER;
    std::fs::write(
        buck.cwd().join(".bucksettings.toml"),
        format!(
            r#"[client_metadata]
env_vars = ["TEST_FORWARDING_SESSION=forwarding_session"]

[event_forwarding]
enabled = true
helper = "{helper}"
trigger_client_metadata = ["forwarding_session"]
"#
        ),
    )?;
    let helper = buck.cwd().join(helper);
    std::fs::write(&helper, script)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755))?;
    }
    // Only the variable gives a command the trigger key.
    buck.remove_env("TEST_FORWARDING_SESSION");
    buck.remove_env("BUCK2_CLIENT_METADATA");
    Ok(())
}

#[buck_test]
async fn test_a_triggered_command_reaches_the_helper(buck: &mut Buck) -> anyhow::Result<()> {
    forward_events(buck)?;

    buck.audit(&["cell"]).await?;
    buck.audit(&["cell"])
        .env("TEST_FORWARDING_SESSION", "session-1")
        .await?;

    let records = forwarded(buck).await?;
    let (header, rest) = records.split_first().expect("the log has a header");
    let args: Vec<_> = header["command_line_args"]
        .as_array()
        .expect("the header holds the command line")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        args.contains(&"audit") && args.contains(&"cell"),
        "{header}"
    );
    let (result, events) = rest.split_last().expect("the log has a result");
    assert!(result.get("Result").is_some(), "{result}");
    assert!(
        !events.is_empty() && events.iter().all(|event| event.get("Event").is_some()),
        "{events:?}"
    );

    // A helper of the command without the variable would have started before the one above.
    let started = std::fs::read_to_string(buck.cwd().join("started.txt"))?;
    assert_eq!(started.lines().count(), 1, "{started}");
    Ok(())
}

/// A command that fails because the daemon cannot open the copy of the event log it asked for
/// gives the helper its result, as one that fails later does.
#[buck_test]
async fn test_a_command_whose_event_log_copy_cannot_be_opened_reaches_the_helper(
    buck: &mut Buck,
) -> anyhow::Result<()> {
    forward_events(buck)?;
    // A file where the copy's directory goes.
    let file = buck.cwd().join("file");
    std::fs::write(&file, "")?;
    let copy = file.join("copy.json-lines");

    buck.audit(&[
        "cell",
        "--setting=event_log.written_by_daemon=true",
        "--event-log",
        copy.to_str().expect("the path is UTF-8"),
    ])
    .env("TEST_FORWARDING_SESSION", "session-1")
    .await
    .expect_failure();

    let records = forwarded(buck).await?;
    let result = records.last().expect("the helper is sent the result");
    assert!(result.get("Result").is_some(), "{result}");
    Ok(())
}
