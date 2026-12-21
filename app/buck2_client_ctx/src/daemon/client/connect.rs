/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::borrow::Cow;
use std::env;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::fmt;
use std::fmt::Display;
use std::fs::File;
use std::io::BufReader;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use buck2_cli_proto::DaemonProcessInfo;
use buck2_cli_proto::daemon_api_client::DaemonApiClient;
use buck2_common::buckd_connection::BUCK_AUTH_TOKEN_HEADER;
use buck2_common::buckd_connection::ConnectionType;
use buck2_common::buckd_connection::daemon_is_exiting;
use buck2_common::client_utils::RetryError;
use buck2_common::client_utils::get_channel_tcp;
use buck2_common::client_utils::retrying;
use buck2_common::daemon_compatibility::DaemonCompatibilityKey;
use buck2_common::daemon_dir::DaemonDir;
use buck2_common::init::DaemonStartupConfig;
use buck2_common::invocation_paths::InvocationPaths;
use buck2_common::invocation_paths::UnidaemonLifetimeLock;
use buck2_core::buck2_env;
use buck2_core::soft_error_or_panic;
use buck2_data::DaemonWasStartedReason;
use buck2_error::BuckErrorContext;
use buck2_error::BuckErrorOptionContext;
use buck2_error::ErrorTag;
use buck2_error::buck2_error;
use buck2_error::conversion::from_any_with_tag;
use buck2_events::daemon_id::DaemonId;
use buck2_fs::fs_util;
use buck2_fs::paths::abs_norm_path::AbsNormPathBuf;
use buck2_resource_control::spawn_daemon::create_daemon_spawn_command;
use buck2_settings::BuckSettingChange;
use buck2_util::truncate::truncate;
use buck2_wrapper_common::invocation_id::TraceId;
use buck2_wrapper_common::kill::process_exists;
use buck2_wrapper_common::kill::process_start_time;
use buck2_wrapper_common::kill::recorded_process_may_be_running;
use buck2_wrapper_common::pid::Pid;
use dupe::Dupe;
use futures::FutureExt;
use futures::future::try_join3;
use serde::Deserialize;
use tokio::io::AsyncReadExt;
use tokio::time::timeout;
use tonic::Request;
use tonic::Status;
use tonic::codegen::InterceptedService;
use tonic::metadata::AsciiMetadataValue;
use tonic::service::Interceptor;
use tonic::transport::Channel;

use crate::client_ctx::AgentAdvice;
use crate::command_outcome::CommandOutcome;
use crate::daemon::client::BuckdClient;
use crate::daemon::client::BuckdClientConnector;
use crate::daemon::client::BuckdLaunchRecord;
use crate::daemon::client::BuckdLifecycleLock;
use crate::daemon::client::BuckdRegistrationIntentGuard;
use crate::daemon::client::BuckdStartupLock;
use crate::daemon::client::PrevDirCleanup;
use crate::daemon::client::clear_buckd_launch_record_best_effort;
use crate::daemon::client::has_active_proxy_spec;
use crate::daemon::client::has_active_registration_intent;
use crate::daemon::client::kill;
use crate::daemon::client::kill::hard_kill_until;
use crate::daemon::client::read_buckd_launch_record;
use crate::daemon::client::read_buckd_pid_file;
use crate::daemon::client::revoke_buckd_launch_record;
use crate::daemon::client::tenant_slot::SlotOwner;
use crate::daemon::client::tenant_slot::TenantProxy;
use crate::daemon::client::tenant_slot::probe_slot;
use crate::daemon::client::tonic_status_to_error;
use crate::daemon::client::verify_launch_token;
use crate::daemon::client::write_buckd_launch_record;
use crate::daemon::daemon_windows::spawn_background_process_on_windows;
use crate::daemon_constraints;
use crate::daemon_constraints::get_possibly_nested_invocation_daemon_uuid;
use crate::events_ctx::DaemonEventsCtx;
use crate::events_ctx::EventsCtx;
use crate::immediate_config::ImmediateConfigContext;
use crate::startup_deadline::StartupDeadline;
use crate::subscribers::classify_server_stderr::classify_server_stderr;
use crate::subscribers::stdout_stderr_forwarder::StdoutStderrForwarder;
use crate::subscribers::system_warning::is_disk_near_full;

#[cfg(all(fbcode_build, target_os = "linux"))]
mod linux_unsandbox;

use futures::future::LocalBoxFuture;

#[cfg(all(fbcode_build, target_os = "linux"))]
use self::linux_unsandbox::get_unix_daemon_and_args;

#[cfg(fbcode_build)]
const HTTP_PROXY_ENV_VARS: [&str; 6] = [
    "HTTP_PROXY",
    "http_proxy",
    "HTTPS_PROXY",
    "https_proxy",
    "NO_PROXY",
    "no_proxy",
];

/// The client side matcher for DaemonConstraints.
#[derive(Clone, Debug)]
pub struct DaemonConstraintsRequest {
    /// The version of buck2.
    version: String,
    /// Sandcastle id.
    user_version: Option<String>,
    desired_trace_io_state: DesiredTraceIoState,
    pub reject_daemon: Option<String>,
    pub reject_materializer_state: Option<String>,
    pub daemon_startup_config: DaemonStartupConfig,
}

#[derive(Debug, derive_more::Display)]
pub enum ConstraintUnsatisfiedReason {
    #[display("Version mismatch")]
    Version,
    #[display("User version mismatch")]
    UserVersion,
    #[display("Startup config mismatch")]
    StartupConfig,
    #[display("Buck settings changed ({})", changes.iter().map(ToString::to_string).collect::<Vec<_>>().join("; "))]
    BuckSettings { changes: Vec<BuckSettingChange> },
    #[display("Reject daemon id")]
    RejectDaemonId,
    #[display("Trace IO mismatch")]
    TraceIo,
    #[display("Sqlite identity mismatch")]
    SqliteIdentity,
}

impl ConstraintUnsatisfiedReason {
    pub(crate) fn to_daemon_was_started_reason(&self) -> buck2_data::DaemonWasStartedReason {
        match self {
            ConstraintUnsatisfiedReason::Version => {
                buck2_data::DaemonWasStartedReason::ConstraintMismatchVersion
            }
            ConstraintUnsatisfiedReason::UserVersion => {
                buck2_data::DaemonWasStartedReason::ConstraintMismatchUserVersion
            }
            ConstraintUnsatisfiedReason::StartupConfig
            | ConstraintUnsatisfiedReason::BuckSettings { .. } => {
                buck2_data::DaemonWasStartedReason::ConstraintMismatchStartupConfig
            }
            ConstraintUnsatisfiedReason::RejectDaemonId => {
                buck2_data::DaemonWasStartedReason::ConstraintRejectDaemonId
            }
            ConstraintUnsatisfiedReason::TraceIo => {
                buck2_data::DaemonWasStartedReason::ConstraintMismatchTraceIo
            }
            ConstraintUnsatisfiedReason::SqliteIdentity => {
                buck2_data::DaemonWasStartedReason::ConstraintMismatchSqliteIdentity
            }
        }
    }
}

impl DaemonConstraintsRequest {
    pub(crate) fn compatibility_key(&self) -> buck2_error::Result<DaemonCompatibilityKey> {
        Ok(DaemonCompatibilityKey::new(
            &self.version,
            self.user_version.as_deref(),
            &self.daemon_startup_config.serialize()?,
            self.is_trace_io_requested(),
        ))
    }

    pub fn new(
        immediate_config: &ImmediateConfigContext<'_>,
        desired_trace_io_state: DesiredTraceIoState,
    ) -> buck2_error::Result<Self> {
        Ok(Self {
            version: daemon_constraints::version()?,
            user_version: daemon_constraints::user_version()?,
            desired_trace_io_state,
            reject_daemon: None,
            reject_materializer_state: None,
            daemon_startup_config: immediate_config.daemon_startup_config()?.clone(),
        })
    }

    fn is_trace_io_requested(&self) -> bool {
        matches!(self.desired_trace_io_state, DesiredTraceIoState::Enabled)
    }

    /// Settles a request with no trace-I/O preference, which a daemon of the tenant's own would
    /// serve either way, on the state of the daemon that serves the tenant under sharing, so that
    /// the request hashes to that daemon's namespace. Without a proxy to follow it settles on no
    /// tracing, as a daemon started for it would.
    ///
    /// A client that an action runs with its own isolation directory has no proxy to follow
    /// either: it inherits the daemon's user version from its environment but not its trace
    /// state, so under a tracing daemon it hashes to the non-tracing namespace and starts a
    /// second shared daemon there. Nested clients under tracing are rare; this is left as is
    /// until it matters.
    pub(crate) fn settle_trace_io(&mut self, proxy: Option<&TenantProxy>) {
        if let DesiredTraceIoState::Existing = self.desired_trace_io_state {
            self.desired_trace_io_state = match proxy {
                Some(proxy) if proxy.trace_io_enabled => DesiredTraceIoState::Enabled,
                _ => DesiredTraceIoState::Disabled,
            };
        }
    }

    pub(crate) fn satisfied(
        &self,
        daemon: &buck2_cli_proto::DaemonConstraints,
    ) -> Result<(), ConstraintUnsatisfiedReason> {
        if self.version != daemon.version {
            return Err(ConstraintUnsatisfiedReason::Version);
        }

        if self.user_version != daemon.user_version {
            return Err(ConstraintUnsatisfiedReason::UserVersion);
        }

        let server_daemon_startup_config = daemon.daemon_startup_config.as_ref().and_then(|c| {
            match DaemonStartupConfig::deserialize(c) {
                Ok(server) => Some(server),
                Err(e) => {
                    soft_error_or_panic!(
                        "daemon_startup_config_invalid",
                        e.context("Daemon returned invalid DaemonStartupConfig")
                    );
                    None
                }
            }
        });

        let Some(server_config) = server_daemon_startup_config else {
            return Err(ConstraintUnsatisfiedReason::StartupConfig);
        };

        let changes = self
            .daemon_startup_config
            .buck_settings_changes_from(&server_config);
        if !changes.is_empty() {
            return Err(ConstraintUnsatisfiedReason::BuckSettings { changes });
        }

        if self.daemon_startup_config.startup_options != server_config.startup_options {
            return Err(ConstraintUnsatisfiedReason::StartupConfig);
        }

        if let Some(r) = &self.reject_daemon {
            if *r == daemon.daemon_id {
                return Err(ConstraintUnsatisfiedReason::RejectDaemonId);
            }
        }

        // At this point, if ExtraDaemonConstraints is missing, we'll reuse the daemon (as that
        // means it failed to start), if not we proceed to check further constraints.

        let extra = match &daemon.extra {
            Some(e) => e,
            None => return Ok(()),
        };

        match (self.desired_trace_io_state, extra.trace_io_enabled) {
            (DesiredTraceIoState::Enabled, false) => {
                return Err(ConstraintUnsatisfiedReason::TraceIo);
            }
            (DesiredTraceIoState::Disabled, true) => {
                return Err(ConstraintUnsatisfiedReason::TraceIo);
            }
            _ => {}
        }

        if let Some(r) = &self.reject_materializer_state {
            if extra.materializer_state_identity.as_ref() == Some(r) {
                return Err(ConstraintUnsatisfiedReason::SqliteIdentity);
            }
        }

        Ok(())
    }
}

#[derive(Debug, Clone, Copy, Dupe)]
pub enum DesiredTraceIoState {
    Enabled,
    Disabled,
    Existing,
}

#[derive(Debug, Clone, Copy, Dupe)]
pub enum DaemonStartupMode {
    Standard,
    CleanStale,
}

/// Policy for handling an already-running daemon whose constraints do not match or
/// that cannot be contacted.
#[derive(Debug, Clone, Copy, Dupe, PartialEq, Eq)]
pub enum DaemonReplacementPolicy {
    /// Kill or evict an incompatible or unreachable live daemon and start a replacement.
    Allow,
    /// Connect to a compatible live daemon or start one if no daemon is running,
    /// but never kill or evict a live daemon that is incompatible or unreachable.
    Refuse,
}

/// Why connecting skipped an already-running daemon under [`DaemonReplacementPolicy::Refuse`].
#[derive(Debug, derive_more::Display)]
pub enum LiveDaemonNotReplaced {
    #[display("incompatible live daemon ({reason})")]
    ConstraintMismatch { reason: ConstraintUnsatisfiedReason },
    #[display("live daemon (pid {pid}) could not be contacted ({reason})")]
    Unreachable { pid: i64, reason: &'static str },
    #[display("live non-shared daemon is running")]
    LegacyDaemon,
    #[display("live shared daemon could not be contacted")]
    UnreachableSharedDaemon,
}

/// Outcome of connecting to a Buck2 daemon when the caller may refuse to replace a live daemon.
#[expect(
    clippy::large_enum_variant,
    reason = "Connected is the hot path; SkippedLiveDaemon is rare and returned once per command"
)]
pub enum BuckdConnectOutcome {
    Connected(BuckdClientConnector),
    SkippedLiveDaemon(LiveDaemonNotReplaced),
}

#[expect(
    clippy::large_enum_variant,
    reason = "Connected is the hot path; SkippedLiveDaemon is rare and returned once per command"
)]
enum BootstrapConnectOutcome {
    Connected(BootstrapBuckdClient),
    SkippedLiveDaemon(LiveDaemonNotReplaced),
}

#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum BuckdConnectOptions {
    ExistingOnly,
    Options(BuckdConnectDaemonOptions),
}

#[derive(Debug, Clone)]
pub struct BuckdConnectDaemonOptions {
    pub(crate) constraints: DaemonConstraintsRequest,
    pub(crate) daemon_startup_mode: DaemonStartupMode,
    pub(crate) replacement_policy: DaemonReplacementPolicy,
    pub(crate) new_isolation_dir_advice: AgentAdvice,
    pub(crate) trace_id: TraceId,
    /// Only connect when routing is unshared and the isolation directory has no active or
    /// occupying daemon under `BuckdLifecycleLock`. Never touches a shared daemon and never
    /// kills or replaces an existing daemon.
    pub(crate) vacant_unshared_only: bool,
    /// Start the daemon by asking the installed Buck wrapper to re-exec it
    /// outside of the AI sandbox.
    ///
    /// The normal Unix daemon startup path runs the daemon executable directly:
    ///
    /// ```text
    /// <daemon-exe> --isolation-dir <dir> daemon ...
    /// ```
    ///
    /// When this is set and the current process certificate has an `agent.id`
    /// identity attribute, Buck preserves the normal daemon argv, but prefixes
    /// it with the wrapper command and the canonical daemon executable:
    ///
    /// ```text
    /// /usr/local/bin/buck unsandbox-daemon <daemon-exe> --isolation-dir <dir> daemon ...
    /// ```
    ///
    /// This _only_ works if the wrapper is installed at `/usr/local/bin/buck`,
    /// as the BPFJailer policy only allows executables with that path the
    /// ability to exit the jail. Wrappers that support the `unsandbox-daemon`
    /// are installed setuid-root, and must be from a release build on or after
    /// 20260630.
    ///
    /// The wrapper owns the privileged/sandbox-specific part of the flow: it
    /// validates that the requested executable is the Buck daemon associated
    /// with the caller, escapes the AI sandbox where supported, and then execs
    /// the daemon executable with the original daemon argv. From this client's
    /// point of view, the spawned process still follows the ordinary Unix Buck
    /// daemon startup contract: it forks, the launcher exits, and this code
    /// waits for that launcher process before connecting to the daemon socket,
    /// it just takes longer.
    ///
    /// This must remain a daemon-start-only path. The wrapper command is
    /// intentionally constructed only around Buck's normal `daemon` argv, so
    /// enabling this option should not create a general mechanism for
    /// unsandboxing arbitrary Buck commands or user-provided executables.
    #[cfg(all(fbcode_build, target_os = "linux"))]
    pub(crate) allow_daemon_start_unsandboxed_via_wrapper: bool,
}

#[derive(Clone)]
pub struct BuckAddAuthTokenInterceptor {
    auth_token: AsciiMetadataValue,
}

impl Interceptor for BuckAddAuthTokenInterceptor {
    fn call(&mut self, mut request: Request<()>) -> Result<Request<()>, Status> {
        request
            .metadata_mut()
            .append(BUCK_AUTH_TOKEN_HEADER, self.auth_token.clone());
        Ok(request)
    }
}

pub async fn new_daemon_api_client(
    endpoint: ConnectionType,
    auth_token: String,
) -> buck2_error::Result<DaemonApiClient<InterceptedService<Channel, BuckAddAuthTokenInterceptor>>>
{
    let ConnectionType::Tcp { port } = endpoint;
    let channel = get_channel_tcp(Ipv4Addr::LOCALHOST, port).await?;
    Ok(DaemonApiClient::with_interceptor(
        channel,
        BuckAddAuthTokenInterceptor {
            auth_token: AsciiMetadataValue::try_from(auth_token)
                .map_err(|e| from_any_with_tag(e, ErrorTag::InvalidAuthToken))?,
        },
    )
    .max_encoding_message_size(usize::MAX)
    .max_decoding_message_size(usize::MAX))
}

// Client-side startup timeouts:
//   BUCKD_STARTUP_TIMEOUT       10 s  connect to an existing daemon (also `buck2 kill`, `--no-buckd` lock)
//   BUCKD_LAUNCH_TIMEOUT        30 s  wait for the daemon launcher to complete; falls back to BUCKD_STARTUP_TIMEOUT when that is larger
//   BUCKD_STARTUP_INIT_TIMEOUT  90 s  the whole connect-or-start sequence; bounds the other two

/// The connect timeout (`BUCKD_STARTUP_TIMEOUT`; env var name is historical).
pub fn buckd_connect_timeout() -> buck2_error::Result<Duration> {
    Ok(Duration::from_secs(
        buck2_env!("BUCKD_STARTUP_TIMEOUT", type=u64)?.unwrap_or(10),
    ))
}

/// The launcher wait (`BUCKD_LAUNCH_TIMEOUT`), clamped to the remaining startup deadline.
pub fn buckd_launch_timeout() -> buck2_error::Result<Duration> {
    Ok(launch_timeout_from(
        buck2_env!("BUCKD_LAUNCH_TIMEOUT", type=u64)?,
        buckd_connect_timeout()?,
    ))
}

/// The overall startup deadline (`BUCKD_STARTUP_INIT_TIMEOUT`).
pub fn buckd_startup_init_timeout() -> buck2_error::Result<Duration> {
    Ok(Duration::from_secs(
        buck2_env!("BUCKD_STARTUP_INIT_TIMEOUT", type=u64)?.unwrap_or(90),
    ))
}

/// How long a command waits for the lifecycle lock of its checkout's tenant. The command that
/// holds it may replace the tenant's daemon within one startup deadline and then start the
/// namespace's daemon within another, so a waiter that arrives as it begins outlasts both.
fn tenant_lifecycle_lock_timeout() -> buck2_error::Result<Duration> {
    Ok(buckd_startup_init_timeout()? * 2)
}

const DEFAULT_LAUNCH_TIMEOUT: Duration = Duration::from_secs(30);

/// An explicit `BUCKD_LAUNCH_TIMEOUT` is taken literally.
fn launch_timeout_from(launch_timeout_secs: Option<u64>, connect_timeout: Duration) -> Duration {
    match launch_timeout_secs {
        Some(secs) => Duration::from_secs(secs),
        None => connect_timeout.max(DEFAULT_LAUNCH_TIMEOUT),
    }
}

fn launcher_wait(configured: Duration, remaining: Duration) -> Duration {
    configured.min(remaining)
}

struct ExecutableAndArgs<'a> {
    executable: OsString,
    args: Vec<Cow<'a, str>>,
}

#[cfg(not(all(fbcode_build, target_os = "linux")))]
async fn get_unix_daemon_and_args<'a>(
    _options: &BuckdConnectDaemonOptions,
    args: Vec<&'a str>,
) -> buck2_error::Result<ExecutableAndArgs<'a>> {
    Ok(ExecutableAndArgs {
        executable: get_daemon_exe()?.into_os_string(),
        args: args.into_iter().map(Cow::Borrowed).collect(),
    })
}

/// One pass of [`BootstrapBuckdClient::connect`].
enum ConnectAttempt {
    Connected(Box<BootstrapBuckdClient>),
    SkippedLiveDaemon(LiveDaemonNotReplaced),
    /// The namespace daemon committed to exit between accepting this command and its
    /// registration; see `BUCK_DAEMON_EXITING_HEADER`.
    DaemonExiting(buck2_error::Error),
}

/// A daemon that could not be contacted.
enum Unreachable {
    /// It did not answer, for the reason given.
    Silent(DaemonWasStartedReason),
    /// It answered that it is exiting, with this refusal.
    Exiting(buck2_error::Error),
}

/// What an attempt to reach an existing daemon found.
enum Contact {
    /// The daemon answered: its client.
    Client(Box<BootstrapBuckdClient>),
    /// The daemon could not be contacted. The caller decides whether to wait for it or replace it.
    Unreachable(Unreachable),
}

/// Tries to turn a channel to an existing daemon into its client. A namespace daemon that has
/// begun to exit answers but refuses the status request and says so; it counts as unreachable,
/// and the caller waits for its exit. A daemon whose process is gone counts the same way, since
/// another process may hold its port by now. Any other failure is an error.
async fn upgrade_existing(
    paths: &InvocationPaths,
    pid: i64,
    channel: BuckdChannel,
) -> buck2_error::Result<Contact> {
    match channel.upgrade_unless_exiting().await {
        Ok(Answer::Ready(client)) => Ok(Contact::Client(Box::new(client))),
        Ok(Answer::Exiting(exiting)) if paths.unidaemon_key().is_some() => {
            Ok(Contact::Unreachable(Unreachable::Exiting(exiting)))
        }
        Ok(Answer::Exiting(exiting)) => Err(exiting),
        Err(error) if pid_present_on_system(pid) == Some(false) => {
            tracing::debug!("Daemon status failed and its pid is gone: {:#}", error);
            Ok(Contact::Unreachable(Unreachable::Silent(
                buck2_data::DaemonWasStartedReason::NoDaemonProcess,
            )))
        }
        Err(error) => Err(error),
    }
}

/// Responsible for starting the daemon when no daemon is running.
/// This struct holds a lock such that only one daemon is ever started per daemon directory.
struct BuckdLifecycle<'a> {
    paths: &'a InvocationPaths,
    lock: BuckdLifecycleLock,
}

