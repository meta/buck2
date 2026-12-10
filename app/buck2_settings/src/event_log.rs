/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use buck2_settings_derive::buck_settings_section;

/// The event log of a command: what goes into it and how many are kept.
// Version 2 is the first whose client uploads a log that the daemon writes: a
// rollout of `written_by_daemon` to an older version loses the upload.
#[buck_settings_section(name = "event_log", version = 2, scope = invocation)]
pub struct EventLog {
    /// How many event logs are kept on disk, counting the one about to be
    /// written.
    #[setting(
        internal_default = 12,
        oss_default = 12,
        overridable_in(CommandLine, HomeLocalSettings, RepoLocalSettings)
    )]
    retained_logs: Option<usize>,
    /// Whether the log records each executed action's direct dependencies,
    /// for `buck2 log graph`.
    #[setting(
        buckconfig_fallback = "buck2.log_action_graph",
        internal_default = false,
        oss_default = false,
        overridable_in(CommandLine, HomeLocalSettings, RepoLocalSettings)
    )]
    action_graph: Option<bool>,
    /// Whether the daemon writes the event log. The client otherwise does,
    /// from the events the daemon sends it.
    #[setting(
        internal_default = false,
        oss_default = false,
        overridable_in(CommandLine, HomeLocalSettings, RepoLocalSettings)
    )]
    written_by_daemon: Option<bool>,
    /// Whether the log keeps the stdout of actions that succeed, for
    /// `buck2 log show`. The stdout of failed actions is always kept. Only
    /// actions that run during the command are affected, and actions run by
    /// persistent workers have no stdout to keep.
    #[setting(
        internal_default = false,
        oss_default = false,
        overridable_in(CommandLine, LocalSettings)
    )]
    success_stdout: Option<bool>,
}
