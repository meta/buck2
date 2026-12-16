/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::ops::ControlFlow;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;

use async_trait::async_trait;
use buck2_build_api::actions::artifact::get_artifact_fs::GetArtifactFs;
use buck2_build_api::actions::graph_recorder::with_graph_recording;
use buck2_build_api::analysis::calculation::RuleAnalysisCalculation;
use buck2_build_api::build::AsyncBuildTargetResultBuilder;
use buck2_build_api::build::BuildConfiguredLabelOptions;
use buck2_build_api::build::BuildEvent;
use buck2_build_api::build::BuildEventConsumer;
use buck2_build_api::build::BuildTargetResult;
use buck2_build_api::build::BuildTargetResultBuilder;
use buck2_build_api::build::ConfiguredBuildEventVariant;
use buck2_build_api::build::ProvidersToBuild;
use buck2_build_api::build::build_configured_label;
use buck2_build_api::build::build_report::build_report_opts;
use buck2_build_api::build::build_report::maybe_stream_build_reports;
use buck2_build_api::build::build_report::streaming_build_result_channel;
use buck2_build_api::build::build_report::write_build_report;
use buck2_build_api::build::build_report_metrics::BuildReportMetricsConfig;
use buck2_build_api::build::build_report_metrics::compute_build_report_supplemental_data;
use buck2_build_api::build::graph_properties::GraphPropertiesOptions;
use buck2_build_api::interpreter::rule_defs::provider::builtin::internal_runner_test_info::InternalRunnerTestInfo;
use buck2_build_api::interpreter::rule_defs::provider::builtin::internal_runner_test_info::OwnedInternalRunnerTestInfo;
use buck2_build_api::interpreter::rule_defs::provider::builtin::run_info::RunInfo;
use buck2_build_api::interpreter::rule_defs::provider::collection::FrozenProviderCollectionValue;
use buck2_build_api::interpreter::rule_defs::provider::test_provider::build_external_runner_spec;
use buck2_build_api::interpreter::rule_defs::provider::test_provider::test_provider_from_collection;
use buck2_build_api::materialize::MaterializationAndUploadContext;
use buck2_cli_proto::HasClientContext;
use buck2_cli_proto::TestRequest;
use buck2_cli_proto::TestResponse;
use buck2_cli_proto::representative_config_flag;
use buck2_cli_proto::test_executor::RunVerdict;
use buck2_cli_proto::test_executor::test_executor_error;
use buck2_common::dice::cells::HasCellResolver;
use buck2_common::events::HasEvents;
use buck2_common::legacy_configs::dice::HasLegacyConfigs;
use buck2_common::liveliness_observer::LivelinessGuard;
use buck2_common::liveliness_observer::LivelinessObserver;
use buck2_common::liveliness_observer::LivelinessObserverExt;
use buck2_common::liveliness_observer::TimeoutLivelinessObserver;
use buck2_common::pattern::parse_from_cli::parse_patterns_with_modifiers_from_cli_args;
use buck2_common::pattern::resolve::ResolveTargetPatterns;
use buck2_common::pattern::resolve::ResolvedPattern;
use buck2_common::tenting::HasTentingAclProvider;
use buck2_common::tenting::TentingStatus;
use buck2_core::cells::CellResolver;
use buck2_core::cells::name::CellName;
use buck2_core::configuration::compatibility::ResultMaybeCompatible;
use buck2_core::fs::project_rel_path::ProjectRelativePathBuf;
use buck2_core::global_cfg_options::GlobalCfgOptions;
use buck2_core::package::PackageLabelWithModifiers;
use buck2_core::pattern::pattern::Modifiers;
use buck2_core::pattern::pattern::ModifiersError;
use buck2_core::pattern::pattern::PackageSpec;
use buck2_core::pattern::pattern::ParsedPattern;
use buck2_core::pattern::pattern::ProvidersLabelWithModifiers;
use buck2_core::pattern::pattern::TargetLabelWithModifiers;
use buck2_core::pattern::pattern_type::ConfiguredProvidersPatternExtra;
use buck2_core::pattern::pattern_type::ProvidersPatternExtra;
use buck2_core::pattern::pattern_type::TargetPatternExtra;
use buck2_core::provider::label::ConfiguredProvidersLabel;
use buck2_core::provider::label::ProvidersLabel;
use buck2_core::tag_result;
use buck2_core::target::label::label::TargetLabel;
use buck2_data::BuildResult;
use buck2_error::BuckErrorContext;
use buck2_error::BuckErrorOptionContext;
use buck2_error::ErrorTag;
use buck2_events::dispatch::console_message;
use buck2_events::dispatch::instant_event;
use buck2_events::dispatch::with_dispatcher_async;
use buck2_hash::BuckMutInsertionSet;
use buck2_hash::BuckMutSet;
use buck2_interpreter::extra::InterpreterHostPlatform;
use buck2_interpreter_for_build::interpreter::context::HasInterpreterContext;
use buck2_node::load_patterns::MissingTargetBehavior;
use buck2_node::nodes::configured_frontend::ConfiguredTargetNodeCalculation;
use buck2_node::nodes::frontend::TargetGraphCalculation;
use buck2_node::target_calculation::ConfiguredTargetCalculation;
use buck2_server_ctx::agent_recursive_patterns::check_recursive_patterns;
use buck2_server_ctx::commands::send_build_phase_end;
use buck2_server_ctx::commands::send_target_cfg_event;
use buck2_server_ctx::ctx::ServerCommandContextTrait;
use buck2_server_ctx::global_cfg_options::global_cfg_options_from_client_context;
use buck2_server_ctx::partial_result_dispatcher::NoPartialResult;
use buck2_server_ctx::partial_result_dispatcher::PartialResultDispatcher;
use buck2_server_ctx::template::ServerCommandTemplate;
use buck2_server_ctx::template::run_server_command;
use buck2_server_ctx::test_command::TEST_COMMAND;
use buck2_server_ctx::tpx_experiment_util::get_tpx_experiments;
use buck2_settings::dice::HasInvocationBuckSettings;
use buck2_test_api::data::ExternalRunnerSpec;
use buck2_test_api::data::TestResult;
use buck2_test_api::data::TestStatus;
use buck2_test_api::protocol::TestExecutor;
use buck2_test_api::protocol::TestOrchestrator;
use dice::DiceTransaction;
use dice::LinearRecomputeDiceComputations;
use dice_futures::cancellation::CancellationContext;
use dupe::Dupe;
use dupe::IterDupedExt;
use futures::channel::mpsc;
use futures::future;
use futures::future::BoxFuture;
use futures::future::FutureExt;
use futures::stream::FuturesUnordered;
use futures::stream::StreamExt;
use futures::stream::TryStreamExt;
use itertools::Itertools;
use tokio::sync::mpsc::UnboundedSender;

use crate::binary_dir;
use crate::downward_api::BuckTestDownwardApi;
use crate::executor_launcher::ExecutorLaunch;
use crate::executor_launcher::ExecutorLauncher;
use crate::executor_launcher::ExecutorOutput;
use crate::executor_launcher::ExecutorProgram;
use crate::executor_launcher::OutOfProcessTestExecutor;
use crate::executor_launcher::TestExecutorClientWrapper;
use crate::local_resource_registry::HasLocalResourceRegistry;
use crate::orchestrator::BuckTestOrchestrator;
use crate::orchestrator::ExecutorMessage;
use crate::session::TestSession;
use crate::session::TestSessionOptions;
use crate::translations::build_configured_target_handle;

struct TestOutcome {
    build_errors: Vec<buck2_data::ErrorReport>,
    test_errors: Vec<buck2_data::ErrorReport>,
    executor_report: ExecutorReport,
    executor_stdout: String,
    executor_stderr: String,
    build_target_result: BuildTargetResult,
}

impl TestOutcome {
    fn exit_code(&self) -> buck2_error::Result<i32> {
        self.executor_report
            .exit_code()
            .internal_error("Test executor did not provide an exit code")
    }
}

#[derive(Default)]
struct ExecutorReport {
    /// Exit code reported by the external test executor via
    /// `end_of_test_results`; `None` if the executor exited without
    /// reporting. Not the run's verdict — see `exit_code()`.
    executor_exit_code: Option<i32>,
    /// Whether any target ran in-process. Only then can the executor's
    /// exit code miss results collected here.
    used_internal_runner: bool,
    /// Set when the executor did not take a request (a new test, or end-of-tests), which leaves
    /// tests out of its exit code: it had ended the run early, as tpx does on an infra error.
    /// The run is categorized by this error, not by the error for its exit code, which does not
    /// tell why the run ended.
    undelivered: Option<buck2_error::Error>,
    statuses: TestStatuses,
    info_messages: Vec<String>,
}

impl ExecutorReport {
    fn ingest(&mut self, status: &ExecutorMessage, session: &TestSession) {
        match status {
            ExecutorMessage::TestResult(res) => {
                self.statuses.ingest(res, session);
            }
            ExecutorMessage::ExitCode(exit_code) => {
                self.executor_exit_code = Some(*exit_code);
            }
            ExecutorMessage::InfoMessage(message) => {
                self.info_messages.push(message.clone());
            }
        }
    }

    /// Verdict for the whole run. The executor's exit code is authoritative
    /// unless it reports a pass that leaves out internal-runner tests that
    /// failed, or tests that the executor did not take.
    fn exit_code(&self) -> Option<i32> {
        let exit_code = self.executor_exit_code?;
        Some(match RunVerdict::from_exit_code(exit_code) {
            Some(RunVerdict::Pass) if self.used_internal_runner && self.statuses.has_failures() => {
                RunVerdict::Fail.exit_code()
            }
            Some(RunVerdict::Pass | RunVerdict::PassWithWarnings) if self.undelivered.is_some() => {
                RunVerdict::CompletedWithCancellations.exit_code()
            }
            _ => exit_code,
        })
    }
}

const MAX_EXAMPLE_VALUES: u64 = 10;
struct CounterWithExamples {
    count: u64,
    max: u64,
    example_tests: Vec<String>,
}

impl CounterWithExamples {
    fn add(&mut self, val: &str) {
        self.count += 1;
        if self.count <= self.max {
            self.example_tests.push(val.to_owned());
        }
    }

    fn into_cli_proto_counter(self) -> buck2_cli_proto::CounterWithExamples {
        buck2_cli_proto::CounterWithExamples {
            count: self.count,
            max: self.max,
            example_tests: self.example_tests,
        }
    }
}
impl Default for CounterWithExamples {
    fn default() -> Self {
        Self {
            count: 0,
            max: MAX_EXAMPLE_VALUES,
            example_tests: vec![],
        }
    }
}

#[derive(Default)]
struct TestStatuses {
    passed: CounterWithExamples,
    skipped: CounterWithExamples,
    omitted: CounterWithExamples,
    failed: CounterWithExamples,
    timed_out: CounterWithExamples,
    infra_failure: CounterWithExamples,
    fatals: CounterWithExamples,
    listing_success: CounterWithExamples,
    listing_failed: CounterWithExamples,
}
impl TestStatuses {
    fn ingest(&mut self, result: &TestResult, session: &TestSession) {
        let display_name: std::borrow::Cow<'_, str> = match session.get(result.target) {
            Ok(label) => std::borrow::Cow::Owned(format!("{} ({})", result.name, label.cfg())),
            Err(_) => std::borrow::Cow::Borrowed(result.name.as_str()),
        };
        let name = display_name.as_ref();
        match result.status {
            TestStatus::PASS => self.passed.add(name),
            TestStatus::FAIL => self.failed.add(name),
            TestStatus::SKIP => self.skipped.add(name),
            TestStatus::OMITTED => self.omitted.add(name),
            TestStatus::FATAL => self.fatals.add(name),
            TestStatus::TIMEOUT => self.timed_out.add(name),
            TestStatus::INFRA_FAILURE => self.infra_failure.add(name),
            TestStatus::UNKNOWN => {}
            TestStatus::RERUN => {}
            TestStatus::LISTING_SUCCESS => self.listing_success.add(name),
            TestStatus::LISTING_FAILED => self.listing_failed.add(name),
        }
    }

    /// Whether any result with a failing status was reported. SKIP/OMITTED
    /// deliberately don't count: ignored tests and cancellations must not
    /// fail a run.
    fn has_failures(&self) -> bool {
        self.failed.count > 0
            || self.fatals.count > 0
            || self.timed_out.count > 0
            || self.infra_failure.count > 0
            || self.listing_failed.count > 0
    }
}