impl<'a> BuckdLifecycle<'a> {
    async fn lock_with_timeout(
        paths: &'a InvocationPaths,
        deadline: StartupDeadline,
    ) -> buck2_error::Result<BuckdLifecycle<'a>> {
        Ok(BuckdLifecycle::<'a> {
            paths,
            lock: BuckdLifecycleLock::lock_with_timeout(paths.daemon_dir()?, deadline).await?,
        })
    }

    async fn try_lock(
        paths: &'a InvocationPaths,
    ) -> buck2_error::Result<Option<BuckdLifecycle<'a>>> {
        Ok(BuckdLifecycleLock::try_lock(paths.daemon_dir()?)
            .await?
            .map(|lock| BuckdLifecycle::<'a> { paths, lock }))
    }

    async fn clean_daemon_dir(
        &self,
        startup_lock: Option<&BuckdStartupLock>,
        prev_cleanup: PrevDirCleanup,
        deadline: &StartupDeadline,
    ) -> buck2_error::Result<()> {
        if self.paths.routing()?.is_shared()
            && !daemon_dir_is_inactive(self.paths, self.lock.daemon_dir()).await?
        {
            return Err(if self.paths.unidaemon_key().is_some() {
                buck2_error!(
                    ErrorTag::Input,
                    "A daemon of this unidaemon namespace is still running, but its connection \
                     records are missing; no metadata was changed. `buck2 killall` stops it."
                )
            } else {
                buck2_error!(
                    ErrorTag::Input,
                    "Cannot verify shared daemon inactivity; no metadata was changed. Restore consistent buckd.info and buckd.pid before retrying."
                )
            });
        }
        let res = match startup_lock {
            Some(startup_lock) => {
                self.lock
                    .clean_daemon_dir_with_startup_lock(prev_cleanup, startup_lock)
                    .await
            }
            None => {
                let clean_deadline = StartupDeadline::duration_from_now(
                    deadline.rem_duration("cleaning daemon dir")?,
                )?;
                self.lock
                    .clean_daemon_dir(prev_cleanup, clean_deadline)
                    .await
            }
        };
        res.buck_error_context("Cleaning daemon dir")
            .tag(ErrorTag::DaemonDirCleanupFailed)
    }

    async fn start_server(
        &self,
        options: &BuckdConnectDaemonOptions,
        startup_lock: Option<BuckdStartupLock>,
        deadline: &StartupDeadline,
    ) -> buck2_error::Result<()> {
        let constraints = &options.constraints;
        let mut args = vec!["--isolation-dir", self.paths.isolation.as_str(), "daemon"];

        let daemon_id = DaemonId::new();
        let daemon_id_s = daemon_id.to_string();

        args.push("--daemon-id");
        args.push(&daemon_id_s);
        let startup_deadline_epoch_ms_s = if cfg!(unix) {
            args.push("--verify-launch-token");
            // Sample wall time BEFORE `rem_duration` so descheduling between the two reads
            // conservatively shrinks rather than extends the transmitted epoch deadline.
            let now_since_epoch = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default();
            let rem = deadline.rem_duration("launching buck2 daemon")?;
            let epoch_ms = now_since_epoch
                .saturating_add(rem)
                .as_millis()
                .min(u128::from(u64::MAX)) as u64;
            Some(epoch_ms.to_string())
        } else {
            None
        };
        if let Some(epoch_ms_s) = &startup_deadline_epoch_ms_s {
            args.push("--startup-deadline-epoch-ms");
            args.push(epoch_ms_s);
        }

        if matches!(options.daemon_startup_mode, DaemonStartupMode::CleanStale) {
            args.push("--started-for-clean-stale");
        }

        if constraints.is_trace_io_requested() {
            args.push("--enable-trace-io");
        }

        if let Some(r) = &constraints.reject_materializer_state {
            args.push("--reject-materializer-state");
            args.push(r);
        }

        let mut daemon_env_vars = Vec::new();
        if self.paths.unidaemon_key().is_some() {
            daemon_env_vars.push((
                OsStr::new("ENABLE_TRACE_IO"),
                OsString::from(if constraints.is_trace_io_requested() {
                    "true"
                } else {
                    "false"
                }),
            ));
        }

        daemon_env_vars.push((OsStr::new("RUST_BACKTRACE"), OsString::from("1")));

        // TODO(nga): We create too many backtraces during `attrs.source()` coercion. Can be
        //   reproduced with this command:
        //   ```
        //   buck2 --isolation-dir=xx audit providers fbcode//buck2:buck2 --quiet
        //   ```
        //   Which regresses from 15s to 80s when `RUST_LIB_BACKTRACE` is set. So we disable
        //   backtraces in the daemon unless the user has explicitly asked for them. We
        //   intentionally avoid considering the `RUST_BACKTRACE` variables that buck was invoked
        //   with, because a lot of Rust tooling sets those without meaning to influence this
        //   behavior.
        daemon_env_vars.push((
            OsStr::new("RUST_LIB_BACKTRACE"),
            OsString::from(buck2_env!("BUCK2_LIB_BACKTRACE")?.unwrap_or("0")),
        ));

        if env::var_os("FORCE_WANT_RESTART").is_some() {
            // Disable restarter for the actual daemon command, even if it was forced, otherwise we
            // restart the daemon when it exits.
            daemon_env_vars.push((OsStr::new("FORCE_WANT_RESTART"), OsString::from("false")));
        }

        #[cfg(fbcode_build)]
        if !constraints
            .daemon_startup_config
            .startup_options
            .http
            .proxy_env_allowlist
            .is_empty()
        {
            daemon_env_vars.extend(
                HTTP_PROXY_ENV_VARS
                    .into_iter()
                    .filter_map(|name| env::var_os(name).map(|value| (OsStr::new(name), value))),
            );
        }

        #[cfg(fbcode_build)]
        let daemon_env_removals = art_cli_lite_rs_native::detach_env("cli.buck2d");
        #[cfg(not(fbcode_build))]
        let daemon_env_removals: Vec<&str> = Vec::new();

        if cfg!(unix) {
            // On Unix we spawn a process which forks and exits, and here we wait for that spawned
            // process to terminate. That process is usually the Buck daemon executable, but may be
            // the installed Buck wrapper, which runs the daemon on our behalf after unsandboxing it.
            let ExecutableAndArgs { executable, args } =
                get_unix_daemon_and_args(options, args).await?;

            self.start_server_unix(
                executable,
                args,
                &daemon_env_vars,
                &daemon_env_removals,
                &constraints.daemon_startup_config,
                &daemon_id,
                startup_lock.internal_error("Unix daemon startup requires BuckdStartupLock")?,
                deadline,
            )
            .await
        } else {
            drop(startup_lock);
            self.start_server_windows(
                args,
                &daemon_env_vars,
                &daemon_env_removals,
                &constraints.daemon_startup_config,
            )
        }
    }

    fn start_server_windows(
        &self,
        mut args: Vec<&str>,
        daemon_env_vars: &[(&OsStr, OsString)],
        daemon_env_removals: &[&str],
        daemon_startup_config: &DaemonStartupConfig,
    ) -> buck2_error::Result<()> {
        let daemon_startup_config = daemon_startup_config.serialize()?;
        args.extend(["--dont-daemonize"]);
        spawn_background_process_on_windows(
            self.paths.project_root().root(),
            &get_daemon_exe()?,
            args.into_iter()
                .chain(std::iter::once(daemon_startup_config.as_str())),
            &daemon_env_vars
                .iter()
                .map(|(key, value)| (*key, value.as_os_str()))
                .collect::<Vec<_>>(),
            daemon_env_removals,
        )
    }

    async fn start_server_unix(
        &self,
        executable: OsString,
        args: Vec<Cow<'_, str>>,
        daemon_env_vars: &[(&OsStr, OsString)],
        daemon_env_removals: &[&str],
        daemon_startup_config: &DaemonStartupConfig,
        daemon_id: &DaemonId,
        startup_lock: BuckdStartupLock,
        deadline: &StartupDeadline,
    ) -> buck2_error::Result<()> {
        let project_dir = self.paths.project_root();
        // The launcher gets its own budget, but never more than the overall startup deadline has
        // left; when the deadline is the smaller of the two it is the effective wait.
        let configured_timeout = buckd_launch_timeout()?;
        let timeout_secs = launcher_wait(
            configured_timeout,
            deadline.rem_duration("launching buck2 daemon")?,
        );

        // Create a unique name that we know won't overlap with other buck2 daemons and has enough
        // information to understand at least a little bit about which daemon it is
        let repo_name = project_dir
            .root()
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let unit_name = format!(
            "buck2-daemon.{}.{}.{}",
            repo_name,
            self.paths.isolation.as_str(),
            daemon_id,
        );

        let (cmd, resource_control_args) = create_daemon_spawn_command(
            &daemon_startup_config.startup_options.resource_control,
            executable,
            unit_name,
            project_dir.root(),
        )
        .await?;
        let mut cmd: tokio::process::Command = cmd.into();

        cmd.current_dir(project_dir.root())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        cmd.args(args.iter().map(Cow::as_ref));

        cmd.arg(daemon_startup_config.serialize()?);

        cmd.args(&resource_control_args);

        if buck2_env!("BUCK_DAEMON_LOG_TO_FILE", type=u8)? == Some(1) {
            cmd.env("BUCK_LOG_TO_FILE_PATH", self.paths.log_dir().as_os_str());
        }

        for (key, val) in daemon_env_vars {
            cmd.env(key, val);
        }
        for key in daemon_env_removals {
            cmd.env_remove(key);
        }

        // For Unix, set a daemon process title
        #[cfg(unix)]
        {
            use std::ffi::OsString;

            let mut title = OsString::new();
            title.push("buck2d");
            if let Some(dir) = project_dir.root().file_name() {
                title.push("[");
                title.push(dir);
                title.push("]");
            }
            cmd.arg0(title);
        }

        let daemon_dir = self.lock.daemon_dir();
        // Spawn the launcher while holding `startup_lock`: the child blocks on `BuckdStartupLock`
        // before inspecting `buckd.launch`, so we write one single committed `BuckdLaunchRecord`
        // carrying the real `launcher_pid` + `launcher_start_time` before releasing `startup_lock`.
        // No uncommitted PID-less record is ever published.
        let launch_start = Instant::now();
        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) => {
                drop(startup_lock);
                return Err(err.into());
            }
        };
        let launcher_pid = child.id();
        let launcher_start_time = launcher_pid.and_then(|pid| {
            Pid::from_u32(pid)
                .ok()
                .and_then(|p| process_start_time(Some(p)))
        });
        let record_result = match launcher_pid {
            Some(pid) => write_buckd_launch_record(
                daemon_dir,
                &BuckdLaunchRecord {
                    daemon_id: daemon_id.to_string(),
                    launcher_pid: Some(pid),
                    launcher_start_time,
                    daemon_pid: None,
                    daemon_start_time: None,
                },
            ),
            None => Err(buck2_error!(
                ErrorTag::DaemonConnect,
                "Spawned buck2 daemon launcher exited before its PID could be recorded"
            )),
        };
        if let Err(err) = record_result {
            // Pre-commit abort (before releasing `startup_lock`): the launcher is still blocked on
            // `BuckdStartupLock` and has not forked or touched `daemon_dir`. Authoritatively revoke
            // any launch record, kill, and reap the launcher before dropping `startup_lock`, and
            // surface any cleanup error rather than silently discarding it.
            let mut cleanup_errors = Vec::new();
            if let Err(e) = revoke_buckd_launch_record(daemon_dir) {
                cleanup_errors.push(format!("revoke buckd.launch: {e:#}"));
            }
            if let Err(e) = child.kill().await {
                if e.kind() != std::io::ErrorKind::InvalidInput {
                    cleanup_errors.push(format!("kill launcher: {e}"));
                }
            }
            if let Err(e) = child.wait().await {
                cleanup_errors.push(format!("reap launcher: {e}"));
            }
            drop(startup_lock);
            if !cleanup_errors.is_empty() {
                return Err(err.context(format!(
                    "Pre-commit launcher abort also encountered cleanup errors: {}",
                    cleanup_errors.join("; ")
                )));
            }
            return Err(err);
        }
        // Committed handoff: release `startup_lock` so the spawned launcher can acquire it, verify
        // its launch token, and double-fork into the detached daemon.
        drop(startup_lock);
        let mut stdout_taken = child
            .stdout
            .take()
            .internal_error("Child should have its stdout piped")?;
        let mut stderr_taken = child
            .stderr
            .take()
            .internal_error("Child should have its stderr piped")?;

        let joined = {
            let status_fut = async {
                let result = timeout(timeout_secs, child.wait()).await;
                match result {
                    Err(_elapsed) => {
                        // The launcher has not completed within the timeout: kill it and collect
                        // the status.
                        child.kill().await.buck_error_context(
                            "Error killing process after buck2 daemon launch timing out",
                        )?;
                        // This should return immediately as kill() waits for the process to end. We
                        // wait here again to fetch the ExitStatus.
                        let status = child
                            .wait()
                            .await
                            .buck_error_context("Daemon startup timed out")?;
                        buck2_error::Ok(LauncherExit::KilledOnTimeout {
                            status,
                            elapsed: Instant::now() - launch_start,
                        })
                    }
                    Ok(result) => Ok(LauncherExit::Exited(result?)),
                }
            };
            let stdout_fut = async {
                let mut buf = Vec::new();
                stdout_taken
                    .read_to_end(&mut buf)
                    .await
                    .buck_error_context("Error reading stdout of child")?;
                Ok(buf)
            };
            let stderr_fut = async {
                let mut buf = Vec::new();
                stderr_taken
                    .read_to_end(&mut buf)
                    .await
                    .buck_error_context("Error reading stderr of child")?;
                Ok(buf)
            };

            // `buck2 daemon` will either:
            // * fork and kill parent (daemonize) on Unix
            // * or spawn another process and exit on Windows
            // so we wait for termination of the child process.
            try_join3(status_fut, stdout_fut, stderr_fut).await
        };
        match joined {
            Err(error) => {
                // Post-commit best-effort cleanup: `startup_lock` was already handed off, so the
                // launcher may already have double-forked. Reap the direct launcher process if it
                // is still alive, and if nobody currently holds `BuckdStartupLock` clear our stale
                // launch token so the slot does not remain blocked.
                if child.try_wait().ok().flatten().is_none() {
                    let _unused = child.kill().await;
                    let _unused = child.wait().await;
                }
                if let Ok(Some(lock)) = BuckdStartupLock::try_lock(daemon_dir.clone()).await {
                    if verify_launch_token(daemon_dir, &daemon_id.to_string()).unwrap_or(false) {
                        clear_buckd_launch_record_best_effort(daemon_dir);
                    }
                    drop(lock);
                }
                Err(BuckdConnectError::BuckDaemonLaunchFailed { error }.into())
            }
            // Our own kill: report it as a launch timeout, not as a daemon that was killed by
            // somebody else. `DAEMON_STARTUP_FAILED:SIGKILL` is left for launchers that die from
            // a signal on their own, within the timeout.
            Ok((LauncherExit::KilledOnTimeout { status, elapsed }, stdout, stderr))
                if maybe_killed_by_sigkill(status) =>
            {
                if let Ok(Some(lock)) = BuckdStartupLock::try_lock(daemon_dir.clone()).await {
                    if verify_launch_token(daemon_dir, &daemon_id.to_string()).unwrap_or(false) {
                        clear_buckd_launch_record_best_effort(daemon_dir);
                    }
                    drop(lock);
                }
                Err(BuckdConnectError::BuckDaemonLaunchTimeout {
                    timeout: timeout_secs,
                    configured: configured_timeout,
                    elapsed,
                    stdout: String::from_utf8_lossy(&stdout).to_string(),
                    stderr: String::from_utf8_lossy(&stderr).to_string(),
                }
                .into())
            }
            Ok((
                LauncherExit::KilledOnTimeout { status, .. } | LauncherExit::Exited(status),
                stdout,
                stderr,
            )) => {
                if !status.success() {
                    if let Ok(Some(lock)) = BuckdStartupLock::try_lock(daemon_dir.clone()).await {
                        if verify_launch_token(daemon_dir, &daemon_id.to_string()).unwrap_or(false)
                        {
                            clear_buckd_launch_record_best_effort(daemon_dir);
                        }
                        drop(lock);
                    }
                    let exit_status_error = buck2_error::Error::from(status);
                    Err(BuckdConnectError::BuckDaemonStartupFailed {
                        stdout: String::from_utf8_lossy(&stdout).to_string(),
                        stderr: String::from_utf8_lossy(&stderr).to_string(),
                        exit_status_error,
                    }
                    .into())
                } else {
                    Ok(())
                }
            }
        }
    }
}

/// How the daemon launcher process (`buck2 daemon`, possibly behind `systemd-run` and the
/// unsandboxing wrapper) ended, as observed by `start_server_unix`.
enum LauncherExit {
    /// The launcher exited on its own within the launch timeout.
    Exited(std::process::ExitStatus),
    /// The launcher did not complete within the launch timeout and the client killed it.
    KilledOnTimeout {
        status: std::process::ExitStatus,
        /// Time from spawning the launcher to the kill.
        elapsed: Duration,
    },
}

/// Whether `status` is the status the client's own `Child::kill` (SIGKILL) produces. Anything
/// else after a timeout means the launcher raced our kill and ended on its own.
#[cfg(unix)]
fn maybe_killed_by_sigkill(status: std::process::ExitStatus) -> bool {
    use std::os::unix::process::ExitStatusExt;
    status.signal() == Some(libc::SIGKILL)
}

/// Where the exit status cannot distinguish a SIGKILL from anything else, assume that a launcher
/// we observed as `KilledOnTimeout` died from our own kill, so the launch-timeout classification
/// is reachable on every platform that ever uses this path.
#[cfg(not(unix))]
fn maybe_killed_by_sigkill(_status: std::process::ExitStatus) -> bool {
    true
}

/// The "(waited Ns)" note for `BuckDaemonLaunchTimeout`: only when the kill took effect a whole
/// second or more after the budget ran out, so the message does not repeat the budget as a
/// fake-precise measurement.
fn launch_wait_note(timeout: Duration, elapsed: Duration) -> String {
    if elapsed.as_secs() > timeout.as_secs() {
        format!(" (waited {}s)", elapsed.as_secs())
    } else {
        String::new()
    }
}

fn launch_timeout_note(timeout: Duration, configured: Duration) -> String {
    if timeout < configured {
        format!(
            " (launch timeout {}s, clamped to the remaining startup deadline)",
            configured.as_secs()
        )
    } else {
        String::new()
    }
}

/// Represents an established connection to the daemon. We then upgrade it into a
/// BootstrapBuckdClient by querying constraints. This is a separate step so that we retry
/// establishing the channel but not querying constraints.
pub struct BuckdChannel {
    info: DaemonProcessInfo,
    daemon_dir: DaemonDir,
    client: DaemonApiClient<InterceptedService<Channel, BuckAddAuthTokenInterceptor>>,
}

impl BuckdChannel {
    /// Upgrade this BuckdChannel to a BootstrapBuckdClient.
    pub async fn upgrade(self) -> buck2_error::Result<BootstrapBuckdClient> {
        self.upgrade_unless_exiting().await?.ready()
    }

    /// Tries to upgrade to the daemon's client. The refusal of a daemon that has begun to exit
    /// comes back as [`Answer::Exiting`]; [`Self::upgrade`] reports it like any other failure.
    async fn upgrade_unless_exiting(self) -> buck2_error::Result<Answer<BootstrapBuckdClient>> {
        let Self {
            info,
            daemon_dir,
            mut client,
        } = self;

        let daemon_status = match get_daemon_status(&mut client)
            .await
            .buck_error_context("Error obtaining daemon status")?
        {
            Answer::Ready(daemon_status) => daemon_status,
            Answer::Exiting(exiting) => {
                return Ok(Answer::Exiting(
                    exiting.context("Error obtaining daemon status".to_owned()),
                ));
            }
        };

        Ok(Answer::Ready(BootstrapBuckdClient {
            info,
            daemon_dir,
            client,
            constraints: daemon_status.constraints,
            tenant_generation: daemon_status.tenant_generation,
            daemon_start_instant: daemon_status.start_instant,
        }))
    }
}

/// Client used for connection setup. Can be used to create BuckdClientConnector instances later.
#[derive(Clone)]
pub struct BootstrapBuckdClient {
    info: DaemonProcessInfo,
    daemon_dir: DaemonDir,
    client: DaemonApiClient<InterceptedService<Channel, BuckAddAuthTokenInterceptor>>,
    /// The constraints for the daemon we're connected to.
    constraints: buck2_cli_proto::DaemonConstraints,
    tenant_generation: Option<u64>,
    daemon_start_instant: Option<Instant>,
}

impl BootstrapBuckdClient {
    /// The constraints the daemon reported when this client connected.
    pub fn daemon_constraints(&self) -> &buck2_cli_proto::DaemonConstraints {
        &self.constraints
    }

    /// The tenant generation a proxy reports; a daemon of its own reports none.
    pub fn tenant_generation(&self) -> Option<u64> {
        self.tenant_generation
    }

