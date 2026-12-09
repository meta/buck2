/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! Typed Buck settings: the configuration buck2 core reads about itself,
//! replacing the buckconfig keys it used to read. Values come from
//! `.bucksettings.toml` files, the wrapper's rollout cache, and `--setting`;
//! every key is declared in this crate with its type, defaults, scope, and
//! override policy, and nothing here is readable from Starlark.

// The declaration macro refers to this crate by name, including from here.
extern crate self as buck2_settings;

mod action_cache;
mod agent_build;
mod agent_config_change;
pub mod agent_interactive;
mod agent_materialization;
mod agent_recursive_patterns;
mod analysis;
pub mod args;
mod buck_out;
pub mod buckconfig;
mod build_metrics;
mod build_report;
mod client_metadata;
mod console;
mod daemon;
mod dep_files;
pub mod dice;
mod digest;
pub mod docs;
mod event_forwarding;
mod event_log;
mod execution;
mod execution_platforms;
mod health_check;
mod http;
mod hydration;
mod labels;
mod log_download;
mod materializer;
pub mod metadata;
mod package_visibility;
pub mod parser;
mod path;
mod paths;
mod remote_execution;
pub mod report;
mod resource_control;
#[cfg(fbcode_build)]
mod rollouts;
mod section;
pub mod settings;
mod source;
mod starlark;
mod target_compatibility;
mod target_platforms;
pub mod telemetry;
mod test;
mod write_actions;

pub use action_cache::ActionCache;
pub use agent_build::AgentBuild;
pub use agent_config_change::AgentConfigChange;
pub use agent_interactive::AgentInteractive;
pub use agent_materialization::AgentMaterialization;
pub use agent_recursive_patterns::AgentRecursivePatterns;
pub use analysis::Analysis;
pub use buck_out::BuckOut;
pub use buck2_settings_derive::buck_settings_section;
pub use buckconfig::BuckconfigSource;
pub use buckconfig::NoBuckconfig;
pub use build_metrics::BuildMetrics;
pub use build_metrics::SketchedProvider;
pub use build_report::BuildReport;
pub use client_metadata::ClientMetadata;
pub use console::Console;
pub use daemon::Daemon;
pub use daemon::MacosQosClass;
pub use dep_files::DepFiles;
pub use digest::Digest;
pub use event_forwarding::EventForwarding;
pub use event_log::EventLog;
pub use execution::Execution;
pub use execution_platforms::ExecutionPlatforms;
pub use health_check::HealthCheck;
pub use http::Http;
pub use hydration::Hydration;
pub use hydration::PageOutOnIdleIsolationDirScope;
pub use labels::Labels;
pub use log_download::LogDownload;
pub use materializer::Materializer;
pub use metadata::SectionReport;
pub use metadata::SettingsSection;
pub use package_visibility::PackageVisibility;
pub use package_visibility::PackageVisibilityDefaultIntersection;
pub use parser::ResolvedSettings;
pub use parser::SettingOrigin;
pub use parser::SettingsLayerReport;
pub use paths::Paths;
pub use remote_execution::RemoteExecution;
pub use report::SettingsReport;
pub use resource_control::ResourceControl;
pub use section::Section;
pub use settings::BuckSettingChange;
pub use settings::BuckSettings;
pub use settings::DaemonBuckSettings;
pub use settings::DiceBuckSettings;
pub use settings::InvocationBuckSettings;
pub use source::Source;
pub use starlark::Starlark;
pub use target_compatibility::TargetCompatibility;
pub use target_platforms::TargetPlatforms;
pub use test::INTERNAL_DEFAULT_EXECUTOR;
pub use test::Test;
pub use write_actions::WriteActionCacheMode;
pub use write_actions::WriteActions;

/// Selects the e2e-test defaults of settings that declare them, and isolates
/// the command from the user's home settings and the rollout cache. Set by
/// the e2e test harness; testing-only.
pub const E2E_TEST_DEFAULTS_ENV_VAR: &str = "BUCK2_TEST_E2E_DEFAULTS";

/// Whether the e2e-test settings defaults apply. Infallible so the settings
/// accessors can consult it; the parser registers and validates the same
/// variable with `buck2_env!`.
pub fn e2e_test_defaults_enabled() -> bool {
    std::env::var(E2E_TEST_DEFAULTS_ENV_VAR)
        .is_ok_and(|value| matches!(value.to_lowercase().as_str(), "1" | "true"))
}
