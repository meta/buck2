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

use dupe::Dupe;

/// Command-level config that can tweak how the executors work.
#[derive(Clone, Dupe, Default)]
pub struct ExecutorGlobalKnobs {
    pub enable_miniperf: bool,

    /// Maximum duration in seconds that an execution can remain in the RE queue state before it is cancelled.
    pub re_cancel_on_estimated_queue_time_exceeds: Option<Duration>,

    /// Maximum duration in seconds that an execution can remain in the RE queue state before local execution is unblocked.
    /// Note this overrides, and should possibly replace, `remote_execution_queue_time_threshold_s` configured per executor.
    pub re_fallback_on_estimated_queue_time_exceeds: Option<Duration>,

    /// Allow an unused local fallback to take over from an over-quota RE queue wait.
    pub re_fallback_on_over_quota: bool,

    /// Actions with at least this many bytes of input files go to RE with a sketch of those
    /// files. `None` sends no sketches.
    pub re_affinity_sketch_min_input_bytes: Option<u64>,
}
