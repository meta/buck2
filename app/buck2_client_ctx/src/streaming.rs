/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use async_trait::async_trait;
use buck2_agent_interactive::Advice;
use buck2_common::argv::Argv;
use buck2_common::argv::SanitizedArgv;
use buck2_common::invocation_paths::DEFAULT_ISOLATION_DIR;
use buck2_common::invocation_paths::InvocationPaths;
use buck2_error::ErrorTag;
use buck2_error::ExitCode;
use buck2_error::buck2_error;
use buck2_event_log::write::EventLogFiles;
use buck2_event_observer::span_tracker::EventTimestamp;
use buck2_settings::BuckconfigSource;
use buck2_settings::BuildMetrics;
use buck2_wrapper_common::BUCK2_SKIPPED_LIVE_DAEMON_MARKER;
use dupe::Dupe;

use crate::client_ctx::AgentAdvice;
use crate::client_ctx::BuckSubcommand;
use crate::client_ctx::ClientCommandContext;
use crate::common::BuckArgMatches;
use crate::common::CommonBuildConfigurationOptions;
use crate::common::CommonEventLogOptions;
use crate::common::CommonStarlarkOptions;
use crate::common::ui::CommonConsoleOptions;
use crate::common::ui::get_console_with_root;
use crate::daemon::client::BuckdClientConnector;
use crate::daemon::client::connect::BuckdConnectDaemonOptions;
use crate::daemon::client::connect::BuckdConnectOptions;
use crate::daemon::client::connect::BuckdConnectOutcome;
use crate::daemon::client::connect::DaemonConstraintsRequest;
use crate::daemon::client::connect::DaemonReplacementPolicy;
use crate::daemon::client::connect::DaemonStartupMode;
use crate::daemon::client::connect::DesiredTraceIoState;
use crate::daemon::client::connect::client_declined_to_connect;
use crate::daemon::client::connect::remove_in_process_daemon_info;
use crate::daemon::client::connect::try_connect_buckd;
use crate::events_ctx::EventsCtx;
use crate::exit_result::ExitResult;
use crate::path_arg::PathArg;
use crate::restarter::RestartState;
use crate::signal_handler::with_simple_sigint_handler;
use crate::subscribers::build_graph_stats::BuildGraphStats;
use crate::subscribers::build_id_writer::BuildIdWriter;
use crate::subscribers::daemon_event_log_upload::DaemonEventLogUpload;
use crate::subscribers::event_log::EventLog;
use crate::subscribers::health_check_subscriber::HealthCheckSubscriber;
#[cfg(fbcode_build)]
use crate::subscribers::re_log::ReLog;
use crate::subscribers::subscriber::EventSubscriber;
use crate::subscribers::superconsole::timekeeper::RealtimeClock;
use crate::subscribers::superconsole::timekeeper::Timekeeper;
use crate::subscribers::test_id_writer::TestIdWriter;

const HEALTH_CHECK_CHANNEL_SIZE: usize = 100;

