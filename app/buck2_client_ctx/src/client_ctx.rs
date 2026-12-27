/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::future::Future;
use std::time::SystemTime;

use buck2_agent_interactive::Advice;
use buck2_agent_interactive::Decision;
use buck2_agent_interactive::Invocation;
use buck2_cli_proto::ClientContext;
use buck2_cli_proto::DaemonEventLogRequest;
use buck2_cli_proto::TenantIdentity;
use buck2_cli_proto::client_context::ExitWhen as GrpcExitWhen;
use buck2_cli_proto::client_context::HostArchOverride as GrpcHostArchOverride;
use buck2_cli_proto::client_context::HostPlatformOverride as GrpcHostPlatformOverride;
use buck2_cli_proto::client_context::PreemptibleWhen as GrpcPreemptibleWhen;
use buck2_common::argv::Argv;
use buck2_common::argv::SanitizedArgv;
use buck2_common::daemon_dir::DaemonDir;
use buck2_common::init::LogDownloadMethod;
use buck2_common::invocation_paths::InvocationPaths;
use buck2_common::invocation_paths_result::InvocationPathsResult;
use buck2_common::manifold::BucketsConfig;
use buck2_core::error::buck2_hard_error_env;
use buck2_core::error::buck2_show_soft_errors_env;
use buck2_error::BuckErrorContext;
use buck2_error::ErrorTag;
use buck2_error::buck2_error;
use buck2_event_observer::verbosity::Verbosity;
use buck2_fs::fs_util;
use buck2_fs::paths::abs_path::AbsPathBuf;
use buck2_fs::paths::file_name::FileNameBuf;
use buck2_fs::working_dir::AbsWorkingDir;
use buck2_settings::BuckSettings;
use buck2_settings::ResolvedSettings;
use buck2_wrapper_common::invocation_id::TraceId;
use dupe::Dupe;
use superconsole::Stdin;
use tokio::runtime::Runtime;

use crate::agent_context::AgentContext;
use crate::agent_context::coding_agent_metadata_env;
use crate::agent_invocation_info::AgentInvocationInfo;
use crate::client_metadata::ClientMetadata;
use crate::command_origin::command_origin_of_this_process;
use crate::common::BuckArgMatches;
use crate::common::CommonEventLogOptions;
use crate::common::ExitWhen;
use crate::common::HostArchOverride;
use crate::common::HostPlatformOverride;
use crate::common::PreemptibleWhen;
use crate::common::ui::CommonConsoleOptions;
use crate::console_interaction_stream::ConsoleInteractionStream;
use crate::daemon::client::connect::DaemonConstraintsRequest;
use crate::daemon::client::connect::DesiredTraceIoState;
use crate::daemon::client::tenant_slot::SlotOwner;
use crate::daemon::client::tenant_slot::probe_slot;
use crate::daemon_constraints::get_possibly_nested_invocation_daemon_uuid;
use crate::events_ctx::EventsCtx;
use crate::exit_result::ExitResult;
use crate::immediate_config::ImmediateConfigContext;
use crate::path_arg::PathArg;
use crate::streaming::StreamingCommand;

pub struct ClientCommandContext<'a> {
    init: fbinit::FacebookInit,
    pub immediate_config: &'a ImmediateConfigContext<'a>,
    paths: InvocationPathsResult,
    pub working_dir: AbsWorkingDir,
    pub verbosity: Verbosity,
    pub start_time: SystemTime,
    /// When set, this function is called to launch in process daemon.
    /// The function returns `Ok` when daemon successfully started
    /// and ready to accept connections.
    pub(crate) start_in_process_daemon:
        Option<Box<dyn FnOnce() -> buck2_error::Result<()> + Send + Sync>>,
    pub(crate) argv: Argv,
    pub trace_id: TraceId,
    stdin: &'a mut Stdin,
    runtime: &'a Runtime,
    oncall: Option<String>,
    pub(crate) client_metadata: Vec<ClientMetadata>,
    pub(crate) isolation: FileNameBuf,
    agent_invocation_info: AgentInvocationInfo,
    /// Set if the daemon writes the event log of the command, and the client none. Set when
    /// the command is run: until then it is not known whether the command has an event log.
    pub(crate) daemon_event_log: Option<DaemonEventLog>,
}