    /// Boxed and not inlinable: this is the entry point to the daemon connection and start-up
    /// logic, and an `async fn` here would be instantiated afresh in every command crate. See
    /// `buck2_event_log::read` for the mechanism.
    #[inline(never)]
    fn connect<'a>(
        paths: &'a InvocationPaths,
        options: BuckdConnectOptions,
        events_ctx: &'a mut EventsCtx,
    ) -> LocalBoxFuture<'a, buck2_error::Result<BootstrapConnectOutcome>> {
        Box::pin(async move {
            let again = options.clone();
            let exiting = match Self::connect_attempt(paths, options, events_ctx).await? {
                ConnectAttempt::Connected(client) => {
                    return Ok(BootstrapConnectOutcome::Connected(*client));
                }
                ConnectAttempt::SkippedLiveDaemon(reason) => {
                    return Ok(BootstrapConnectOutcome::SkippedLiveDaemon(reason));
                }
                ConnectAttempt::DaemonExiting(error) => error,
            };
            // The daemon committed to exit between accepting this command and its registration.
            // Connecting again waits for it to be gone and starts a replacement, with a fresh
            // budget, since the first connection's budget did not cover this. Once only: a daemon
            // exiting on two connections in a row is reported.
            events_ctx
                .eprintln("Shared daemon is exiting; connecting again...")
                .await?;
            match Self::connect_attempt(paths, again, events_ctx).await {
                Ok(ConnectAttempt::Connected(client)) => {
                    Ok(BootstrapConnectOutcome::Connected(*client))
                }
                Ok(ConnectAttempt::SkippedLiveDaemon(reason)) => {
                    Ok(BootstrapConnectOutcome::SkippedLiveDaemon(reason))
                }
                Ok(ConnectAttempt::DaemonExiting(error)) => Err(daemon_connect_error(error, paths)
                    .await
                    .tag([ErrorTag::DaemonConnect])
                    .context(format!(
                        "The shared daemon was exiting on two connections in a row; the first: {exiting:#}"
                    ))),
                Err(error) => Err(error.context(format!(
                    "Connecting again after the shared daemon began to exit: {exiting:#}"
                ))),
            }
        })
    }

    fn connect_attempt<'a>(
        paths: &'a InvocationPaths,
        mut options: BuckdConnectOptions,
        events_ctx: &'a mut EventsCtx,
    ) -> LocalBoxFuture<'a, buck2_error::Result<ConnectAttempt>> {
        Box::pin(async move {
            let shared = paths.routing()?.is_shared();
            let vacant_unshared_only = matches!(
                &options,
                BuckdConnectOptions::Options(opts) if opts.vacant_unshared_only
            );
            if vacant_unshared_only && shared {
                return Err(BuckdConnectError::DeclinedSharedDaemon.into());
            }
            let deadline = StartupDeadline::duration_from_now(buckd_startup_init_timeout()?)?;
            let tenant_lifecycle = if shared && matches!(&options, BuckdConnectOptions::Options(_))
            {
                Some(
                    BuckdLifecycleLock::lock_with_timeout(
                        paths.tenant_paths().unshared_daemon_dir()?,
                        StartupDeadline::duration_from_now(tenant_lifecycle_lock_timeout()?)?,
                    )
                    .await
                    .buck_error_context(
                        "Waiting for this checkout's lifecycle lock, which a command holds while \
                         it starts, replaces or stops the checkout's daemon",
                    )?,
                )
            } else {
                None
            };
            let mut slot_daemon_id = None;
            if shared {
                let slot = probe_slot(paths).await?;
                let key = match &mut options {
                    BuckdConnectOptions::ExistingOnly => match slot {
                        SlotOwner::Proxy(proxy) => {
                            paths.select_tenant_generation(proxy.generation);
                            proxy.key
                        }
                        _ => {
                            return Err(buck2_error!(
                                ErrorTag::Input,
                                "No unidaemon is registered for this tenant"
                            ));
                        }
                    },
                    BuckdConnectOptions::Options(options) => {
                        // The tenant this command runs in cannot be replaced from inside it:
                        // stopping it cancels the command whose action or test started this
                        // one, and until then its disk stays owned.
                        if let SlotOwner::Unreachable(record) = &slot {
                            refuse_stopping_unreachable_parent(
                                record,
                                DaemonWasStartedReason::CouldNotConnectToDaemon,
                            )?;
                        }
                        let proxy = match &slot {
                            SlotOwner::Proxy(proxy) => Some(proxy),
                            _ => None,
                        };
                        slot_daemon_id = proxy.map(|proxy| proxy.daemon_id.clone());
                        // The slot's proxy stands for this tenant only while it represents the
                        // daemon of its namespace; the proxy of a daemon that is gone is killed
                        // below and does not decide the trace state either.
                        let live_proxy = match proxy {
                            // The daemon this command runs under is alive by construction, so its
                            // proxy is never mistaken for a stale one and killed from inside it.
                            Some(proxy)
                                if get_possibly_nested_invocation_daemon_uuid().as_deref()
                                    == Some(proxy.daemon_id.as_str()) =>
                            {
                                Some(proxy)
                            }
                            Some(proxy)
                                if establish_connection_existing(
                                    &paths.unidaemon_dir(&proxy.key)?,
                                )
                                .await
                                .is_ok_and(|daemon| {
                                    daemon.constraints.daemon_id == proxy.daemon_id
                                }) =>
                            {
                                Some(proxy)
                            }
                            _ => None,
                        };
                        options.constraints.settle_trace_io(live_proxy);
                        let key = options.constraints.compatibility_key()?;
                        let reuse = live_proxy.is_some_and(|proxy| proxy.key == key);
                        if !reuse
                            && matches!(options.replacement_policy, DaemonReplacementPolicy::Refuse)
                        {
                            match &slot {
                                SlotOwner::Vacant => {}
                                SlotOwner::Legacy(_) => {
                                    return Ok(ConnectAttempt::SkippedLiveDaemon(
                                        LiveDaemonNotReplaced::LegacyDaemon,
                                    ));
                                }
                                SlotOwner::Unreachable(info) => {
                                    return Ok(ConnectAttempt::SkippedLiveDaemon(
                                        LiveDaemonNotReplaced::Unreachable {
                                            pid: info.pid,
                                            reason: "Could not connect to daemon",
                                        },
                                    ));
                                }
                                SlotOwner::Proxy(raw_proxy) => {
                                    if let Some(proxy) = live_proxy {
                                        let reason = options
                                            .constraints
                                            .satisfied(proxy.client.daemon_constraints())
                                            .err()
                                            .unwrap_or(ConstraintUnsatisfiedReason::StartupConfig);
                                        return Ok(ConnectAttempt::SkippedLiveDaemon(
                                            LiveDaemonNotReplaced::ConstraintMismatch { reason },
                                        ));
                                    }
                                    if UnidaemonLifetimeLock::is_held(paths, &raw_proxy.key).await?
                                    {
                                        return Ok(ConnectAttempt::SkippedLiveDaemon(
                                            LiveDaemonNotReplaced::UnreachableSharedDaemon,
                                        ));
                                    }
                                }
                            }
                        }
                        if let Some(proxy) = live_proxy {
                            refuse_moving_parent_tenant(&options.constraints, proxy, &key)?;
                        }
                        drop(slot);
                        if !reuse && let Some(lifecycle) = &tenant_lifecycle {
                            let had_owner =
                                BuckdProcessInfo::load_if_exists(lifecycle.daemon_dir())?.is_some();
                            kill::kill_unidaemon_tenant(
                                lifecycle,
                                kill::TenantShutdownCommand::Replace,
                                None,
                            )
                            .await?;
                            // A vacant slot can be a shared tenant whose first registration is
                            // still publishing its proxy. Its disk ownership must be joined, not
                            // waited out while holding the lifecycle lock needed for publication.
                            if had_owner {
                                paths
                                    .tenant_paths()
                                    .wait_until_disk_unowned(deadline.rem_duration(
                                        "waiting for the previous daemon to release its outputs",
                                    )?)
                                    .await??;
                            }
                        }
                        key
                    }
                };
                paths.select_unidaemon(key);
            }
            let daemon_dir = paths.daemon_dir()?;

            fs_util::create_dir_all(&daemon_dir.path)
                .with_buck_error_context(|| format!("Error creating daemon dir: {daemon_dir}"))?;

            let res = match &options {
                BuckdConnectOptions::ExistingOnly => establish_connection_existing(&daemon_dir)
                    .await
                    .map(BootstrapConnectOutcome::Connected)
                    .map_err(EstablishConnectionError::Connect),
                BuckdConnectOptions::Options(options) => {
                    establish_connection(paths, options, events_ctx).await
                }
            };

            let mut client = match res {
                Err(EstablishConnectionError::Declined(e)) => return Err(e),
                #[cfg(windows)]
                Err(EstablishConnectionError::Unsupported(e)) => return Err(e),
                Err(EstablishConnectionError::PreLaunchProbe(e)) => {
                    return Err(e.tag([ErrorTag::DaemonConnect]));
                }
                Err(EstablishConnectionError::Connect(e)) => {
                    if client_declined_to_connect(&e) {
                        return Err(e);
                    }
                    return Err(daemon_connect_error(e, paths)
                        .await
                        .tag([ErrorTag::DaemonConnect]));
                }
                Ok(BootstrapConnectOutcome::Connected(client)) => client,
                Ok(BootstrapConnectOutcome::SkippedLiveDaemon(reason)) => {
                    return Ok(ConnectAttempt::SkippedLiveDaemon(reason));
                }
            };
            if paths.unidaemon_key().is_some() {
                if let BuckdConnectOptions::Options(options) = &options {
                    if let Some(rejected) = &options.constraints.reject_daemon {
                        // The slot's proxy stood for the daemon that was just replaced.
                        if client.constraints.daemon_id != *rejected
                            && slot_daemon_id.as_deref() == Some(rejected.as_str())
                            && let Some(lifecycle) = &tenant_lifecycle
                        {
                            // A sibling command may have registered with the replacement
                            // and published a new proxy by now, which is left alone. A proxy
                            // that could not be stopped is found by the next command's
                            // connect, standing for a daemon that is gone, and killed there.
                            if let Err(error) = kill::kill_unidaemon_tenant(
                                lifecycle,
                                kill::TenantShutdownCommand::Rejected,
                                Some(rejected),
                            )
                            .await
                            {
                                tracing::warn!(
                                    "Could not stop the rejected daemon's proxy in `{}`: {error:#}",
                                    lifecycle.daemon_dir()
                                );
                            }
                        }
                    }
                    // The lock covers changes of the tenant directory's owner, and the daemon
                    // this command may have just started is one: until the tenant's proxy
                    // owns the directory, a client of any release that finds it vacant starts
                    // a daemon of its own over the tenant's outputs. Registration publishes
                    // the proxy under the lock and then waits for the tenant to initialize,
                    // which may take long, so the lock is released only here — AFTER recording
                    // a lifecycle-protected registration intent so guarded unshared warmups
                    // (`--start-daemon-only-if-vacant-unshared`) decline instead of cleaning
                    // the slot and racing registration.
                    let _registration_intent = if let Some(lifecycle) = &tenant_lifecycle {
                        Some(BuckdRegistrationIntentGuard::record(
                            lifecycle,
                            client.constraints.daemon_id.clone(),
                            client.info.pid,
                            client.info.pid_start_time,
                        )?)
                    } else {
                        None
                    };
                    drop(tenant_lifecycle);
                    // Test gate, `<isolation>,<path>`: a command of that isolation writes
                    // `<path>.started` here, connected but not yet registered, and waits for
                    // `<path>.release`.
                    if let Some(gate) = buck2_env!(
                        "BUCK2_TEST_UNIDAEMON_REGISTER_GATE",
                        applicability = testing
                    )? && let Some((isolation, gate)) = gate.split_once(',')
                        && paths.isolation == isolation
                    {
                        std::fs::write(format!("{gate}.started"), b"registering")?;
                        while !std::path::Path::new(&format!("{gate}.release")).exists() {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    }
                    let registration = client
                        .client
                        .unstable_register_tenant(tonic::Request::new(
                            buck2_cli_proto::UnstableRegisterTenantRequest {
                                context: Some(buck2_cli_proto::ClientContext {
                                    working_dir: paths.project_root().root().to_string(),
                                    tenant_identity: Some(buck2_cli_proto::TenantIdentity {
                                        project_root: paths.project_root().root().to_string(),
                                        isolation: paths.isolation.to_string(),
                                    }),
                                    command_name: "register-unidaemon".to_owned(),
                                    trace_id: options.trace_id.to_string(),
                                    ..Default::default()
                                }),
                                reject_materializer_state: options
                                    .constraints
                                    .reject_materializer_state
                                    .clone(),
                            },
                        ))
                        .await;
                    let response = match registration {
                        Ok(response) => response.into_inner(),
                        Err(status) if daemon_is_exiting(&status) => {
                            return Ok(ConnectAttempt::DaemonExiting(status.into()));
                        }
                        // The connection broke, and the daemon's process went between
                        // accepting this command and its registration, with an exit this
                        // command did not see refused or with a crash. Connecting again starts
                        // a fresh one either way. An answer the daemon sent stands, whatever
                        // the daemon does next: a refusal of a `kill` or `clean` must not be
                        // undone by a replacement.
                        Err(status)
                            if !answered_by_daemon(&status)
                                && namespace_daemon_gone(paths, client.info.pid).await =>
                        {
                            return Ok(ConnectAttempt::DaemonExiting(status.into()));
                        }
                        Err(status) => return Err(status.into()),
                    };
                    if let Some(extra) = &mut client.constraints.extra {
                        extra.materializer_state_identity = response.materializer_state_identity;
                    }
                    paths.select_tenant_generation(response.generation);
                }
            }
            Ok(ConnectAttempt::Connected(Box::new(client)))
        })
    }

    pub fn to_connector(self) -> BuckdClientConnector {
        let daemon_pid = self.info.pid;
        let cgroup_path_of_buck2_daemon = {
            #[cfg(target_os = "linux")]
            {
                buck2_resource_control::buck_cgroup_tree::read_cgroup_path_of_buck2_daemon(
                    daemon_pid,
                )
                .ok()
                .flatten()
            }
            #[cfg(not(target_os = "linux"))]
            {
                None
            }
        };
        BuckdClientConnector {
            client: BuckdClient {
                daemon_dir: self.daemon_dir,
                client: self.client,
                constraints: self.constraints,
            },
            daemon_pid,
            cgroup_path_of_buck2_daemon,
            daemon_start_instant: self.daemon_start_instant,
        }
    }

    pub(crate) fn process_info(&self) -> &DaemonProcessInfo {
        &self.info
    }

    pub(crate) async fn kill(&mut self, reason: &str) -> buck2_error::Result<Pid> {
        kill::kill(&mut self.client, &self.info, reason).await?;
        Pid::from_i64(self.info.pid)
    }

    /// Kills with `graceful` as the shutdown grace instead of the default, for a daemon or proxy
    /// that this client knows needs longer and is prepared to wait for.
    pub(crate) async fn kill_with_timeout(
        &mut self,
        reason: &str,
        graceful: Duration,
    ) -> buck2_error::Result<Pid> {
        kill::kill_with_timeout(&mut self.client, &self.info, reason, graceful).await?;
        Pid::from_i64(self.info.pid)
    }

    async fn stop_unidaemon(&mut self) -> buck2_error::Result<()> {
        kill::stop_unidaemon(&mut self.client, &self.info).await
    }

    async fn kill_for_constraints_mismatch(&mut self) -> buck2_error::Result<Pid> {
        self.kill("client expected different buckd constraints")
            .await
    }

    pub fn pid(&self) -> i64 {
        self.info.pid
    }
}

/// Attempt to connect to a daemon, returning [`BuckdConnectOutcome::SkippedLiveDaemon`]
/// without killing or evicting an incompatible or unreachable live daemon when
/// [`DaemonReplacementPolicy::Refuse`] is configured.
pub async fn try_connect_buckd(
    options: BuckdConnectOptions,
    events_ctx: &mut EventsCtx,
    paths: &InvocationPaths,
) -> buck2_error::Result<BuckdConnectOutcome> {
    match BootstrapBuckdClient::connect(paths, options, events_ctx).await {
        Ok(BootstrapConnectOutcome::Connected(client)) => {
            Ok(BuckdConnectOutcome::Connected(client.to_connector()))
        }
        Ok(BootstrapConnectOutcome::SkippedLiveDaemon(reason)) => {
            Ok(BuckdConnectOutcome::SkippedLiveDaemon(reason))
        }
        Err(e) => {
            if !client_declined_to_connect(&e) {
                events_ctx.handle_daemon_connection_failure();
            }
            Err(e)
        }
    }
}

/// Attempt to connect to a daemon that can satisfy specified constraints.
/// If the daemon does not match constraints (different version or does not enable I/O tracing),
/// it will kill it and restart it with the correct constraints.
/// This behavior can be overridden by passing `BuckdConnectOptions::ExistingOnly`.
/// In that case, then any existing buck daemon (regardless of constraint) is accepted.
pub async fn connect_buckd(
    options: BuckdConnectOptions,
    events_ctx: &mut EventsCtx,
    paths: &InvocationPaths,
) -> buck2_error::Result<BuckdClientConnector> {
    match try_connect_buckd(options, events_ctx, paths).await? {
        BuckdConnectOutcome::Connected(connector) => Ok(connector),
        BuckdConnectOutcome::SkippedLiveDaemon(reason) => Err(buck2_error!(
            ErrorTag::DaemonConnect,
            "Cannot connect without replacing live buck2 daemon: {reason}"
        )),
    }
}

/// Whether connecting failed because this client chose not to go on, rather than because a
/// daemon could not be started or reached and replaced. Such an error is reported as it is: the
/// command did not crash, and the advice to kill the daemon or delete its directory would be
/// wrong, most of all for a client that runs under that daemon.
pub(crate) fn client_declined_to_connect(error: &buck2_error::Error) -> bool {
    error.has_tag(ErrorTag::AgentAdviceBlocked)
        || error.has_tag(ErrorTag::DaemonUnreachableFromNestedClient)
        || error.has_tag(ErrorTag::DaemonIsBusy)
}

pub async fn establish_connection_existing(
    daemon_dir: &DaemonDir,
) -> buck2_error::Result<BootstrapBuckdClient> {
    let deadline = StartupDeadline::duration_from_now(buckd_connect_timeout()?)?;
    deadline
        .run(
            "establishing connection to existing Buck daemon",
            async move {
                BuckdProcessInfo::load(daemon_dir)?
                    .create_channel()
                    .await?
                    .upgrade()
                    .await
            },
        )
        .await
}

/// The status of the daemon in `daemon_dir`, for a command that reports on daemons it does not
/// run anything in: asked once and within `timeout`, without following the daemon's logs.
pub async fn existing_daemon_status(
    daemon_dir: &DaemonDir,
    timeout: Duration,
    snapshot: bool,
    include_tokio_runtime_metrics: bool,
) -> buck2_error::Result<buck2_cli_proto::StatusResponse> {
    let deadline = StartupDeadline::duration_from_now(timeout)?;
    deadline
        .run(
            "asking an existing Buck daemon for its status",
            async move {
                let mut channel = BuckdProcessInfo::load(daemon_dir)?.create_channel().await?;
                Ok(
                    *request_status(&mut channel.client, snapshot, include_tokio_runtime_metrics)
                        .await?
                        .ready()?,
                )
            },
        )
        .await
}

/// How long a namespace daemon that was just stopped may keep its lifetime lock after its process
/// was seen to go: the kernel releases the lock as the last of the daemon's threads ends.
const LIFETIME_LOCK_RELEASE_GRACE: Duration = Duration::from_secs(5);

/// Whether no daemon runs in the invocation's daemon directory: for a unidaemon namespace, whether
/// its [`UnidaemonLifetimeLock`] is free, allowing a stopped daemon a moment to release it;
/// otherwise [`shared_daemon_is_inactive`].
async fn daemon_dir_is_inactive(
    paths: &InvocationPaths,
    daemon_dir: &DaemonDir,
) -> buck2_error::Result<bool> {
    match paths.unidaemon_key() {
        Some(key) => {
            UnidaemonLifetimeLock::wait_until_free(paths, &key, LIFETIME_LOCK_RELEASE_GRACE).await
        }
        None => shared_daemon_is_inactive(daemon_dir).await,
    }
}

/// Returns `true` if `daemon_dir.buckd_launch()` carries a committed launch record naming a
/// launcher or daemon process that may still be running.
///
/// Explicitly separates absent or corrupt/oversized records (`Ok(false)`, reclaimable) from I/O
/// errors or non-regular files such as symlinks/FIFOs (`Err(_)`, fail-closed) so an unreadable
/// launch record is never mistaken for a vacant slot.
pub(crate) fn has_active_launch_record(daemon_dir: &DaemonDir) -> buck2_error::Result<bool> {
    let record = match read_buckd_launch_record(daemon_dir)? {
        crate::daemon::client::BuckdLaunchRecordRead::Missing
        | crate::daemon::client::BuckdLaunchRecordRead::InvalidOrCorrupt => return Ok(false),
        crate::daemon::client::BuckdLaunchRecordRead::Valid(record) => record,
    };
    let recorded_at = fs_util::metadata(daemon_dir.buckd_launch())
        .ok()
        .and_then(|metadata| metadata.modified().ok());
    for (pid, start_time) in [
        (record.daemon_pid, record.daemon_start_time),
        (record.launcher_pid, record.launcher_start_time),
    ] {
        if let Some(pid) = pid
            && recorded_process_may_be_running(
                Pid::from_u32(pid)?,
                start_time.unwrap_or(0),
                recorded_at,
            )?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Checks for an inactive daemon directory: no active `buckd.launch` record, no live shared-tenant
/// registration intent (`buckd.registering.*`) or live `proxy-spec.json`, and either no live
/// recorded process (`buckd.info` / `buckd.pid`) or consistent metadata naming a daemon that is no
/// longer running, judged as [`BuckdProcessInfo::may_be_running`] does.
///
/// Leftover log files (`buckd.stdout`, `buckd.stderr`, `buckd.error.log`) and dead `buckd.pid`
/// files from tenant eviction, `--no-buckd`, or a failed daemon start are treated as stale once
/// none of the active markers above exist. Callers acting on vacancy MUST hold both
/// [`BuckdLifecycleLock`] and [`BuckdStartupLock`] (and verify tenant disk ownership).
pub async fn shared_daemon_is_inactive(daemon_dir: &DaemonDir) -> buck2_error::Result<bool> {
    let daemon_dir = daemon_dir.clone();
    tokio::task::spawn_blocking(move || -> buck2_error::Result<bool> {
        if has_active_launch_record(&daemon_dir)?
            || has_active_registration_intent(&daemon_dir)?
            || has_active_proxy_spec(&daemon_dir)?
        {
            return Ok(false);
        }
        let Some(info) = BuckdProcessInfo::load_if_exists(&daemon_dir)? else {
            if let Some(pid_contents) = read_buckd_pid_file(&daemon_dir)? {
                let trimmed = pid_contents.trim();
                if !trimmed.is_empty() {
                    let recorded_pid: i64 = trimmed.parse()?;
                    if recorded_pid > 0 {
                        let recorded_at = fs_util::metadata(daemon_dir.buckd_pid())
                            .ok()
                            .and_then(|metadata| metadata.modified().ok());
                        if recorded_process_may_be_running(
                            Pid::from_i64(recorded_pid)?,
                            0,
                            recorded_at,
                        )? {
                            return Ok(false);
                        }
                    }
                }
            }
            return Ok(true);
        };
        let Some(pid_contents) = read_buckd_pid_file(&daemon_dir)? else {
            return Err(buck2_error::buck2_error!(
                ErrorTag::Environment,
                "buckd.info exists without buckd.pid in `{}`",
                daemon_dir.path
            ));
        };
        let recorded_pid: i64 = pid_contents.trim().parse()?;
        Ok(recorded_pid == info.info.pid && !info.may_be_running()?)
    })
    .await?
    .buck_error_context(
        "Cannot verify shared daemon inactivity; restore consistent buckd.info and buckd.pid before retrying",
    )
}

/// A client that an action runs must not move the tenant its parent's command runs in: the
/// daemon would evict the tenant and cancel that command. `proxy` is the live proxy of the
/// tenant's own daemon directory and `key` the namespace this client's constraints hash to.
fn refuse_moving_parent_tenant(
    request: &DaemonConstraintsRequest,
    proxy: &TenantProxy,
    key: &DaemonCompatibilityKey,
) -> buck2_error::Result<()> {
    if get_possibly_nested_invocation_daemon_uuid().as_deref() != Some(proxy.daemon_id.as_str())
        || proxy.key == *key
    {
        return Ok(());
    }
    let reason = if proxy.client.daemon_constraints().version != request.version {
        ConstraintUnsatisfiedReason::Version
    } else if proxy.user_version != request.user_version {
        ConstraintUnsatisfiedReason::UserVersion
    } else if proxy.trace_io_enabled != request.is_trace_io_requested() {
        ConstraintUnsatisfiedReason::TraceIo
    } else {
        ConstraintUnsatisfiedReason::StartupConfig
    };
    Err(BuckdConnectError::NestedConstraintMismatch { reason }.into())
}

/// A client that an action or test runs must not kill or replace the daemon that runs it: that
/// fails the command the action or test belongs to, and with it this client. `record` is of a
/// live daemon this client could not connect to for `reason`.
fn refuse_stopping_unreachable_parent(
    record: &DaemonProcessInfo,
    reason: DaemonWasStartedReason,
) -> buck2_error::Result<()> {
    if !is_record_of_parent_daemon(
        get_possibly_nested_invocation_daemon_uuid().as_deref(),
        record,
    ) {
        return Ok(());
    }
    Err(BuckdConnectError::UnreachableFromNestedClient {
        pid: record.pid,
        reason,
    }
    .into())
}

#[derive(Clone, Copy)]
enum ColdStartupPhase {
    CleanDaemonDir,
    WaitForOutputs,
    LaunchDaemon,
    ConnectChannel,
    AwaitStatus,
    FinishConnection,
}

impl ColdStartupPhase {
    fn invocation_tag(self) -> &'static str {
        match self {
            Self::CleanDaemonDir => "cold-start-timeout:clean-daemon-dir",
            Self::WaitForOutputs => "cold-start-timeout:wait-for-outputs",
            Self::LaunchDaemon => "cold-start-timeout:launch-daemon",
            Self::ConnectChannel => "cold-start-timeout:connect-channel",
            Self::AwaitStatus => "cold-start-timeout:await-status",
            Self::FinishConnection => "cold-start-timeout:finish-connection",
        }
    }
}

async fn buckd_pid_may_be_running(daemon_dir: &DaemonDir) -> Option<i64> {
    let pid_path = daemon_dir.buckd_pid();
    let raw_pid: i64 = tokio::fs::read_to_string(&pid_path)
        .await
        .ok()?
        .trim()
        .parse()
        .ok()?;
    let pid = Pid::from_i64(raw_pid).ok()?;
    let recorded_at = tokio::fs::metadata(&pid_path)
        .await
        .ok()
        .and_then(|metadata| metadata.modified().ok());
    recorded_process_may_be_running(pid, 0, recorded_at)
        .unwrap_or(true)
        .then_some(raw_pid)
}

enum EstablishConnectionError {
    /// Client intentionally declined to connect/start before mutating daemon state.
    Declined(buck2_error::Error),
    /// Option is unsupported on this platform; fail closed without touching daemon state or logs.
    #[cfg(windows)]
    Unsupported(buck2_error::Error),
    /// A pre-launch vacancy probe failed before this invocation tried to start a daemon.
    /// Must NOT be replaced by a prior daemon's stale `buckd.error.log` or `buckd.stderr`.
    PreLaunchProbe(buck2_error::Error),
    /// Ordinary connect/launch failure where daemon logs from this attempt are diagnostic.
    Connect(buck2_error::Error),
}

async fn establish_connection(
    paths: &InvocationPaths,
    options: &BuckdConnectDaemonOptions,
    events_ctx: &mut EventsCtx,
) -> Result<BootstrapConnectOutcome, EstablishConnectionError> {
    #[cfg(windows)]
    if options.vacant_unshared_only {
        return Err(EstablishConnectionError::Unsupported(
            buck2_error::buck2_error!(
                ErrorTag::Input,
                "`--start-daemon-only-if-vacant-unshared` is not supported on Windows because detached daemon startup does not synchronize first-marker publication under `BuckdLifecycleLock`"
            ),
        ));
    }
    // There are many places where `establish_connection_inner` may hang.
    // If it does, better print something to the user instead of hanging quietly forever.
    let timeout = buckd_startup_init_timeout().map_err(EstablishConnectionError::Connect)?;
    let deadline =
        StartupDeadline::duration_from_now(timeout).map_err(EstablishConnectionError::Connect)?;
    let vacant_lock = if options.vacant_unshared_only {
        let daemon_dir = paths
            .daemon_dir()
            .map_err(EstablishConnectionError::PreLaunchProbe)?;
        match deadline
            .run(
                "checking vacant unshared daemon slot",
                acquire_vacant_unshared_lifecycle(paths, &daemon_dir),
            )
            .await
        {
            Ok(lock) => Some(lock),
            Err(e) if client_declined_to_connect(&e) => {
                return Err(EstablishConnectionError::Declined(e));
            }
            Err(e) => return Err(EstablishConnectionError::PreLaunchProbe(e)),
        }
    } else {
        None
    };
    let mut cold_startup_phase = None;
    let result = deadline
        .down(
            "establishing connection to Buck daemon or start a daemon",
            |timeout| {
                establish_connection_inner(
                    paths,
                    options,
                    vacant_lock,
                    timeout,
                    events_ctx,
                    &mut cold_startup_phase,
                )
            },
        )
        .await;
    // Read the phase after the timed future is dropped, including on the outer timeout.
    if let (Err(error), Some(phase)) = (&result, cold_startup_phase)
        && error.has_tag(ErrorTag::ClientStartupTimeout)
        && let Some(recorder) = events_ctx.recorder.as_mut()
    {
        recorder.record_client_tag(phase.invocation_tag());
    }
    result.map_err(EstablishConnectionError::Connect)
}

fn explain_failed_to_connect_reason(reason: buck2_data::DaemonWasStartedReason) -> &'static str {
    match reason {
        DaemonWasStartedReason::UnknownReason => "Unknown reason",
        DaemonWasStartedReason::ConstraintMismatchVersion => "Version mismatch",
        DaemonWasStartedReason::ConstraintMismatchUserVersion => "User version mismatch",
        DaemonWasStartedReason::ConstraintMismatchStartupConfig => "Startup config mismatch",
        DaemonWasStartedReason::ConstraintRejectDaemonId => "Reject daemon id",
        DaemonWasStartedReason::ConstraintMismatchTraceIo => "Trace IO mismatch",
        DaemonWasStartedReason::ConstraintMismatchSqliteIdentity => "Sqlite identity mismatch",
        DaemonWasStartedReason::CouldNotConnectToDaemon => {
            // TODO(nga): get rid of this variant.
            "Could not connect to daemon"
        }
        DaemonWasStartedReason::TimedOutConnectingToDaemon => "Timed out connecting to daemon",
        DaemonWasStartedReason::TimeoutCalculationError => "Timeout calculation error",
        DaemonWasStartedReason::NoBuckdInfo => "No buckd.info",
        DaemonWasStartedReason::CouldNotLoadBuckdInfo => "Could not load buckd.info",
        DaemonWasStartedReason::NoDaemonProcess => "buck2 daemon is not running",
    }
}