#[derive(Debug, buck2_error_derive::Error)]
#[buck2(tag = TestDeadlineExpired)]
#[error("This test run exceeded the deadline that was provided")]
struct DeadlineExpired;

#[derive(Debug, Clone)]
pub(crate) enum InternalRunnerConfig {
    All,
    None,
    Frameworks(BuckMutSet<String>),
}

impl InternalRunnerConfig {
    pub(crate) fn parse(value: Option<&str>) -> Self {
        match value {
            None | Some("true") => Self::All,
            Some("false") => Self::None,
            Some(list) => {
                let frameworks: BuckMutSet<String> = list
                    .split(',')
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .collect();
                if frameworks.is_empty() {
                    Self::None
                } else {
                    Self::Frameworks(frameworks)
                }
            }
        }
    }

    pub(crate) fn should_use(&self, framework_type: &str) -> bool {
        match self {
            Self::All => true,
            Self::None => false,
            Self::Frameworks(set) => set.contains(framework_type),
        }
    }
}

async fn test_command(
    ctx: &dyn ServerCommandContextTrait,
    partial_result_dispatcher: PartialResultDispatcher<NoPartialResult>,
    req: TestRequest,
) -> buck2_error::Result<TestResponse> {
    run_server_command(TestServerCommand { req }, ctx, partial_result_dispatcher).await
}

pub(crate) fn init_test_command() {
    TEST_COMMAND.init(|ctx, partial_result_dispatcher, req| {
        Box::pin(test_command(ctx, partial_result_dispatcher, req))
    })
}

struct TestServerCommand {
    req: buck2_cli_proto::TestRequest,
}

#[async_trait]
impl ServerCommandTemplate for TestServerCommand {
    type StartEvent = buck2_data::TestCommandStart;
    type EndEvent = buck2_data::TestCommandEnd;
    type Response = buck2_cli_proto::TestResponse;
    type PartialResult = NoPartialResult;

    fn build_result(&self, response: &Self::Response) -> Option<BuildResult> {
        Some(BuildResult {
            build_completed: response.build_errors.is_empty(),
        })
    }

    fn end_event(&self, _response: &buck2_error::Result<Self::Response>) -> Self::EndEvent {
        buck2_data::TestCommandEnd {
            unresolved_target_patterns: self
                .req
                .target_patterns
                .iter()
                .map(|p| buck2_data::TargetPattern { value: p.clone() })
                .collect(),
        }
    }

    async fn command(
        &self,
        server_ctx: &dyn ServerCommandContextTrait,
        _partial_result_dispatcher: PartialResultDispatcher<Self::PartialResult>,
        ctx: DiceTransaction,
    ) -> buck2_error::Result<Self::Response> {
        test(server_ctx, ctx, &self.req).await
    }
}

async fn test(
    server_ctx: &dyn ServerCommandContextTrait,
    ctx: DiceTransaction,
    request: &TestRequest,
) -> buck2_error::Result<TestResponse> {
    with_graph_recording(
        ctx.dupe(),
        test_inner(server_ctx, ctx, request),
        |response| {
            // Test failures don't make the graph incomplete; build errors do.
            (!response.build_errors.is_empty())
                .then_some(buck2_data::action_graph_footer::Incomplete::BuildFailed)
        },
    )
    .await
}

async fn test_inner(
    server_ctx: &dyn ServerCommandContextTrait,
    ctx: DiceTransaction,
    request: &TestRequest,
) -> buck2_error::Result<TestResponse> {
    // TODO (torozco): Should the --fail-fast flag work here?

    let cwd = server_ctx.working_dir();
    let cell_resolver = ctx.ctx().get_cell_resolver().await?;
    let working_dir_cell = cell_resolver.find(cwd);
    let mut excluded_targets = BuckMutSet::default();
    if !request.excluded_targets.is_empty() {
        let aliases = ctx.ctx().get_cell_alias_resolver(working_dir_cell).await?;
        for target in &request.excluded_targets {
            if !target
                .split_once("//")
                .is_some_and(|(cell, _)| !cell.is_empty())
            {
                return Err(buck2_error::buck2_error!(
                    ErrorTag::Input,
                    "Expected a fully qualified target in --exclude-targets, got `{target}`"
                ));
            }
            let label = ParsedPattern::<TargetPatternExtra>::parse_precise(
                target,
                working_dir_cell,
                cell_resolver,
                aliases,
            )?
            .as_target_label(target)?;
            excluded_targets.insert(label);
        }
    }

    // Where a setting is unset, its buckconfig fallback is read from the root cell's config
    // through DICE.
    let (test_builds_targets, test_executor_config, agent_pass_with_skips_is_success) = {
        let settings = &server_ctx.buck_settings().invocation.test;
        let mut dice = ctx.ctx();
        let root_config = dice.get_legacy_root_config_on_dice().await?;
        let mut buckconfig = root_config.view(&mut dice);
        (
            settings.build_targets(&mut buckconfig)?,
            settings
                .executor(&mut buckconfig)?
                .filter(|s| !s.is_empty()),
            settings.agent_pass_with_skips_is_success(&mut buckconfig)?,
        )
    };
    let build_default_info = request.build_default_info.unwrap_or(test_builds_targets);
    let build_run_info = request.build_run_info.unwrap_or(test_builds_targets);

    let client_ctx = request.client_context()?;
    let global_cfg_options = global_cfg_options_from_client_context(
        request
            .target_cfg
            .as_ref()
            .internal_error("target_cfg must be set")?,
        server_ctx,
        &mut ctx.ctx(),
    )
    .await?;

    let (test_executor, test_executor_args) = match test_executor_config {
        Some(config) => {
            let test_executor = post_process_test_executor(&config)
                .with_buck_error_context(|| format!("Invalid test executor `{config}`"))?;
            let mut test_executor_args =
                vec!["--buck-trace-id".to_owned(), client_ctx.trace_id.clone()];
            let platform = match ctx
                .ctx()
                .get_interpreter_configuror()
                .await?
                .host_info()
                .platform
            {
                InterpreterHostPlatform::Linux => "linux",
                InterpreterHostPlatform::MacOS => "mac",
                InterpreterHostPlatform::Windows => "windows",
                _ => "",
            };
            test_executor_args.push("--config-entry".to_owned());
            test_executor_args.push(format!("host={platform}"));

            generate_config_entry_args(
                &mut test_executor_args,
                &client_ctx.representative_config_flags,
            );

            (test_executor, test_executor_args)
        }
        None => {
            let test_executor = ExecutorProgram {
                path: std::env::current_exe()?,
                program: buck2_wrapper_common::current_exe_for_exec()?,
            };
            let test_executor_args = vec!["internal-test-runner".to_owned()];
            (test_executor, test_executor_args)
        }
    };

    let parsed_patterns_with_modifiers =
        parse_patterns_with_modifiers_from_cli_args(&mut ctx.ctx(), &request.target_patterns, cwd)
            .await?;
    server_ctx.log_target_pattern_with_modifiers(&parsed_patterns_with_modifiers);
    check_recursive_patterns(
        &server_ctx.buck_settings().invocation,
        request.context.as_ref(),
        &parsed_patterns_with_modifiers,
    )?;

    let has_pattern_modifiers = parsed_patterns_with_modifiers
        .iter()
        .any(|p| p.modifiers.as_slice().is_some());
    if !global_cfg_options.cli_modifiers.is_empty() && has_pattern_modifiers {
        return Err(ModifiersError::PatternModifiersWithGlobalModifiers.into());
    }

    let resolved_pattern = ResolveTargetPatterns::resolve_with_modifiers(
        &mut ctx.ctx(),
        &parsed_patterns_with_modifiers,
    )
    .await?;

    let launcher: Box<dyn ExecutorLauncher> = Box::new(OutOfProcessTestExecutor {
        executable: test_executor,
        args: test_executor_args,
        dispatcher: ctx.per_transaction_data().get_dispatcher().dupe(),
    });

    let options = request
        .session_options
        .as_ref()
        .internal_error("Missing `options`")?;

    let session = TestSession::new(TestSessionOptions {
        allow_re: options.allow_re,
        force_use_project_relative_paths: options.force_use_project_relative_paths,
        force_run_from_project_root: options.force_run_from_project_root,
    });

    let build_opts = request
        .build_opts
        .as_ref()
        .internal_error("should have build options")?;
    let build_report_metrics_config = BuildReportMetricsConfig::new(&mut ctx.ctx()).await?;
    let graph_properties = build_report_metrics_config.graph_properties;

    let timeout = request
        .timeout
        .as_ref()
        .map(|t| (*t).try_into())
        .transpose()
        .buck_error_context("Invalid `duration`")?;

    let project_root = server_ctx.project_root();
    let tpx_experiments = get_tpx_experiments(ctx.dupe(), project_root).await?;

    // Forward AI agent identity to TPX as run tags (e.g. ai_agent_id=claude_code).
    #[allow(unused_mut)]
    let mut extra_tpx_args: Vec<String> = Vec::new();
    #[cfg(fbcode_build)]
    extra_tpx_args.extend(ai_agent_tpx_args(&client_ctx.agent_context));

    let mut test_executor_args = request.test_executor_args.clone();
    test_executor_args.extend(extra_tpx_args);

    let (streaming_build_result_tx, streaming_build_result_rx) =
        streaming_build_result_channel(build_opts);

    let build_start = Instant::now();
    let test_future = test_targets(
        ctx.dupe(),
        resolved_pattern,
        global_cfg_options,
        test_executor_args,
        Arc::new(TestLabelFiltering {
            excluded_targets,
            ..TestLabelFiltering::new(
                request.included_labels.clone(),
                request.excluded_labels.clone(),
                request.always_exclude,
                request.build_filtered_targets,
            )
        }),
        &*launcher,
        session,
        cell_resolver.dupe(),
        working_dir_cell,
        build_opts.skip_incompatible_targets,
        MissingTargetBehavior::from_skip(build_opts.skip_missing_targets),
        timeout,
        request.ignore_tests_attribute,
        build_default_info,
        build_run_info,
        tpx_experiments,
        streaming_build_result_tx,
        build_start,
        graph_properties,
    );

    let mut test_outcome = maybe_stream_build_reports(
        test_future,
        build_opts,
        ctx.dupe(),
        server_ctx.project_root(),
        server_ctx.working_dir(),
        server_ctx.events().trace_id().dupe(),
        graph_properties,
        streaming_build_result_rx,
    )
    .await?;

    send_target_cfg_event(
        server_ctx.events(),
        test_outcome.build_target_result.configured.keys(),
        &request.target_cfg,
    );

    // TODO(bobyf) remap exit code for buck reserved exit code
    let mut executor_exit_code = test_outcome.exit_code()?;
    if agent_pass_with_skips_is_success
        && agent_passed_with_skips(
            executor_exit_code,
            &test_outcome.executor_report.statuses,
            &client_ctx.agent_context,
        )
    {
        let skipped = test_outcome.executor_report.statuses.skipped.count;
        test_outcome.executor_report.info_messages.push(format!(
            "Every test passed or was skipped ({skipped} skipped): reporting success instead of the test executor's exit code {executor_exit_code}, as `test.agent_pass_with_skips_is_success` asks for a run an AI agent started"
        ));
        ctx.per_transaction_data()
            .get_dispatcher()
            .instant_event(buck2_data::TagEvent {
                tags: vec![AGENT_PASS_WITH_SKIPS_TAG.to_owned()],
            });
        executor_exit_code = 0;
    }

    let test_statuses = buck2_cli_proto::test_response::TestStatuses {
        passed: Some(
            test_outcome
                .executor_report
                .statuses
                .passed
                .into_cli_proto_counter(),
        ),
        skipped: Some(
            test_outcome
                .executor_report
                .statuses
                .skipped
                .into_cli_proto_counter(),
        ),
        omitted: Some(
            test_outcome
                .executor_report
                .statuses
                .omitted
                .into_cli_proto_counter(),
        ),
        failed: Some(
            test_outcome
                .executor_report
                .statuses
                .failed
                .into_cli_proto_counter(),
        ),
        fatals: Some(
            test_outcome
                .executor_report
                .statuses
                .fatals
                .into_cli_proto_counter(),
        ),
        infra_failure: Some(
            test_outcome
                .executor_report
                .statuses
                .infra_failure
                .into_cli_proto_counter(),
        ),
        listing_success: Some(
            test_outcome
                .executor_report
                .statuses
                .listing_success
                .into_cli_proto_counter(),
        ),
        listing_failed: Some(
            test_outcome
                .executor_report
                .statuses
                .listing_failed
                .into_cli_proto_counter(),
        ),
        timed_out: Some(
            test_outcome
                .executor_report
                .statuses
                .timed_out
                .into_cli_proto_counter(),
        ),
    };

    let supplemental_data = compute_build_report_supplemental_data(
        &mut ctx.ctx(),
        &test_outcome.build_target_result,
        build_report_metrics_config,
    )
    .await?;

    let serialized_build_report = if build_opts.unstable_print_build_report {
        let artifact_fs = ctx.ctx().get_artifact_fs().await?;
        let build_report_opts =
            build_report_opts(&mut ctx.ctx(), build_opts, graph_properties).await?;

        write_build_report(
            build_report_opts,
            artifact_fs,
            &cell_resolver,
            server_ctx.project_root(),
            cwd,
            server_ctx.events().trace_id(),
            &test_outcome.build_target_result.configured,
            &test_outcome
                .build_target_result
                .configured_to_pattern_modifiers,
            &test_outcome.build_target_result.other_errors,
            supplemental_data.detailed_metrics,
            supplemental_data.action_graph_sketch_result,
            supplemental_data.artifact_path_sketch_result,
            Some(executor_exit_code),
        )?
    } else {
        None
    };

    let executor_exit_code_error = test_outcome
        .executor_report
        .undelivered
        .or_else(|| test_executor_error(executor_exit_code, &test_statuses))
        .map(|error| buck2_data::ErrorReport::from(&error));

    Ok(TestResponse {
        executor_exit_code,
        executor_exit_code_error,
        build_errors: test_outcome.build_errors,
        test_errors: test_outcome.test_errors,
        test_statuses: Some(test_statuses),
        executor_stdout: test_outcome.executor_stdout,
        executor_stderr: test_outcome.executor_stderr,
        executor_info_messages: test_outcome.executor_report.info_messages,
        serialized_build_report,
        // Rule types are sourced from `TargetRuleTypeName` instant events
        // emitted in `TestDriver::interpret_targets` and accumulated by the
        // invocation recorder.
        target_rule_type_names: Vec::new(),
    })
}

