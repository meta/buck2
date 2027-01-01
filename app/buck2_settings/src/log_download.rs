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

/// Where `buck2 log` commands fetch an event log that is not on this machine.
#[buck_settings_section(name = "log_download", version = 0, scope = daemon)]
pub struct LogDownload {
    /// Whether such logs are fetched from Manifold, Meta's blob store.
    #[setting(
        buckconfig_fallback = "buck2.log_use_manifold",
        internal_default = true,
        oss_default = false,
        overridable_in(CommandLine, HomeLocalSettings, RepoLocalSettings)
    )]
    log_use_manifold: Option<bool>,
    /// With `log_use_manifold` off, the base URL such logs are fetched from,
    /// as `<log_url>/v1/logs/get/<trace id>`.
    #[setting(
        buckconfig_fallback = "buck2.log_url",
        overridable_in(CommandLine, HomeLocalSettings, RepoLocalSettings)
    )]
    log_url: Option<String>,
}