/// Ensures that `paths` uses unshared routing and that `daemon_dir` and its tenant disk lock are
/// genuinely vacant. Must be called while holding [`BuckdLifecycle`].
async fn ensure_vacant_unshared_slot(
    paths: &InvocationPaths,
    daemon_dir: &DaemonDir,
) -> buck2_error::Result<()> {
    if paths.routing()?.is_shared() {
        return Err(BuckdConnectError::DeclinedSharedDaemon.into());
    }
    if BuckdLifecycleLock::daemon_dir_has_overlapping_subdir(daemon_dir)? {
        return Err(BuckdConnectError::DeclinedNonVacantDaemon.into());
    }
    if !shared_daemon_is_inactive(daemon_dir).await? {
        return Err(BuckdConnectError::DeclinedNonVacantDaemon.into());
    }
    if !paths.tenant_paths().try_check_disk_unowned().await? {
        return Err(BuckdConnectError::DeclinedNonVacantDaemon.into());
    }
    Ok(())
}

/// Checks routing, acquires [`BuckdLifecycle`] and [`BuckdStartupLock`] without waiting, and
/// verifies the slot is genuinely vacant before starting an unshared daemon. Declines immediately
/// with `DaemonIsBusy` on shared routing, lifecycle- or startup-lock contention, active/pending
/// daemon state, or an owned tenant disk lock.
async fn acquire_vacant_unshared_lifecycle<'a>(
    paths: &'a InvocationPaths,
    daemon_dir: &DaemonDir,
) -> buck2_error::Result<(BuckdLifecycle<'a>, BuckdStartupLock)> {
    if paths.routing()?.is_shared() {
        return Err(BuckdConnectError::DeclinedSharedDaemon.into());
    }
    let Some(lifecycle_lock) = BuckdLifecycle::try_lock(paths).await? else {
        return Err(BuckdConnectError::DeclinedNonVacantDaemon.into());
    };
    let Some(startup_lock) = BuckdStartupLock::try_lock(daemon_dir.clone()).await? else {
        return Err(BuckdConnectError::DeclinedNonVacantDaemon.into());
    };
    ensure_vacant_unshared_slot(paths, daemon_dir).await?;
    Ok((lifecycle_lock, startup_lock))
}

#[allow(clippy::collapsible_match)]
async fn establish_connection_inner(
    paths: &InvocationPaths,
    options: &BuckdConnectDaemonOptions,
    vacant_lock: Option<(BuckdLifecycle<'_>, BuckdStartupLock)>,
    deadline: StartupDeadline,
    events_ctx: &mut EventsCtx,
    cold_startup_phase: &mut Option<ColdStartupPhase>,
) -> buck2_error::Result<BootstrapConnectOutcome> {
    let constraints = &options.constraints;
    let daemon_dir = paths.daemon_dir()?;
    let refuse_replacement = matches!(options.replacement_policy, DaemonReplacementPolicy::Refuse);

    if vacant_lock.is_none() {
        let res = deadline
            .half()?
            .run("connecting to existing buck daemon", {
                try_connect_existing_before_acquiring_lifecycle_lock(&daemon_dir, constraints)
                    .map(Ok)
            })
            .await;
        if let Ok(connect_before_restart) = res {
            if let ConnectBeforeRestart::Accepted(client) = connect_before_restart {
                return Ok(BootstrapConnectOutcome::Connected(client));
            };
        }
    }

    // At this point, we've either failed to connect to buckd or buckd had the wrong constraints.
    // Get the lifecycle lock to ensure we don't have races with other processes as we check and change things.
    let (lifecycle_lock, startup_lock, daemon_was_started_reason, unstopped_daemon) = if let Some(
        (lifecycle_lock, startup_lock),
    ) =
        vacant_lock
    {
        events_ctx
            .handle_agent_advice(options.trace_id.dupe(), options.new_isolation_dir_advice)
            .await?;
        events_ctx.eprintln("Starting new buck2 daemon...").await?;
        (
            lifecycle_lock,
            Some(startup_lock),
            buck2_data::DaemonWasStartedReason::NoBuckdInfo,
            None,
        )
    } else {
        let lifecycle_lock = deadline
            .down("acquire lifecycle lock", |deadline| {
                BuckdLifecycle::lock_with_timeout(paths, deadline)
            })
            .await?;
        // On Unix, wait for any detached daemon launcher/daemonization still holding
        // `BuckdStartupLock` (for example after its connecting client was killed before
        // `buckd.info` was published) before inspecting `buckd.info` or cleaning `daemon_dir`.
        // Compiled out on Windows where detached `CreateProcessW` daemon startup does not
        // participate in `BuckdStartupLock`.
        #[cfg(unix)]
        let startup_lock = Some(
            deadline
                .down("acquire daemon startup lock", |deadline| {
                    BuckdStartupLock::lock_with_timeout(daemon_dir.clone(), deadline)
                })
                .await?,
        );
        #[cfg(not(unix))]
        let startup_lock: Option<BuckdStartupLock> = None;
        let mut unstopped_daemon = None;
        let daemon_was_started_reason = match BuckdProcessInfo::load_if_exists(&daemon_dir) {
            Ok(Some(buckd_info)) => {
                let connected = match try_connect_existing(&buckd_info, &deadline, &lifecycle_lock)
                    .await
                {
                    Ok(channel) => {
                        match upgrade_existing(paths, buckd_info.info.pid, channel).await {
                            Ok(contact) => contact,
                            Err(e) => {
                                if refuse_replacement && buckd_info.may_be_running().unwrap_or(true)
                                {
                                    return Ok(BootstrapConnectOutcome::SkippedLiveDaemon(
                                        LiveDaemonNotReplaced::Unreachable {
                                            pid: buckd_info.info.pid,
                                            reason: "daemon status RPC failed",
                                        },
                                    ));
                                }
                                return Err(e);
                            }
                        }
                    }
                    Err(reason) => Contact::Unreachable(Unreachable::Silent(reason)),
                };
                match connected {
                    Contact::Client(client) => {
                        let mut client = *client;
                        let reason = match constraints.satisfied(&client.constraints) {
                            Ok(()) => return Ok(BootstrapConnectOutcome::Connected(client)),
                            Err(reason) => reason,
                        };

                        if paths.unidaemon_key().is_some()
                            && matches!(reason, ConstraintUnsatisfiedReason::SqliteIdentity)
                        {
                            // Materializer state belongs to the tenant: registering below with
                            // the rejected identity has the daemon replace this tenant's
                            // generation and reset only that database.
                            return Ok(BootstrapConnectOutcome::Connected(client));
                        }

                        if refuse_replacement {
                            return Ok(BootstrapConnectOutcome::SkippedLiveDaemon(
                                LiveDaemonNotReplaced::ConstraintMismatch { reason },
                            ));
                        }

                        if is_nested_invocation(
                            get_possibly_nested_invocation_daemon_uuid().as_ref(),
                            &client.constraints,
                        ) {
                            match reason {
                                ConstraintUnsatisfiedReason::Version
                                | ConstraintUnsatisfiedReason::UserVersion
                                | ConstraintUnsatisfiedReason::TraceIo
                                | ConstraintUnsatisfiedReason::StartupConfig
                                | ConstraintUnsatisfiedReason::BuckSettings { .. } => {
                                    return Err(BuckdConnectError::NestedConstraintMismatch {
                                        reason,
                                    }
                                    .into());
                                }
                                // The daemon's state is corrupt, also for the command that
                                // runs this client's action.
                                ConstraintUnsatisfiedReason::RejectDaemonId
                                | ConstraintUnsatisfiedReason::SqliteIdentity => (),
                            }
                        }

                        // A shared daemon's namespace is keyed by the compatibility key, so the
                        // only mismatches a client meets there report unhealthy runtime state.
                        let corruption_restart = paths.unidaemon_key().is_some()
                            && matches!(reason, ConstraintUnsatisfiedReason::RejectDaemonId);

                        // A rejected daemon id reports process-wide state: the forkserver, the
                        // working directory and digest tracking are shared, as is DICE when
                        // enabled, so the whole daemon is replaced.
                        if corruption_restart {
                            events_ctx
                                .eprintln(
                                    "Restarting rejected unidaemon; all tenants will be evicted",
                                )
                                .await?;
                            deadline
                                .run(
                                    "stopping rejected unidaemon and its actions",
                                    client.stop_unidaemon(),
                                )
                                .await?;
                        } else {
                            let message = match reason {
                                ConstraintUnsatisfiedReason::BuckSettings { .. } => {
                                    format!("{reason}; restarting daemon...")
                                }
                                _ => format!(
                                    "buck2 daemon constraint mismatch: {reason}; killing daemon..."
                                ),
                            };
                            events_ctx.eprintln(&message).await?;

                            deadline
                                .run(
                                    "sending kill command to the Buck daemon",
                                    client.kill_for_constraints_mismatch(),
                                )
                                .await?;
                        }

                        events_ctx.eprintln("Starting new buck2 daemon...").await?;

                        reason.to_daemon_was_started_reason()
                    }
                    Contact::Unreachable(unreachable) => {
                        let process_gone = matches!(
                            unreachable,
                            Unreachable::Silent(
                                buck2_data::DaemonWasStartedReason::NoDaemonProcess
                            )
                        );
                        if let Unreachable::Silent(reason) = &unreachable
                            && !process_gone
                        {
                            refuse_stopping_unreachable_parent(&buckd_info.info, *reason)?;
                        }
                        // A namespace daemon that could not be contacted may be on its way out. One
                        // that committed to exit refuses requests until its last eviction has
                        // drained, then releases its lifetime lock as its process ends; this
                        // command waits for that for as long as it can. One that went silent gets a
                        // moment to do the same.
                        if paths.routing()?.is_shared()
                            && match (&unreachable, paths.unidaemon_key()) {
                                (Unreachable::Exiting(_), Some(key)) => {
                                    // Half the remaining budget; the other half starts the
                                    // replacement daemon. A budget already spent still gets one
                                    // probe and the message below rather than a timeout.
                                    let wait = deadline
                                        .rem_duration("waiting for the namespace daemon to exit")
                                        .map_or(Duration::ZERO, |remaining| remaining / 2);
                                    !UnidaemonLifetimeLock::wait_until_free(paths, &key, wait)
                                        .await?
                                }
                                // An exiting daemon closes its socket before it releases the lock,
                                // so an uncontactable daemon gets the same moment as one whose
                                // process was seen to go, within what the command may still wait.
                                (_, Some(key)) => {
                                    let grace = LIFETIME_LOCK_RELEASE_GRACE.min(
                                        deadline
                                            .rem_duration("waiting for the namespace daemon to go")
                                            .unwrap_or(Duration::ZERO),
                                    );
                                    !UnidaemonLifetimeLock::wait_until_free(paths, &key, grace)
                                        .await?
                                }
                                (_, None) => buckd_info.may_be_running()?,
                            }
                        {
                            if refuse_replacement {
                                return Ok(BootstrapConnectOutcome::SkippedLiveDaemon(
                                    LiveDaemonNotReplaced::UnreachableSharedDaemon,
                                ));
                            }
                            return Err(match unreachable {
                                Unreachable::Exiting(exiting) => exiting.context(
                                    "Shared daemon is exiting but has not released its namespace yet; retry shortly, or `buck2 killall` stops it now"
                                        .to_owned(),
                                ),
                                Unreachable::Silent(reason) => buck2_error!(
                                    ErrorTag::Input,
                                    "Shared daemon is alive but could not be contacted: {}. No daemon was killed; if it does not recover, `buck2 killall` stops it.",
                                    explain_failed_to_connect_reason(reason)
                                ),
                            });
                        }
                        let reason = match unreachable {
                            Unreachable::Silent(reason) => reason,
                            // Its lock was released: treat it like a silent daemon that has gone.
                            Unreachable::Exiting(_) => {
                                DaemonWasStartedReason::CouldNotConnectToDaemon
                            }
                        };
                        //
                        // This kill can fail with EPERM when the recorded pid belongs to another
                        // uid, or was recorded inside a pid namespace and resolves to an unrelated
                        // host process. A privileged helper (e.g. a verb on the setuid Buck
                        // wrapper) could kill such daemons from the host side, but exposing "kill
                        // a process" through a setuid binary is severe-incident territory: it
                        // would have to verify on the host that the target really is a Buck2
                        // daemon for this project root and isolation dir (unit name, /proc cwd,
                        // cmdline) before signalling, and any gap in that check is a
                        // cross-user kill primitive. Until that is designed carefully, we accept
                        // that these daemons cannot be removed from here.
                        if !paths.routing()?.is_shared() {
                            if refuse_replacement && !process_gone && buckd_info.may_be_running()? {
                                return Ok(BootstrapConnectOutcome::SkippedLiveDaemon(
                                    LiveDaemonNotReplaced::Unreachable {
                                        pid: buckd_info.info.pid,
                                        reason: explain_failed_to_connect_reason(reason),
                                    },
                                ));
                            }
                            events_ctx
                                .eprintln(&format!(
                                    "Could not connect to buck2 daemon ({}), {}",
                                    explain_failed_to_connect_reason(reason),
                                    if process_gone {
                                        "starting new buck2 daemon.."
                                    } else {
                                        "killing daemon.."
                                    }
                                ))
                                .await?;
                            // Half the remaining time. The other half is for waiting until the
                            // daemon releases its outputs (`start_new_buckd_and_connect`), so a
                            // daemon that dies late still lets the command start, and one that
                            // never dies leaves time to be named in the error there.
                            if !process_gone
                                && let Err(error) =
                                    hard_kill_until(&buckd_info.info, &deadline.half()?).await
                            {
                                let error = BuckdConnectError::DaemonKillFailed { error };
                                events_ctx.eprintln(&format!("{error}")).await?;
                                unstopped_daemon = Some((buckd_info.info.pid, error));
                            }
                        }

                        reason
                    }
                }
            }
            Ok(None) => {
                if refuse_replacement && let Some(pid) = buckd_pid_may_be_running(&daemon_dir).await
                {
                    return Ok(BootstrapConnectOutcome::SkippedLiveDaemon(
                        LiveDaemonNotReplaced::Unreachable {
                            pid,
                            reason: "No buckd.info",
                        },
                    ));
                }
                // Check under the lifecycle lock after retrying the connection: another
                // invocation may have initialized this isolation directory while we waited.
                events_ctx
                    .handle_agent_advice(options.trace_id.dupe(), options.new_isolation_dir_advice)
                    .await?;
                events_ctx.eprintln("Starting new buck2 daemon...").await?;

                buck2_data::DaemonWasStartedReason::NoBuckdInfo
            }
            Err(e) => {
                if refuse_replacement && let Some(pid) = buckd_pid_may_be_running(&daemon_dir).await
                {
                    return Ok(BootstrapConnectOutcome::SkippedLiveDaemon(
                        LiveDaemonNotReplaced::Unreachable {
                            pid,
                            reason: "Could not load buckd.info",
                        },
                    ));
                }
                events_ctx
                    .handle_agent_advice(options.trace_id.dupe(), options.new_isolation_dir_advice)
                    .await?;
                events_ctx
                    .eprintln(&format!(
                        "Could not load buckd.info: {e}, starting new buck2 daemon..."
                    ))
                    .await?;

                buck2_data::DaemonWasStartedReason::CouldNotLoadBuckdInfo
            }
        };
        (
            lifecycle_lock,
            startup_lock,
            daemon_was_started_reason,
            unstopped_daemon,
        )
    };

    let client = deadline
        .down(
            &format!(
                "starting new buck2 daemon for reason: {}",
                explain_failed_to_connect_reason(daemon_was_started_reason)
            ),
            |deadline| {
                start_new_buckd_and_connect(
                    deadline,
                    &lifecycle_lock,
                    startup_lock,
                    options,
                    events_ctx,
                    daemon_was_started_reason,
                    unstopped_daemon,
                    cold_startup_phase,
                )
            },
        )
        .await?;
    Ok(BootstrapConnectOutcome::Connected(client))
}

async fn start_new_buckd_and_connect(
    deadline: StartupDeadline,
    lifecycle_lock: &BuckdLifecycle<'_>,
    startup_lock: Option<BuckdStartupLock>,
    options: &BuckdConnectDaemonOptions,
    events_ctx: &mut EventsCtx,
    daemon_was_started_reason: buck2_data::DaemonWasStartedReason,
    unstopped_daemon: Option<(i64, BuckdConnectError)>,
    cold_startup_phase: &mut Option<ColdStartupPhase>,
) -> buck2_error::Result<BootstrapBuckdClient> {
    let paths = lifecycle_lock.paths;
    let constraints = &options.constraints;

    // Daemon dir may be corrupted. Safer to delete it.
    // On guarded `--start-daemon-only-if-vacant-unshared` warmup, leave `<daemon_dir>/prev/`
    // completely untouched and only unlink stale flat files inside `daemon_dir` itself so cleanup
    // can never race a nested checkout initializing under `prev/`.
    *cold_startup_phase = Some(ColdStartupPhase::CleanDaemonDir);
    let prev_cleanup = if options.vacant_unshared_only {
        PrevDirCleanup::Skip
    } else {
        PrevDirCleanup::Backup
    };
    lifecycle_lock
        .clean_daemon_dir(startup_lock.as_ref(), prev_cleanup, &deadline)
        .await?;

    // A previous daemon of this isolation directory may still be releasing its outputs, and the
    // new daemon cannot start until it has. A running `buck2 clean` holds the lifecycle lock, so
    // it has finished by now.
    if !paths.routing()?.is_shared() {
        *cold_startup_phase = Some(ColdStartupPhase::WaitForOutputs);
        // All the remaining time: when the previous daemon was killed above, that is the half the
        // kill left.
        let wait =
            deadline.rem_duration("waiting for the previous daemon to release its outputs")?;
        let unowned = paths.tenant_paths().wait_until_disk_unowned(wait).await?;
        if let (Err(_), Some((pid, kill_error))) = (&unowned, unstopped_daemon) {
            // Only this command knows which process failed to stop: `buckd.info` is gone, so
            // later commands report the plain timeout.
            return Err(BuckdConnectError::UnstoppedDaemonOwnsOutputs {
                pid,
                buck_out: paths.buck_out_path(),
                error: kill_error.into(),
            }
            .into());
        }
        unowned?;
    }

    // Now there's definitely no server that can be connected to
    *cold_startup_phase = Some(ColdStartupPhase::LaunchDaemon);
    lifecycle_lock
        .start_server(options, startup_lock, &deadline)
        .await
        .buck_error_context("Error starting buck2 daemon")?;

    *cold_startup_phase = Some(ColdStartupPhase::ConnectChannel);
    let channel = connect_to_started_daemon(&paths.daemon_dir()?, &deadline).await?;

    *cold_startup_phase = Some(ColdStartupPhase::AwaitStatus);
    let client = channel.upgrade().await?;

    *cold_startup_phase = Some(ColdStartupPhase::FinishConnection);
    if let Err(reason) = constraints.satisfied(&client.constraints) {
        return Err(BuckdConnectError::BuckDaemonConstraintWrongAfterStart {
            reason,
            expected: (*constraints).clone(),
            actual: client.constraints,
        }
        .into());
    }

    events_ctx.handle_daemon_started(daemon_was_started_reason);

    events_ctx
        .eprintln("Connected to new buck2 daemon.")
        .await?;

    Ok(client)
}

/// Connects to the daemon that was just started in `daemon_dir`, waiting for it to come up.
///
/// Stops waiting once the daemon has reported that it failed to start: it exits after writing its
/// error log, possibly before this client's first attempt, and nothing would ever answer.
async fn connect_to_started_daemon(
    daemon_dir: &DaemonDir,
    deadline: &StartupDeadline,
) -> buck2_error::Result<BuckdChannel> {
    deadline
        .retrying(
            "connect to buckd after server start",
            Duration::from_millis(5),
            Duration::from_millis(100),
            // We could wait for the buckd.info file to appear, but it's just as easy to just retry
            // the connection itself.
            || async {
                match BuckdProcessInfo::load_and_create_channel(daemon_dir).await {
                    Ok(channel) => Ok(Ok(channel)),
                    // Retrying cannot succeed.
                    Err(e) if daemon_dir.buckd_error_log().exists() => Ok(Err(e)),
                    Err(e) => Err(e),
                }
            },
        )
        .await?
}

#[allow(clippy::large_enum_variant)]
enum ConnectBeforeRestart {
    Accepted(BootstrapBuckdClient),
    Rejected,
}

/// Connect to buckd before attempt to restart the server.
///
/// # Returns
///
/// * `Ok(Some(client))` if we connected to an existing buckd
/// * `Ok(None)` if we failed to connect and should restart buckd
/// * `Err` if we failed to connect and should abandon startup
async fn try_connect_existing_before_acquiring_lifecycle_lock(
    daemon_dir: &DaemonDir,
    constraints: &DaemonConstraintsRequest,
) -> ConnectBeforeRestart {
    match BuckdProcessInfo::load_and_create_channel(daemon_dir).await {
        Ok(channel) => {
            let Ok(client) = channel.upgrade().await else {
                return ConnectBeforeRestart::Rejected;
            };
            if constraints.satisfied(&client.constraints).is_ok() {
                ConnectBeforeRestart::Accepted(client)
            } else {
                ConnectBeforeRestart::Rejected
            }
        }
        Err(e) => {
            tracing::debug!("Connect failed: {:#}", e);
            ConnectBeforeRestart::Rejected
        }
    }
}

async fn try_connect_existing(
    buckd_info: &BuckdProcessInfo<'_>,
    timeout: &StartupDeadline,
    _lock: &BuckdLifecycle<'_>,
) -> Result<BuckdChannel, buck2_data::DaemonWasStartedReason> {
    let timeout: buck2_error::Result<_> = try { timeout.min(buckd_connect_timeout()?)? };
    let Ok(timeout) = timeout else {
        return Err(buck2_data::DaemonWasStartedReason::TimeoutCalculationError);
    };
    let Ok(rem_duration) = timeout.rem_duration("connect existing buckd") else {
        return Err(buck2_data::DaemonWasStartedReason::TimedOutConnectingToDaemon);
    };
    match tokio::time::timeout(rem_duration, buckd_info.create_channel()).await {
        Ok(Ok(channel)) => Ok(channel),
        Ok(Err(_)) => {
            let Ok(pid) = buckd_info.pid() else {
                return Err(buck2_data::DaemonWasStartedReason::CouldNotLoadBuckdInfo);
            };
            let buckd_process_exists = process_exists(pid).unwrap_or(true);
            if !buckd_process_exists {
                // We don't delete the `buckd.info` file, and if we failed to connect,
                // the most likely reason is that the daemon process doesn't exist.
                Err(buck2_data::DaemonWasStartedReason::NoDaemonProcess)
            } else {
                Err(buck2_data::DaemonWasStartedReason::CouldNotConnectToDaemon)
            }
        }
        Err(e) => {
            let _assert_type: tokio::time::error::Elapsed = e;
            Err(buck2_data::DaemonWasStartedReason::TimedOutConnectingToDaemon)
        }
    }
}

pub struct BuckdProcessInfo<'a> {
    pub(crate) info: DaemonProcessInfo,
    daemon_dir: &'a DaemonDir,
}