/// What the daemon is given to write a command's event log: the command line for the log's
/// header, and the copies of the log that the command's arguments ask for.
pub(crate) struct DaemonEventLog {
    argv: SanitizedArgv,
    event_log: Option<AbsPathBuf>,
    user_event_log: Option<AbsPathBuf>,
}

/// The path that the daemon is given for a copy of the event log at `path`: `path` with its
/// symlinks resolved.
///
/// `/dev/stdout` and `/dev/fd/N` are symlinks to what this process has open, and lead to
/// the daemon's own files in the daemon. Resolved, they are the path of the file itself.
/// A pipe has no path: its link (`pipe:[1234]`) leads nowhere, so it exists but does not
/// resolve, and is refused. Linux only: on macOS these are not symlinks.
fn resolve_event_log_copy_path(path: AbsPathBuf) -> buck2_error::Result<AbsPathBuf> {
    match fs_util::canonicalize(&path) {
        Ok(resolved) => Ok(resolved.into_abs_path_buf()),
        // It exists and does not resolve: a pipe.
        Err(_) if matches!(fs_util::try_exists(&path), Ok(true)) => Err(buck2_error!(
            ErrorTag::Input,
            "The daemon writes the copies of this command's event log, and cannot open `{}`: \
             it is a pipe, or another file that only the buck2 client has open. Give the \
             path of a file.",
            path.display()
        )),
        // The daemon creates it, or reports why it cannot.
        Err(_) => Ok(path),
    }
}

/// A client-side guard's verdict on one operation, together with what to record about it.
#[derive(Debug, Clone, Copy)]
pub struct AgentAdvice {
    advice: Advice,
    decision: Decision,
    /// Whether the guard is on, for a direct call in a repository. `None` for every other call,
    /// which is outside the guards' A/B tests and records nothing.
    enabled: Option<bool>,
}

impl AgentAdvice {
    /// For an operation the guard does not cover, such as starting the default isolation's daemon.
    pub(crate) fn not_applicable(advice: Advice) -> Self {
        Self {
            advice,
            decision: Decision::Inactive,
            enabled: None,
        }
    }

    pub(crate) fn decision(self) -> Decision {
        self.decision
    }

    /// The guard's state, recorded in both arms of its A/B test, followed by its decision when it
    /// acted.
    pub(crate) fn tags(self) -> Vec<String> {
        self.enabled
            .map(|enabled| self.advice.state_tag(enabled))
            .into_iter()
            .chain(self.decision.tag().map(str::to_owned))
            .collect()
    }
}

impl<'a> ClientCommandContext<'a> {
    pub fn new(
        init: fbinit::FacebookInit,
        immediate_config: &'a ImmediateConfigContext<'a>,
        paths: InvocationPathsResult,
        working_dir: AbsWorkingDir,
        verbosity: Verbosity,
        start_time: SystemTime,
        start_in_process_daemon: Option<Box<dyn FnOnce() -> buck2_error::Result<()> + Send + Sync>>,
        argv: Argv,
        trace_id: TraceId,
        stdin: &'a mut Stdin,
        runtime: &'a Runtime,
        oncall: Option<String>,
        client_metadata: Vec<ClientMetadata>,
        isolation: FileNameBuf,
        agent_invocation_info: AgentInvocationInfo,
    ) -> Self {
        ClientCommandContext {
            init,
            immediate_config,
            paths,
            working_dir,
            verbosity,
            start_time,
            start_in_process_daemon,
            argv,
            trace_id,
            stdin,
            runtime,
            oncall,
            client_metadata,
            isolation,
            agent_invocation_info,
            daemon_event_log: None,
        }
    }

    /// Check whether the expanded argv (after flagfile expansion) contains a `--` separator.
    pub fn expanded_argv_has_separator(&self) -> bool {
        self.argv.expanded_argv.args().any(|arg| arg == "--")
    }

    pub fn fbinit(&self) -> fbinit::FacebookInit {
        self.init
    }

    pub fn agent_context(&self) -> &AgentContext {
        self.agent_invocation_info.agent_context()
    }

    pub(crate) fn agent_invocation_info(&self) -> &AgentInvocationInfo {
        &self.agent_invocation_info
    }