fn update_events_ctx<T: StreamingCommand>(
    cmd: &T,
    matches: BuckArgMatches<'_>,
    ctx: &ClientCommandContext,
    events_ctx: &mut EventsCtx,
) {
    let console_opts = cmd.console_opts();
    let event_log_opts = cmd.event_log_opts();
    let mut subscribers = vec![];
    let expect_spans = cmd.should_expect_spans();

    let paths = ctx.paths().ok();

    // Need this to get information from one subscriber (event_log)
    // and log it in another (invocation_recorder)
    let log_size_counter_bytes = Some(Arc::new(AtomicU64::new(0)));

    let enable_health_checks = ctx
        .buck_settings()
        .and_then(|settings| {
            let mut buckconfig = ctx.immediate_config.root_config()?;
            settings.invocation.health_check.enabled(&mut buckconfig)
        })
        .unwrap_or(false);

    let (
        health_check_tags_receiver,
        health_check_display_reports_receiver,
        health_check_subscriber,
    ) = if enable_health_checks {
        let (tag_tx, tag_rx) = tokio::sync::mpsc::channel(HEALTH_CHECK_CHANNEL_SIZE);
        let (report_tx, report_rx) = tokio::sync::mpsc::channel(HEALTH_CHECK_CHANNEL_SIZE);
        let subscriber = HealthCheckSubscriber::new(tag_tx, report_tx, paths);
        (Some(tag_rx), Some(report_rx), Some(subscriber))
    } else {
        (None, None, None)
    };

    let (console_subscriber, used_superconsole) = get_console_with_root(
        ctx.trace_id.dupe(),
        console_opts.console_type,
        ctx.verbosity,
        expect_spans,
        Timekeeper::new(
            Box::new(RealtimeClock),
            EventTimestamp(ctx.start_time.into()),
        ),
        T::COMMAND_NAME,
        console_opts.superconsole_config(),
        health_check_display_reports_receiver,
    );
    subscribers.push(console_subscriber);
    events_ctx.used_superconsole = used_superconsole;

    if let Some(paths) = paths {
        #[cfg(fbcode_build)]
        {
            let re_log_subscriber = ReLog::new(paths.isolation.clone());
            subscribers.push(Box::new(re_log_subscriber));
        }

        if !event_log_opts.no_event_log {
            if ctx.daemon_event_log.is_some() {
                subscribers.push(Box::<DaemonEventLogUpload>::default());
            } else {
                subscribers.push(Box::new(EventLog::new(
                    command_event_log::<T>(ctx, paths),
                    event_log_copies(cmd, ctx),
                    ctx.working_dir.clone(),
                    cmd.sanitize_argv(ctx.argv.clone()),
                    ctx.start_time,
                    log_size_counter_bytes.clone(),
                )));
            }
        }
    }
    if let Some(build_id_writer) = get_build_id_writer(cmd.event_log_opts(), ctx) {
        subscribers.push(build_id_writer)
    }
    if let Some(test_id_writer) = get_test_id_writer(cmd, ctx) {
        subscribers.push(test_id_writer)
    }
    if let Some(build_graph_stats) = get_build_graph_stats(cmd, ctx) {
        subscribers.push(build_graph_stats)
    }
    let representative_config_flags = if ctx.paths().is_ok() {
        matches.get_representative_config_flags()
    } else {
        Vec::new()
    };

    if let Some(recorder) = events_ctx.recorder.as_mut() {
        recorder.update_for_command(
            ctx,
            cmd.event_log_opts(),
            cmd.sanitize_argv(ctx.argv.clone()).argv,
            Some(cmd.build_config_opts()),
            representative_config_flags,
            log_size_counter_bytes,
            health_check_tags_receiver,
            paths,
        );
    }

    if let Some(subscriber) = health_check_subscriber {
        subscribers.push(subscriber);
    }

    subscribers.extend(cmd.extra_subscribers());
    events_ctx.subscribers = subscribers;
}

/// Trait to generalize the behavior of executable buck2 commands that rely on a server.
/// This trait is most helpful when the command wants a superconsole, to stream events, etc.
/// However, this is the most robustly tested of our code paths, and there is little cost to defaulting to it.
/// As a result, prefer to default to streaming mode unless there is a compelling reason not to
/// (e.g `status`)
#[async_trait(?Send)]
pub trait StreamingCommand: Sized + Send + Sync {
    const COMMAND_NAME: &'static str;

    /// Run the command.
    async fn exec_impl(
        self,
        buckd: &mut BuckdClientConnector,
        matches: BuckArgMatches<'_>,
        ctx: &mut ClientCommandContext<'_>,
        events_ctx: &mut EventsCtx,
    ) -> ExitResult;

    /// Should we only connect to existing servers (`true`), or spawn a new server if required (`false`).
    /// Defaults to `false`.
    fn existing_only() -> bool {
        false
    }

    fn trace_io(&self) -> DesiredTraceIoState {
        DesiredTraceIoState::Existing
    }

    fn daemon_startup_mode() -> DaemonStartupMode {
        DaemonStartupMode::Standard
    }

    fn daemon_replacement_policy(&self) -> DaemonReplacementPolicy {
        DaemonReplacementPolicy::Allow
    }

    fn console_opts(&self) -> &CommonConsoleOptions;

    fn event_log_opts(&self) -> &CommonEventLogOptions;

    fn build_config_opts(&self) -> &CommonBuildConfigurationOptions;

    fn starlark_opts(&self) -> &CommonStarlarkOptions;

    fn extra_subscribers(&self) -> Vec<Box<dyn EventSubscriber>> {
        vec![]
    }

    fn sanitize_argv(&self, argv: Argv) -> SanitizedArgv {
        argv.no_need_to_sanitize()
    }

