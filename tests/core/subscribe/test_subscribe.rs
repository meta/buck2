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
use std::time::Instant;

use buck2_e2e::prelude::*;

// Length-prefixed protobuf frame for:
// `SubscriptionRequest { subscribe_to_active_commands: SubscribeToActiveCommands {} }`.
// This test intentionally uses the raw frame to verify stdin requests keep the
// daemon alive without going through the CLI's `--active-commands` helper. The
// wire shape is stable enough for this test: the subscription API is part of
// Buck2's client/daemon protocol, and the existing field number for
// `subscribe_to_active_commands` must remain backward-compatible.
const SUBSCRIBE_TO_ACTIVE_COMMANDS_REQUEST: &[u8] = b"\x02\x22\x00";

/// What `BUCK2_TESTING_INACTIVITY_TIMEOUT` makes the daemon's inactivity timeout.
const TESTING_INACTIVITY_TIMEOUT: Duration = Duration::from_secs(1);

#[buck_test]
async fn test_active_commands(buck: &Buck) -> anyhow::Result<()> {
    let mut subscribe = buck.subscribe(&["--active-commands"]);
    let msg = subscribe.read_message().await?;
    let commands = msg["response"]["ActiveCommandsSnapshot"]["active_commands"]
        .as_array()
        .expect("a list of active commands");
    assert_eq!(commands.len(), 1, "{msg}");
    assert!(
        commands[0]["argv"]
            .as_array()
            .expect("a list of arguments")
            .iter()
            .any(|a| a == "subscribe"),
        "{msg}"
    );
    subscribe.close().await?;
    Ok(())
}

#[buck_test]
async fn test_disconnect_eof(buck: &Buck) -> anyhow::Result<()> {
    let mut subscribe = buck.subscribe(&[]);
    subscribe.process().close_stdin();
    let msg = subscribe.read_message().await?;
    assert!(
        msg["response"]["Goodbye"]["reason"]
            .as_str()
            .is_some_and(|r| r.contains("EOF")),
        "{msg}"
    );
    subscribe.close().await?;
    Ok(())
}

#[buck_test(env = [("BUCK2_TESTING_INACTIVITY_TIMEOUT", "true")])]
async fn test_requests_keep_daemon_alive(buck: &Buck) -> anyhow::Result<()> {
    // Resolved up front: a buck2 command started between two requests would add the time that it
    // takes to start to the gap that the daemon sees between them.
    let daemon_stderr = buck.daemon_dir().await?.join("buckd.stderr");

    let mut subscribe = buck.subscribe(&[]);
    subscribe
        .process()
        .write_stdin(SUBSCRIBE_TO_ACTIVE_COMMANDS_REQUEST)
        .await?;
    subscribe.read_message().await?;

    // Nothing but these requests is activity to the daemon once the subscription has started, so
    // a daemon that has not timed out after more than the timeout was kept alive by them. A
    // request goes out for each snapshot, which the daemon sends every 100ms: that keeps the
    // requests well inside the timeout without a sleep here, which a slow machine stretches.
    let start = Instant::now();
    let requests: anyhow::Result<()> = async {
        while start.elapsed() < 2 * TESTING_INACTIVITY_TIMEOUT {
            subscribe
                .process()
                .write_stdin(SUBSCRIBE_TO_ACTIVE_COMMANDS_REQUEST)
                .await?;
            subscribe.read_message().await?;
        }
        Ok(())
    }
    .await;

    // Before `requests?`: a daemon that timed out also ends the subscription, and that error
    // does not say why.
    assert!(
        !tokio::fs::read_to_string(&daemon_stderr)
            .await?
            .contains("inactivity timeout elapsed"),
        "The daemon's inactivity timeout elapsed while it was receiving requests"
    );
    requests?;
    assert!(subscribe.process().try_wait().is_none());
    subscribe.close().await?;
    Ok(())
}

#[buck_test]
async fn test_disconnect_error(buck: &Buck) -> anyhow::Result<()> {
    let mut subscribe = buck.subscribe(&[]);
    subscribe.process().write_stdin(b"x").await?;
    subscribe.process().close_stdin();
    let msg = subscribe.read_message().await?;
    assert!(
        msg["response"]["Goodbye"]["reason"]
            .as_str()
            .is_some_and(|r| r.contains("Error parsing request")),
        "{msg}"
    );
    subscribe.close().await.expect_failure();
    Ok(())
}

#[buck_test]
async fn test_unknown_request_error(buck: &Buck) -> anyhow::Result<()> {
    let mut subscribe = buck.subscribe(&[]);
    subscribe.process().write_stdin(b"\x00").await?; // Would decode to a None request
    subscribe.close().await.expect_failure();
    Ok(())
}