async fn test_targets(
    ctx: DiceTransaction,
    pattern: ResolvedPattern<ConfiguredProvidersPatternExtra>,
    global_cfg_options: GlobalCfgOptions,
    external_runner_args: Vec<String>,
    label_filtering: Arc<TestLabelFiltering>,
    launcher: &dyn ExecutorLauncher,
    session: TestSession,
    cell_resolver: CellResolver,
    working_dir_cell: CellName,
    skip_incompatible_targets: bool,
    missing_target_behavior: MissingTargetBehavior,
    timeout: Option<Duration>,
    ignore_tests_attribute: bool,
    build_default_info: bool,
    build_run_info: bool,
    tpx_experiments: BuckMutSet<String>,
    streaming_build_result_tx: Option<UnboundedSender<BuildTargetResult>>,
    build_start: Instant,
    graph_properties: GraphPropertiesOptions,
) -> buck2_error::Result<TestOutcome> {
    let session = Arc::new(session);

    let (mut liveliness_observer, _guard) = LivelinessGuard::create();
    let timeout_observer = timeout.map(|timeout| {
        Arc::new(TimeoutLivelinessObserver::new(timeout)) as Arc<dyn LivelinessObserver>
    });
    if let Some(timeout_observer) = &timeout_observer {
        liveliness_observer = Arc::new(liveliness_observer.and(timeout_observer.dupe())) as _;
    }

    let tpx_args = {
        let mut args = vec![
            "ignored".to_owned(),
            "--buck-test-info".to_owned(),
            "ignored".to_owned(),
        ];
        args.extend(external_runner_args);

        if cfg!(fbcode_build) {
            // Our OSS test runner does not support `--experiment` flags, so only pass these flags internally.
            args.extend(
                tpx_experiments
                    .iter()
                    .flat_map(|experiment| ["--experiment".to_owned(), experiment.to_owned()]),
            );
        }

        args
    };

    let res = launcher
        .launch(tpx_args)
        .await
        .buck_error_context("Failed to launch executor");

    let res = tag_result!(
        "executor_launch_failed",
        res,
        daemon_in_memory_state_is_corrupted: true,
        task: false
    )?;

    let ExecutorLaunch {
        handle: executor_handle,
        client: test_executor,
        make_server,
    } = res;

    let test_executor = Arc::new(test_executor) as Arc<dyn TestExecutor>;
    let test_executor_wrapper = TestExecutorClientWrapper::new(test_executor.dupe());

    let (test_status_sender, test_status_receiver) = mpsc::unbounded();

    let (internal_test_timeout, internal_runner_config) = {
        let settings = ctx
            .per_transaction_data()
            .get_invocation_buck_settings()
            .test;
        let mut dice = ctx.ctx();
        let root_config = dice.get_legacy_root_config_on_dice().await?;
        let mut buckconfig = root_config.view(&mut dice);
        (
            Duration::from_secs(settings.default_timeout_s(&mut buckconfig)?),
            InternalRunnerConfig::parse(settings.internal_runner(&mut buckconfig)?.as_deref()),
        )
    };

    let internal_test_status_sender = test_status_sender.clone();

    let test_server = tokio::spawn({
        let test_status_sender = test_status_sender.clone();
        let liveliness_observer = liveliness_observer.dupe();
        with_dispatcher_async(
            ctx.per_transaction_data().get_dispatcher().dupe(),
            // NOTE: This is will cancel if the liveliness guard indicates we should.
            async move {
                // Spawn our server to listen to the test runner's requests for execution.

                // Keep wrapper alive for the lifetime of the executor to ensure it stays registered.
                let _test_executor_wrapper = test_executor_wrapper;

                let orchestrator = BuckTestOrchestrator::new(
                    ctx.dupe(),
                    session.dupe(),
                    liveliness_observer.dupe(),
                    test_status_sender,
                    CancellationContext::never_cancelled(), // sending the orchestrator directly to be spawned by make_server, which never calls it.
                    internal_runner_config.clone(),
                )
                .await
                .buck_error_context("Failed to create a BuckTestOrchestrator")?;

                let server_handle = make_server(orchestrator, BuckTestDownwardApi);

                // Lazily created orchestrator for the in-process internal runner path.
                // Only initialized when a target has InternalRunnerTestInfo.
                let internal_orchestrator = tokio::sync::OnceCell::new();

                let mut driver = TestDriver::new(
                    TestDriverState {
                        ctx: &ctx,
                        label_filtering: &label_filtering,
                        global_cfg_options: &global_cfg_options,
                        session: &session,
                        test_executor: &test_executor,
                        internal_orchestrator: &internal_orchestrator,
                        internal_test_status_sender: &internal_test_status_sender,
                        liveliness_observer: &liveliness_observer,
                        cell_resolver: &cell_resolver,
                        working_dir_cell,
                        internal_test_timeout,
                        internal_runner_config: &internal_runner_config,
                        missing_target_behavior,
                        ignore_tests_attribute,
                        build_default_info,
                        build_run_info,
                        build_start,
                        graph_properties,
                    },
                    streaming_build_result_tx,
                );

                driver.push_pattern(
                    pattern.convert_pattern().buck_error_context(
                        "Test with explicit configuration pattern is not supported yet",
                    )?,
                    skip_incompatible_targets,
                );

                {
                    let drive = driver.drive_to_completion();
                    let alive = liveliness_observer.while_alive();
                    futures::pin_mut!(drive);
                    futures::pin_mut!(alive);
                    match futures::future::select(drive, alive).await {
                        futures::future::Either::Left(..) => {}
                        futures::future::Either::Right(..) => {}
                    }
                }

                // Extract data from driver before dropping it so we can
                // release the internal runner's sender clones.
                let error_target_result = driver.errors.build();
                let first_internal_error = driver.first_internal_error.take();
                let mut undelivered = driver.first_undelivered.take();
                let mut build_target_result =
                    std::mem::replace(&mut driver.build_target_result, BuildTargetResult::new());
                // A run cancelled while targets were still being built has no build outcome.
                if driver.pending_build_work == 0 {
                    send_build_phase_end(
                        ctx.per_transaction_data().get_dispatcher(),
                        driver.build_phase_end,
                        convert_error(&build_target_result).is_empty()
                            && convert_error(&error_target_result).is_empty(),
                    );
                }
                drop(driver);

                // Drop the internal runner's sender clone so it doesn't keep
                // the results channel open during try_fold. Orchestrator is not
                // dropped yet -- see below.
                drop(internal_test_status_sender);

                // Whether any target ran in-process deciding whether the exit code accounts for every result collected.
                let used_internal_runner = internal_orchestrator.initialized();

                if let Err(e) = test_executor
                    .end_of_test_requests()
                    .await
                    .buck_error_context("Failed to notify test executor of end-of-tests")
                {
                    undelivered.get_or_insert(e);
                }

                // Wait for the tests to finish running.
                let test_statuses = test_status_receiver
                    .try_fold(ExecutorReport::default(), |mut acc, result| {
                        acc.ingest(&result, &session);
                        future::ready(Ok(acc))
                    })
                    .await
                    .buck_error_context("Did not receive all results from executor");
                let mut test_statuses = match test_statuses {
                    Ok(test_statuses) => test_statuses,
                    // With no report from the executor, a request it did not take is what went
                    // wrong first.
                    Err(e) => return Err(undelivered.unwrap_or(e)),
                };

                test_statuses.used_internal_runner = used_internal_runner;
                test_statuses.undelivered =
                    undelivered.map(|request_error| undelivered_error(request_error, &session));

                // The results channel is closed now, so the internal
                // orchestrator's Drop poison lands nowhere.
                drop(internal_orchestrator);

                // Shutdown our server. This is technically not *required* since dropping it would shut it
                // down implicitly, but let's do it anyway so we can collect any errors.
                server_handle
                    .shutdown()
                    .await
                    .buck_error_context("Failed to shutdown orchestrator")?;

                let local_resource_registry = ctx.ctx().get_local_resource_registry()?;

                local_resource_registry
                    .release_all_resources()
                    .await
                    .buck_error_context("Failed to release local resources")?;

                if let Some(e) = first_internal_error {
                    return Err(e);
                }
                build_target_result.extend(error_target_result);

                // And finally return our results;
                buck2_error::Ok((build_target_result, test_statuses))
            },
        )
    });

    let executor_output = executor_handle
        .await
        .buck_error_context("Failed to retrieve executor exit code")?;

    if let Some(error) = executor_termination_error(&executor_output) {
        return Err(error);
    }

    // Now that the executor has exited, we notify our results channel. Two things can happen:
    // - The executor has reported end-of-tests. In this case the channel is closed and nothing
    // happened.
    // - The executor had not reported end-of-tests. Assuming we didn't crash on our end (in which
    // case we're about to get this Err out of test_statuses), then this will ensure we don't wait
    // forever on the executor to notify us!
    let _ignored = test_status_sender.unbounded_send(Err(buck2_error::buck2_error!(
        ErrorTag::TestExecutorNoEndOfTests,
        "Executor exited without reporting end-of-tests",
    )));

    // TODO(bobyf, torozco) we can use cancellation handle here instead of liveliness observer
    let (build_target_result, executor_report) = test_server
        .await
        .buck_error_context("Failed to collect executor report")??;

    let build_errors = convert_error(&build_target_result)
        .iter()
        .map(buck2_data::ErrorReport::from)
        .unique_by(|e| e.message.clone())
        .collect::<Vec<_>>();

    let mut test_errors = Vec::new();
    if let Some(timeout_observer) = timeout_observer {
        if !timeout_observer.is_alive().await {
            test_errors.push(buck2_data::ErrorReport::from(&DeadlineExpired.into()));
        }
    }

    Ok(TestOutcome {
        build_errors,
        test_errors,
        executor_stdout: executor_output.stdout,
        executor_stderr: executor_output.stderr,
        executor_report,
        build_target_result,
    })
}

