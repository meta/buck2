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

/// The HTTP client the daemon downloads with.
#[buck_settings_section(name = "http", version = 0, scope = daemon)]
pub struct Http {
    /// Milliseconds to establish a connection; `0` for no limit, `5000` when
    /// unset.
    #[setting(
        buckconfig_fallback = "http.connect_timeout_ms",
        overridable_in(CommandLine, HomeLocalSettings, RepoLocalSettings)
    )]
    connect_timeout_ms: Option<u64>,
    /// Milliseconds to wait for response data; `0` for no limit, `10000`
    /// when unset.
    #[setting(
        buckconfig_fallback = "http.read_timeout_ms",
        overridable_in(CommandLine, HomeLocalSettings, RepoLocalSettings)
    )]
    read_timeout_ms: Option<u64>,
    /// Milliseconds to send request data; `0` or unset for no limit.
    #[setting(
        buckconfig_fallback = "http.write_timeout_ms",
        overridable_in(CommandLine, HomeLocalSettings, RepoLocalSettings)
    )]
    write_timeout_ms: Option<u64>,
    /// Whether HTTP/2 is negotiated.
    #[setting(
        buckconfig_fallback = "http.http2",
        internal_default = true,
        oss_default = true,
        overridable_in(CommandLine, HomeLocalSettings, RepoLocalSettings)
    )]
    http2: Option<bool>,
    /// Redirects followed per request; `10` when unset.
    #[setting(
        buckconfig_fallback = "http.max_redirects",
        overridable_in(CommandLine, HomeLocalSettings, RepoLocalSettings)
    )]
    max_redirects: Option<usize>,
    /// Requests in flight at once; unset for no limit.
    #[setting(
        buckconfig_fallback = "http.max_concurrent_requests",
        overridable_in(CommandLine, HomeLocalSettings, RepoLocalSettings)
    )]
    max_concurrent_requests: Option<usize>,
    /// In internal builds, the hosts that are reached through the proxy
    /// named in the daemon's environment: exact hostnames or IP addresses.
    /// Every other host is reached directly.
    #[setting(
        buckconfig_fallback = "http.proxy_env_allowlist",
        overridable_in(CommandLine, HomeLocalSettings, RepoLocalSettings)
    )]
    proxy_env_allowlist: Option<Vec<String>>,
}
