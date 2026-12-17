/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! What the thread that loads a build hands to the window: the build as it was read, and
//! what the load had to say.

use super::Worker;
use crate::graph;
use crate::types::Trace;

pub struct LoadedTrace {
    pub tr: Trace,
    /// Conversion warnings retained for a GUI launched without a terminal.
    pub notices: Vec<String>,
    /// The hold on this trace's command in the local cache, taken before the trace is read so
    /// that no retrace removes the command while it loads.
    pub viewing: Option<crate::ingest::store::Viewing>,
    /// What to say once the command is on screen, when opening it did something that was not
    /// asked for.
    pub toast: Option<String>,
    /// The graph of the build, or why it cannot be used, where the build has one.
    graph: Option<anyhow::Result<graph::Graph>>,
}

impl LoadedTrace {
    /// A build that was read whole: its trace, and its own graph as it was read, where it
    /// has one.
    pub(super) fn read(tr: Trace, graph: Option<anyhow::Result<graph::Graph>>) -> Self {
        Self {
            tr,
            notices: Vec::new(),
            viewing: None,
            toast: None,
            graph,
        }
    }

    pub(super) fn into_parts(self) -> (Trace, Option<Worker<anyhow::Result<graph::Graph>>>) {
        (self.tr, self.graph.map(Worker::done))
    }
}