enum TestDriverTask {
    InterpretTarget {
        package_with_modifiers: PackageLabelWithModifiers,
        spec: PackageSpec<ProvidersPatternExtra>,
        skip_incompatible_targets: bool,
    },
    ConfigureTarget {
        label_with_modifiers: ProvidersLabelWithModifiers,
        skippable: bool,
        test_config_unification_rollout: bool,
        tenting_acl_names: TentingStatus,
    },
    BuildTarget {
        label: ConfiguredProvidersLabel,
        modifiers: Modifiers,
        test_config_unification_rollout: bool,
        oncall: Option<String>,
        tenting_acl_names: TentingStatus,
    },
    TestTarget {
        label: ConfiguredProvidersLabel,
        modifiers: Modifiers,
        providers: FrozenProviderCollectionValue,
        build_target_result: BuildTargetResult,
        test_config_unification_rollout: bool,
        oncall: Option<String>,
        tenting_acl_names: TentingStatus,
    },
    /// Errors for the report, from work that goes on with its other tasks.
    RecordErrors { events: Vec<BuildEvent> },
    /// The test executor did not take a target's tests.
    RecordUndelivered { err: buck2_error::Error },
}

#[derive(Copy, Clone, Dupe)]
struct TestDriverState<'a, 'e> {
    ctx: &'a DiceTransaction,
    label_filtering: &'a Arc<TestLabelFiltering>,
    global_cfg_options: &'a GlobalCfgOptions,
    session: &'a Arc<TestSession>,
    test_executor: &'a Arc<dyn TestExecutor + 'e>,
    internal_orchestrator: &'a tokio::sync::OnceCell<Arc<dyn TestOrchestrator + Send + Sync>>,
    internal_test_status_sender: &'a mpsc::UnboundedSender<buck2_error::Result<ExecutorMessage>>,
    liveliness_observer: &'a Arc<dyn LivelinessObserver>,
    cell_resolver: &'a CellResolver,
    working_dir_cell: CellName,
    internal_test_timeout: Duration,
    internal_runner_config: &'a InternalRunnerConfig,
    missing_target_behavior: MissingTargetBehavior,
    ignore_tests_attribute: bool,
    build_default_info: bool,
    build_run_info: bool,
    build_start: Instant,
    graph_properties: GraphPropertiesOptions,
}

type DriverWorkResult = ControlFlow<Vec<BuildEvent>, Vec<TestDriverTask>>;

#[derive(Clone, Copy, Dupe, PartialEq, Eq)]
enum DriverWorkKind {
    Build,
    Test,
}

/// Maintains the state of an ongoing test execution.
struct TestDriver<'a, 'e> {
    state: TestDriverState<'a, 'e>,
    work: FuturesUnordered<BoxFuture<'a, (DriverWorkKind, DriverWorkResult)>>,
    /// When the last build work item (interpreting, configuring or building a target)
    /// finished. Test work items don't move it.
    build_phase_end: SystemTime,
    pending_build_work: usize,
    labels_configured: BuckMutSet<(ProvidersLabelWithModifiers, bool)>,
    labels_tested: BuckMutSet<ConfiguredProvidersLabel>,
    /// Fed the events of every `ControlFlow::Break` and `TestDriverTask::RecordErrors`.
    errors: BuildTargetResultBuilder,
    /// The first error `errors` returned, which fails the run once it has been cleaned up.
    first_internal_error: Option<buck2_error::Error>,
    /// The first test the executor did not take. It fails the run only if the executor
    /// reports nothing, see `ExecutorReport::undelivered`.
    first_undelivered: Option<buck2_error::Error>,
    build_target_result: BuildTargetResult,
    streaming_build_result_tx: Option<UnboundedSender<BuildTargetResult>>,
}

impl<'a, 'e> TestDriver<'a, 'e> {
    fn new(
        state: TestDriverState<'a, 'e>,
        streaming_build_result_tx: Option<UnboundedSender<BuildTargetResult>>,
    ) -> Self {
        Self {
            state,
            work: FuturesUnordered::new(),
            build_phase_end: SystemTime::now(),
            pending_build_work: 0,
            labels_configured: BuckMutSet::default(),
            labels_tested: BuckMutSet::default(),
            errors: BuildTargetResultBuilder::new(
                streaming_build_result_tx.clone(),
                state.build_start,
            ),
            first_internal_error: None,
            first_undelivered: None,
            build_target_result: BuildTargetResult::new(),
            streaming_build_result_tx,
        }
    }

    fn push_work(&mut self, kind: DriverWorkKind, fut: BoxFuture<'a, DriverWorkResult>) {
        if kind == DriverWorkKind::Build {
            self.pending_build_work += 1;
        }
        self.work.push(fut.map(move |res| (kind, res)).boxed());
    }

    /// Add new patterns for the test driver to process.
    fn push_pattern(
        &mut self,
        pattern: ResolvedPattern<ProvidersPatternExtra>,
        skip_incompatible_targets: bool,
    ) {
        for (package_with_modifiers, spec) in pattern.specs.into_iter() {
            let fut = future::ready(ControlFlow::Continue(vec![
                TestDriverTask::InterpretTarget {
                    package_with_modifiers,
                    spec,
                    skip_incompatible_targets,
                },
            ]))
            .boxed();

            self.push_work(DriverWorkKind::Build, fut);
        }
    }

    /// Drive the test loop until all work is complete.
    async fn drive_to_completion(&mut self) {
        while let Some((kind, tasks)) = self.work.next().await {
            if kind == DriverWorkKind::Build {
                self.pending_build_work -= 1;
                self.build_phase_end = SystemTime::now();
            }
            match tasks {
                ControlFlow::Continue(tasks) => {
                    for task in tasks {
                        match task {
                            TestDriverTask::InterpretTarget {
                                package_with_modifiers,
                                spec,
                                skip_incompatible_targets,
                            } => {
                                self.interpret_targets(
                                    package_with_modifiers,
                                    spec,
                                    skip_incompatible_targets,
                                );
                            }
                            TestDriverTask::ConfigureTarget {
                                label_with_modifiers,
                                skippable,
                                test_config_unification_rollout,
                                tenting_acl_names,
                            } => {
                                self.configure_target(
                                    label_with_modifiers,
                                    skippable,
                                    test_config_unification_rollout,
                                    tenting_acl_names,
                                );
                            }
                            TestDriverTask::BuildTarget {
                                label,
                                modifiers,
                                test_config_unification_rollout,
                                oncall,
                                tenting_acl_names,
                            } => {
                                self.build_target(
                                    label,
                                    modifiers,
                                    test_config_unification_rollout,
                                    oncall,
                                    tenting_acl_names,
                                );
                            }
                            TestDriverTask::TestTarget {
                                label,
                                modifiers,
                                providers,
                                build_target_result,
                                test_config_unification_rollout,
                                oncall,
                                tenting_acl_names,
                            } => {
                                self.test_target(
                                    label,
                                    modifiers,
                                    providers,
                                    build_target_result,
                                    test_config_unification_rollout,
                                    oncall,
                                    tenting_acl_names,
                                );
                            }
                            TestDriverTask::RecordErrors { events } => self.record_errors(events),
                            TestDriverTask::RecordUndelivered { err } => {
                                self.first_undelivered.get_or_insert(err);
                            }
                        }
                    }
                }
                ControlFlow::Break(events) => self.record_errors(events),
            }
        }
    }

    fn record_errors(&mut self, events: Vec<BuildEvent>) {
        for event in events {
            if let Err(e) = self.errors.event(event) {
                self.first_internal_error.get_or_insert(e);
            }
        }
    }

