/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use allocative::Allocative;
use buck2_common::legacy_configs::key::BuckconfigKeyRef;
use buck2_common::legacy_configs::view::LegacyBuckConfigView;
use buck2_core::execution_types::executor_config::RemoteExecutorUseCase;
use dice::UserComputationData;
use dupe::Dupe;

/// The RE use case a buck2 invocation talks to the CAS as on its own behalf, unless
/// overridden.
pub const DEFAULT_RE_USE_CASE_KEY: BuckconfigKeyRef<'static> = BuckconfigKeyRef {
    section: "build",
    property: "default_remote_execution_use_case",
};

/// Replaces every RE use case in the daemon when set: the executors' and the invocation's own.
pub const RE_USE_CASE_OVERRIDE_KEY: BuckconfigKeyRef<'static> = BuckconfigKeyRef {
    section: "buck2_re_client",
    property: "override_use_case",
};

/// When set and not empty, replaces the budget entity RE charges the command's remote executions
/// to. CAS traffic is not affected.
pub const RE_BUDGET_ENTITY_OVERRIDE_KEY: BuckconfigKeyRef<'static> = BuckconfigKeyRef {
    section: "buck2_re_client",
    property: "override_budget_entity",
};

/// How a buck2 invocation talks to the CAS on its own behalf, which is everything except an
/// action's RE request and the uploads that feed it: those run under the action's executor
/// configuration.
#[derive(Clone, Copy, Dupe, Debug, Allocative)]
pub struct InvocationReSettings {
    /// The use case for the invocation's own CAS traffic: materialize requests, probes for content
    /// an action could skip producing, TTL refresh.
    pub use_case: RemoteExecutorUseCase,
    /// Whether there is a CAS to talk to at all. Independent of any executor configuration: a
    /// build that runs nothing remotely still has one.
    pub cas_configured: bool,
    /// Whether an action may ask the CAS whether it already holds content it would otherwise
    /// produce: false without a CAS, and under `--local-only` and `--no-remote-cache`, which forgo
    /// what remote caches hold. Says nothing about materialization: content tracked as the CAS's
    /// is fetched from it either way.
    pub may_probe_cas: bool,
}

/// `use_case`, with `buck2-unspecified` replaced by `when_unspecified`.
pub fn resolve_unspecified_use_case(
    use_case: RemoteExecutorUseCase,
    when_unspecified: RemoteExecutorUseCase,
) -> RemoteExecutorUseCase {
    if use_case == RemoteExecutorUseCase::buck2_unspecified() {
        when_unspecified
    } else {
        use_case
    }
}

/// The invocation's own RE use case: [`RE_USE_CASE_OVERRIDE_KEY`] if set, else
/// [`DEFAULT_RE_USE_CASE_KEY`], else `when_unspecified`.
pub fn invocation_re_use_case(
    mut config: impl LegacyBuckConfigView,
    when_unspecified: RemoteExecutorUseCase,
) -> buck2_error::Result<RemoteExecutorUseCase> {
    let override_use_case: Option<RemoteExecutorUseCase> =
        config.parse(RE_USE_CASE_OVERRIDE_KEY)?;
    let use_case = match override_use_case {
        Some(use_case) => use_case,
        None => config
            .parse(DEFAULT_RE_USE_CASE_KEY)?
            .unwrap_or_else(RemoteExecutorUseCase::buck2_unspecified),
    };
    Ok(resolve_unspecified_use_case(use_case, when_unspecified))
}

pub trait SetInvocationReSettings {
    fn set_invocation_re_settings(&mut self, settings: InvocationReSettings);
}

pub trait HasInvocationReSettings {
    fn get_invocation_re_settings(&self) -> InvocationReSettings;
}

impl SetInvocationReSettings for UserComputationData {
    fn set_invocation_re_settings(&mut self, settings: InvocationReSettings) {
        self.data.set(settings);
    }
}

impl HasInvocationReSettings for UserComputationData {
    fn get_invocation_re_settings(&self) -> InvocationReSettings {
        *self
            .data
            .get::<InvocationReSettings>()
            .expect("InvocationReSettings should be set")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_buck2_unspecified_is_resolved() {
        let resolved = RemoteExecutorUseCase::new("resolved".to_owned());
        assert_eq!(
            resolve_unspecified_use_case(RemoteExecutorUseCase::buck2_unspecified(), resolved),
            resolved
        );
        for written in [
            RemoteExecutorUseCase::buck2_default(),
            RemoteExecutorUseCase::new("specialized".to_owned()),
        ] {
            assert_eq!(
                resolve_unspecified_use_case(written, resolved),
                written,
                "a written use case is used as written"
            );
        }
    }

    #[test]
    fn invocation_use_case_is_never_buck2_unspecified() -> buck2_error::Result<()> {
        let resolved = RemoteExecutorUseCase::new("resolved".to_owned());
        let specialized = RemoteExecutorUseCase::new("specialized".to_owned());
        for (buckconfig, expected) in [
            ("[unrelated]\nkey = value\n", resolved),
            (
                "[build]\ndefault_remote_execution_use_case = buck2-unspecified\n",
                resolved,
            ),
            (
                "[build]\ndefault_remote_execution_use_case = specialized\n",
                specialized,
            ),
            (
                "[buck2_re_client]\noverride_use_case = buck2-unspecified\n\
                 [build]\ndefault_remote_execution_use_case = specialized\n",
                resolved,
            ),
            (
                "[buck2_re_client]\noverride_use_case = specialized\n",
                specialized,
            ),
        ] {
            let config = buck2_common::legacy_configs::configs::testing::parse(
                &[("config", buckconfig)],
                "config",
            )?;
            assert_eq!(
                invocation_re_use_case(&config, resolved)?,
                expected,
                "{buckconfig}"
            );
        }
        Ok(())
    }
}