impl<'a> BuckdProcessInfo<'a> {
    /// Utility method for places that want to match on the overall result of those two operations.
    async fn load_and_create_channel(
        daemon_dir: &'a DaemonDir,
    ) -> buck2_error::Result<BuckdChannel> {
        Self::load(daemon_dir)?.create_channel().await
    }

    pub fn load(daemon_dir: &'a DaemonDir) -> buck2_error::Result<Self> {
        match Self::load_if_exists(daemon_dir) {
            Ok(Some(info)) => Ok(info),
            Ok(None) => Err(BuckdConnectError::BuckdInfoMissing {
                path: daemon_dir.buckd_info(),
            }
            .into()),
            Err(e) => Err(e),
        }
    }

    pub fn load_if_exists(daemon_dir: &'a DaemonDir) -> buck2_error::Result<Option<Self>> {
        let location = daemon_dir.buckd_info();
        let file = match File::open(&location) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(e).with_buck_error_context(|| {
                    format!("Trying to open buckd info, `{}`", location.display())
                });
            }
        };
        let reader = BufReader::new(file);
        let info = serde_json::from_reader(reader)
            .map_err(|error| BuckdConnectError::BuckdInfoParseError { location, error })?;

        Ok(Some(BuckdProcessInfo { info, daemon_dir }))
    }

    pub async fn create_channel(&self) -> buck2_error::Result<BuckdChannel> {
        tracing::debug!("Creating channel to: {}", self.info.endpoint);
        let connection_type = ConnectionType::parse(&self.info.endpoint)?;

        let client = new_daemon_api_client(connection_type, self.info.auth_token.clone())
            .await
            .buck_error_context("Error connecting")?;

        Ok(BuckdChannel {
            info: self.info.clone(),
            daemon_dir: self.daemon_dir.clone(),
            client,
        })
    }

    pub async fn hard_kill(&self) -> buck2_error::Result<()> {
        kill::hard_kill(&self.info).await
    }

    /// Whether the recorded pid still belongs to the daemon that wrote this record: the process
    /// must exist and have the recorded start time. A record without a start time never matches.
    pub(crate) fn recorded_daemon_is_running(&self) -> bool {
        let Ok(pid) = Pid::from_i64(self.info.pid) else {
            return false;
        };
        self.info.pid_start_time != 0
            && buck2_wrapper_common::kill::process_start_time(Some(pid))
                == Some(self.info.pid_start_time)
    }

    /// Whether the recorded daemon may still be running: `false` only when its process is gone or
    /// the recorded pid now names another process. Unlike
    /// [`recorded_daemon_is_running`](Self::recorded_daemon_is_running), which decides whether
    /// the pid may be killed, a record without a start time counts as running unless the process
    /// with its pid started well after the record was written.
    pub fn may_be_running(&self) -> buck2_error::Result<bool> {
        let recorded_at = fs_util::metadata(self.daemon_dir.buckd_info())
            .ok()
            .and_then(|metadata| metadata.modified().ok());
        recorded_process_may_be_running(self.pid()?, self.info.pid_start_time, recorded_at)
    }

    pub fn pid(&self) -> buck2_error::Result<Pid> {
        Pid::from_i64(self.info.pid)
    }
}

/// Forget the in-process daemon (`--no-buckd`) that dies with this client: a buckd.info or
/// buckd.pid left behind would send the next invocation chasing a pid that is no longer a Buck
/// daemon (for example, the target binary after `buck2 run --no-buckd` execs).
pub fn remove_in_process_daemon_info(daemon_dir: &DaemonDir) {
    let current_pid = i64::from(std::process::id());
    match BuckdProcessInfo::load_if_exists(daemon_dir) {
        Ok(Some(info)) if info.info.pid == current_pid => {
            if fs_util::read_to_string(daemon_dir.buckd_pid())
                .ok()
                .and_then(|s| s.trim().parse::<i64>().ok())
                == Some(current_pid)
                && let Err(e) = fs_util::remove_file(daemon_dir.buckd_pid())
                && e.io_error_kind() != Some(std::io::ErrorKind::NotFound)
            {
                let _ignored = crate::eprintln!(
                    "Failed to remove {}: {:#}",
                    daemon_dir.buckd_pid(),
                    e.categorize_internal()
                );
            }
            if let Err(e) = fs_util::remove_file(daemon_dir.buckd_info()) {
                let _ignored = crate::eprintln!(
                    "Failed to remove {}: {:#}",
                    daemon_dir.buckd_info(),
                    e.categorize_internal()
                );
            }
        }
        _ => {}
    }
}

struct DaemonStatus {
    constraints: buck2_cli_proto::DaemonConstraints,
    tenant_generation: Option<u64>,
    start_instant: Option<Instant>,
}

/// What a daemon answered a request with.
enum Answer<T> {
    Ready(T),
    /// The daemon refused because it has begun to exit; see `BUCK_DAEMON_EXITING_HEADER`. The error
    /// is that refusal, for callers that do not tell it apart.
    Exiting(buck2_error::Error),
}

impl<T> Answer<T> {
    /// The answer, with an exiting daemon's refusal reported like any other failure.
    fn ready(self) -> buck2_error::Result<T> {
        match self {
            Self::Ready(answer) => Ok(answer),
            Self::Exiting(error) => Err(error),
        }
    }
}

async fn request_status(
    client: &mut DaemonApiClient<InterceptedService<Channel, BuckAddAuthTokenInterceptor>>,
    snapshot: bool,
    include_tokio_runtime_metrics: bool,
) -> buck2_error::Result<Answer<Box<buck2_cli_proto::StatusResponse>>> {
    // No tailers: a status request does not follow the daemon's logs.
    let mut events_ctx = EventsCtx::new(None, vec![Box::new(StdoutStderrForwarder)]);
    let response = match client
        .status(tonic::Request::new(buck2_cli_proto::StatusRequest {
            snapshot,
            include_tokio_runtime_metrics,
        }))
        .await
    {
        // Expected of a daemon on its way out; not reported to subscribers as a failure.
        Err(status) if daemon_is_exiting(&status) => {
            return Ok(Answer::Exiting(tonic_status_to_error(status)));
        }
        response => response,
    };
    let status = DaemonEventsCtx::without_tailers(&mut events_ctx)
        .unpack_oneshot(async { response })
        .await;

    match status {
        Err(error) => Err(error),
        Ok(CommandOutcome::Success(r)) => Ok(Answer::Ready(Box::new(r))),
        Ok(CommandOutcome::Failure(_)) => Err(buck2_error!(
            ErrorTag::DaemonStatus,
            "Unexpected failure message in status()"
        )),
    }
}

/// The daemon's status, or the refusal of a daemon that has begun to exit.
async fn get_daemon_status(
    client: &mut DaemonApiClient<InterceptedService<Channel, BuckAddAuthTokenInterceptor>>,
) -> buck2_error::Result<Answer<DaemonStatus>> {
    // Subtracting server uptime from the request start makes RPC latency move the estimated
    // daemon start earlier, so it cannot exclude a relevant OOM record.
    let status_request_start = Instant::now();
    let status = match request_status(client, false, false).await? {
        Answer::Ready(status) => *status,
        Answer::Exiting(error) => return Ok(Answer::Exiting(error)),
    };

    let start_instant = status
        .uptime
        .and_then(|uptime| Duration::try_from(uptime).ok())
        .and_then(|uptime| status_request_start.checked_sub(uptime));

    Ok(Answer::Ready(DaemonStatus {
        constraints: status.daemon_constraints.unwrap_or_default(),
        tenant_generation: status.tenant_generation,
        start_instant,
    }))
}

pub fn get_daemon_exe() -> buck2_error::Result<PathBuf> {
    let exe = env::current_exe().buck_error_context("Failed to get current exe")?;
    if buck2_core::client_only::is_client_only()? {
        let ext = if cfg!(windows) { ".exe" } else { "" };
        Ok(exe
            .parent()
            .internal_error("Expected current exe to be in a directory")?
            .join(format!("buck2-daemon{ext}")))
    } else {
        Ok(exe)
    }
}

#[derive(Debug, buck2_error::Error)]
#[allow(clippy::large_enum_variant)]
#[buck2(tag = DaemonConnect)]
enum BuckdConnectError {
    #[error("buck daemon startup failed\nstdout:\n{stdout}\nstderr:\n{stderr}")]
    #[buck2(tag = DaemonStartupFailed)]
    BuckDaemonStartupFailed {
        stdout: String,
        stderr: String,
        #[source]
        exit_status_error: buck2_error::Error,
    },
    #[error("Failed to launch Buck2 daemon: {error:#}")]
    #[buck2(tag = DaemonLaunchFailed)]
    BuckDaemonLaunchFailed {
        #[source]
        error: buck2_error::Error,
    },
    #[error(
        "buck2 daemon launcher did not complete within {}s{}{}; the host may be overloaded \
         (systemd-run / cgroup setup / Eden chdir / binary page-in); killed it\nstdout:\n{stdout}\nstderr:\n{stderr}",
        .timeout.as_secs(),
        launch_wait_note(*.timeout, *.elapsed),
        launch_timeout_note(*.timeout, *.configured)
    )]
    #[buck2(tag = DaemonLaunchTimeout)]
    BuckDaemonLaunchTimeout {
        /// The effective wait (`launcher_wait`).
        timeout: Duration,
        /// The configured launch timeout (`buckd_launch_timeout`).
        configured: Duration,
        /// Spawn-to-kill time; shown only when it overshoots `timeout` by a second or more.
        elapsed: Duration,
        stdout: String,
        stderr: String,
    },
    #[error(
        "during buck daemon startup, the started process did not match constraints ({reason}).\nexpected: {expected:?}\nactual: {actual:?}"
    )]
    #[buck2(tag = DaemonConstraintsWrongAfterStart)]
    BuckDaemonConstraintWrongAfterStart {
        reason: ConstraintUnsatisfiedReason,
        expected: DaemonConstraintsRequest,
        actual: buck2_cli_proto::DaemonConstraints,
    },
    #[error("buck2 daemon constraint mismatch during nested invocation: {reason}")]
    #[buck2(tag = DaemonNestedConstraintsMismatch)]
    NestedConstraintMismatch { reason: ConstraintUnsatisfiedReason },
    #[error(
        "Cannot run this `buck2` command: it was started by an action or test of the buck2 daemon it has to use (pid {pid}), and it cannot reach that daemon ({}). \
        The daemon was left running, because killing it would fail the command that runs this action or test. \
        This usually means the action or test runs without network access, where the daemon cannot be reached: \
        mock the `buck2` call, or give the test network access",
        explain_failed_to_connect_reason(*.reason)
    )]
    #[buck2(tag = DaemonUnreachableFromNestedClient)]
    UnreachableFromNestedClient {
        pid: i64,
        reason: DaemonWasStartedReason,
    },
    #[error(
        "Declined to connect or start a daemon because `--start-daemon-only-if-vacant-unshared` \
         was set and this checkout uses shared daemon routing"
    )]
    #[buck2(tag = DaemonIsBusy)]
    DeclinedSharedDaemon,
    #[error(
        "Declined to connect or start a daemon because `--start-daemon-only-if-vacant-unshared` \
         was set and this isolation directory already has an active or non-vacant daemon"
    )]
    #[buck2(tag = DaemonIsBusy)]
    DeclinedNonVacantDaemon,
    #[error("buckd info {path} does not exist")]
    #[buck2(tag = BuckdInfoMissing)]
    BuckdInfoMissing { path: AbsNormPathBuf },
    #[error("Error parsing daemon info in `{}`. \
                Try deleting that file and running `buck2 killall` before running your command again",
                location.display())]
    #[buck2(tag = BuckdInfoParseError)]
    BuckdInfoParseError {
        location: AbsNormPathBuf,
        #[source]
        error: serde_json::Error,
    },
    #[error("Failed to kill buckd: {error:#}")]
    #[buck2(tag = DaemonKillFailed)]
    DaemonKillFailed {
        #[source]
        error: buck2_error::Error,
    },
    #[error(
        "The previous buck2 daemon, recorded as pid {pid}, could not be stopped, and `{buck_out}` is still owned by a daemon, so no new daemon can start without risking corrupted outputs. \
        Check what pid {pid} is before acting on it (`ps -o user,stat,args -p {pid}`): if it was recorded inside a container it may name an unrelated process here. \
        If it is a buck2 daemon for this repo, it may belong to another user, or be stuck in the kernel on a hung filesystem (`stat` shows `D`); stop it and retry. \
        To keep working meanwhile, pass a different `--isolation-dir`. Kill error: {error:#}"
    )]
    #[buck2(tag = BuckdLifecycleLock)]
    UnstoppedDaemonOwnsOutputs {
        pid: i64,
        buck_out: AbsNormPathBuf,
        error: buck2_error::Error,
    },
}

async fn daemon_connect_error(
    error: buck2_error::Error,
    paths: &InvocationPaths,
) -> buck2_error::Error {
    let error_report: Result<buck2_data::ErrorReport, RetryError<buck2_error::Error>> = retrying(
        Duration::from_millis(50),
        Duration::from_millis(100),
        Duration::from_millis(500),
        || async {
            let daemon_dir = paths.daemon_dir()?;
            let error_log = std::fs::read(daemon_dir.buckd_error_log())?;

            let error_report = buck2_data::ErrorReport::deserialize(
                &mut serde_json::Deserializer::from_slice(&error_log),
            )?;
            Ok(error_report)
        },
    )
    .await;

    let error = if let Ok(error_report) = error_report {
        // Daemon wrote an error and most likely quit.
        let daemon_error: buck2_error::Error = error_report.into();
        if daemon_error.has_tag(ErrorTag::DaemonStateInitFailed) {
            // If error is in this stage of daemon init, exclude connection error details/workaround message.
            // TODO(ctolliday) always hide connection error details/workaround message if there is a structured error from daemon.
            return daemon_error;
        }
        daemon_error
    } else {
        // Daemon crashed or panicked, or is still running but can't be connected to.
        let stderr = paths
            .daemon_dir()
            .and_then(|dir| {
                let stderr = std::fs::read(dir.buckd_stderr())?;
                Ok(String::from_utf8_lossy(&stderr).into_owned())
            })
            .unwrap_or_else(|_| "<none>".to_owned());

        let stderr = truncate(&stderr, 64000);
        let error = error
            .context(format!(
                "Error connecting to the daemon, daemon stderr follows:\n{stderr}"
            ))
            .tag([ErrorTag::DaemonConnect]);

        let disk_near_full = fs_util::disk_space_stats(paths.buck_out_path())
            .is_ok_and(|stats| is_disk_near_full(stats.free_space, stats.total_space));

        classify_server_stderr(error, &stderr, disk_near_full)
    };
    if paths.routing().is_ok_and(|routing| routing.is_shared()) {
        return error.context(
            "Failed to connect to the shared buck daemon. `buck2 killall` stops a daemon that is stuck.",
        );
    }
    let delete_command = if cfg!(windows) {
        "rmdir /s /q %USERPROFILE%\\.buck\\buckd"
    } else {
        "rm -rf ~/.buck/buckd"
    };
    let daemon_process_info = BuckdProcessInfoDiagnostic::new(paths);

    let kill_command = if daemon_process_info.process_exists() {
        "running `buck2 kill` and your command afterwards.
    Alternatively, try "
    } else {
        ""
    };

    let error_message = if error.has_tag(ErrorTag::DaemonLaunchTimeout) {
        // The client killed its own launcher for being slow. There is no daemon state to clean
        // up, and deleting the daemon dir does not make the next launch any faster.
        format!(
            "Failed to connect to buck daemon.
    {daemon_process_info}

    The daemon launcher was killed because it did not complete in time; try again, and if the \
    host is busy raise the launcher wait (`BUCKD_LAUNCH_TIMEOUT`, in seconds; default 30)"
        )
    } else {
        format!(
            "Failed to connect to buck daemon.
    {daemon_process_info}

    Try {kill_command}running `{delete_command}` and your command afterwards"
        )
    };
    error.context(error_message)
}

enum BuckdProcessInfoDiagnostic {
    DaemonDirUnavailable(buck2_error::Error),
    MissingBuckdInfo(DaemonDir),
    LoadError {
        daemon_dir: DaemonDir,
        error: buck2_error::Error,
    },
    ProcessInfo {
        daemon_dir: DaemonDir,
        info: DaemonProcessInfo,
        pid_present_on_system: Option<bool>,
    },
}

impl BuckdProcessInfoDiagnostic {
    fn new(paths: &InvocationPaths) -> Self {
        let daemon_dir = match paths.daemon_dir() {
            Ok(daemon_dir) => daemon_dir,
            Err(e) => return BuckdProcessInfoDiagnostic::DaemonDirUnavailable(e),
        };
        let daemon_dir_for_load = daemon_dir.clone();

        match BuckdProcessInfo::load_if_exists(&daemon_dir_for_load) {
            Ok(Some(process_info)) => BuckdProcessInfoDiagnostic::ProcessInfo {
                pid_present_on_system: pid_present_on_system(process_info.info.pid),
                daemon_dir,
                info: process_info.info,
            },
            Ok(None) => BuckdProcessInfoDiagnostic::MissingBuckdInfo(daemon_dir),
            Err(e) => BuckdProcessInfoDiagnostic::LoadError {
                daemon_dir,
                error: e,
            },
        }
    }

    fn process_exists(&self) -> bool {
        match self {
            BuckdProcessInfoDiagnostic::ProcessInfo {
                pid_present_on_system,
                ..
            } => *pid_present_on_system == Some(true),
            _ => false,
        }
    }

    fn pid_present_for_display(&self) -> &'static str {
        match self {
            BuckdProcessInfoDiagnostic::ProcessInfo {
                pid_present_on_system,
                ..
            } => match pid_present_on_system {
                Some(true) => "yes",
                Some(false) => "no",
                None => "unknown",
            },
            _ => "unknown",
        }
    }
}

// N.B. that if the daemon has already exited and the pid has been reused, this
// may give incorrect results.
/// Whether the namespace daemon recorded as `pid` is gone or going. Its connection breaks a
/// moment before its process is gone, and the process releases the namespace's lifetime lock as
/// it goes, so a process still present is given the moment a stopping one needs. A failure to
/// probe counts as "not gone": the caller reports the error it had, not the probe's.
async fn namespace_daemon_gone(paths: &InvocationPaths, pid: i64) -> bool {
    if pid_present_on_system(pid) == Some(false) {
        return true;
    }
    let Some(key) = paths.unidaemon_key() else {
        return false;
    };
    match UnidaemonLifetimeLock::wait_until_free(paths, &key, LIFETIME_LOCK_RELEASE_GRACE).await {
        Ok(gone) => gone,
        Err(error) => {
            tracing::debug!("Could not tell whether the namespace daemon is gone: {error:#}");
            false
        }
    }
}

/// Whether `status` is an answer the daemon sent, as opposed to one tonic made on this side for a
/// connection that failed or broke. tonic builds a received status from the response headers with
/// no error source, and attaches the underlying error as the source of every status it derives
/// from a local failure.
fn answered_by_daemon(status: &tonic::Status) -> bool {
    std::error::Error::source(status).is_none()
}

fn pid_present_on_system(pid: i64) -> Option<bool> {
    Pid::from_i64(pid)
        .ok()
        .and_then(|pid| process_exists(pid).ok())
}

impl Display for BuckdProcessInfoDiagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BuckdProcessInfoDiagnostic::ProcessInfo {
                daemon_dir, info, ..
            } => write!(
                f,
                "Daemon process info from {}:
    daemon dir: {}
    pid: {}
    endpoint: {}
    version: {}
    pid present on system: {}",
                daemon_dir.buckd_info(),
                daemon_dir.path,
                info.pid,
                info.endpoint,
                info.version,
                self.pid_present_for_display(),
            ),
            BuckdProcessInfoDiagnostic::MissingBuckdInfo(daemon_dir) => write!(
                f,
                "Daemon process info from {}:
    daemon dir: {}
    status: <missing>",
                daemon_dir.buckd_info(),
                daemon_dir.path,
            ),
            BuckdProcessInfoDiagnostic::LoadError { daemon_dir, error } => write!(
                f,
                "Daemon process info from {}:
    daemon dir: {}
    status: unavailable: {error:#}",
                daemon_dir.buckd_info(),
                daemon_dir.path,
            ),
            BuckdProcessInfoDiagnostic::DaemonDirUnavailable(error) => {
                write!(f, "Daemon process info unavailable: {error:#}")
            }
        }
    }
}

fn is_nested_invocation(
    buck2_daemon_uuid: Option<&String>,
    daemon: &buck2_cli_proto::DaemonConstraints,
) -> bool {
    buck2_daemon_uuid == Some(&daemon.daemon_id)
}

/// [`is_nested_invocation`] for a daemon this client cannot ask: whether `record` leads to the
/// daemon whose action or test started this client. A record without an id, written by a daemon
/// that predates the field, never does.
fn is_record_of_parent_daemon(buck2_daemon_uuid: Option<&str>, record: &DaemonProcessInfo) -> bool {
    !record.daemon_id.is_empty() && buck2_daemon_uuid == Some(record.daemon_id.as_str())
}

#[cfg(test)]
mod tests {
    use buck2_error::Tier;
    use buck2_error::internal_error;
    use buck2_settings::BuckSettings;

    use super::*;

    fn constraints(trace_io_enabled: bool) -> buck2_cli_proto::DaemonConstraints {
        buck2_cli_proto::DaemonConstraints {
            version: "version".to_owned(),
            user_version: Some("test".to_owned()),
            daemon_id: "foo".to_owned(),
            extra: Some(buck2_cli_proto::ExtraDaemonConstraints {
                trace_io_enabled,
                materializer_state_identity: None,
            }),
            daemon_startup_config: Some(
                serde_json::to_string(&DaemonStartupConfig::testing_empty()).unwrap(),
            ),
        }
    }

    fn request(desired_trace_io_state: DesiredTraceIoState) -> DaemonConstraintsRequest {
        DaemonConstraintsRequest {
            version: "version".to_owned(),
            user_version: Some("test".to_owned()),
            desired_trace_io_state,
            reject_daemon: None,
            reject_materializer_state: None,
            daemon_startup_config: DaemonStartupConfig::testing_empty(),
        }
    }