    fn interpret_targets(
        &mut self,
        package_with_modifiers: PackageLabelWithModifiers,
        spec: PackageSpec<ProvidersPatternExtra>,
        skip_incompatible_targets: bool,
    ) {
        let state = self.state;

        let PackageLabelWithModifiers { package, modifiers } = package_with_modifiers;

        self.push_work(
            DriverWorkKind::Build,
            async move {
                let res = match state
                    .ctx
                    .ctx()
                    .get_interpreter_results(package.dupe())
                    .await
                {
                    Ok(res) => res,
                    Err(e) => {
                        let e: buck2_error::Error = e;
                        let mut events = Vec::new();
                        // Try to associate the error to concrete targets, if possible
                        match spec {
                            PackageSpec::Targets(targets) => {
                                for (target, providers) in targets {
                                    let label = Some(ProvidersLabel::new(
                                        TargetLabel::new(package.dupe(), target.as_ref()),
                                        providers.providers,
                                    ));

                                    events.push(BuildEvent::OtherError {
                                        label,
                                        err: e.dupe(),
                                    });
                                }
                            }
                            PackageSpec::All() => events.push(BuildEvent::OtherError {
                                label: None,
                                err: e,
                            }),
                        };

                        return ControlFlow::Break(finish_error_only_targets(events));
                    }
                };

                // Indicates whether this should be skipped if incompatible.
                let skippable = match spec {
                    PackageSpec::Targets(..) => skip_incompatible_targets,
                    PackageSpec::All() => true,
                };

                let (targets, missing) = res.apply_spec(spec);

                let mut missing_target_errors = None;
                if let Some(missing) = missing {
                    match state.missing_target_behavior {
                        MissingTargetBehavior::Fail => {
                            // As in `buck2 build`, each missing target fails on its own and the
                            // package's other targets are still tested.
                            let events = missing
                                .into_all_errors()
                                .map(|err| BuildEvent::OtherError {
                                    label: Some(ProvidersLabel::new(
                                        TargetLabel::new(err.package.dupe(), err.target.as_ref()),
                                        buck2_core::provider::label::ProvidersName::Default,
                                    )),
                                    err: err.into(),
                                })
                                .collect();
                            missing_target_errors = Some(TestDriverTask::RecordErrors {
                                events: finish_error_only_targets(events),
                            });
                        }
                        MissingTargetBehavior::Warn => {
                            console_message(missing.missing_targets_warning());
                        }
                    }
                }

                let tenting_acl_names = if let Ok(project_path) =
                    state.cell_resolver.resolve_path(package.as_cell_path())
                {
                    if let Ok(rel_path) = ProjectRelativePathBuf::try_from(project_path.to_string())
                    {
                        match state.ctx.global_data().get_tenting_acl_provider() {
                            Some(provider) => provider
                                .get_tenting_acl_names(&rel_path)
                                .await
                                .unwrap_or(TentingStatus::Unknown),
                            // No provider configured: we cannot determine tenting.
                            None => TentingStatus::Unknown,
                        }
                    } else {
                        TentingStatus::Unknown
                    }
                } else {
                    TentingStatus::Unknown
                };

                let labels =
                    targets
                        .into_iter()
                        .map(|((target_name, providers_pattern), target_node)| {
                            // Emit one rule-type event per CLI-resolved top-level target so the
                            // invocation recorder can populate
                            // `InvocationRecord.target_rule_type_names`. Covers every rule kind,
                            // including non-test rules like `genrule`/`cxx_library` siblings that
                            // tests get bundled with via macros.
                            instant_event(buck2_data::TargetRuleTypeName {
                                rule_type: target_node.rule_type().name().to_owned(),
                            });
                            (
                                providers_pattern.into_providers_label_with_modifiers(
                                    package.dupe(),
                                    target_name.as_ref(),
                                    modifiers.dupe(),
                                ),
                                target_node.test_config_unification_rollout(),
                            )
                        });
                let work = missing_target_errors
                    .into_iter()
                    .chain(labels.into_iter().map(
                        |(label_with_modifiers, test_config_unification_rollout)| {
                            TestDriverTask::ConfigureTarget {
                                label_with_modifiers,
                                skippable,
                                test_config_unification_rollout,
                                tenting_acl_names: tenting_acl_names.dupe(),
                            }
                        },
                    ))
                    .collect();

                ControlFlow::Continue(work)
            }
            .boxed(),
        );
    }

    fn configure_target(
        &mut self,
        label_with_modifiers: ProvidersLabelWithModifiers,
        skippable: bool,
        test_config_unification_rollout: bool,
        tenting_acl_names: TentingStatus,
    ) {
        if !self
            .labels_configured
            .insert((label_with_modifiers.dupe(), skippable))
        {
            return;
        }

        let ProvidersLabelWithModifiers {
            providers_label,
            modifiers,
        } = label_with_modifiers;

        let state = self.state;

        let local_cfg_options = match modifiers.as_slice() {
            Some(modifiers) => GlobalCfgOptions {
                target_platform: state.global_cfg_options.target_platform.dupe(),
                cli_modifiers: modifiers.to_vec().into(),
            },
            None => state.global_cfg_options.dupe(),
        };

        let fut = async move {
            let label = match state
                .ctx
                .ctx()
                .get_configured_provider_label(&providers_label, &local_cfg_options)
                .await
            {
                Ok(label) => label,
                Err(e) => {
                    return ControlFlow::Break(finish_error_only_targets(vec![
                        BuildEvent::OtherError {
                            label: Some(providers_label),
                            err: e,
                        },
                    ]));
                }
            };

            let node = match state
                .ctx
                .ctx()
                .get_configured_target_node(label.target())
                .await
            {
                ResultMaybeCompatible::Compatible(node) => node.dupe(),
                ResultMaybeCompatible::Incompatible(reason) => {
                    if skippable {
                        //TODO: add aggregated error message
                        tracing::debug!("{}", reason.skipping_message(label.target()));
                        return ControlFlow::Continue(vec![]);
                    } else {
                        return ControlFlow::Break(create_and_map_configured_build_error(
                            label,
                            reason.to_err(),
                            modifiers,
                        ));
                    }
                }
                ResultMaybeCompatible::Err(e) => {
                    return ControlFlow::Break(create_and_map_configured_build_error(
                        label, e, modifiers,
                    ));
                }
            };

            let oncall = match node.body() {
                Ok(body) => body.oncall().map(|s| s.to_owned()),
                Err(e) => {
                    return ControlFlow::Break(create_and_map_configured_build_error(
                        label, e, modifiers,
                    ));
                }
            };

            // Build and then test this: it's compatible.
            let mut work = vec![TestDriverTask::BuildTarget {
                label: label.dupe(),
                modifiers: modifiers.dupe(),
                test_config_unification_rollout,
                oncall,
                tenting_acl_names: tenting_acl_names.dupe(),
            }];

            // Look up `tests` in the target we're testing, and if we find any tests, add them to the test backlog.
            if !state.ignore_tests_attribute {
                // If this node is a forward, it'll get flattened when we do analysis and run the
                // test later, but its `tests` attribute here will not be, and that means we'll
                // just ignore it (since we don't traverse `tests` recursively). So ... just
                // flatten it?
                let tests = match node.unwrap_forward().body() {
                    Ok(body) => body.tests(),
                    Err(e) => {
                        return ControlFlow::Break(create_and_map_configured_build_error(
                            label, e, modifiers,
                        ));
                    }
                };
                for test in tests {
                    work.push(TestDriverTask::ConfigureTarget {
                        label_with_modifiers: ProvidersLabelWithModifiers {
                            providers_label: test.unconfigured(),
                            modifiers: modifiers.dupe(),
                        },
                        // Historically `skippable: false` is what we enforced here, perhaps that
                        // should change.
                        skippable: false,
                        test_config_unification_rollout,
                        // Tenting is resolved per top-level target, not for targets
                        // pulled in via the `tests` attribute; treat as undetermined.
                        tenting_acl_names: TentingStatus::Unknown,
                    });
                }
            }

            ControlFlow::Continue(work)
        }
        .boxed();

        self.push_work(DriverWorkKind::Build, fut);
    }

    fn build_target(
        &mut self,
        label: ConfiguredProvidersLabel,
        modifiers: Modifiers,
        test_config_unification_rollout: bool,
        oncall: Option<String>,
        tenting_acl_names: TentingStatus,
    ) {
        if !self.labels_tested.insert(label.dupe()) {
            self.push_work(
                DriverWorkKind::Build,
                async move {
                    ControlFlow::Break(vec![BuildEvent::new_configured(
                        label,
                        ConfiguredBuildEventVariant::MapModifiers { modifiers },
                    )])
                }
                .boxed(),
            );

            return;
        }

        let state = self.state;
        let build_label = label.dupe();
        let streaming_build_result_tx = self.streaming_build_result_tx.clone();
        let fut = async move {
            let ctx = state.ctx.clone();

            let modifiers_dupe = modifiers.dupe();

            let result = match ctx
                .ctx()
                .with_linear_recompute(|ctx| {
                    async move {
                        build_target_result(
                            ctx,
                            state.label_filtering,
                            build_label,
                            modifiers_dupe,
                            state.build_default_info,
                            state.build_run_info,
                            streaming_build_result_tx,
                            state.build_start,
                            state.graph_properties,
                        )
                        .await
                    }
                    .boxed()
                })
                .await
            {
                Ok(result) => result,
                Err(e) => {
                    return ControlFlow::Break(create_and_map_configured_build_error(
                        label, e, modifiers,
                    ));
                }
            };

            ControlFlow::Continue(vec![TestDriverTask::TestTarget {
                label,
                build_target_result: result.0,
                providers: result.1,
                modifiers,
                test_config_unification_rollout,
                oncall,
                tenting_acl_names,
            }])
        }
        .boxed();

        self.push_work(DriverWorkKind::Build, fut);
    }

    fn test_target(
        &mut self,
        label: ConfiguredProvidersLabel,
        modifiers: Modifiers,
        providers: FrozenProviderCollectionValue,
        build_target_result: BuildTargetResult,
        test_config_unification_rollout: bool,
        oncall: Option<String>,
        tenting_acl_names: TentingStatus,
    ) {
        let should_test = !build_target_result.build_failed && !build_target_result.is_empty();
        self.build_target_result.extend(build_target_result);

        if !should_test {
            return;
        }

        let state = self.state;
        let fut = async move {
            let spec = match test_target(
                label.dupe(),
                providers,
                state,
                state.label_filtering.dupe(),
                state.cell_resolver,
                state.working_dir_cell,
                state.internal_test_timeout,
                test_config_unification_rollout,
                oncall,
                tenting_acl_names,
            )
            .await
            {
                Ok(Some(spec)) => spec,
                Ok(None) => return ControlFlow::Continue(vec![]),
                Err(e) => {
                    return ControlFlow::Break(create_and_map_configured_build_error(
                        label, e, modifiers,
                    ));
                }
            };

            match state
                .test_executor
                .external_runner_spec(spec)
                .await
                .buck_error_context("Failed to notify test executor of a new test")
            {
                Ok(()) => ControlFlow::Continue(vec![]),
                Err(err) => ControlFlow::Continue(vec![TestDriverTask::RecordUndelivered { err }]),
            }
        }
        .boxed();

        self.push_work(DriverWorkKind::Test, fut);
    }
}

async fn build_target_result(
    ctx: LinearRecomputeDiceComputations<'_, '_>,
    label_filtering: &TestLabelFiltering,
    label: ConfiguredProvidersLabel,
    modifiers: Modifiers,
    build_default_info: bool,
    build_run_info: bool,
    streaming_build_result_tx: Option<UnboundedSender<BuildTargetResult>>,
    build_start: Instant,
    graph_properties: GraphPropertiesOptions,
) -> buck2_error::Result<(BuildTargetResult, FrozenProviderCollectionValue)> {
    // NOTE: We fail if we hit an incompatible target here. This can happen if we reach an
    // incompatible target via `tests = [...]`. This should perhaps change, but that's how it works
    // in v1: https://fb.workplace.com/groups/buckeng/posts/8520953297953210
    let providers = ctx
        .get()
        .get_providers(&label)
        .await?
        .require_compatible()?;
    let collections = providers.provider_collection();

    // Test targets skipped by filtering still build with --build-filtered.
    // Non-test targets follow --build-default-info and --build-run-info.
    if let Some(test_info) = test_provider_from_collection(collections)? {
        if !label_filtering.build_filtered_targets
            && (label_filtering
                .excluded_targets
                .contains(label.target().unconfigured())
                || label_filtering.is_excluded(test_info.labels()?))
        {
            return Ok((BuildTargetResult::new(), providers));
        }
    } else if !(build_default_info
        || build_run_info
            && providers
                .provider_collection()
                .builtin_provider::<RunInfo>()?
                .is_some())
    {
        return Ok((BuildTargetResult::new(), providers));
    }

    let materialization_and_upload = MaterializationAndUploadContext::skip();
    let (result_builder, consumer) =
        AsyncBuildTargetResultBuilder::new(streaming_build_result_tx, build_start);
    let configured_target = label.target().dupe();
    let target = TargetLabelWithModifiers {
        target_label: configured_target.unconfigured().dupe(),
        modifiers: modifiers.dupe(),
    };
    consumer.consume(BuildEvent::new_configured(
        label.dupe(),
        ConfiguredBuildEventVariant::MapModifiers { modifiers },
    ));
    let build_target_result = result_builder
        .wait_for(false, async {
            build_configured_label(
                &consumer,
                ctx,
                materialization_and_upload,
                label,
                &ProvidersToBuild {
                    default: build_default_info,
                    default_other: build_default_info,
                    run: build_run_info,
                    tests: true,
                },
                BuildConfiguredLabelOptions {
                    skippable: false,
                    graph_properties,
                    return_run_args: false,
                },
                None, // TODO: is this right?
            )
            .await;
            // Each builder holds one provider label, so a target tested under several provider
            // labels is reported finished once per label.
            consumer.consume(BuildEvent::ConfiguredTargetBuildFinished {
                target: configured_target,
                modifiers: target.modifiers.dupe(),
            });
            consumer.consume(BuildEvent::TargetBuildFinished { target });
        })
        .await?;

    Ok((build_target_result, providers))
}