    /// Some commands should always be displaying
    /// at least 1 ongoing process in the terminal, aka "spans".
    /// In the simple console, we want to display a "Waiting for daemon..." message
    /// exclusively for these commands whenever there are long periods without spans.
    fn should_expect_spans(&self) -> bool {
        true
    }

    /// Currently only for BxlCommand.
    fn user_event_log(&self) -> &Option<PathArg> {
        &None
    }

    /// Path to write test session ID. Currently only for TestCommand.
    fn write_test_id(&self) -> &Option<PathArg> {
        &None
    }
}

impl<T: StreamingCommand> BuckSubcommand for T {
    const COMMAND_NAME: &'static str = T::COMMAND_NAME;

    /// Actual call that runs a `StreamingCommand`.
    /// Handles the business of setting up a server connection for streaming.
    async fn exec_impl(
        self,
        matches: BuckArgMatches<'_>,
        mut ctx: ClientCommandContext<'_>,
        events_ctx: &mut EventsCtx,
    ) -> ExitResult {
        if ctx.start_in_process_daemon.is_some()
            && matches!(
                self.daemon_replacement_policy(),
                DaemonReplacementPolicy::Refuse
            )
        {
            return ExitResult::bail(format!(
                "`--no-buckd` cannot be used when `{}` refuses to replace a live daemon",
                T::COMMAND_NAME
            ));
        }
        if let Err(err) = validate_vacant_unshared_option(
            self.build_config_opts()
                .start_daemon_only_if_vacant_unshared,
            ctx.start_in_process_daemon.is_some(),
            cfg!(windows),
        ) {
            return ExitResult::err_with_exit_code(err, ExitCode::UserError);
        }
        let in_process_daemon_dir = match &ctx.start_in_process_daemon {
            None => None,
            Some(_) => Some(ctx.paths()?.daemon_dir()?),
        };
        let work = async {
            let mut connect_options = if T::existing_only() {
                BuckdConnectOptions::ExistingOnly
            } else {
                let mut req =
                    DaemonConstraintsRequest::new(ctx.immediate_config, T::trace_io(&self))?;
                if let RestartState::Restarted(restart_request) = &events_ctx.restart_state {
                    restart_request.apply_to_constraints(&mut req);
                }
                BuckdConnectOptions::Options(BuckdConnectDaemonOptions {
                    constraints: req,
                    daemon_startup_mode: T::daemon_startup_mode(),
                    replacement_policy: self.daemon_replacement_policy(),
                    new_isolation_dir_advice: if ctx.paths()?.isolation.as_str()
                        == DEFAULT_ISOLATION_DIR
                    {
                        AgentAdvice::not_applicable(Advice::NewIsolationDir)
                    } else {
                        ctx.agent_advice(Advice::NewIsolationDir)?
                    },
                    trace_id: ctx.trace_id.dupe(),
                    vacant_unshared_only: self
                        .build_config_opts()
                        .start_daemon_only_if_vacant_unshared,
                    #[cfg(all(fbcode_build, target_os = "linux"))]
                    allow_daemon_start_unsandboxed_via_wrapper: ctx
                        .immediate_config
                        .allow_daemon_start_unsandboxed_via_wrapper()?,
                })
            };
            let buckd = match ctx.start_in_process_daemon.take() {
                None => try_connect_buckd(connect_options, events_ctx, ctx.paths()?).await,
                Some(start_in_process_daemon) => {
                    // Start in-process daemon, wait until it is ready to accept connections.
                    start_in_process_daemon()?;

                    // Do not attempt to spawn a daemon if connect failed.
                    // Connect should not fail.
                    connect_options = BuckdConnectOptions::ExistingOnly;

                    try_connect_buckd(connect_options, events_ctx, ctx.paths()?).await
                }
            };

            let mut buckd = match buckd {
                Ok(BuckdConnectOutcome::Connected(buckd)) => buckd,
                Ok(BuckdConnectOutcome::SkippedLiveDaemon(reason)) => {
                    if matches!(events_ctx.restart_state, RestartState::Restarted(_)) {
                        return ExitResult::err_with_exit_code(
                            buck2_error!(
                                ErrorTag::DaemonConnect,
                                "Cannot restart {}: {reason}; {BUCK2_SKIPPED_LIVE_DAEMON_MARKER}",
                                T::COMMAND_NAME
                            ),
                            ExitCode::ConnectError,
                        );
                    }
                    events_ctx
                        .eprintln(&format!(
                            "Skipping {}: {reason}; {BUCK2_SKIPPED_LIVE_DAEMON_MARKER}",
                            T::COMMAND_NAME
                        ))
                        .await?;
                    return ExitResult::success();
                }
                Err(e) if client_declined_to_connect(&e) => return ExitResult::err(e),
                Err(e) => {
                    return ExitResult::err_with_exit_code(e, ExitCode::ConnectError);
                }
            };

            events_ctx.daemon_pid = Some(buckd.daemon_pid);
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            events_ctx.monitor_daemon_exit(buckd.daemon_pid);
            events_ctx.cgroup_path_of_buck2_daemon = buckd.cgroup_path_of_buck2_daemon.clone();
            events_ctx.daemon_start_instant = buckd.daemon_start_instant;
            if let RestartState::Watching(restarter) = &mut events_ctx.restart_state {
                restarter.connected(buckd.daemon_constraints());
            }

            self.exec_impl(&mut buckd, matches, &mut ctx, events_ctx)
                .await
        };

        // FIXME: move this into client_ctx
        let result = with_simple_sigint_handler(work)
            .await
            .unwrap_or_else(ExitResult::signal_interrupt);
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        events_ctx.stop_monitoring_daemon_exit();

        // The in-process daemon dies with this client: by exit, or by `run` replacing the client
        // with the target. The command is done or interrupted, so the record goes now, before
        // either.
        if let Some(daemon_dir) = in_process_daemon_dir {
            remove_in_process_daemon_info(&daemon_dir);
        }

        result
    }

