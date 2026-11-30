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

/// Client metadata that the client takes from its environment for each command.
#[buck_settings_section(name = "client_metadata", version = 0, scope = invocation)]
pub struct ClientMetadata {
    /// Environment variables whose values the client adds to each command's client metadata, as
    /// `NAME=key` entries: a command whose client sees `NAME` set to a non-blank value carries
    /// `key=<value>`, where `key` follows the rules of `--client-metadata` keys. The entry
    /// replaces any with the same key from `BUCK2_CLIENT_METADATA`, and `--client-metadata` flags
    /// override it. A variable that is set but not UTF-8 fails the command.
    // Enforcement control: event forwarding starts on client metadata, so only the repository
    // chooses which variables feed it.
    #[setting(internal_default = Vec::new(), oss_default = Vec::new(), overridable_in())]
    env_vars: Option<Vec<String>>,
}