/// Runs the target's tests in-process if they go to the internal runner. Otherwise returns the
/// spec to send to the test executor, or `None` if the target has no tests to run.
async fn test_target<'a, 'e>(
    target: ConfiguredProvidersLabel,
    providers: FrozenProviderCollectionValue,
    driver_state: TestDriverState<'a, 'e>,
    label_filtering: Arc<TestLabelFiltering>,
    cell_resolver: &CellResolver,
    working_dir_cell: CellName,
    internal_test_timeout: Duration,
    test_config_unification_rollout: bool,
    oncall: Option<String>,
    tenting_acl_names: TentingStatus,
) -> buck2_error::Result<Option<ExternalRunnerSpec>> {
    if label_filtering
        .excluded_targets
        .contains(target.target().unconfigured())
    {
        return Ok(None);
    }
    let collection = providers.provider_collection();

    // Check for InternalRunnerTestInfo first — run in-process.
    // Gated by [test].use_internal_runner (default true, comma-separated framework types,
    // or false to force TPX fallback).
    let internal_provider: Option<OwnedInternalRunnerTestInfo> =
        providers.builtin_provider_value::<InternalRunnerTestInfo>()?;
    if let Some(internal_provider) = internal_provider {
        // `'v`-branded views of the provider must not be held across awaits (only the
        // `OwnedFrozen` may be), so views are derived in scopes that end before the next await.
        let use_internal_runner = {
            let provider = internal_provider.as_ref().value().as_ref();
            driver_state
                .internal_runner_config
                .should_use(provider.test_type())
        };
        if use_internal_runner {
            let excluded = {
                let provider = internal_provider.as_ref().value().as_ref();
                label_filtering
                    .is_excluded(provider.labels().collect::<buck2_error::Result<Vec<_>>>()?)
            };
            if excluded {
                return Ok(None);
            }

            let handle = build_configured_target_handle(
                target.dupe(),
                driver_state.session,
                cell_resolver,
                test_config_unification_rollout,
                oncall,
            )?;

            let orchestrator = driver_state
                .internal_orchestrator
                .get_or_try_init(|| async {
                    let orchestrator = BuckTestOrchestrator::new(
                        driver_state.ctx.dupe(),
                        driver_state.session.dupe(),
                        driver_state.liveliness_observer.dupe(),
                        driver_state.internal_test_status_sender.clone(),
                        CancellationContext::never_cancelled(),
                        driver_state.internal_runner_config.clone(),
                    )
                    .await
                    .buck_error_context("Failed to create internal BuckTestOrchestrator")?;
                    Ok::<_, buck2_error::Error>(
                        Arc::new(orchestrator) as Arc<dyn TestOrchestrator + Send + Sync>
                    )
                })
                .await?;

            let (spec, listing_spec) = {
                let provider = internal_provider.as_ref().value().as_ref();
                let listing_spec = build_external_runner_spec(
                    provider.listing_command(),
                    provider.env().map(|entry| Ok(entry?.0)),
                    provider.test_type(),
                    provider.labels(),
                    provider.contacts(),
                    handle.clone(),
                    working_dir_cell,
                    &tenting_acl_names,
                )?;
                let spec = build_external_runner_spec(
                    provider.command(),
                    provider.env().map(|entry| Ok(entry?.0)),
                    provider.test_type(),
                    provider.labels(),
                    provider.contacts(),
                    handle,
                    working_dir_cell,
                    &tenting_acl_names,
                )?;
                (spec, listing_spec)
            };
            crate::internal_runner::run_internal_test(
                orchestrator.as_ref(),
                spec,
                listing_spec,
                &internal_provider,
                internal_test_timeout,
            )
            .await?;
            return Ok(None);
        }
    }

    let Some(test_info) = test_provider_from_collection(collection)? else {
        // not a test
        return Ok(None);
    };
    if label_filtering.is_excluded(test_info.labels()?) {
        return Ok(None);
    }

    let handle = build_configured_target_handle(
        target,
        driver_state.session,
        cell_resolver,
        test_config_unification_rollout,
        oncall,
    )?;
    test_info
        .external_runner_spec(handle, working_dir_cell, tenting_acl_names)
        .map(Some)
}

fn convert_error(build_result: &BuildTargetResult) -> Vec<buck2_error::Error> {
    let mut errors = Vec::new();
    errors.extend(build_result.other_errors.values().flatten().duped());

    for v in build_result.configured.values().flatten() {
        errors.extend(v.errors.iter().map(|t| t.inner.dupe()));
        errors.extend(
            v.outputs
                .iter()
                .filter_map(|x| x.inner.as_ref().err())
                .duped(),
        );
    }

    errors
}

// TODO(azhang2542): Ideally we would only have to map the `Modifier`` to a `ConfiguredProvidersLabel`
// just once when we first get the `ConfiguredProvidersLabel`. Refactor the code so that we have to do
// a call to mapping minimally, potentially by adding the mappings to the `TestDriverState`.
/// Also finishes the entry that `err` is filed under, since nothing more is built for the label.
fn create_and_map_configured_build_error(
    label: ConfiguredProvidersLabel,
    err: buck2_error::Error,
    modifiers: Modifiers,
) -> Vec<BuildEvent> {
    let target = TargetLabelWithModifiers {
        target_label: label.target().unconfigured().dupe(),
        modifiers: modifiers.dupe(),
    };
    vec![
        BuildEvent::new_configured(label.dupe(), ConfiguredBuildEventVariant::Error { err }),
        BuildEvent::new_configured(
            label,
            ConfiguredBuildEventVariant::MapModifiers { modifiers },
        ),
        BuildEvent::TargetBuildFinished { target },
    ]
}

/// Appends `TargetBuildFinished` for the targets of the `OtherError`s in `events`. These targets
/// failed before configuring, and the report files their errors under no modifiers.
fn finish_error_only_targets(mut events: Vec<BuildEvent>) -> Vec<BuildEvent> {
    let finished: Vec<BuildEvent> = events
        .iter()
        .filter_map(|event| match event {
            BuildEvent::OtherError {
                label: Some(label), ..
            } => Some(label.target().dupe()),
            _ => None,
        })
        .unique()
        .map(|target_label| BuildEvent::TargetBuildFinished {
            target: TargetLabelWithModifiers {
                target_label,
                modifiers: Modifiers::new(None),
            },
        })
        .collect();
    events.extend(finished);
    events
}

struct TestLabelFiltering {
    // Explicit target exclusions apply independently of label precedence.
    excluded_targets: BuckMutSet<TargetLabel>,
    /// These have the highest order of precedence. Order of precedence within the label is the
    /// iteration order.
    /// A single string label will mean match that label. A `!` prefix turns that label into an
    /// exclusion match.
    /// If positive include label filters are present, then this filter will ONLY match sets of
    /// labels that contains the label filter. Otherwise, if only exclusion filters are present, or
    /// no label filters are present, this will match any set of labels as long as its not excluded.
    included_labels: BuckMutInsertionSet<String>,
    /// Additional excluded labels. These have order of precedence after `included_labels`.
    excluded_labels: BuckMutInsertionSet<String>,
    /// If true, ignores order of precedence such that as long as an exclusion filter matches, we
    /// don't match the set of labels.
    always_exclude: bool,
    /// Whether to build targets that are filtered out, but don't run it.
    build_filtered_targets: bool,
}

impl TestLabelFiltering {
    fn is_excluded(&self, labels: Vec<&str>) -> bool {
        let mut matched = !self
            .included_labels
            .iter()
            .any(|label| !label.starts_with('!'));
        for include_label in &self.included_labels {
            if let Some(include) = include_label.strip_prefix('!') {
                // exclusion filters
                if labels.contains(&include) {
                    return true;
                }
            } else {
                // inclusion filters
                if labels.contains(&include_label.as_str()) {
                    if !self.always_exclude {
                        return false;
                    } else {
                        matched = true;
                    }
                }
            }
        }
        for exclude_label in &self.excluded_labels {
            if labels.contains(&exclude_label.as_str()) {
                return true;
            }
        }

        !matched
    }

    fn new(
        included_labels: Vec<String>,
        excluded_labels: Vec<String>,
        always_exclude: bool,
        build_filtered_targets: bool,
    ) -> Self {
        Self {
            excluded_targets: BuckMutSet::default(),
            included_labels: included_labels.into_iter().collect(),
            excluded_labels: excluded_labels.into_iter().collect(),
            always_exclude,
            build_filtered_targets,
        }
    }
}

fn generate_config_entry_args(
    test_executor_args: &mut Vec<String>,
    representative_config_flags: &[buck2_cli_proto::RepresentativeConfigFlag],
) {
    let mut config_flags = String::new();
    let mut config_files = String::new();
    let mut flagfiles = String::new();
    let mut modifiers = String::new();
    let mut target_platforms = String::new();

    for s in representative_config_flags {
        if let Some(source) = &s.source {
            match source {
                representative_config_flag::Source::ConfigFlag(s) => {
                    if config_flags.is_empty() {
                        config_flags.push_str(s);
                    } else {
                        config_flags.push(';');
                        config_flags.push_str(s);
                    }
                }
                representative_config_flag::Source::ConfigFile(s) => {
                    if config_files.is_empty() {
                        config_files.push_str(s);
                    } else {
                        config_files.push(';');
                        config_files.push_str(s);
                    }
                }
                representative_config_flag::Source::ModeFile(s) => {
                    if flagfiles.is_empty() {
                        flagfiles.push_str(s);
                    } else {
                        flagfiles.push(';');
                        flagfiles.push_str(s);
                    }
                }
                representative_config_flag::Source::Modifier(s) => {
                    if modifiers.is_empty() {
                        modifiers.push_str(s);
                    } else {
                        modifiers.push(';');
                        modifiers.push_str(s);
                    }
                }
                representative_config_flag::Source::TargetPlatforms(s) => {
                    if target_platforms.is_empty() {
                        target_platforms.push_str(s);
                    } else {
                        target_platforms.push(';');
                        target_platforms.push_str(s);
                    }
                }
                representative_config_flag::Source::TargetUniverse(_) => {
                    // Target universe is not passed to TPX
                }
            }
        }
    }

    if !config_flags.is_empty() {
        test_executor_args.push("--config-entry".to_owned());
        test_executor_args.push(format!("config={config_flags}"));
    }
    if !config_files.is_empty() {
        test_executor_args.push("--config-entry".to_owned());
        test_executor_args.push(format!("config_file={config_files}"));
    }
    if !flagfiles.is_empty() {
        test_executor_args.push("--config-entry".to_owned());
        test_executor_args.push(format!("mode={flagfiles}"));
    }
    if !modifiers.is_empty() {
        test_executor_args.push("--config-entry".to_owned());
        test_executor_args.push(format!("modifier={modifiers}"));
    }
    if !target_platforms.is_empty() {
        test_executor_args.push("--config-entry".to_owned());
        test_executor_args.push(format!("target_platforms={target_platforms}"));
    }
}

