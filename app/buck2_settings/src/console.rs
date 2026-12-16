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

/// What the console shows while a command runs.
#[buck_settings_section(name = "console", version = 0, scope = invocation)]
pub struct Console {
    /// The most lines the console spends on what is running; unset leaves
    /// the console's own limit.
    #[setting(
        buckconfig_fallback = "ui.thread_line_limit",
        overridable_in(CommandLine, HomeLocalSettings, RepoLocalSettings)
    )]
    thread_line_limit: Option<u64>,
}