    pub fn paths(&self) -> buck2_error::Result<&InvocationPaths> {
        match &self.paths {
            InvocationPathsResult::Paths(p) => {
                self.select_unidaemon_namespace(p)?;
                Ok(p)
            }
            InvocationPathsResult::OutsideOfRepo(e) | InvocationPathsResult::OtherError(e) => {
                Err(e.dupe())
            }
        }
    }

    pub fn maybe_paths(&self) -> buck2_error::Result<Option<&InvocationPaths>> {
        match &self.paths {
            InvocationPathsResult::Paths(p) => {
                self.select_unidaemon_namespace(p)?;
                Ok(Some(p))
            }
            InvocationPathsResult::OutsideOfRepo(_) => Ok(None), // commands like log don't need a root but still need to create an invocation record
            InvocationPathsResult::OtherError(e) => Err(e.dupe()),
        }
    }

    /// Under daemon sharing a client addresses the namespace its own constraints hash to,
    /// before it has talked to any daemon. The key here takes the trace-I/O state as whatever
    /// a running daemon has; a command that may start a daemon hashes again when it connects,
    /// with the trace-I/O state it was asked for, which can name another namespace.
    fn select_unidaemon_namespace(&self, paths: &InvocationPaths) -> buck2_error::Result<()> {
        if paths.unidaemon_key().is_none() && paths.shares_daemon() {
            let constraints = DaemonConstraintsRequest::new(
                self.immediate_config,
                DesiredTraceIoState::Existing,
            )?;
            paths.select_unidaemon(constraints.compatibility_key()?);
        }
        Ok(())
    }

    /// The directory of the daemon that serves this tenant, for commands that read it without
    /// connecting. Under daemon sharing that is the namespace the tenant's proxy reports,
    /// or, without a proxy, the namespace of this client's own constraints.
    pub async fn resolve_tenant_daemon_dir(&self) -> buck2_error::Result<DaemonDir> {
        let paths = self.paths()?;
        if paths.routing()?.is_shared()
            && let SlotOwner::Proxy(proxy) = probe_slot(paths).await?
        {
            paths.select_tenant_generation(proxy.generation);
            paths.select_unidaemon(proxy.key);
        }
        paths.daemon_dir()
    }

    /// Loads settings for the invocation's repository without parsing its build configuration.
    pub fn buck_settings(&self) -> buck2_error::Result<&BuckSettings> {
        self.immediate_config
            .buck_settings(self.paths()?.project_root())
    }

    /// Like [`buck_settings`](Self::buck_settings), with where each value came from.
    pub fn resolved_settings(&self) -> buck2_error::Result<ResolvedSettings> {
        self.immediate_config
            .resolved_settings(self.paths()?.project_root())
    }

    /// The report `buck2 audit settings` and `buck2 rage` show, with the
    /// buckconfig fallbacks read from the root config as the client reads them.
    pub fn settings_report(&self) -> buck2_error::Result<buck2_settings::SettingsReport> {
        let resolved = self.resolved_settings()?;
        let mut buckconfig = self.immediate_config.root_config()?;
        buck2_settings::SettingsReport::new(&resolved, &mut buckconfig)
    }

    /// Evaluates repository-scoped advice without loading build configuration.
    /// Callers apply the decision only when the guarded operation will actually run.
    pub fn agent_advice(&self, advice: Advice) -> buck2_error::Result<AgentAdvice> {
        let agent = self.agent_context();
        if !agent.is_direct_call() || self.maybe_paths()?.is_none() {
            return Ok(AgentAdvice::not_applicable(advice));
        }
        let settings = &self.buck_settings()?.invocation;
        let enabled = match advice {
            Advice::Killall => settings.agent_interactive.killall_enabled(),
            Advice::Clean => settings.agent_interactive.clean_enabled(),
            Advice::NewIsolationDir => settings.agent_interactive.new_isolation_dir_enabled(),
            // These policies need daemon configuration, parsed patterns, or resolved rule types.
            Advice::Build(_) | Advice::ConfigChange | Advice::RecursivePatterns => {
                return Ok(AgentAdvice::not_applicable(advice));
            }
        };
        let decision = advice.evaluate(
            &Invocation {
                enabled,
                direct_call: agent.is_direct_call(),
                reason: agent.reason(),
            },
            agent.is_advice_acknowledged(advice.id()),
        );
        Ok(AgentAdvice {
            advice,
            decision,
            enabled: Some(enabled),
        })
    }