    fn update_events_ctx(
        &self,
        matches: BuckArgMatches<'_>,
        ctx: &ClientCommandContext,
        events_ctx: &mut EventsCtx,
    ) {
        update_events_ctx(self, matches, ctx, events_ctx);
    }

    fn event_log_opts(&self) -> &CommonEventLogOptions {
        self.event_log_opts()
    }

    fn user_event_log(&self) -> &Option<PathArg> {
        self.user_event_log()
    }

    fn sanitize_argv(&self, argv: Argv) -> SanitizedArgv {
        self.sanitize_argv(argv)
    }

    fn logging_name(&self) -> &'static str {
        Self::COMMAND_NAME
    }
}

/// The event log of the command, in the log directory.
fn command_event_log<T: StreamingCommand>(
    ctx: &ClientCommandContext,
    paths: &InvocationPaths,
) -> EventLogFiles {
    EventLogFiles::Command {
        logdir: paths.log_dir(),
        command_name: T::COMMAND_NAME.to_owned(),
        retained_event_logs: ctx
            .buck_settings()
            .map(|settings| settings.invocation.event_log.retained_logs())
            .unwrap_or_else(|_| buck2_settings::EventLog::default().retained_logs()),
        recompressed_for_upload: false,
    }
}

/// The copies of the event log that the command's arguments ask for, if any.
fn event_log_copies<T: StreamingCommand>(
    cmd: &T,
    ctx: &ClientCommandContext,
) -> Option<EventLogFiles> {
    let resolve = |path: &Option<PathArg>| path.as_ref().map(|p| p.resolve(&ctx.working_dir));
    let event_log = resolve(&cmd.event_log_opts().event_log);
    let user_event_log = resolve(cmd.user_event_log());
    (event_log.is_some() || user_event_log.is_some()).then_some(EventLogFiles::Copies {
        event_log,
        user_event_log,
    })
}

fn get_build_id_writer(
    opts: &CommonEventLogOptions,
    ctx: &ClientCommandContext,
) -> Option<Box<dyn EventSubscriber>> {
    if let Some(file_loc) = opts.write_build_id.as_ref() {
        Some(Box::new(BuildIdWriter::new(
            file_loc.resolve(&ctx.working_dir),
        )))
    } else {
        None
    }
}

fn get_test_id_writer<T: StreamingCommand>(
    cmd: &T,
    ctx: &ClientCommandContext,
) -> Option<Box<dyn EventSubscriber>> {
    if let Some(file_loc) = cmd.write_test_id().as_ref() {
        Some(Box::new(TestIdWriter::new(
            file_loc.resolve(&ctx.working_dir),
        )))
    } else {
        None
    }
}

