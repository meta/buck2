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

/// Rule-specific check and test advice for the builds an AI agent runs
/// directly (commands given `--agent-context direct_call=true`) that request
/// no artifacts.
// A separate section preserves the exact-version rollouts of `agent_interactive`.
#[buck_settings_section(name = "agent_build", version = 0, scope = invocation)]
pub struct AgentBuild {
    /// Stops an AI agent's direct `buck2 build` that asks for no outputs when
    /// the rule of a target has a check or test to recommend instead, until
    /// the agent acknowledges the advice.
    #[setting(
        internal_default = false,
        oss_default = false,
        overridable_in(CommandLine, HomeLocalSettings, RepoLocalSettings)
    )]
    enabled: Option<bool>,
}
