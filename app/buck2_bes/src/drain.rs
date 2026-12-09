/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! What a drain of the BES client's streams reports.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DrainScope {
    /// The streams of commands that ended. A running command's stream is sent what it holds
    /// and stays open.
    FinishedCommands,
    /// Every stream, a running command's marked interrupted, and no stream opens afterwards:
    /// the daemon is shutting down.
    Shutdown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StreamDrainOutcome {
    Acked,
    /// The deadline passed with `events` events not yet acknowledged, which the sink still
    /// holds and goes on delivering.
    Pending {
        events: u64,
    },
    Failed {
        events: u64,
        error: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamDrain {
    pub invocation_id: String,
    pub outcome: StreamDrainOutcome,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DrainReport {
    pub streams: Vec<StreamDrain>,
}

impl DrainReport {
    pub fn is_complete(&self) -> bool {
        self.streams
            .iter()
            .all(|stream| stream.outcome == StreamDrainOutcome::Acked)
    }

    pub fn unacked_events(&self) -> u64 {
        self.streams
            .iter()
            .map(|stream| match &stream.outcome {
                StreamDrainOutcome::Acked => 0,
                StreamDrainOutcome::Pending { events } => *events,
                StreamDrainOutcome::Failed { events, .. } => *events,
            })
            .sum()
    }

    pub fn unacked_invocations(&self) -> Vec<&str> {
        self.streams
            .iter()
            .filter(|stream| stream.outcome != StreamDrainOutcome::Acked)
            .map(|stream| stream.invocation_id.as_str())
            .collect()
    }
}