fn get_build_graph_stats<T: StreamingCommand>(
    cmd: &T,
    ctx: &ClientCommandContext,
) -> Option<Box<dyn EventSubscriber>> {
    if should_handle_build_graph_stats(cmd, ctx) {
        Some(Box::new(BuildGraphStats::new(
            ctx.fbinit(),
            ctx.trace_id.dupe(),
        )))
    } else {
        None
    }
}

/// The `--config section.property=value` flags of a command, read as a buckconfig. The client
/// has not loaded the repository's buckconfig files when it decides what to subscribe to, so
/// this is all of buckconfig that a setting's fallback can see here.
struct ConfigFlags<'a>(&'a [String]);

impl BuckconfigSource for ConfigFlags<'_> {
    fn get(&mut self, section: &str, property: &str) -> buck2_error::Result<Option<String>> {
        Ok(self
            .0
            .iter()
            .rev()
            .find_map(|flag| {
                let (key, value) = flag.split_once('=')?;
                (key.split_once('.') == Some((section, property))).then_some(value)
            })
            // An empty value unsets the key.
            .filter(|value| !value.is_empty())
            .map(str::to_owned))
    }
}

fn should_handle_build_graph_stats<T: StreamingCommand>(
    cmd: &T,
    ctx: &ClientCommandContext,
) -> bool {
    // Currently, we only care about graph size info in BuildResponse which build command produces
    if cmd.logging_name() != "build" {
        return false;
    }
    let default_settings;
    let build_metrics = match ctx.buck_settings() {
        Ok(settings) => &settings.invocation.build_metrics,
        // Outside of a repository there are no settings files; the flags still count.
        Err(_) => {
            default_settings = BuildMetrics::default();
            &default_settings
        }
    };
    build_metrics
        .configured_graph_size(&mut ConfigFlags(&cmd.build_config_opts().config_values))
        .unwrap_or(false)
}

fn validate_vacant_unshared_option(
    vacant_unshared_only: bool,
    has_in_process_daemon: bool,
    is_windows: bool,
) -> buck2_error::Result<()> {
    if vacant_unshared_only && is_windows {
        return Err(buck2_error::buck2_error!(
            buck2_error::ErrorTag::Input,
            "`--start-daemon-only-if-vacant-unshared` is not supported on Windows because detached daemon startup does not synchronize first-marker publication under `BuckdLifecycleLock`"
        ));
    }
    if vacant_unshared_only && has_in_process_daemon {
        return Err(buck2_error::buck2_error!(
            buck2_error::ErrorTag::Input,
            "`--start-daemon-only-if-vacant-unshared` cannot be combined with `--no-buckd` / `BUCK2_NO_BUCKD`"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_validate_vacant_unshared_option() {
        assert!(validate_vacant_unshared_option(false, false, false).is_ok());
        assert!(validate_vacant_unshared_option(false, true, false).is_ok());
        assert!(validate_vacant_unshared_option(false, false, true).is_ok());
        assert!(validate_vacant_unshared_option(true, false, false).is_ok());

        let in_process_err = validate_vacant_unshared_option(true, true, false)
            .expect_err("vacant_unshared_only must reject --no-buckd / BUCK2_NO_BUCKD");
        assert!(in_process_err.has_tag(buck2_error::ErrorTag::Input));

        let windows_err = validate_vacant_unshared_option(true, false, true)
            .expect_err("vacant_unshared_only must reject Windows detached daemon startup");
        assert!(windows_err.has_tag(buck2_error::ErrorTag::Input));
        assert!(windows_err.to_string().contains("not supported on Windows"));
    }

    #[test]
    fn test_config_flags_read_the_last_flag_for_a_key() -> buck2_error::Result<()> {
        let flags = [
            "buck2.log_configured_graph_size=false".to_owned(),
            "buck2.other=1".to_owned(),
            "buck2.log_configured_graph_size=true".to_owned(),
        ];
        let mut flags = ConfigFlags(&flags);
        assert_eq!(
            flags.get("buck2", "log_configured_graph_size")?.as_deref(),
            Some("true")
        );
        assert_eq!(flags.get("buck2", "missing")?, None);
        assert_eq!(
            ConfigFlags(&["a.b=1".to_owned(), "a.b=".to_owned()]).get("a", "b")?,
            None
        );
        assert_eq!(flags.get("other", "log_configured_graph_size")?, None);
        // The setting falls back to the flag.
        assert!(BuildMetrics::default().configured_graph_size(&mut flags)?);
        Ok(())
    }
}