    fn request_with_settings(settings: &str) -> DaemonConstraintsRequest {
        let mut req = request(DesiredTraceIoState::Existing);
        let mut startup = serde_json::to_value(&req.daemon_startup_config).unwrap();
        let settings: BuckSettings = serde_json::from_str(settings).unwrap();
        startup["buck_settings"] = serde_json::to_value(settings.daemon).unwrap();
        req.daemon_startup_config = serde_json::from_value(startup).unwrap();
        req
    }

    /// The client's own kill of a slow launcher and a launcher killed by somebody else must land
    /// under different category keys.
    #[cfg(unix)]
    #[test]
    fn test_launcher_kill_category_keys() {
        use std::os::unix::process::ExitStatusExt;

        let killed_by_client: buck2_error::Error = BuckdConnectError::BuckDaemonLaunchTimeout {
            timeout: Duration::from_secs(10),
            configured: Duration::from_secs(30),
            elapsed: Duration::from_millis(10_020),
            stdout: String::new(),
            stderr: String::new(),
        }
        .into();
        assert!(killed_by_client.has_tag(ErrorTag::DaemonLaunchTimeout));
        assert_eq!(killed_by_client.category_key(), "DAEMON_LAUNCH_TIMEOUT");
        let message = format!("{:#}", killed_by_client);
        assert!(message.contains("did not complete within 10s"), "{message}");
        assert!(message.contains("launch timeout 30s"), "{message}");
        // 10.02 s against a 10 s budget is not worth repeating.
        assert!(!message.contains("waited"), "{message}");
        assert_eq!(
            launch_wait_note(Duration::from_secs(10), Duration::from_millis(13_400)),
            " (waited 13s)"
        );
        assert_eq!(
            launch_wait_note(Duration::from_secs(10), Duration::from_millis(10_900)),
            ""
        );

        let sigkill = std::process::ExitStatus::from_raw(libc::SIGKILL);
        assert!(maybe_killed_by_sigkill(sigkill));
        assert!(!maybe_killed_by_sigkill(
            std::process::ExitStatus::from_raw(libc::SIGTERM)
        ));
        assert!(!maybe_killed_by_sigkill(
            std::process::ExitStatus::from_raw(0)
        ));
        let killed_by_someone_else: buck2_error::Error =
            BuckdConnectError::BuckDaemonStartupFailed {
                stdout: String::new(),
                stderr: String::new(),
                exit_status_error: buck2_error::Error::from(sigkill),
            }
            .into();
        assert_eq!(
            killed_by_someone_else.category_key(),
            "DAEMON_STARTUP_FAILED:SIGKILL"
        );
    }

    #[test]
    fn test_is_record_of_parent_daemon() {
        let record = |daemon_id: &str| DaemonProcessInfo {
            daemon_id: daemon_id.to_owned(),
            ..Default::default()
        };
        assert!(
            is_record_of_parent_daemon(Some("foo"), &record("foo")),
            "the daemon that exported its id to this client wrote the record"
        );
        assert!(
            !is_record_of_parent_daemon(Some("foo"), &record("bar")),
            "the record is of another daemon than the one this client runs under"
        );
        assert!(
            !is_record_of_parent_daemon(Some("foo"), &record("")),
            "a record without an id is of a daemon that predates it"
        );
        assert!(
            !is_record_of_parent_daemon(Some(""), &record("")),
            "an empty id in the environment names no daemon"
        );
        assert!(
            !is_record_of_parent_daemon(None, &record("foo")),
            "without an id in the environment this client runs under no daemon"
        );
    }

    #[test]
    fn test_unreachable_from_nested_client_is_a_user_error() {
        let error: buck2_error::Error = BuckdConnectError::UnreachableFromNestedClient {
            pid: 123,
            reason: DaemonWasStartedReason::CouldNotConnectToDaemon,
        }
        .into();
        assert_eq!(
            error.category_key(),
            "DAEMON_UNREACHABLE_FROM_NESTED_CLIENT"
        );
        assert_eq!(error.get_tier(), Some(Tier::Input));
        let message = format!("{error:#}");
        assert!(
            message.contains(
                "(pid 123), and it cannot reach that daemon (Could not connect to daemon)"
            ),
            "{message}"
        );
    }

    #[test]
    fn test_launch_timeout_message() {
        for (timeout, configured, expected_note) in [
            (Duration::from_secs(30), Duration::from_secs(30), ""),
            (Duration::from_secs(120), Duration::from_secs(120), ""),
            (Duration::ZERO, Duration::ZERO, ""),
            (
                Duration::from_secs(12),
                Duration::from_secs(30),
                " (launch timeout 30s, clamped to the remaining startup deadline)",
            ),
            (
                Duration::from_millis(29_900),
                Duration::from_secs(30),
                " (launch timeout 30s, clamped to the remaining startup deadline)",
            ),
            (
                Duration::ZERO,
                Duration::from_secs(30),
                " (launch timeout 30s, clamped to the remaining startup deadline)",
            ),
        ] {
            let error: buck2_error::Error = BuckdConnectError::BuckDaemonLaunchTimeout {
                timeout,
                configured,
                elapsed: timeout,
                stdout: String::new(),
                stderr: String::new(),
            }
            .into();
            let message = format!("{error:#}");
            assert!(
                message.starts_with(&format!(
                    "buck2 daemon launcher did not complete within {}s{expected_note}; the host",
                    timeout.as_secs()
                )),
                "{message}"
            );
            assert_eq!(error.category_key(), "DAEMON_LAUNCH_TIMEOUT");
        }
    }

    /// The launcher wait is its own knob: 30 s by default, a raised `BUCKD_STARTUP_TIMEOUT` when
    /// that is larger (it used to bound the launcher), `BUCKD_LAUNCH_TIMEOUT` when set; and it
    /// is clamped to whatever the overall startup deadline has left.
    #[test]
    fn test_launcher_wait() {
        if std::env::var_os("BUCKD_LAUNCH_TIMEOUT").is_none()
            && std::env::var_os("BUCKD_STARTUP_TIMEOUT").is_none()
        {
            assert_eq!(buckd_launch_timeout().unwrap(), Duration::from_secs(30));
            assert_eq!(buckd_connect_timeout().unwrap(), Duration::from_secs(10));
        }
        // Unset: the default, unless `BUCKD_STARTUP_TIMEOUT` was raised above it.
        assert_eq!(
            launch_timeout_from(None, Duration::from_secs(10)),
            Duration::from_secs(30)
        );
        assert_eq!(
            launch_timeout_from(None, Duration::from_secs(0)),
            Duration::from_secs(30)
        );
        assert_eq!(
            launch_timeout_from(None, Duration::from_secs(120)),
            Duration::from_secs(120)
        );
        // Set: taken literally, even below the startup timeout.
        assert_eq!(
            launch_timeout_from(Some(0), Duration::from_secs(120)),
            Duration::ZERO
        );
        assert_eq!(
            launch_timeout_from(Some(45), Duration::from_secs(10)),
            Duration::from_secs(45)
        );
        assert_eq!(
            launcher_wait(Duration::from_secs(30), Duration::from_secs(90)),
            Duration::from_secs(30)
        );
        assert_eq!(
            launcher_wait(Duration::from_secs(30), Duration::from_secs(12)),
            Duration::from_secs(12)
        );
        assert_eq!(
            launcher_wait(Duration::from_secs(0), Duration::from_secs(90)),
            Duration::ZERO
        );
    }

    #[test]
    fn test_constraints_equal_for_same_constraints() {
        let req = request(DesiredTraceIoState::Enabled);
        let daemon = constraints(true);
        assert!(req.satisfied(&daemon).is_ok());
    }

    #[test]
    fn test_buck_settings_mismatch() {
        for settings in [
            r#"{"digest":{"source_algorithm":"SHA1"}}"#,
            r#"{"hydration":{"enable_paging":true}}"#,
            r#"{"log_download":{"log_url":"https://example.com/"}}"#,
            r#"{"package_visibility":{"default_intersection":"enforce"}}"#,
        ] {
            let req = request_with_settings(settings);
            let daemon = constraints(false);

            let reason = req.satisfied(&daemon).unwrap_err();
            assert!(matches!(
                reason,
                ConstraintUnsatisfiedReason::BuckSettings { .. }
            ));
            assert_eq!(
                reason.to_daemon_was_started_reason(),
                DaemonWasStartedReason::ConstraintMismatchStartupConfig,
            );
        }
    }

    #[test]
    fn test_buck_settings_details_survive_error_chain() {
        let req = request_with_settings(
            r#"{"hydration":{"enable_paging":true},"agent_materialization":{"enabled":true}}"#,
        );
        let daemon = constraints(false);

        let reason = req.satisfied(&daemon).unwrap_err();
        let expected = "Buck settings changed (hydration.enable_paging: null -> true)";
        assert_eq!(reason.to_string(), expected);
        let error: buck2_error::Error =
            BuckdConnectError::NestedConstraintMismatch { reason }.into();
        assert!(format!("{error:#}").contains(expected));
    }

    #[test]
    fn test_invocation_sections_reuse_daemon() {
        for settings in [
            r#"{"agent_materialization":{"enabled":true}}"#,
            r#"{"agent_materialization":{"enabled":false}}"#,
            r#"{"agent_interactive":{"enabled":true,"killall_enabled":true,"clean_enabled":true,"new_isolation_dir_enabled":true}}"#,
            r#"{"agent_interactive":{"enabled":false}}"#,
            r#"{"agent_config_change":{"enabled":true}}"#,
        ] {
            let req = request_with_settings(settings);
            let mut daemon = constraints(false);
            assert!(req.satisfied(&daemon).is_ok(), "{settings}");

            daemon.daemon_startup_config = Some(req.daemon_startup_config.serialize().unwrap());
            let req = request(DesiredTraceIoState::Existing);
            assert!(req.satisfied(&daemon).is_ok(), "{settings}");
        }
    }

    #[test]
    fn test_missing_or_invalid_startup_config() {
        let req = request(DesiredTraceIoState::Existing);
        for config in [None, Some("{}"), Some("invalid json")] {
            let mut daemon = constraints(false);
            daemon.daemon_startup_config = config.map(str::to_owned);
            assert!(matches!(
                req.satisfied(&daemon),
                Err(ConstraintUnsatisfiedReason::StartupConfig)
            ));
        }
    }

    #[test]
    fn test_constraints_equal_for_trace_io_existing() {
        let req = request(DesiredTraceIoState::Existing);
        let daemon = constraints(true);
        assert!(req.satisfied(&daemon).is_ok());
    }

    #[test]
    fn test_constraints_unequal_for_trace_io() {
        let req = request(DesiredTraceIoState::Disabled);
        let daemon = constraints(true);
        assert!(req.satisfied(&daemon).is_err());
    }

    #[test]
    fn test_trace_io_is_enabled() {
        let c = request(DesiredTraceIoState::Enabled);
        assert!(c.is_trace_io_requested());

        let c = request(DesiredTraceIoState::Disabled);
        assert!(!c.is_trace_io_requested());
    }

    #[test]
    fn test_reject_daemon() {
        let mut req = DaemonConstraintsRequest {
            version: "foo".to_owned(),
            user_version: None,
            desired_trace_io_state: DesiredTraceIoState::Existing,
            reject_daemon: None,
            reject_materializer_state: None,
            daemon_startup_config: DaemonStartupConfig::testing_empty(),
        };

        let daemon = buck2_cli_proto::DaemonConstraints {
            version: "foo".to_owned(),
            user_version: None,
            daemon_id: "ddd".to_owned(),
            extra: None,
            daemon_startup_config: Some(
                serde_json::to_string(&DaemonStartupConfig::testing_empty()).unwrap(),
            ),
        };

        assert!(req.satisfied(&daemon).is_ok());
        req.reject_daemon = Some("zzz".to_owned());
        assert!(req.satisfied(&daemon).is_ok());
        req.reject_daemon = Some("ddd".to_owned());
        assert!(req.satisfied(&daemon).is_err());
    }

    #[test]
    fn test_reject_materializer_state() {
        let mut req = DaemonConstraintsRequest {
            version: "foo".to_owned(),
            user_version: None,
            desired_trace_io_state: DesiredTraceIoState::Existing,
            reject_daemon: None,
            reject_materializer_state: None,
            daemon_startup_config: DaemonStartupConfig::testing_empty(),
        };

        let daemon = buck2_cli_proto::DaemonConstraints {
            version: "foo".to_owned(),
            user_version: None,
            daemon_id: "ddd".to_owned(),
            extra: Some(buck2_cli_proto::ExtraDaemonConstraints {
                trace_io_enabled: false,
                materializer_state_identity: Some("mmm".to_owned()),
            }),
            daemon_startup_config: Some(
                serde_json::to_string(&DaemonStartupConfig::testing_empty()).unwrap(),
            ),
        };

        assert!(req.satisfied(&daemon).is_ok());
        req.reject_materializer_state = Some("zzz".to_owned());
        assert!(req.satisfied(&daemon).is_ok());
        req.reject_materializer_state = Some("mmm".to_owned());
        assert!(req.satisfied(&daemon).is_err());
    }

    #[test]
    fn test_daemon_buster() {
        let mut req = DaemonConstraintsRequest {
            version: "foo".to_owned(),
            user_version: None,
            desired_trace_io_state: DesiredTraceIoState::Existing,
            reject_daemon: None,
            reject_materializer_state: None,
            daemon_startup_config: DaemonStartupConfig::testing_empty(),
        };

        let daemon = buck2_cli_proto::DaemonConstraints {
            version: "foo".to_owned(),
            user_version: None,
            daemon_id: "ddd".to_owned(),
            extra: Some(buck2_cli_proto::ExtraDaemonConstraints {
                trace_io_enabled: false,
                materializer_state_identity: Some("mmm".to_owned()),
            }),
            daemon_startup_config: Some(
                serde_json::to_string(&DaemonStartupConfig::testing_empty()).unwrap(),
            ),
        };

        assert!(req.satisfied(&daemon).is_ok());
        req.daemon_startup_config.startup_options.daemon_buster = Some("1".to_owned());
        assert!(matches!(
            req.satisfied(&daemon),
            Err(ConstraintUnsatisfiedReason::StartupConfig)
        ));
    }

    #[cfg(not(windows))]
    #[test]
    fn test_format_daemon_process_info_active() {
        let pid = i64::from(std::process::id());
        let process_info = DaemonProcessInfo {
            pid,
            endpoint: "tcp:44805".to_owned(),
            version: "92ca877522e06be7580a7ea2d622a3c06712322a".to_owned(),
            auth_token: "redacted".to_owned(),
            pid_start_time: 0,
            daemon_id: String::new(),
        };
        let daemon_dir = DaemonDir {
            path: AbsNormPathBuf::new("/tmp/buckd".into()).expect("daemon dir should be valid"),
        };
        let wrapper = BuckdProcessInfoDiagnostic::ProcessInfo {
            daemon_dir,
            info: process_info,
            pid_present_on_system: Some(true),
        };

        assert_eq!(
            wrapper.to_string(),
            format!(
                "Daemon process info from /tmp/buckd/buckd.info:\n    daemon dir: /tmp/buckd\n    pid: {pid}\n    endpoint: tcp:44805\n    version: 92ca877522e06be7580a7ea2d622a3c06712322a\n    pid present on system: yes"
            )
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn test_format_daemon_process_info_missing_pid() {
        let process_info = DaemonProcessInfo {
            pid: 999_999_999,
            endpoint: "tcp:44805".to_owned(),
            version: "92ca877522e06be7580a7ea2d622a3c06712322a".to_owned(),
            auth_token: "redacted".to_owned(),
            pid_start_time: 0,
            daemon_id: String::new(),
        };
        let daemon_dir = DaemonDir {
            path: AbsNormPathBuf::new("/tmp/buckd".into()).expect("daemon dir should be valid"),
        };
        let wrapper = BuckdProcessInfoDiagnostic::ProcessInfo {
            daemon_dir,
            info: process_info,
            pid_present_on_system: Some(false),
        };

        assert_eq!(
            wrapper.to_string(),
            "Daemon process info from /tmp/buckd/buckd.info:\n    daemon dir: /tmp/buckd\n    pid: 999999999\n    endpoint: tcp:44805\n    version: 92ca877522e06be7580a7ea2d622a3c06712322a\n    pid present on system: no"
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn test_format_daemon_process_info_missing_buckd_info() {
        let daemon_dir = DaemonDir {
            path: AbsNormPathBuf::new("/tmp/buckd".into()).expect("daemon dir should be valid"),
        };

        assert_eq!(
            BuckdProcessInfoDiagnostic::MissingBuckdInfo(daemon_dir).to_string(),
            "Daemon process info from /tmp/buckd/buckd.info:\n    daemon dir: /tmp/buckd\n    status: <missing>"
        );
    }

    #[test]
    fn test_format_daemon_process_info_daemon_dir_unavailable() {
        assert_eq!(
            BuckdProcessInfoDiagnostic::DaemonDirUnavailable(internal_error!("no daemon dir"))
                .to_string(),
            "Daemon process info unavailable: no daemon dir (internal error)"
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn test_format_daemon_process_info_load_error() {
        let daemon_dir = DaemonDir {
            path: AbsNormPathBuf::new("/tmp/buckd".into()).expect("daemon dir should be valid"),
        };

        assert_eq!(
            BuckdProcessInfoDiagnostic::LoadError {
                daemon_dir,
                error: internal_error!("failed to load buckd.info"),
            }
            .to_string(),
            "Daemon process info from /tmp/buckd/buckd.info:\n    daemon dir: /tmp/buckd\n    status: unavailable: failed to load buckd.info (internal error)"
        );
    }

    /// A daemon that fails to start can be gone before the client's first attempt to connect.
    /// Waiting out the startup deadline for it only delays reporting its error.
    #[tokio::test]
    async fn test_does_not_wait_for_a_daemon_that_failed_to_start() {
        let tmp = tempfile::tempdir().unwrap();
        let daemon_dir = DaemonDir {
            path: AbsNormPathBuf::new(tmp.path().to_owned()).unwrap(),
        };
        std::fs::write(daemon_dir.buckd_error_log(), "{}").unwrap();

        let deadline = StartupDeadline::duration_from_now(Duration::from_secs(3600)).unwrap();
        let connected = tokio::time::timeout(
            Duration::from_secs(60),
            connect_to_started_daemon(&daemon_dir, &deadline),
        )
        .await
        .expect("Waited for a daemon that reported that it failed to start");
        assert!(connected.is_err());
    }

    #[test]
    fn test_record_without_daemon_id_loads() {
        let older: DaemonProcessInfo = serde_json::from_str(
            r#"{"pid":1,"endpoint":"tcp:1","version":"v","auth_token":"t","pid_start_time":2}"#,
        )
        .expect("a record written before the daemon id was recorded should load");
        assert_eq!(older.daemon_id, "");
    }

    #[tokio::test]
    async fn test_remove_in_process_daemon_info_removes_pid() {
        let tmp = tempfile::tempdir().unwrap();
        let daemon_dir = DaemonDir {
            path: AbsNormPathBuf::new(tmp.path().to_owned()).unwrap(),
        };
        let current_pid = i64::from(std::process::id());
        let info = DaemonProcessInfo {
            pid: current_pid,
            endpoint: "tcp:127.0.0.1:0".to_owned(),
            version: "test".to_owned(),
            auth_token: String::new(),
            pid_start_time: 0,
            daemon_id: String::new(),
        };
        std::fs::write(
            daemon_dir.buckd_info(),
            serde_json::to_string(&info).unwrap(),
        )
        .unwrap();
        std::fs::write(daemon_dir.buckd_pid(), current_pid.to_string()).unwrap();

        remove_in_process_daemon_info(&daemon_dir);
        assert!(!daemon_dir.buckd_info().exists());
        assert!(!daemon_dir.buckd_pid().exists());
        assert_eq!(buckd_pid_may_be_running(&daemon_dir).await, None);

        // Files belonging to another pid are left untouched.
        let other_pid = current_pid + 1;
        let other_info = DaemonProcessInfo {
            pid: other_pid,
            ..info
        };
        std::fs::write(
            daemon_dir.buckd_info(),
            serde_json::to_string(&other_info).unwrap(),
        )
        .unwrap();
        std::fs::write(daemon_dir.buckd_pid(), other_pid.to_string()).unwrap();

        remove_in_process_daemon_info(&daemon_dir);
        assert!(daemon_dir.buckd_info().exists());
        assert!(daemon_dir.buckd_pid().exists());
    }

    fn test_invocation_paths(
        project_root: &std::path::Path,
        routing: buck2_common::daemon_routing::DaemonRouting,
    ) -> InvocationPaths {
        let root = buck2_core::fs::project::ProjectRoot::new_unchecked(
            AbsNormPathBuf::new(project_root.to_owned()).unwrap(),
        );
        InvocationPaths::new(
            buck2_common::invocation_roots::InvocationRoots {
                project_root: root,
                cwd: buck2_core::fs::project_rel_path::ProjectRelativePath::empty().to_buf(),
            },
            buck2_fs::paths::file_name::FileNameBuf::try_from("v2".to_owned()).unwrap(),
            Some(routing),
        )
    }

    #[tokio::test]
    async fn test_vacant_unshared_only_declines_shared_routing() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = test_invocation_paths(
            tmp.path(),
            buck2_common::daemon_routing::DaemonRouting::Shared,
        );
        let daemon_dir = DaemonDir {
            path: AbsNormPathBuf::new(tmp.path().join("daemon")).unwrap(),
        };
        let err = ensure_vacant_unshared_slot(&paths, &daemon_dir)
            .await
            .expect_err("shared routing must be declined");
        assert!(client_declined_to_connect(&err));
        assert!(err.has_tag(ErrorTag::DaemonIsBusy));
        assert!(
            err.to_string().contains("shared daemon routing"),
            "got: {err:#}"
        );
    }

    #[tokio::test]
    async fn test_vacant_unshared_only_declines_active_or_inconsistent_daemon() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = test_invocation_paths(
            tmp.path(),
            buck2_common::daemon_routing::DaemonRouting::Unshared,
        );
        let daemon_dir = DaemonDir {
            path: AbsNormPathBuf::new(tmp.path().join("daemon")).unwrap(),
        };
        std::fs::create_dir_all(&daemon_dir.path).unwrap();

        // Active process occupying the slot must be declined untouched.
        let pid = i64::from(std::process::id());
        let info = DaemonProcessInfo {
            pid,
            endpoint: "tcp:44805".to_owned(),
            version: "v".to_owned(),
            auth_token: "t".to_owned(),
            pid_start_time: 0,
            daemon_id: "d".to_owned(),
        };
        std::fs::write(daemon_dir.buckd_info(), serde_json::to_vec(&info).unwrap()).unwrap();
        std::fs::write(daemon_dir.buckd_pid(), format!("{pid}\n")).unwrap();
        let err = ensure_vacant_unshared_slot(&paths, &daemon_dir)
            .await
            .expect_err("active daemon must be declined");
        assert!(client_declined_to_connect(&err));
        assert!(err.has_tag(ErrorTag::DaemonIsBusy));
        assert!(
            daemon_dir.buckd_info().exists(),
            "existing buckd.info must remain untouched"
        );

        // Corrupt/unparseable metadata must fail closed while preserving the probe error context
        // instead of misreporting it as a busy/occupied slot.
        std::fs::write(daemon_dir.buckd_info(), "not-json").unwrap();
        let err = ensure_vacant_unshared_slot(&paths, &daemon_dir)
            .await
            .expect_err("corrupt daemon dir must propagate probe error");
        assert!(!client_declined_to_connect(&err));
        assert!(
            format!("{err:#}").contains("restore consistent buckd.info and buckd.pid"),
            "probe error must preserve actionable context: {err:#}"
        );
    }

    #[tokio::test]
    async fn test_vacant_unshared_probe_error_not_replaced_by_stale_daemon_error_log() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = test_invocation_paths(
            tmp.path(),
            buck2_common::daemon_routing::DaemonRouting::Unshared,
        );
        let daemon_dir = paths.daemon_dir().unwrap();
        std::fs::create_dir_all(&daemon_dir.path).unwrap();

        // Corrupt buckd.info alongside a stale prior daemon structured error log.
        std::fs::write(daemon_dir.buckd_info(), "not-json").unwrap();
        let stale_report = buck2_data::ErrorReport {
            message: "stale prior daemon error".to_owned(),
            ..Default::default()
        };
        std::fs::write(
            daemon_dir.buckd_error_log(),
            serde_json::to_vec(&stale_report).unwrap(),
        )
        .unwrap();

        let opts = BuckdConnectDaemonOptions {
            constraints: request(DesiredTraceIoState::Existing),
            daemon_startup_mode: DaemonStartupMode::Standard,
            replacement_policy: DaemonReplacementPolicy::Allow,
            new_isolation_dir_advice: AgentAdvice::not_applicable(
                buck2_agent_interactive::Advice::NewIsolationDir,
            ),
            trace_id: TraceId::new(),
            vacant_unshared_only: true,
            #[cfg(all(fbcode_build, target_os = "linux"))]
            allow_daemon_start_unsandboxed_via_wrapper: false,
        };
        let mut events_ctx = EventsCtx::new(None, vec![]);
        let err = match BootstrapBuckdClient::connect(
            &paths,
            BuckdConnectOptions::Options(opts),
            &mut events_ctx,
        )
        .await
        {
            Ok(_) => panic!("corrupt daemon dir must fail pre-launch probe"),
            Err(err) => err,
        };
        let rendered = format!("{err:#}");
        #[cfg(windows)]
        {
            assert!(
                err.has_tag(ErrorTag::Input) && rendered.contains("not supported on Windows"),
                "Windows must reject vacant_unshared_only with Input error, got: {rendered}"
            );
        }
        #[cfg(not(windows))]
        {
            assert!(
                rendered.contains("restore consistent buckd.info and buckd.pid"),
                "expected pre-launch probe error to be preserved, got: {rendered}"
            );
        }
        assert!(
            !rendered.contains("stale prior daemon error"),
            "stale buckd.error.log must not replace pre-launch error, got: {rendered}"
        );
    }

    #[tokio::test]
    async fn test_vacant_unshared_only_declines_contended_lifecycle_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = test_invocation_paths(
            tmp.path(),
            buck2_common::daemon_routing::DaemonRouting::Unshared,
        );
        let daemon_dir = paths.daemon_dir().unwrap();
        let held = BuckdLifecycleLock::lock_with_timeout(
            daemon_dir.clone(),
            StartupDeadline::duration_from_now(Duration::from_secs(5)).unwrap(),
        )
        .await
        .unwrap();

        let err = match acquire_vacant_unshared_lifecycle(&paths, &daemon_dir).await {
            Ok(_) => panic!("contended lifecycle lock must decline immediately"),
            Err(err) => err,
        };
        assert!(client_declined_to_connect(&err));
        assert!(err.has_tag(ErrorTag::DaemonIsBusy));

        drop(held);
        let acquired = acquire_vacant_unshared_lifecycle(&paths, &daemon_dir)
            .await
            .expect("released empty slot should acquire lifecycle lock");
        drop(acquired);
    }

    #[tokio::test]
    async fn test_vacant_unshared_only_allows_empty_or_dead_slot() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = test_invocation_paths(
            tmp.path(),
            buck2_common::daemon_routing::DaemonRouting::Unshared,
        );
        let daemon_dir = DaemonDir {
            path: AbsNormPathBuf::new(tmp.path().join("daemon")).unwrap(),
        };
        std::fs::create_dir_all(&daemon_dir.path).unwrap();

        ensure_vacant_unshared_slot(&paths, &daemon_dir)
            .await
            .expect("empty unshared daemon dir must be accepted");

        // Consistent record pointing to a non-existent PID is treated as vacant.
        let dead_pid = 999_999_999_i64;
        let info = DaemonProcessInfo {
            pid: dead_pid,
            endpoint: "tcp:44805".to_owned(),
            version: "v".to_owned(),
            auth_token: "t".to_owned(),
            pid_start_time: 0,
            daemon_id: "d".to_owned(),
        };
        std::fs::write(daemon_dir.buckd_info(), serde_json::to_vec(&info).unwrap()).unwrap();
        std::fs::write(daemon_dir.buckd_pid(), format!("{dead_pid}\n")).unwrap();
        ensure_vacant_unshared_slot(&paths, &daemon_dir)
            .await
            .expect("consistent dead-pid daemon dir must be accepted");

        // Holding the tenant disk lock must cause vacant-slot check to decline with DaemonIsBusy.
        let _held = buck2_common::invocation_paths::TenantDiskForCleanup::take(
            &paths.tenant_paths(),
            Duration::from_secs(1),
        )
        .await
        .expect("acquire tenant disk lock");
        let err = ensure_vacant_unshared_slot(&paths, &daemon_dir)
            .await
            .expect_err("held tenant disk lock must be declined");
        assert!(err.has_tag(buck2_error::ErrorTag::DaemonIsBusy));
        assert!(client_declined_to_connect(&err));
    }

    #[tokio::test]
    async fn test_vacant_unshared_declines_pending_launch_and_allows_exited_launcher() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = test_invocation_paths(
            tmp.path(),
            buck2_common::daemon_routing::DaemonRouting::Unshared,
        );
        let daemon_dir = paths.daemon_dir().unwrap();
        std::fs::create_dir_all(&daemon_dir.path).unwrap();

        // 1. Live launcher recorded before first daemon marker must decline.
        let mut live_launcher =
            buck2_util::process::background_command(if cfg!(windows) { "cmd" } else { "sleep" })
                .args(if cfg!(windows) {
                    &["/C", "ping -n 30 127.0.0.1 >nul"][..]
                } else {
                    &["30"][..]
                })
                .spawn()
                .unwrap();
        let launcher_pid = live_launcher.id();
        let launcher_start_time = Pid::from_u32(launcher_pid)
            .ok()
            .and_then(|p| process_start_time(Some(p)));
        write_buckd_launch_record(
            &daemon_dir,
            &BuckdLaunchRecord {
                daemon_id: "daemon-live-launcher".to_owned(),
                launcher_pid: Some(launcher_pid),
                launcher_start_time,
                daemon_pid: None,
                daemon_start_time: None,
            },
        )
        .unwrap();
        let err = acquire_vacant_unshared_lifecycle(&paths, &daemon_dir)
            .await
            .err()
            .expect("live pending launcher must decline");
        assert!(err.has_tag(ErrorTag::DaemonIsBusy));
        assert!(client_declined_to_connect(&err));

        // 2. Once the launcher exits without publishing any daemon files, slot is vacant again.
        drop(live_launcher.kill());
        drop(live_launcher.wait());
        let acquired = acquire_vacant_unshared_lifecycle(&paths, &daemon_dir)
            .await
            .expect("exited launcher with no daemon markers should be vacant");
        drop(acquired);
    }