    pub fn with_runtime<Fut, F>(self, func: F) -> <Fut as Future>::Output
    where
        Fut: Future + 'a,
        F: FnOnce(ClientCommandContext<'a>) -> Fut,
    {
        self.runtime.block_on(func(self))
    }

    pub fn exec<T: BuckSubcommand>(
        self,
        cmd: T,
        matches: BuckArgMatches<'_>,
        events_ctx: &mut EventsCtx,
    ) -> ExitResult {
        self.with_runtime(|ctx| ctx.exec_async(cmd, matches, events_ctx))
    }

    // Handles setting up subscribers, executing a command and finalizing logging.
    pub async fn exec_async<T: BuckSubcommand>(
        mut self,
        cmd: T,
        matches: BuckArgMatches<'_>,
        events_ctx: &mut EventsCtx,
    ) -> ExitResult {
        // The daemon writes the log of a command that has one, if the setting says so.
        if !cmd.event_log_opts().no_event_log && self.event_log_written_by_daemon() {
            let copy = |path: &Option<PathArg>| {
                path.as_ref()
                    .map(|p| resolve_event_log_copy_path(p.resolve(&self.working_dir)))
                    .transpose()
            };
            let event_log = copy(&cmd.event_log_opts().event_log)?;
            let user_event_log = copy(cmd.user_event_log())?;
            self.daemon_event_log = Some(DaemonEventLog {
                argv: cmd.sanitize_argv(self.argv.clone()),
                event_log,
                user_event_log,
            });
        }
        cmd.update_events_ctx(matches, &self, events_ctx);
        events_ctx.buck_log_dir = self.paths().map(|paths| paths.log_dir()).ok();
        events_ctx.command_report_path = cmd
            .event_log_opts()
            .command_report_path
            .as_ref()
            .map(|path| path.resolve(&self.working_dir));
        cmd.exec_impl(matches, self, events_ctx).await
    }

    pub fn stdin(&mut self) -> &mut Stdin {
        self.stdin
    }

    pub fn console_interaction_stream(
        &mut self,
        opts: &CommonConsoleOptions,
    ) -> Option<ConsoleInteractionStream<'_>> {
        if opts.no_interactive_console {
            tracing::debug!("Disabling console interaction: no_interactive_console is set");
            return None;
        }

        ConsoleInteractionStream::new(self.stdin)
    }

    pub fn client_context<T: StreamingCommand>(
        &self,
        arg_matches: BuckArgMatches<'_>,
        cmd: &T,
    ) -> buck2_error::Result<ClientContext> {
        // TODO(cjhopman): Support non unicode paths?
        let config_opts = cmd.build_config_opts();
        let starlark_opts = cmd.starlark_opts();

        Ok(ClientContext {
            config_overrides: config_opts.config_overrides(
                arg_matches,
                self.immediate_config,
                &self.working_dir,
            )?,
            host_platform: match config_opts.host_platform_override() {
                HostPlatformOverride::Default => GrpcHostPlatformOverride::DefaultPlatform,
                HostPlatformOverride::Linux => GrpcHostPlatformOverride::Linux,
                HostPlatformOverride::MacOs => GrpcHostPlatformOverride::MacOs,
                HostPlatformOverride::Windows => GrpcHostPlatformOverride::Windows,
            }
            .into(),
            host_arch: match config_opts.host_arch_override() {
                HostArchOverride::Default => GrpcHostArchOverride::DefaultArch,
                HostArchOverride::X86_64 => GrpcHostArchOverride::X8664,
                HostArchOverride::AArch64 => GrpcHostArchOverride::AArch64,
            }
            .into(),
            host_xcode_version: config_opts.host_xcode_version_override(),
            disable_starlark_types: starlark_opts.disable_starlark_types,
            unstable_typecheck: starlark_opts.unstable_typecheck,
            skip_targets_with_duplicate_names: starlark_opts.skip_targets_with_duplicate_names,
            reuse_current_config: config_opts.reuse_current_config,
            sanitized_argv: cmd.sanitize_argv(self.argv.clone()).argv,
            preemptible: match config_opts.preemptible {
                None => GrpcPreemptibleWhen::Never,
                Some(PreemptibleWhen::Never) => GrpcPreemptibleWhen::Never,
                Some(PreemptibleWhen::Always) => GrpcPreemptibleWhen::Always,
                Some(PreemptibleWhen::OnDifferentState) => GrpcPreemptibleWhen::OnDifferentState,
            }
            .into(),
            argfiles: self
                .immediate_config
                .trace()
                .iter()
                .map(|path| path.to_string())
                .collect(),
            target_call_stacks: starlark_opts.target_call_stacks,
            representative_config_flags: arg_matches.get_representative_config_flags_by_source(),
            exit_when: match config_opts.exit_when {
                None => GrpcExitWhen::ExitNever,
                Some(ExitWhen::Never) => GrpcExitWhen::ExitNever,
                Some(ExitWhen::DifferentState) => GrpcExitWhen::ExitDifferentState,
                Some(ExitWhen::NotIdle) => GrpcExitWhen::ExitNotIdle,
            }
            .into(),
            profile_pattern_opts: starlark_opts.profile_pattern_opts(&self.working_dir),
            invocation_settings: Some(serde_json::to_string(&self.buck_settings()?.invocation)?),
            dice_settings: Some(serde_json::to_string(
                self.buck_settings()?.dice_sections(),
            )?),
            ..self.empty_client_context(cmd.logging_name())?
        })
    }