/// Resolves the executor that the test executor setting `setting` names, if it is in the
/// directory of the buck2 binary, so that `buck2 test` can run it for the rest of this process
/// even once its file is removed. Does nothing otherwise.
pub fn pin_test_executor(setting: &str) {
    if let Err(e) = post_process_test_executor(setting) {
        tracing::debug!("Not pinning test executor `{}`: {:#}", setting, e);
    }
}

fn post_process_test_executor(s: &str) -> buck2_error::Result<ExecutorProgram> {
    match s.split_once("$BUCK2_BINARY_DIR/") {
        Some(("", rest)) => binary_dir::program(rest),
        Some(..) => Err(buck2_error::buck2_error!(
            ErrorTag::Environment,
            "Invalid value: {}",
            s
        )),
        None => Ok(ExecutorProgram::at(s.into())),
    }
}

/// Exit code of a run with no failures in which some tests were skipped;
/// matches `RunVerdict::PassWithWarnings` in the test executor.
const PASS_WITH_WARNINGS_EXIT_CODE: i32 = 64;

/// Invocation tag of a run whose pass-with-warnings exit code was reported as
/// success because an AI agent started it.
const AGENT_PASS_WITH_SKIPS_TAG: &str = "agent_pass_with_skips_as_success";

/// Whether `exit_code` is the executor's pass-with-warnings code for a run that an AI agent
/// started (an `id` in `agent_context`) in which at least one test passed and none failed.
/// Such a run is reported as a success: the non-zero code reads as a failure to an agent, which
/// answers it by running the same tests again. A run in which no test passed keeps the code, so
/// an empty or entirely skipped selection still stands out.
fn agent_passed_with_skips(
    exit_code: i32,
    statuses: &TestStatuses,
    agent_context: &[buck2_data::AgentContextEntry],
) -> bool {
    exit_code == PASS_WITH_WARNINGS_EXIT_CODE
        && statuses.passed.count > 0
        && !statuses.has_failures()
        && agent_context
            .iter()
            .any(|entry| entry.key == buck2_data::AgentContextEntry::KEY_ID)
}

/// Generates `--tags` TPX args from agent context entries.
/// Tags exceeding 80 chars are silently dropped to avoid TPX failures
/// (testinfra MAXIMUM_TAG_LENGTH = 80).
#[cfg(any(fbcode_build, test))]
fn ai_agent_tpx_args(agent_context: &[buck2_data::AgentContextEntry]) -> Vec<String> {
    use buck2_data::AgentContextEntry;

    const MAX_TAG_LEN: usize = 80;

    let find = |key: &str| agent_context.iter().find(|e| e.key == key);

    let Some(id_entry) = find(AgentContextEntry::KEY_ID) else {
        return Vec::new();
    };

    let mut args = Vec::new();
    let mut push_tag = |tag: String| {
        if tag.len() <= MAX_TAG_LEN {
            args.extend(["--tags".to_owned(), tag]);
        }
    };

    push_tag("ai-agent".to_owned());
    push_tag(format!("ai_agent_id={}", id_entry.value));

    if let Some(inv) = find(AgentContextEntry::KEY_INVOCATION_ID) {
        let inv_id = inv
            .value
            .rsplit_once("_invocation_")
            .map_or(inv.value.as_str(), |(_, uuid)| uuid);
        push_tag(format!("ai_inv_id={}", inv_id));
    }

    args
}

/// The error that a run is categorized by when the executor did not take a request, which
/// failed with `request_error`.
///
/// An executor stops taking requests when it ends the run early, and it does that over an error
/// that buck2 returned to it for an execution, so the first such error is the cause. Without
/// one, `request_error` stands in.
fn undelivered_error(
    request_error: buck2_error::Error,
    session: &TestSession,
) -> buck2_error::Error {
    let cause = match session.first_execution_error() {
        Some(error) => error.dupe(),
        None => request_error,
    };
    cause.context("Test executor ended the run early")
}

/// The error for a test executor that did not exit cleanly, or `None` if it did.
///
/// The string tags become part of the error's category key, which is the identity
/// of the Logview MIDs tracking executor deaths: signal deaths are split by signal
/// and core-dumped bit on purpose; non-zero exits are not split by status, since
/// nearly all of them are status 1 and the status is already in the message.
fn executor_termination_error(output: &ExecutorOutput) -> Option<buck2_error::Error> {
    if let Some(signal) = output.signal {
        // A crash (e.g. SIGSEGV) or an OOM kill, as opposed to an orderly non-zero exit.
        let mut error = buck2_error::buck2_error!(
            ErrorTag::TestExecutorSignaled,
            "{}",
            output.termination_message()
        );
        error = error.string_tag(&format!("signal({signal})"));
        if output.core_dumped {
            error = error.string_tag("core_dumped");
        }
        return Some(error);
    }

    if output.exit_code != Some(0) {
        return Some(buck2_error::buck2_error!(
            ErrorTag::TestExecutorNonZeroExit,
            "{}",
            output.termination_message()
        ));
    }

    None
}

#[cfg(test)]
mod tests {
    use buck2_cli_proto::RepresentativeConfigFlag;
    use buck2_cli_proto::representative_config_flag;
    use buck2_data::AgentContextEntry;
    use buck2_error::ErrorTag;
    use buck2_error::Tier;
    use buck2_error::buck2_error;
    use buck2_error::classify::ErrorLike;
    use dupe::Dupe;

    use crate::command::ExecutorReport;
    use crate::command::InternalRunnerConfig;
    use crate::command::PASS_WITH_WARNINGS_EXIT_CODE;
    use crate::command::TestLabelFiltering;
    use crate::command::TestStatuses;
    use crate::command::agent_passed_with_skips;
    use crate::command::ai_agent_tpx_args;
    use crate::command::executor_termination_error;
    use crate::command::generate_config_entry_args;
    use crate::command::undelivered_error;
    use crate::executor_launcher::ExecutorOutput;
    use crate::session::TestSession;
    use crate::session::TestSessionOptions;

    fn executor_output(
        exit_code: Option<i32>,
        signal: Option<i32>,
        core_dumped: bool,
    ) -> ExecutorOutput {
        ExecutorOutput {
            exit_code,
            signal,
            core_dumped,
            stdout: String::new(),
            stderr: String::new(),
        }
    }

    fn statuses(passed: u64, skipped: u64, failed: u64) -> TestStatuses {
        let mut statuses = TestStatuses::default();
        for _ in 0..passed {
            statuses.passed.add("passes");
        }
        for _ in 0..skipped {
            statuses.skipped.add("skips");
        }
        for _ in 0..failed {
            statuses.failed.add("fails");
        }
        statuses
    }

    fn agent_context() -> Vec<AgentContextEntry> {
        vec![AgentContextEntry {
            key: AgentContextEntry::KEY_ID.to_owned(),
            value: "claude_code".to_owned(),
        }]
    }

    #[test]
    fn agent_run_that_passed_with_skips_is_a_success() {
        assert!(agent_passed_with_skips(
            PASS_WITH_WARNINGS_EXIT_CODE,
            &statuses(1, 1, 0),
            &agent_context()
        ));
    }

    #[test]
    fn pass_with_skips_keeps_its_exit_code_without_an_agent() {
        assert!(!agent_passed_with_skips(
            PASS_WITH_WARNINGS_EXIT_CODE,
            &statuses(1, 1, 0),
            &[]
        ));
        let direct_call_only = vec![AgentContextEntry {
            key: AgentContextEntry::KEY_DIRECT_CALL.to_owned(),
            value: "true".to_owned(),
        }];
        assert!(!agent_passed_with_skips(
            PASS_WITH_WARNINGS_EXIT_CODE,
            &statuses(1, 1, 0),
            &direct_call_only
        ));
    }

    #[test]
    fn pass_with_skips_keeps_its_exit_code_when_nothing_passed() {
        assert!(!agent_passed_with_skips(
            PASS_WITH_WARNINGS_EXIT_CODE,
            &statuses(0, 2, 0),
            &agent_context()
        ));
    }

    #[test]
    fn pass_with_skips_keeps_its_exit_code_with_a_failure() {
        assert!(!agent_passed_with_skips(
            PASS_WITH_WARNINGS_EXIT_CODE,
            &statuses(1, 1, 1),
            &agent_context()
        ));
    }

    #[test]
    fn other_exit_codes_are_not_a_pass_with_skips() {
        for exit_code in [0, 1, 2, 32] {
            assert!(
                !agent_passed_with_skips(exit_code, &statuses(1, 1, 0), &agent_context()),
                "exit code {exit_code}"
            );
        }
    }

    // These category keys identify the Logview MIDs that track executor deaths;
    // a changed key opens a new regression task.
    #[test]
    fn non_zero_exit_category_key_is_not_split_by_status() {
        let error = executor_termination_error(&executor_output(Some(1), None, false)).unwrap();
        assert_eq!(
            error.category_key(),
            "buck2_test/src/command.rs:TEST_EXECUTOR_NON_ZERO_EXIT"
        );
    }

    #[test]
    fn signal_death_category_key_includes_signal_and_core_dump() {
        let error = executor_termination_error(&executor_output(None, Some(11), true)).unwrap();
        assert_eq!(
            error.category_key(),
            "buck2_test/src/command.rs:TEST_EXECUTOR_SIGNALED:core_dumped:signal(11)"
        );
    }

    #[test]
    fn signal_death_without_core_dump_omits_core_tag() {
        let error = executor_termination_error(&executor_output(None, Some(9), false)).unwrap();
        assert_eq!(
            error.category_key(),
            "buck2_test/src/command.rs:TEST_EXECUTOR_SIGNALED:signal(9)"
        );
    }

    #[test]
    fn clean_exit_is_not_an_error() {
        assert!(executor_termination_error(&executor_output(Some(0), None, false)).is_none());
    }

    fn report(executor_exit_code: Option<i32>, undelivered: bool) -> ExecutorReport {
        ExecutorReport {
            executor_exit_code,
            undelivered: undelivered
                .then(|| buck2_error!(ErrorTag::Tonic, "Test executor ended the run early")),
            ..Default::default()
        }
    }

    #[test]
    fn executor_exit_code_stands_when_every_request_was_delivered() {
        for exit_code in [0, 2, 32, 64] {
            assert_eq!(report(Some(exit_code), false).exit_code(), Some(exit_code));
        }
    }

    #[test]
    fn pass_with_an_undelivered_request_is_a_run_with_cancelled_tests() {
        // 64 is tpx's exit code for a pass with skipped tests.
        for passed in [0, 64] {
            assert_eq!(
                report(Some(passed), true).exit_code(),
                Some(2),
                "A pass does not cover the tests the executor never saw"
            );
        }
    }

    #[test]
    fn failing_executor_exit_code_stands_with_an_undelivered_request() {
        for failed in [1, 2, 32, 42] {
            assert_eq!(report(Some(failed), true).exit_code(), Some(failed));
        }
    }

    #[test]
    fn no_executor_exit_code_is_no_verdict() {
        assert_eq!(report(None, true).exit_code(), None);
    }

    fn request_error() -> buck2_error::Error {
        buck2_error!(ErrorTag::Tonic, "Cannot reconnect after connection loss")
    }

    #[test]
    fn undelivered_error_is_categorized_as_the_first_execution_error() {
        for tag in [ErrorTag::ReUnavailable, ErrorTag::ReResourceExhausted] {
            let cause = buck2_error!(tag, "Not run");
            let session = TestSession::new(TestSessionOptions::default());
            session.record_execution_error(cause.dupe());

            let error =
                buck2_data::ErrorReport::from(&undelivered_error(request_error(), &session));
            let cause = buck2_data::ErrorReport::from(&cause);
            assert!(
                error
                    .message
                    .starts_with("Test executor ended the run early\n\nCaused by:\n    Not run"),
                "{}",
                error.message
            );
            assert_eq!(error.category(), cause.category());
            assert_eq!(error.category_key, cause.category_key);
        }
    }