    #[tokio::test]
    async fn test_launch_token_fences_superseded_launcher_and_clean_preserves_startup_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let daemon_dir = DaemonDir {
            path: AbsNormPathBuf::new(tmp.path().join("daemon")).unwrap(),
        };
        std::fs::create_dir_all(&daemon_dir.path).unwrap();

        let lifecycle = BuckdLifecycleLock::lock_with_timeout(
            daemon_dir.clone(),
            StartupDeadline::duration_from_now(Duration::from_secs(5)).unwrap(),
        )
        .await
        .unwrap();
        let startup_lock = BuckdStartupLock::try_lock(daemon_dir.clone())
            .await
            .unwrap()
            .expect("uncontended startup lock");
        write_buckd_launch_record(
            &daemon_dir,
            &BuckdLaunchRecord {
                daemon_id: "daemon-A".to_owned(),
                launcher_pid: Some(std::process::id()),
                launcher_start_time: process_start_time(Pid::from_u32(std::process::id()).ok()),
                daemon_pid: None,
                daemon_start_time: None,
            },
        )
        .unwrap();
        assert!(
            crate::daemon::client::verify_launch_token(&daemon_dir, "daemon-A").unwrap(),
            "committed matching launch token must verify"
        );
        assert!(
            !crate::daemon::client::verify_launch_token(&daemon_dir, "daemon-B").unwrap(),
            "superseded launch token must be rejected"
        );

        // Cleaning the daemon dir must remove `buckd.launch`, preserve `buckd.lifecycle` inside
        // `daemon_dir` (with `prev/` created by `PrevDirCleanup::Backup`), and preserve the
        // reserved `BuckdStartupLock` file outside `daemon_dir`.
        lifecycle
            .clean_daemon_dir_with_startup_lock(PrevDirCleanup::Backup, &startup_lock)
            .await
            .unwrap();
        assert!(
            !daemon_dir.buckd_launch().exists(),
            "clean_daemon_dir must clear stale buckd.launch"
        );
        let lock_path = BuckdStartupLock::lock_path(&daemon_dir).unwrap();
        assert!(
            lock_path.exists(),
            "clean_daemon_dir must preserve reserved BuckdStartupLock outside daemon_dir"
        );
        assert!(
            !lock_path.starts_with(daemon_dir.path.as_path()),
            "startup lock must live outside daemon_dir so clean leaves only buckd.lifecycle"
        );
        assert!(
            !crate::daemon::client::verify_launch_token(&daemon_dir, "daemon-A").unwrap(),
            "cleaned launch record must fence out stale launcher"
        );
        drop(startup_lock);
        drop(lifecycle);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_startup_lock_disjoint_from_isolation_dir_nested_checkouts_and_name_max() {
        let tmp = tempfile::tempdir().unwrap();
        // Order 1: an existing legal isolation dir literally named `.v2.buckd.startup.lock` must
        // never collide with `v2`'s startup lock.
        let project_root = tmp.path().join("outer");
        let v2_dir = DaemonDir {
            path: AbsNormPathBuf::new(project_root.join("v2")).unwrap(),
        };
        let colliding_iso = project_root.join(".v2.buckd.startup.lock");
        std::fs::create_dir_all(&colliding_iso).unwrap();
        std::fs::create_dir_all(&v2_dir.path).unwrap();
        let lock1 = BuckdStartupLock::lock_blocking(&v2_dir).unwrap();
        let lock1_path = BuckdStartupLock::lock_path(&v2_dir).unwrap();
        assert!(
            !lock1_path.starts_with(&project_root),
            "startup lock must live outside the project daemon tree: {}",
            lock1_path.display()
        );
        drop(lock1);

        // Order 2: creating a legal isolation dir named `.v2.buckd.startup.lock` after locking a
        // fresh `v2` slot must also succeed with zero collision.
        let project_root_2 = tmp.path().join("outer2");
        let v2_dir_2 = DaemonDir {
            path: AbsNormPathBuf::new(project_root_2.join("v2")).unwrap(),
        };
        std::fs::create_dir_all(&v2_dir_2.path).unwrap();
        let lock2 = BuckdStartupLock::lock_blocking(&v2_dir_2).unwrap();
        std::fs::create_dir_all(project_root_2.join(".v2.buckd.startup.lock")).unwrap();
        drop(lock2);

        // Nested checkout: cleaning `outer/v2` must leave both `outer/v2` and `outer/inner/v2`
        // startup locks completely untouched.
        let nested_dir = DaemonDir {
            path: AbsNormPathBuf::new(project_root.join("inner").join("v2")).unwrap(),
        };
        std::fs::create_dir_all(&nested_dir.path).unwrap();
        let nested_lock = BuckdStartupLock::lock_blocking(&nested_dir).unwrap();
        let nested_lock_path = BuckdStartupLock::lock_path(&nested_dir).unwrap();
        assert_ne!(lock1_path, nested_lock_path);
        let lc = BuckdLifecycleLock::try_lock(v2_dir.clone())
            .await
            .unwrap()
            .unwrap();
        lc.clean_daemon_dir(
            PrevDirCleanup::Remove,
            StartupDeadline::duration_from_now(Duration::from_secs(5)).unwrap(),
        )
        .await
        .unwrap();
        assert!(lock1_path.exists());
        assert!(nested_lock_path.exists());
        drop(lc);
        drop(nested_lock);

        // Basename near NAME_MAX (250 bytes) must map to a fixed 69-byte `<blake3>.lock` name.
        let long_name = "a".repeat(250);
        let long_dir = DaemonDir {
            path: AbsNormPathBuf::new(tmp.path().join(&long_name)).unwrap(),
        };
        std::fs::create_dir_all(&long_dir.path).unwrap();
        let long_lock = BuckdStartupLock::lock_blocking(&long_dir).unwrap();
        let long_lock_path = BuckdStartupLock::lock_path(&long_dir).unwrap();
        assert_eq!(
            long_lock_path.file_name().unwrap().len(),
            64 + ".lock".len()
        );
        drop(long_lock);
    }

    #[cfg(unix)]
    #[test]
    fn test_startup_lock_non_truncating_and_rejects_symlink_or_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let daemon_dir = DaemonDir {
            path: AbsNormPathBuf::new(tmp.path().join("slot_non_trunc")).unwrap(),
        };
        std::fs::create_dir_all(&daemon_dir.path).unwrap();
        let lock_path = BuckdStartupLock::lock_path(&daemon_dir).unwrap();
        if let Some(parent) = lock_path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        // Pre-seed marker bytes and verify opening the lock never truncates them.
        std::fs::write(&lock_path, b"keep-me").unwrap();
        let lock = BuckdStartupLock::lock_blocking(&daemon_dir).unwrap();
        assert_eq!(std::fs::read(&lock_path).unwrap(), b"keep-me");
        drop(lock);
        let _unused = std::fs::remove_file(&lock_path);

        // Symlink at lock path must be rejected via O_NOFOLLOW.
        let target = tmp.path().join("symlink_target");
        std::fs::write(&target, b"untouched").unwrap();
        std::os::unix::fs::symlink(&target, &lock_path).unwrap();
        assert!(
            BuckdStartupLock::try_lock_blocking(&daemon_dir).is_err(),
            "symlink at startup lock path must be rejected"
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"untouched");
        let _unused = std::fs::remove_file(&lock_path);

        // Directory at lock path must be rejected (regular files only).
        std::fs::create_dir(&lock_path).unwrap();
        assert!(
            BuckdStartupLock::try_lock_blocking(&daemon_dir).is_err(),
            "directory at startup lock path must be rejected"
        );
        let _unused = std::fs::remove_dir(&lock_path);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_wait_and_fence_propagates_launch_record_unlink_error() {
        let tmp = tempfile::tempdir().unwrap();
        let daemon_dir = DaemonDir {
            path: AbsNormPathBuf::new(tmp.path().join("slot_unlink_err")).unwrap(),
        };
        std::fs::create_dir_all(&daemon_dir.path).unwrap();
        // Placing a directory at `buckd.launch` causes `std::fs::remove_file` to fail with
        // EISDIR/EPERM (non-NotFound), proving `wait_and_fence_in_flight_startup` fails closed
        // instead of claiming a queued launch token was revoked.
        std::fs::create_dir(daemon_dir.buckd_launch()).unwrap();
        let res = BuckdStartupLock::wait_and_fence_in_flight_startup(
            daemon_dir.clone(),
            StartupDeadline::duration_from_now(Duration::from_secs(5)).unwrap(),
        )
        .await;
        assert!(
            res.is_err(),
            "wait_and_fence_in_flight_startup must fail closed when revoking buckd.launch fails"
        );
        assert!(
            daemon_dir.buckd_launch().exists(),
            "unrevoked entry must still be observed after failed fence"
        );
        let _unused = std::fs::remove_dir(daemon_dir.buckd_launch());
    }