    /// A client context for commands where CommonConfigOptions are not provided.
    pub fn empty_client_context(&self, command_name: &str) -> buck2_error::Result<ClientContext> {
        #[derive(Debug, buck2_error::Error)]
        #[error("Current directory is not UTF-8")]
        #[buck2(tag = Input)]
        struct CurrentDirIsNotUtf8;

        let tenant_identity = self.maybe_paths()?.map(|paths| TenantIdentity {
            project_root: paths.project_root().root().to_string(),
            isolation: paths.isolation.to_string(),
        });

        Ok(ClientContext {
            tenant_generation: self
                .maybe_paths()?
                .and_then(|paths| paths.tenant_generation()),
            working_dir: self
                .working_dir
                .path()
                .to_str()
                .buck_error_context(CurrentDirIsNotUtf8.to_string())?
                .to_owned(),
            config_overrides: Default::default(),
            host_platform: Default::default(),
            host_arch: Default::default(),
            host_xcode_version: Default::default(),
            oncall: self.oncall.clone().unwrap_or_default(), // TODO: Why do we not make this optional?
            disable_starlark_types: false,
            unstable_typecheck: false,
            target_call_stacks: false,
            skip_targets_with_duplicate_names: false,
            trace_id: format!("{}", self.trace_id),
            reuse_current_config: false,
            reuse_current_config_implicitly: false,
            daemon_uuid: get_possibly_nested_invocation_daemon_uuid(),
            // Intentionally don't use `buck2_env!` because we don't want this showing up in help output
            daemon_tenant_instance_id: std::env::var("BUCK2_DAEMON_TENANT_INSTANCE_ID").ok(),
            sanitized_argv: Vec::new(),
            argfiles: Vec::new(),
            buck2_hard_error: buck2_hard_error_env()?.unwrap_or_default().to_owned(),
            buck2_show_soft_errors: buck2_show_soft_errors_env()?.unwrap_or_default().to_owned(),
            command_name: command_name.to_owned(),
            client_metadata: self
                .client_metadata
                .iter()
                .map(ClientMetadata::to_proto)
                .collect(),
            preemptible: Default::default(),
            representative_config_flags: Vec::new(),
            exit_when: Default::default(),
            profile_pattern_opts: None,
            agent_context: self.agent_context().to_proto(),
            tenant_identity,
            invocation_settings: None,
            daemon_event_log: match &self.daemon_event_log {
                Some(log) => {
                    let path = |path: &Option<AbsPathBuf>| {
                        path.as_ref().map(|p| p.to_str().map(str::to_owned))
                    };
                    let expanded_argv = log.argv.expanded_argv.args();
                    Some(DaemonEventLogRequest {
                        command_line_args: log.argv.argv.clone(),
                        expanded_command_line_args: expanded_argv.map(str::to_owned).collect(),
                        event_log_copy: path(&log.event_log).transpose()?,
                        user_event_log_copy: path(&log.user_event_log).transpose()?,
                    })
                }
                None => None,
            },
            dice_settings: None,
            coding_agent_metadata: coding_agent_metadata_env()?.map(str::to_owned),
            command_origin: command_origin_of_this_process()?.into(),
        })
    }