    #[test]
    fn undelivered_error_without_an_execution_error_is_the_request_error() {
        let session = TestSession::new(TestSessionOptions::default());
        let error = buck2_data::ErrorReport::from(&undelivered_error(request_error(), &session));
        assert!(
            error.message.starts_with(
                "Test executor ended the run early\n\nCaused by:\n    \
                 Cannot reconnect after connection loss"
            ),
            "{}",
            error.message
        );
        assert_eq!(
            error.category(),
            Tier::Tier0,
            "The run does not count as a user error"
        );
    }

    #[test]
    fn only_include_labels_in_includes() {
        let filter = TestLabelFiltering::new(
            vec!["include_me".to_owned(), "!not_me".to_owned()],
            vec!["this_doesnt_affect_anything".to_owned()],
            false,
            false,
        );

        assert!(!filter.is_excluded(vec!["include_me"]));
        assert!(filter.is_excluded(vec!["not_me"]));
        assert!(filter.is_excluded(vec!["blah"]));
    }

    /// An include list made only of `!` exclusions (`--include '!slow'`) keeps every target that
    /// is not excluded: without a positive entry there is no allow list.
    #[test]
    fn only_negative_includes_keep_unexcluded_targets() {
        let filter = TestLabelFiltering::new(vec!["!slow".to_owned()], vec![], false, false);
        assert!(filter.is_excluded(vec!["slow"]));
        assert!(!filter.is_excluded(vec!["fast"]));
        assert!(!filter.is_excluded(vec![]));

        let filter = TestLabelFiltering::new(
            vec!["!slow".to_owned(), "!flaky".to_owned()],
            vec!["broken".to_owned()],
            true,
            false,
        );
        assert!(!filter.is_excluded(vec!["fast"]));
        assert!(filter.is_excluded(vec!["flaky"]));
        assert!(filter.is_excluded(vec!["broken"]));
    }

    #[test]
    fn order_of_precedence() {
        let conflicting_filter = TestLabelFiltering::new(
            vec!["!not_me1".to_owned(), "not_me1".to_owned()],
            vec!["not_me2".to_owned()],
            false,
            false,
        );

        assert!(conflicting_filter.is_excluded(vec!["not_me1"]));

        let conflicting_filter = TestLabelFiltering::new(
            vec!["include_me".to_owned(), "!include_me".to_owned()],
            vec!["include_me".to_owned()],
            false,
            false,
        );

        assert!(!conflicting_filter.is_excluded(vec!["include_me"]));

        let conflicting_filter = TestLabelFiltering::new(
            vec!["include_me".to_owned()],
            vec!["!include_me".to_owned()],
            false,
            false,
        );

        assert!(!conflicting_filter.is_excluded(vec!["include_me"]));
    }

    #[test]
    fn always_excludes_overrides_precedence() {
        let filter = TestLabelFiltering::new(
            vec!["include_me".to_owned(), "!not_me1".to_owned()],
            vec!["not_me2".to_owned()],
            true,
            false,
        );

        assert!(!filter.is_excluded(vec!["include_me", "blah"]));
        assert!(filter.is_excluded(vec!["include_me", "not_me1"]));
        assert!(filter.is_excluded(vec!["include_me", "not_me2"]));

        let conflicting_filter = TestLabelFiltering::new(
            vec!["include_me".to_owned(), "!include_me".to_owned()],
            vec!["include_me".to_owned()],
            true,
            false,
        );

        assert!(conflicting_filter.is_excluded(vec!["include_me"]));
    }

    #[test]
    fn test_generate_config_entry_args_empty() {
        let mut args = Vec::new();
        let config_flags = Vec::new();

        generate_config_entry_args(&mut args, &config_flags);

        assert!(args.is_empty());
    }

    #[test]
    fn test_generate_config_entry_args_single_config_flag() {
        let mut args = Vec::new();
        let config_flags = vec![RepresentativeConfigFlag {
            source: Some(representative_config_flag::Source::ConfigFlag(
                "key=value".to_owned(),
            )),
        }];

        generate_config_entry_args(&mut args, &config_flags);

        assert_eq!(args, vec!["--config-entry", "config=key=value"]);
    }

    #[test]
    fn test_generate_config_entry_args_multiple_config_flags() {
        let mut args = Vec::new();
        let config_flags = vec![
            RepresentativeConfigFlag {
                source: Some(representative_config_flag::Source::ConfigFlag(
                    "key1=value1".to_owned(),
                )),
            },
            RepresentativeConfigFlag {
                source: Some(representative_config_flag::Source::ConfigFlag(
                    "key2=value2".to_owned(),
                )),
            },
        ];

        generate_config_entry_args(&mut args, &config_flags);

        assert_eq!(
            args,
            vec!["--config-entry", "config=key1=value1;key2=value2"]
        );
    }

    #[test]
    fn test_generate_config_entry_args_all_types() {
        let mut args = Vec::new();
        let config_flags = vec![
            RepresentativeConfigFlag {
                source: Some(representative_config_flag::Source::ConfigFlag(
                    "config_key=config_value".to_owned(),
                )),
            },
            RepresentativeConfigFlag {
                source: Some(representative_config_flag::Source::ConfigFile(
                    "config_file_path".to_owned(),
                )),
            },
            RepresentativeConfigFlag {
                source: Some(representative_config_flag::Source::ModeFile(
                    "mode_file_path".to_owned(),
                )),
            },
            RepresentativeConfigFlag {
                source: Some(representative_config_flag::Source::Modifier(
                    "modifier_value".to_owned(),
                )),
            },
            RepresentativeConfigFlag {
                source: Some(representative_config_flag::Source::TargetPlatforms(
                    "platform1".to_owned(),
                )),
            },
            RepresentativeConfigFlag {
                source: Some(representative_config_flag::Source::TargetUniverse(
                    "//uni:target".to_owned(),
                )),
            },
        ];

        generate_config_entry_args(&mut args, &config_flags);

        // TargetUniverse is intentionally not passed to TPX, so the output
        // should contain all other types but no entry for target_universe.
        let expected = vec![
            "--config-entry",
            "config=config_key=config_value",
            "--config-entry",
            "config_file=config_file_path",
            "--config-entry",
            "mode=mode_file_path",
            "--config-entry",
            "modifier=modifier_value",
            "--config-entry",
            "target_platforms=platform1",
        ];
        assert_eq!(args, expected);
    }

    #[test]
    fn test_generate_config_entry_args_multiple_same_type() {
        let mut args = Vec::new();
        let config_flags = vec![
            RepresentativeConfigFlag {
                source: Some(representative_config_flag::Source::ConfigFile(
                    "file1.cfg".to_owned(),
                )),
            },
            RepresentativeConfigFlag {
                source: Some(representative_config_flag::Source::ConfigFile(
                    "file2.cfg".to_owned(),
                )),
            },
            RepresentativeConfigFlag {
                source: Some(representative_config_flag::Source::Modifier(
                    "mod1".to_owned(),
                )),
            },
            RepresentativeConfigFlag {
                source: Some(representative_config_flag::Source::Modifier(
                    "mod2".to_owned(),
                )),
            },
        ];

        generate_config_entry_args(&mut args, &config_flags);

        let expected = vec![
            "--config-entry",
            "config_file=file1.cfg;file2.cfg",
            "--config-entry",
            "modifier=mod1;mod2",
        ];
        assert_eq!(args, expected);
    }

    #[test]
    fn test_generate_config_entry_args_with_none_source() {
        let mut args = Vec::new();
        let config_flags = vec![
            RepresentativeConfigFlag {
                source: Some(representative_config_flag::Source::ConfigFlag(
                    "key=value".to_owned(),
                )),
            },
            RepresentativeConfigFlag { source: None },
        ];

        generate_config_entry_args(&mut args, &config_flags);

        assert_eq!(args, vec!["--config-entry", "config=key=value"]);
    }

    fn agent_entry(key: &str, value: &str) -> AgentContextEntry {
        AgentContextEntry {
            key: key.to_owned(),
            value: value.to_owned(),
        }
    }

    #[test]
    fn test_ai_agent_tpx_args_claude_code() {
        let ctx = vec![
            agent_entry("id", "claude_code"),
            agent_entry(
                "invocation_id",
                "claude_code_invocation_c9e892fa-148a-4494-8466-c1f44f1647d3",
            ),
        ];
        assert_eq!(
            ai_agent_tpx_args(&ctx),
            vec![
                "--tags",
                "ai-agent",
                "--tags",
                "ai_agent_id=claude_code",
                "--tags",
                "ai_inv_id=c9e892fa-148a-4494-8466-c1f44f1647d3",
            ]
        );
    }

    #[test]
    fn test_ai_agent_tpx_args_devmate() {
        let ctx = vec![
            agent_entry("id", "devmate_vscode"),
            agent_entry(
                "invocation_id",
                "agent--38920caa-4558-45dd-bc90-b6abff501f8a",
            ),
        ];
        let args = ai_agent_tpx_args(&ctx);
        assert_eq!(
            args,
            vec![
                "--tags",
                "ai-agent",
                "--tags",
                "ai_agent_id=devmate_vscode",
                "--tags",
                "ai_inv_id=agent--38920caa-4558-45dd-bc90-b6abff501f8a",
            ]
        );
    }

    #[test]
    fn test_ai_agent_tpx_args_no_invocation_id() {
        let ctx = vec![agent_entry("id", "some_agent")];
        assert_eq!(
            ai_agent_tpx_args(&ctx),
            vec!["--tags", "ai-agent", "--tags", "ai_agent_id=some_agent"]
        );
    }

    #[test]
    fn test_ai_agent_tpx_args_no_agent() {
        let ctx = vec![agent_entry("intent", "build")];
        let args = ai_agent_tpx_args(&ctx);
        assert!(args.is_empty());
    }

    #[test]
    fn test_ai_agent_tpx_args_tag_too_long() {
        let long_name = "a".repeat(80); // ai_agent_id= is 14 chars + 80 = 94 > 80
        let ctx = vec![agent_entry("id", &long_name)];
        let args = ai_agent_tpx_args(&ctx);
        // ai-agent (8 chars) is kept, ai_agent_id=aaa... (94 chars) is dropped
        assert_eq!(args, vec!["--tags", "ai-agent"]);
    }

    #[test]
    fn internal_runner_config_defaults_to_all() {
        let config = InternalRunnerConfig::parse(None);
        assert!(config.should_use("rust"));
        assert!(config.should_use("gtest"));
    }

    #[test]
    fn internal_runner_config_true_enables_all() {
        let config = InternalRunnerConfig::parse(Some("true"));
        assert!(config.should_use("rust"));
        assert!(config.should_use("gtest"));
    }

    #[test]
    fn internal_runner_config_false_disables_all() {
        let config = InternalRunnerConfig::parse(Some("false"));
        assert!(!config.should_use("rust"));
        assert!(!config.should_use("gtest"));
    }

    #[test]
    fn internal_runner_config_comma_separated_frameworks() {
        let config = InternalRunnerConfig::parse(Some("rust,gtest"));
        assert!(config.should_use("rust"));
        assert!(config.should_use("gtest"));
        assert!(!config.should_use("python"));
    }

    #[test]
    fn internal_runner_config_trims_whitespace() {
        let config = InternalRunnerConfig::parse(Some(" rust , gtest "));
        assert!(config.should_use("rust"));
        assert!(config.should_use("gtest"));
    }

    #[test]
    fn internal_runner_config_empty_string_disables() {
        let config = InternalRunnerConfig::parse(Some(""));
        assert!(!config.should_use("rust"));
    }
}