    #[cfg(unix)]
    #[test]
    fn test_unix_startup_lock_fork_helper() {
        let Ok(daemon_dir_str) = std::env::var("BUCK2_TEST_STARTUP_LOCK_DAEMON_DIR") else {
            return;
        };
        let ready_path = std::env::var("BUCK2_TEST_STARTUP_LOCK_READY_PATH").unwrap();
        let release_path = std::env::var("BUCK2_TEST_STARTUP_LOCK_RELEASE_PATH").unwrap();
        let daemon_dir = DaemonDir {
            path: AbsNormPathBuf::new(PathBuf::from(daemon_dir_str)).unwrap(),
        };
        let lock = BuckdStartupLock::lock_blocking(&daemon_dir).unwrap();
        // SAFETY: invoked via `--test-threads=1` as a dedicated helper subprocess before spawning
        // any threads, mirroring `Daemonize::start`'s fork with `BuckdStartupLock` held.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork failed");
        if pid > 0 {
            // Forget `lock` so parent exits cleanly without calling `unlock()`, matching
            // `Daemonize::start`'s parent `_exit(0)` leaving the open-file-description flock held
            // by the forked child.
            std::mem::forget(lock);
            return;
        }
        std::fs::write(&ready_path, format!("{}", std::process::id())).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !std::path::Path::new(&release_path).exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        // Publish `buckd.info` and remove `buckd.launch` FROM INSIDE the forked daemon process
        // right before releasing `BuckdStartupLock`, matching `daemon.rs`'s post-daemonize sequence.
        let published = DaemonProcessInfo {
            pid: i64::from(std::process::id()),
            endpoint: "tcp:44805".to_owned(),
            version: "v".to_owned(),
            auth_token: "t".to_owned(),
            pid_start_time: 0,
            daemon_id: "forked-daemon".to_owned(),
        };
        std::fs::write(
            daemon_dir.buckd_info(),
            serde_json::to_vec(&published).unwrap(),
        )
        .unwrap();
        crate::daemon::client::clear_buckd_launch_record_best_effort(&daemon_dir);
        drop(lock);
        // SAFETY: immediate exit in forked child so libtest does not run twice.
        unsafe { libc::_exit(0) };
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_unix_startup_lock_held_by_launcher_blocks_guarded_and_waits_for_ordinary() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = test_invocation_paths(
            tmp.path(),
            buck2_common::daemon_routing::DaemonRouting::Unshared,
        );
        let daemon_dir = paths.daemon_dir().unwrap();
        std::fs::create_dir_all(&daemon_dir.path).unwrap();

        // Simulate a detached Unix launcher that has already acquired `BuckdStartupLock` and
        // forked (`Daemonize::start`) while its connecting client was killed before `buckd.info`
        // was written.
        let ready_path = tmp.path().join("locked.ready");
        let release_path = tmp.path().join("release.go");
        let exe = std::env::current_exe().unwrap();
        let status = buck2_util::process::background_command(exe)
            .args([
                "--exact",
                "daemon::client::connect::tests::test_unix_startup_lock_fork_helper",
                "--nocapture",
                "--test-threads=1",
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .env(
                "BUCK2_TEST_STARTUP_LOCK_DAEMON_DIR",
                daemon_dir.path.as_os_str(),
            )
            .env("BUCK2_TEST_STARTUP_LOCK_READY_PATH", &ready_path)
            .env("BUCK2_TEST_STARTUP_LOCK_RELEASE_PATH", &release_path)
            .status()
            .unwrap();
        assert!(status.success(), "fork helper exited with {status}");

        let wait_deadline = Instant::now() + Duration::from_secs(5);
        while !ready_path.exists() {
            assert!(
                Instant::now() < wait_deadline,
                "forked lock holder failed to signal readiness"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // 1. Guarded connector must decline immediately even though `buckd.lifecycle` is free and
        // `buckd.info` does not exist yet.
        let err = acquire_vacant_unshared_lifecycle(&paths, &daemon_dir)
            .await
            .err()
            .expect("held BuckdStartupLock across fork must decline guarded connector");
        assert!(err.has_tag(ErrorTag::DaemonIsBusy));
        assert!(client_declined_to_connect(&err));

        // 2. Ordinary connector AND per-slot mutators (`kill_command_impl` used by `--no-buckd`,
        // `buck kill`, and `buck clean`; note `buck killall` enumerates processes without holding
        // per-slot lifecycle locks) must wait on `BuckdStartupLock` until the forked daemon
        // publishes `buckd.info` and releases the lock.
        let daemon_dir_for_kill = daemon_dir.clone();
        let kill_waiter = tokio::spawn(async move {
            let lifecycle = BuckdLifecycleLock::lock_with_timeout(
                daemon_dir_for_kill.clone(),
                StartupDeadline::duration_from_now(Duration::from_secs(5)).unwrap(),
            )
            .await
            .unwrap();
            BuckdStartupLock::wait_and_fence_in_flight_startup(
                lifecycle.daemon_dir().clone(),
                StartupDeadline::duration_from_now(Duration::from_secs(5)).unwrap(),
            )
            .await
            .unwrap();
            let saw_info = BuckdProcessInfo::load_if_exists(lifecycle.daemon_dir())
                .unwrap()
                .map(|p| p.info.daemon_id);
            drop(lifecycle);
            saw_info
        });

        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            !kill_waiter.is_finished(),
            "slot mutator must still be waiting while forked daemon holds BuckdStartupLock"
        );

        // Signal the forked daemon child to publish `buckd.info` and release `BuckdStartupLock`.
        std::fs::write(&release_path, "go\n").unwrap();

        let saw_daemon_id = kill_waiter.await.unwrap();
        assert_eq!(
            saw_daemon_id.as_deref(),
            Some("forked-daemon"),
            "slot mutator must observe buckd.info published by the forked daemon before startup lock release"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_uncommitted_pidless_launch_record_is_rejected_and_does_not_strand_vacant_slot() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = test_invocation_paths(
            tmp.path(),
            buck2_common::daemon_routing::DaemonRouting::Unshared,
        );
        let daemon_dir = paths.daemon_dir().unwrap();
        std::fs::create_dir_all(&daemon_dir.path).unwrap();

        // Write an uncommitted (PID-less) `buckd.launch` record as if an older crash or corrupted
        // write left one behind.
        crate::daemon::client::write_buckd_launch_record(
            &daemon_dir,
            &crate::daemon::client::BuckdLaunchRecord {
                daemon_id: "uncommitted-daemon".to_owned(),
                launcher_pid: None,
                launcher_start_time: None,
                daemon_pid: None,
                daemon_start_time: None,
            },
        )
        .unwrap();

        // `verify_launch_token` must reject uncommitted PID-less records.
        assert!(
            !crate::daemon::client::verify_launch_token(&daemon_dir, "uncommitted-daemon").unwrap(),
            "PID-less launch record must never authorize daemonization"
        );

        // And `shared_daemon_is_inactive` / guarded connect must NOT be permanently stranded by it.
        assert!(
            shared_daemon_is_inactive(&daemon_dir).await.unwrap(),
            "uncommitted PID-less launch record must be reclaimable on a vacant slot"
        );
        let (_lifecycle, _startup_lock) = acquire_vacant_unshared_lifecycle(&paths, &daemon_dir)
            .await
            .expect("vacant slot with uncommitted PID-less launch record must remain claimable");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_kill_command_fences_queued_launcher_before_it_acquires_startup_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let daemon_dir = DaemonDir {
            path: AbsNormPathBuf::new(tmp.path().join("daemon")).unwrap(),
        };
        std::fs::create_dir_all(&daemon_dir.path).unwrap();

        crate::daemon::client::write_buckd_launch_record(
            &daemon_dir,
            &crate::daemon::client::BuckdLaunchRecord {
                daemon_id: "queued-daemon".to_owned(),
                launcher_pid: Some(std::process::id()),
                launcher_start_time: process_start_time(Pid::from_u32(std::process::id()).ok()),
                daemon_pid: None,
                daemon_start_time: None,
            },
        )
        .unwrap();
        assert!(crate::daemon::client::verify_launch_token(&daemon_dir, "queued-daemon").unwrap());

        let lifecycle = BuckdLifecycleLock::lock_with_timeout(
            daemon_dir.clone(),
            StartupDeadline::duration_from_now(Duration::from_secs(5)).unwrap(),
        )
        .await
        .unwrap();
        crate::daemon::client::kill::kill_command_impl(&lifecycle, "competing --no-buckd", true)
            .await
            .unwrap();
        drop(lifecycle);

        assert!(
            !crate::daemon::client::verify_launch_token(&daemon_dir, "queued-daemon").unwrap(),
            "kill_command_impl must fence queued detached launchers before returning"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_overlapping_nested_checkout_subdir_declines_guarded_connect_and_survives_clean() {
        let tmp = tempfile::tempdir().unwrap();
        let outer = tmp.path().join("outer");
        let nested = outer.join("v2").join("sub");
        std::fs::create_dir_all(&nested).unwrap();

        let outer_paths = test_invocation_paths(
            &outer,
            buck2_common::daemon_routing::DaemonRouting::Unshared,
        );
        let nested_paths = test_invocation_paths(
            &nested,
            buck2_common::daemon_routing::DaemonRouting::Unshared,
        );

        let outer_daemon_dir = outer_paths.daemon_dir().unwrap();
        let nested_daemon_dir = nested_paths.daemon_dir().unwrap();
        assert!(
            nested_daemon_dir.path.starts_with(&outer_daemon_dir.path),
            "nested checkout starting with parent isolation name nests under parent daemon_dir"
        );
        std::fs::create_dir_all(&nested_daemon_dir.path).unwrap();
        std::fs::write(nested_daemon_dir.buckd_info(), b"{}").unwrap();

        // 1. Guarded connect on outer must decline rather than touch overlapping nested metadata.
        let err = acquire_vacant_unshared_lifecycle(&outer_paths, &outer_daemon_dir)
            .await
            .err()
            .expect("overlapping nested daemon subdir must decline guarded connect");
        assert!(err.has_tag(ErrorTag::DaemonIsBusy));
        assert!(client_declined_to_connect(&err));

        // 2. Cleaning outer's daemon_dir (`PrevDirCleanup::Backup` and `PrevDirCleanup::Remove`)
        // must preserve the nested checkout's daemon metadata subtree intact.
        let lifecycle = BuckdLifecycleLock::lock_with_timeout(
            outer_daemon_dir.clone(),
            StartupDeadline::duration_from_now(Duration::from_secs(5)).unwrap(),
        )
        .await
        .unwrap();
        let startup = BuckdStartupLock::try_lock(outer_daemon_dir.clone())
            .await
            .unwrap()
            .expect("uncontended outer startup lock");
        std::fs::write(outer_daemon_dir.buckd_stdout(), b"outer-log").unwrap();
        lifecycle
            .clean_daemon_dir_with_startup_lock(PrevDirCleanup::Backup, &startup)
            .await
            .unwrap();
        assert!(
            nested_daemon_dir.buckd_info().exists(),
            "Backup clean on outer must preserve nested checkout daemon metadata"
        );
        lifecycle
            .clean_daemon_dir_with_startup_lock(PrevDirCleanup::Remove, &startup)
            .await
            .unwrap();
        assert!(
            nested_daemon_dir.buckd_info().exists(),
            "Remove clean on outer must preserve nested checkout daemon metadata"
        );
        drop(startup);
        drop(lifecycle);

        // 3. Flat `prev/buckd.lifecycle` branch (isolated with NO subdirectories inside `prev/`):
        // must decline guarded connect and survive `Backup` and `Remove` cleans.
        let prev_flat_outer = tmp.path().join("outer_prev_flat");
        std::fs::create_dir_all(&prev_flat_outer).unwrap();
        let prev_flat_paths = test_invocation_paths(
            &prev_flat_outer,
            buck2_common::daemon_routing::DaemonRouting::Unshared,
        );
        let prev_flat_dd = prev_flat_paths.daemon_dir().unwrap();
        let flat_prev_dir = prev_flat_dd.path.as_path().join("prev");
        std::fs::create_dir_all(&flat_prev_dir).unwrap();
        std::fs::write(flat_prev_dir.join("buckd.lifecycle"), b"").unwrap();
        std::fs::write(flat_prev_dir.join("buckd.info"), b"{}").unwrap();
        let err = acquire_vacant_unshared_lifecycle(&prev_flat_paths, &prev_flat_dd)
            .await
            .err()
            .expect("flat prev/buckd.lifecycle must decline guarded connect");
        assert!(err.has_tag(ErrorTag::DaemonIsBusy));
        assert!(client_declined_to_connect(&err));

        // 4. Nested subdirectory `<outer>/v2/prev/deep` branch (isolated with NO flat
        // `prev/buckd.lifecycle` at `prev/`): must decline guarded connect and survive cleanup.
        let prev_deep_outer = tmp.path().join("outer_prev_deep");
        let prev_nested_deep = prev_deep_outer.join("v2").join("prev").join("deep");
        std::fs::create_dir_all(&prev_nested_deep).unwrap();
        let prev_deep_outer_paths = test_invocation_paths(
            &prev_deep_outer,
            buck2_common::daemon_routing::DaemonRouting::Unshared,
        );
        let prev_deep_paths = test_invocation_paths(
            &prev_nested_deep,
            buck2_common::daemon_routing::DaemonRouting::Unshared,
        );
        let prev_deep_outer_dd = prev_deep_outer_paths.daemon_dir().unwrap();
        let prev_deep_dd = prev_deep_paths.daemon_dir().unwrap();
        std::fs::create_dir_all(&prev_deep_dd.path).unwrap();
        std::fs::write(prev_deep_dd.buckd_info(), b"{}").unwrap();
        let err = acquire_vacant_unshared_lifecycle(&prev_deep_outer_paths, &prev_deep_outer_dd)
            .await
            .err()
            .expect("nested checkout under prev/deep must decline guarded connect");
        assert!(err.has_tag(ErrorTag::DaemonIsBusy));
        assert!(client_declined_to_connect(&err));

        // 5. Standalone `prev/` contract + nested checkout survival: a plain flat `prev/` backup
        // directory refreshes with the latest daemon logs on `PrevDirCleanup::Backup` (never
        // copying transient coordination metadata like `buckd.registering.*`/`proxy-spec.json`/
        // `buckd.launch` into `prev/`), stays untouched on `PrevDirCleanup::Skip`, and is removed
        // on `PrevDirCleanup::Remove`, while a `prev/` containing nested-checkout metadata
        // (`prev/buckd.lifecycle` + `prev/buckd.info`) survives both `Backup` and `Remove`.
        let race_outer = tmp.path().join("outer_prev_race");
        std::fs::create_dir_all(&race_outer).unwrap();
        let race_outer_paths = test_invocation_paths(
            &race_outer,
            buck2_common::daemon_routing::DaemonRouting::Unshared,
        );
        let race_outer_dd = race_outer_paths.daemon_dir().unwrap();
        let race_prev_dir = race_outer_dd.path.as_path().join("prev");
        std::fs::create_dir_all(&race_prev_dir).unwrap();
        assert!(
            !BuckdLifecycleLock::daemon_dir_has_overlapping_subdir(&race_outer_dd).unwrap(),
            "empty legacy prev/ must not falsely trip overlap probe"
        );
        let race_lifecycle = BuckdLifecycleLock::lock_with_timeout(
            race_outer_dd.clone(),
            StartupDeadline::duration_from_now(Duration::from_secs(5)).unwrap(),
        )
        .await
        .unwrap();
        let race_startup = BuckdStartupLock::try_lock(race_outer_dd.clone())
            .await
            .unwrap()
            .expect("uncontended race_outer startup lock");
        // Plain flat `prev/` refreshes backup logs into `<daemon_dir>/prev/` on Backup.
        std::fs::write(race_prev_dir.join("stale.log"), b"old-backup").unwrap();
        std::fs::write(race_outer_dd.buckd_stdout(), b"outer-log-0").unwrap();
        race_lifecycle
            .clean_daemon_dir_with_startup_lock(PrevDirCleanup::Backup, &race_startup)
            .await
            .unwrap();
        assert!(
            !race_outer_dd.buckd_stdout().exists(),
            "outer flat file must be cleaned out of daemon_dir"
        );
        assert!(
            !race_prev_dir.join("stale.log").exists(),
            "stale flat backup file in disposable prev/ must be rotated out on Backup"
        );
        assert_eq!(
            std::fs::read_to_string(race_prev_dir.join("buckd.stdout")).unwrap(),
            "outer-log-0",
            "standalone Backup must preserve <daemon_dir>/prev backup contract"
        );

        // Guarded warmup path (`PrevDirCleanup::Skip`) must clean only stale flat files inside
        // `daemon_dir` itself and leave `prev/` (even without `prev/buckd.lifecycle`) completely
        // untouched so it can never unlink newly published `prev/buckd.info` or `prev/buckd.pid`.
        std::fs::write(race_prev_dir.join("buckd.info"), b"{\"pid\":77}").unwrap();
        std::fs::write(race_prev_dir.join("buckd.pid"), b"77\n").unwrap();
        std::fs::write(race_outer_dd.buckd_stdout(), b"outer-stale-for-skip").unwrap();
        race_lifecycle
            .clean_daemon_dir_with_startup_lock(PrevDirCleanup::Skip, &race_startup)
            .await
            .unwrap();
        assert!(
            !race_outer_dd.buckd_stdout().exists(),
            "Skip clean must still unlink stale flat files in daemon_dir itself"
        );
        assert_eq!(
            std::fs::read_to_string(race_prev_dir.join("buckd.info")).unwrap(),
            "{\"pid\":77}",
            "Skip clean must leave prev/buckd.info untouched"
        );
        assert_eq!(
            std::fs::read_to_string(race_prev_dir.join("buckd.pid")).unwrap(),
            "77\n",
            "Skip clean must leave prev/buckd.pid untouched"
        );
        assert_eq!(
            std::fs::read_to_string(race_prev_dir.join("buckd.stdout")).unwrap(),
            "outer-log-0",
            "Skip clean must leave existing prev/ files untouched"
        );

        // Stale transient coordination metadata (`buckd.registering.*`, `proxy-spec.json`,
        // `buckd.launch`) in `daemon_dir` must NEVER be copied into `prev/` during `Backup`,
        // otherwise `is_disposable_prev_backup_dir` would permanently misclassify `prev/` as an
        // overlapping nested checkout.
        let stale_reg = race_outer_dd.buckd_registering("stale-reg-token").unwrap();
        let stale_proxy = race_outer_dd.path.as_path().join("proxy-spec.json");
        std::fs::write(&stale_reg, b"{}").unwrap();
        std::fs::write(&stale_proxy, b"{}").unwrap();
        std::fs::write(race_outer_dd.buckd_launch(), b"{}").unwrap();
        std::fs::write(race_outer_dd.buckd_stdout(), b"outer-log-after-stale-meta").unwrap();
        race_lifecycle
            .clean_daemon_dir_with_startup_lock(PrevDirCleanup::Backup, &race_startup)
            .await
            .unwrap();
        assert!(
            !race_prev_dir
                .join("buckd.registering.stale-reg-token")
                .exists()
                && !race_prev_dir.join("proxy-spec.json").exists()
                && !race_prev_dir.join("buckd.launch").exists(),
            "Backup clean must not copy transient coordination metadata into prev/"
        );
        assert!(
            !stale_reg.exists() && !stale_proxy.exists() && !race_outer_dd.buckd_launch().exists(),
            "Backup clean must still remove stale transient coordination metadata from daemon_dir"
        );
        assert_eq!(
            std::fs::read_to_string(race_prev_dir.join("buckd.stdout")).unwrap(),
            "outer-log-after-stale-meta",
            "Backup clean must still back up regular daemon logs into prev/"
        );
        assert!(
            !BuckdLifecycleLock::daemon_dir_has_overlapping_subdir(&race_outer_dd).unwrap(),
            "prev/ after Backup of stale coordination metadata must stay disposable"
        );

        race_lifecycle
            .clean_daemon_dir_with_startup_lock(PrevDirCleanup::Remove, &race_startup)
            .await
            .unwrap();
        assert!(
            !race_prev_dir.exists(),
            "standalone Remove clean must remove a disposable flat prev/ backup dir"
        );

        // Simulate concurrent nested checkout starting at `prev/` AFTER parent's probe and BEFORE
        // parent's clean executes.
        std::fs::create_dir_all(&race_prev_dir).unwrap();
        std::fs::write(race_prev_dir.join("buckd.lifecycle"), b"").unwrap();
        std::fs::write(race_prev_dir.join("buckd.info"), b"{\"pid\":42}").unwrap();
        std::fs::write(race_outer_dd.buckd_stdout(), b"outer-log").unwrap();
        race_lifecycle
            .clean_daemon_dir_with_startup_lock(PrevDirCleanup::Backup, &race_startup)
            .await
            .unwrap();
        assert!(
            !race_outer_dd.buckd_stdout().exists(),
            "outer flat file must be moved out of daemon_dir"
        );
        assert!(
            race_prev_dir.join("buckd.lifecycle").exists()
                && race_prev_dir.join("buckd.info").exists(),
            "nested prev/ metadata created after probe must survive Backup clean"
        );
        std::fs::write(race_outer_dd.buckd_stdout(), b"outer-log-2").unwrap();
        race_lifecycle
            .clean_daemon_dir_with_startup_lock(PrevDirCleanup::Remove, &race_startup)
            .await
            .unwrap();
        assert!(
            race_prev_dir.join("buckd.lifecycle").exists()
                && race_prev_dir.join("buckd.info").exists(),
            "nested prev/ metadata must survive Remove clean"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_read_buckd_launch_record_hardens_non_regular_io_and_corrupt_files() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let daemon_dir = DaemonDir {
            path: AbsNormPathBuf::new(tmp.path().join("launch-hardening")).unwrap(),
        };
        std::fs::create_dir_all(&daemon_dir.path).unwrap();

        // 1. Missing record -> Missing (reclaimable).
        assert_eq!(
            read_buckd_launch_record(&daemon_dir).unwrap(),
            crate::daemon::client::BuckdLaunchRecordRead::Missing
        );
        assert!(!has_active_launch_record(&daemon_dir).unwrap());

        // 2. Corrupt JSON and oversized (> 8 KiB) JSON -> InvalidOrCorrupt (reclaimable).
        std::fs::write(daemon_dir.buckd_launch(), b"{not valid json").unwrap();
        assert_eq!(
            read_buckd_launch_record(&daemon_dir).unwrap(),
            crate::daemon::client::BuckdLaunchRecordRead::InvalidOrCorrupt
        );
        assert!(!has_active_launch_record(&daemon_dir).unwrap());

        let huge = vec![b' '; 16 * 1024];
        std::fs::write(daemon_dir.buckd_launch(), huge).unwrap();
        assert_eq!(
            read_buckd_launch_record(&daemon_dir).unwrap(),
            crate::daemon::client::BuckdLaunchRecordRead::InvalidOrCorrupt
        );
        assert!(!has_active_launch_record(&daemon_dir).unwrap());

        // 3. Symlink at `buckd.launch` -> fail-closed Err (O_NOFOLLOW).
        std::fs::remove_file(daemon_dir.buckd_launch()).unwrap();
        let target = tmp.path().join("target.json");
        std::fs::write(&target, b"{}").unwrap();
        std::os::unix::fs::symlink(&target, daemon_dir.buckd_launch()).unwrap();
        assert!(
            has_active_launch_record(&daemon_dir).is_err(),
            "symlink at buckd.launch must fail closed"
        );

        // 4. FIFO at `buckd.launch` -> fail-closed Err WITHOUT blocking (O_NONBLOCK + is_file).
        std::fs::remove_file(daemon_dir.buckd_launch()).unwrap();
        let c_fifo =
            std::ffi::CString::new(daemon_dir.buckd_launch().as_os_str().as_encoded_bytes())
                .unwrap();
        let mkfifo_rc = unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) };
        assert_eq!(mkfifo_rc, 0, "mkfifo should succeed");
        assert!(
            has_active_launch_record(&daemon_dir).is_err(),
            "FIFO at buckd.launch must fail closed without blocking"
        );

        // 5. Unreadable regular file (chmod 000, when not running as root) -> fail-closed Err.
        std::fs::remove_file(daemon_dir.buckd_launch()).unwrap();
        std::fs::write(daemon_dir.buckd_launch(), b"{}").unwrap();
        std::fs::set_permissions(
            daemon_dir.buckd_launch(),
            std::fs::Permissions::from_mode(0o000),
        )
        .unwrap();
        if unsafe { libc::geteuid() } != 0 {
            assert!(
                has_active_launch_record(&daemon_dir).is_err(),
                "unreadable buckd.launch must propagate I/O error fail-closed"
            );
        }
        std::fs::set_permissions(
            daemon_dir.buckd_launch(),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_registration_intent_blocks_guarded_connect_and_isolates_concurrent_clients() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = test_invocation_paths(
            tmp.path(),
            buck2_common::daemon_routing::DaemonRouting::Unshared,
        );
        let daemon_dir = paths.daemon_dir().unwrap();
        std::fs::create_dir_all(&daemon_dir.path).unwrap();

        let lifecycle = BuckdLifecycleLock::lock_with_timeout(
            daemon_dir.clone(),
            StartupDeadline::duration_from_now(Duration::from_secs(5)).unwrap(),
        )
        .await
        .unwrap();
        let guard_a = BuckdRegistrationIntentGuard::record(
            &lifecycle,
            "shared-daemon-1".to_owned(),
            i64::from(std::process::id()),
            0,
        )
        .unwrap();
        let guard_b = BuckdRegistrationIntentGuard::record(
            &lifecycle,
            "shared-daemon-1".to_owned(),
            i64::from(std::process::id()),
            0,
        )
        .unwrap();
        // Release lifecycle lock, reproducing the exact window between `drop(tenant_lifecycle)`
        // and `unstable_register_tenant` publishing the tenant proxy.
        drop(lifecycle);

        // Guarded connect must decline while both intents are live.
        let err = acquire_vacant_unshared_lifecycle(&paths, &daemon_dir)
            .await
            .err()
            .expect("live registration intent must decline guarded connect");
        assert!(err.has_tag(ErrorTag::DaemonIsBusy));
        assert!(client_declined_to_connect(&err));

        // Dropping one client's intent must NOT clobber the other concurrent client's intent.
        drop(guard_a);
        let err = acquire_vacant_unshared_lifecycle(&paths, &daemon_dir)
            .await
            .err()
            .expect("remaining concurrent registration intent must still decline guarded connect");
        assert!(err.has_tag(ErrorTag::DaemonIsBusy));
        assert!(client_declined_to_connect(&err));

        // Once all live registration intents complete, the slot is vacant again.
        drop(guard_b);
        let acquired = acquire_vacant_unshared_lifecycle(&paths, &daemon_dir)
            .await
            .expect("slot must become vacant once registration intents clear");
        drop(acquired);

        // A stale registration intent whose client PID is dead must NOT strand the slot.
        crate::daemon::client::write_buckd_registration_intent(
            &daemon_dir,
            &crate::daemon::client::BuckdRegistrationIntent {
                token: "dead-client-intent".to_owned(),
                client_pid: 999_999_999,
                client_start_time: None,
                daemon_id: "shared-daemon-dead".to_owned(),
                daemon_pid: 999_999_999,
                daemon_start_time: 0,
            },
        )
        .unwrap();
        let acquired = acquire_vacant_unshared_lifecycle(&paths, &daemon_dir)
            .await
            .expect("stale registration intent from dead client must be reclaimable");
        drop(acquired);

        // Symlink at `buckd.registering.*` must fail closed instead of looking vacant.
        let target = tmp.path().join("intent_symlink_target");
        std::fs::write(&target, b"{}").unwrap();
        let symlink_path = daemon_dir.buckd_registering("badlink").unwrap();
        std::os::unix::fs::symlink(&target, &symlink_path).unwrap();
        let err = ensure_vacant_unshared_slot(&paths, &daemon_dir)
            .await
            .expect_err("symlink at buckd.registering.* must fail closed");
        assert!(
            !client_declined_to_connect(&err),
            "symlink probe error must propagate as probe error, not busy decline: {err:#}"
        );
        std::fs::remove_file(&symlink_path).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_live_and_stale_proxy_spec_handling_for_guarded_connect() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = test_invocation_paths(
            tmp.path(),
            buck2_common::daemon_routing::DaemonRouting::Unshared,
        );
        let daemon_dir = paths.daemon_dir().unwrap();
        std::fs::create_dir_all(&daemon_dir.path).unwrap();

        let key = DaemonCompatibilityKey::new("v", None, "{}", false);
        let make_spec = |pid: i64| buck2_common::daemon_compatibility::TenantProxySpec {
            reference: buck2_common::daemon_compatibility::UnidaemonTenantReference {
                compatibility_key: key.clone(),
                daemon_id: "shared-daemon".to_owned(),
                generation: 1,
            },
            tenant: buck2_cli_proto::TenantIdentity {
                project_root: tmp.path().display().to_string(),
                isolation: "v2".to_owned(),
            },
            daemon: DaemonProcessInfo {
                pid,
                endpoint: "tcp:44805".to_owned(),
                version: "v".to_owned(),
                auth_token: "t".to_owned(),
                pid_start_time: 0,
                daemon_id: "shared-daemon".to_owned(),
            },
            constraints: buck2_cli_proto::DaemonConstraints::default(),
            io_provider: None,
        };
        let spec_path = daemon_dir
            .path
            .join(buck2_fs::paths::file_name::FileName::unchecked_new(
                buck2_common::daemon_compatibility::TENANT_PROXY_SPEC_FILE,
            ));

        // Live shared daemon in proxy-spec.json must decline guarded connect.
        std::fs::write(
            &spec_path,
            serde_json::to_vec(&make_spec(i64::from(std::process::id()))).unwrap(),
        )
        .unwrap();
        let err = acquire_vacant_unshared_lifecycle(&paths, &daemon_dir)
            .await
            .err()
            .expect("live proxy-spec.json must decline guarded connect");
        assert!(err.has_tag(ErrorTag::DaemonIsBusy));
        assert!(client_declined_to_connect(&err));

        // Stale proxy-spec.json naming a dead shared daemon must be reclaimable.
        std::fs::write(
            &spec_path,
            serde_json::to_vec(&make_spec(999_999_999)).unwrap(),
        )
        .unwrap();
        let acquired = acquire_vacant_unshared_lifecycle(&paths, &daemon_dir)
            .await
            .expect("stale proxy-spec.json from dead shared daemon must be reclaimable");
        drop(acquired);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_stale_logs_and_dead_pid_do_not_strand_vacant_slot_while_live_pid_declines() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = test_invocation_paths(
            tmp.path(),
            buck2_common::daemon_routing::DaemonRouting::Unshared,
        );
        let daemon_dir = paths.daemon_dir().unwrap();
        std::fs::create_dir_all(&daemon_dir.path).unwrap();

        // Leftover logs and a dead `buckd.pid` (as left after tenant eviction, `--no-buckd`, or a
        // failed start) must NOT permanently strand the dead slot when no intent, launch record,
        // live process, proxy spec, or disk owner exists.
        std::fs::write(daemon_dir.buckd_stdout(), b"old stdout\n").unwrap();
        std::fs::write(daemon_dir.buckd_stderr(), b"old stderr\n").unwrap();
        std::fs::write(daemon_dir.buckd_error_log(), b"{}").unwrap();
        std::fs::write(daemon_dir.buckd_pid(), "999999999\n").unwrap();
        assert!(
            shared_daemon_is_inactive(&daemon_dir).await.unwrap(),
            "stale logs and dead buckd.pid must be treated as inactive"
        );
        let acquired = acquire_vacant_unshared_lifecycle(&paths, &daemon_dir)
            .await
            .expect("stale logs and dead buckd.pid must allow guarded connect to claim slot");
        drop(acquired);

        // A LIVE `buckd.pid` without `buckd.info` (e.g. mid-startup or active `--no-buckd`) MUST
        // still decline guarded connect.
        std::fs::write(daemon_dir.buckd_pid(), format!("{}\n", std::process::id())).unwrap();
        assert!(
            !shared_daemon_is_inactive(&daemon_dir).await.unwrap(),
            "live buckd.pid without buckd.info must report active"
        );
        let err = acquire_vacant_unshared_lifecycle(&paths, &daemon_dir)
            .await
            .err()
            .expect("live buckd.pid without buckd.info must decline guarded connect");
        assert!(err.has_tag(ErrorTag::DaemonIsBusy));
        assert!(client_declined_to_connect(&err));

        // Corrupt non-numeric `buckd.pid` must fail closed as a probe error.
        std::fs::write(daemon_dir.buckd_pid(), "not-a-pid\n").unwrap();
        let err = ensure_vacant_unshared_slot(&paths, &daemon_dir)
            .await
            .expect_err("corrupt buckd.pid must fail closed");
        assert!(!client_declined_to_connect(&err));
    }
}