    /// What the `event_log.written_by_daemon` setting says. Settings are those of a
    /// repository, and the client writes the log if they cannot be read.
    fn event_log_written_by_daemon(&self) -> bool {
        matches!(self.maybe_paths(), Ok(Some(_)))
            && self
                .buck_settings()
                .is_ok_and(|settings| settings.invocation.event_log.written_by_daemon())
    }

    pub fn log_download_method(&self) -> buck2_error::Result<LogDownloadMethod> {
        Ok(self
            .immediate_config
            .daemon_startup_config()?
            .startup_options
            .log_download_method
            .clone())
    }

    pub fn buckets_config(&self) -> buck2_error::Result<Option<BucketsConfig>> {
        Ok(self
            .immediate_config
            .daemon_startup_config()?
            .startup_options
            .buckets_config
            .clone())
    }
}

/// Provides a common interface for buck subcommands that use event subscribers for logging.
/// Executed by a ClientCommandContext.
#[allow(async_fn_in_trait)]
pub trait BuckSubcommand {
    /// Give the command a name for printing, debugging, etc.
    const COMMAND_NAME: &'static str;

    async fn exec_impl(
        self,
        matches: BuckArgMatches<'_>,
        ctx: ClientCommandContext<'_>,
        events_ctx: &mut EventsCtx,
    ) -> ExitResult;

    fn logging_name(&self) -> &'static str {
        Self::COMMAND_NAME
    }

    // Don't return an error, all logging will break if this fails.
    fn update_events_ctx(
        &self,
        _matches: BuckArgMatches<'_>,
        ctx: &ClientCommandContext,
        events_ctx: &mut EventsCtx,
    ) {
        let paths = ctx.paths().ok();
        if let Some(recorder) = events_ctx.recorder.as_mut() {
            recorder.update_for_command(
                ctx,
                self.event_log_opts(),
                ctx.argv.argv.clone(),
                None,
                Vec::new(),
                None,
                None,
                paths,
            );
        }
    }

    fn event_log_opts(&self) -> &CommonEventLogOptions {
        CommonEventLogOptions::no_event_log_ref()
    }

    fn user_event_log(&self) -> &Option<PathArg> {
        &None
    }

    fn sanitize_argv(&self, argv: Argv) -> SanitizedArgv {
        argv.no_need_to_sanitize()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn abs(path: &std::path::Path) -> AbsPathBuf {
        AbsPathBuf::new(path).unwrap()
    }

    #[test]
    fn test_copy_that_does_not_exist_is_given_as_it_is() -> buck2_error::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = abs(&dir.path().join("copy.json-lines"));
        assert_eq!(resolve_event_log_copy_path(path.clone())?, path);

        // Nor does a path under a file. The daemon reports it when it opens the copy.
        let file = dir.path().join("file");
        std::fs::write(&file, "")?;
        let under_file = abs(&file.join("copy.json-lines"));
        assert_eq!(resolve_event_log_copy_path(under_file.clone())?, under_file);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_copy_is_given_as_what_its_links_lead_to() -> buck2_error::Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().canonicalize()?.join("file");
        std::fs::write(&file, "")?;
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&file, &link)?;

        assert_eq!(resolve_event_log_copy_path(abs(&link))?, abs(&file));
        // A device has a path of its own.
        let null = abs(std::path::Path::new("/dev/null"));
        assert_eq!(resolve_event_log_copy_path(null.clone())?, null);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_copy_to_a_pipe_of_this_process_is_refused() -> buck2_error::Result<()> {
        use std::os::fd::AsRawFd;

        let (_reader, writer) = std::io::pipe()?;
        let path = format!("/proc/self/fd/{}", writer.as_raw_fd());

        let error = resolve_event_log_copy_path(abs(std::path::Path::new(&path))).unwrap_err();

        assert!(
            format!("{error:?}").contains("only the buck2 client has open"),
            "{error:?}"
        );
        Ok(())
    }
}
