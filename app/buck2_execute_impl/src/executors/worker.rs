/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::any::Any;
use std::ffi::OsString;
use std::sync::Arc;
use std::sync::Weak;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use buck2_common::client_utils::get_channel_uds;
use buck2_common::client_utils::retrying;
use buck2_common::file_ops::metadata::TrackedFileDigest;
use buck2_common::liveliness_observer::LivelinessGuard;
use buck2_common::liveliness_observer::LivelinessObserver;
use buck2_core::soft_error_or_panic;
use buck2_directory::directory::fingerprinted_directory::FingerprintedDirectory;
use buck2_error::ErrorTag;
use buck2_error::buck2_error;
use buck2_events::dispatch::EventDispatcher;
use buck2_execute::execute::kind::CommandExecutionKind;
use buck2_execute::execute::manager::CommandExecutionManagerExt;
use buck2_execute::execute::manager::CommandExecutionManagerWithClaim;
use buck2_execute::execute::output::CommandStdStreams;
use buck2_execute::execute::request::CommandExecutionRequest;
use buck2_execute::execute::request::WorkerId;
use buck2_execute::execute::request::WorkerSpec;
use buck2_execute::execute::result::CommandExecutionMetadata;
use buck2_execute::execute::result::CommandExecutionResult;
use buck2_execute_local::CommandResult;
use buck2_execute_local::GatherOutputStatus;
use buck2_execute_local::StdRedirectPaths;
use buck2_fs::error::IoResultExt;
use buck2_fs::fs_util;
use buck2_fs::paths::abs_norm_path::AbsNormPathBuf;
use buck2_fs::paths::file_name::FileName;
use buck2_hash::BuckDashMap;
use buck2_hash::BuckMutInsertionMap;
use buck2_hash::BuckMutMap;
use buck2_util::time_span::TimeSpan;
use buck2_worker_proto::ExecuteCommand;
use buck2_worker_proto::ExecuteCommandStream;
use buck2_worker_proto::ExecuteResponse;
use buck2_worker_proto::ExecuteResponseStream;
use buck2_worker_proto::execute_command::EnvironmentEntry;
use buck2_worker_proto::worker_client;
use buck2_worker_proto::worker_streaming_client;
use dupe::Dupe;
use futures::FutureExt;
use futures::future::BoxFuture;
use futures::future::Shared;
use host_sharing::HostSharingBroker;
use host_sharing::HostSharingStrategy;
use tokio::sync::mpsc::UnboundedSender;
use tokio::task::JoinHandle;
use tokio_stream::wrappers::UnboundedReceiverStream;
use tonic::Status;
use tonic::transport::Channel;

use crate::executors::local::ForkserverAccess;

// Request to the worker can contain a command to run the tests, and that command
// might explicitly spell out the lists of tests to run. In case of a large target
// and/or very lengthy test names, this part of a request can be very large.
// Response of the worker can contain a stderr of the command => also can be very large.
// To avoid unnecessarily limiting the usecases, let's use a maximum allowed value
// for the request/response.
const MAX_MESSAGE_SIZE_BYTES: usize = usize::MAX;

#[derive(buck2_error::Error, Debug)]
#[buck2(tag = WorkerInit)]
pub enum WorkerInitError {
    #[error("Worker failed to spawn: {0}")]
    SpawnFailed(String),
    #[error("Worker exited before connecting")]
    EarlyExit {
        exit_code: Option<i32>,
        stdout: String,
        stderr: String,
    },
    #[error("Worker failed to connect within `{0:.2}` seconds: {1}")]
    ConnectionTimeout(f64, String),
    /// Any error not related to worker behavior
    #[error("Error initializing worker `{0}`")]
    InternalError(buck2_error::Error),
}

#[cfg_attr(windows, allow(dead_code))]
impl WorkerInitError {
    pub(crate) fn to_command_execution_result(
        &self,
        request: &CommandExecutionRequest,
        manager: CommandExecutionManagerWithClaim,
    ) -> CommandExecutionResult {
        let worker_spec = request.worker().as_ref().unwrap();
        let execution_kind = CommandExecutionKind::LocalWorkerInit {
            command: worker_spec.exe.clone(),
            env: request.env().clone(),
        };
        let manager = manager.with_execution_kind(execution_kind.clone());

        match self {
            WorkerInitError::EarlyExit {
                exit_code,
                stdout,
                stderr,
            } => {
                let std_streams = CommandStdStreams::Local {
                    stdout: stdout.to_owned().into(),
                    stderr: stderr.to_owned().into(),
                };
                // TODO(ctolliday) this should be a new failure type (worker_init_failure), not conflated with a "command failure" which
                // implies that it is the primary command and that exit code != 0
                manager.failure(
                    execution_kind,
                    BuckMutInsertionMap::default(),
                    std_streams,
                    *exit_code,
                    CommandExecutionMetadata::empty(TimeSpan::empty_now()),
                    None,
                    false,
                )
            }
            // TODO(ctolliday) as above, use a new failure type (worker_init_failure) that indicates this is a worker initialization error.
            WorkerInitError::ConnectionTimeout(..) | WorkerInitError::SpawnFailed(..) => manager
                .failure(
                    execution_kind,
                    BuckMutInsertionMap::default(),
                    CommandStdStreams::Local {
                        stdout: Default::default(),
                        stderr: format!("Error initializing worker: {self}").into_bytes(),
                    },
                    None,
                    CommandExecutionMetadata::empty(TimeSpan::empty_now()),
                    None,
                    false,
                ),
            WorkerInitError::InternalError(error) => {
                manager.error("get_worker_failed", error.clone())
            }
        }
    }
}

#[cfg(unix)]
fn spawn_via_forkserver(
    forkserver: ForkserverAccess,
    exe: OsString,
    args: Vec<OsString>,
    env: Vec<(OsString, OsString)>,
    working_directory: AbsNormPathBuf,
    liveliness_observer: impl LivelinessObserver + 'static,
    std_redirects: &StdRedirectPaths,
    socket_path: &AbsNormPathBuf,
    graceful_shutdown_timeout_s: Option<u32>,
    dispatcher: EventDispatcher,
) -> JoinHandle<buck2_error::Result<GatherOutputStatus>> {
    use std::os::unix::ffi::OsStrExt;

    use buck2_events::dispatch::with_dispatcher_async;

    use crate::executors::local::apply_local_execution_environment;

    let ForkserverAccess::Client(forkserver) = forkserver else {
        unreachable!("Worker should not be spawned without a forkserver")
    };

    let std_redirects = std_redirects.clone();

    let socket_path = socket_path.clone();
    tokio::spawn(with_dispatcher_async(dispatcher, async move {
        let mut req = buck2_forkserver_proto::CommandRequest {
            exe: exe.as_bytes().into(),
            argv: args.into_iter().map(|s| s.as_bytes().into()).collect(),
            cwd: Some(buck2_forkserver_proto::WorkingDirectory {
                path: working_directory.as_path().as_os_str().as_bytes().into(),
            }),
            env: vec![],
            timeout: None,
            enable_miniperf: false,
            std_redirects: Some(buck2_forkserver_proto::command_request::StdRedirectPaths {
                stdout: std_redirects.stdout.to_string(),
                stderr: std_redirects.stderr.to_string(),
            }),
            // On shutdown the worker gets `SIGTERM` and this long to exit, if set; then its whole
            // process group gets `SIGKILL`. With no `command_cgroup`, that is what stops the
            // processes the worker started.
            graceful_shutdown_timeout_s,
            command_cgroup: None,
            network_access: None,
            timeout_grace_period_s: None,
            kill_detached_descendants: None,
            mapped_execution: false,
        };
        apply_local_execution_environment(&mut req, &working_directory, env, None);
        let res = forkserver
            .execute(
                req,
                async move { liveliness_observer.while_alive().await },
                futures::stream::pending(),
            )
            .await
            .map(|CommandResult { status, .. }| status);

        // Socket is created by worker so won't exist if initialization fails.
        if fs_util::try_exists(&socket_path)? {
            // TODO(ctolliday) delete directory (after logs are moved to buck-out)
            fs_util::remove_file(&socket_path).categorize_internal()?;
        }
        res
    }))
}

#[cfg(not(unix))]
fn spawn_via_forkserver(
    _forkserver: ForkserverAccess,
    _exe: OsString,
    _args: Vec<OsString>,
    _env: Vec<(OsString, OsString)>,
    _working_directory: AbsNormPathBuf,
    _liveliness_observer: impl LivelinessObserver + 'static,
    _std_redirects: &StdRedirectPaths,
    _socket_path: &AbsNormPathBuf,
    _graceful_shutdown_timeout_s: Option<u32>,
    _dispatcher: EventDispatcher,
) -> JoinHandle<buck2_error::Result<GatherOutputStatus>> {
    unreachable!("workers should not be initialized off unix")
}

async fn spawn_worker(
    worker_id: WorkerId,
    args: Vec<String>,
    env: impl IntoIterator<Item = (OsString, OsString)>,
    streaming: bool,
    root: &AbsNormPathBuf,
    forkserver: ForkserverAccess,
    dispatcher: EventDispatcher,
    graceful_shutdown_timeout_s: Option<u32>,
) -> Result<WorkerHandle, WorkerInitError> {
    let diagnostics = WorkerDiagnostics::new();
    // Use fixed length path at /tmp to avoid 108 character limit for unix domain sockets. A pool
    // kept across commands can start a worker for the same `WorkerInfo` again within one command,
    // after stopping it for being idle.
    let dir_name = format!(
        "{}-{}-{}",
        dispatcher.trace_id(),
        worker_id,
        diagnostics.ordinal
    );
    let worker_dir = AbsNormPathBuf::from("/tmp/buck2_worker".to_owned())
        .map_err(WorkerInitError::InternalError)?
        .join(FileName::unchecked_new(&dir_name));
    let socket_path = worker_dir.join(FileName::unchecked_new("socket"));
    if fs_util::try_exists(&worker_dir).map_err(|e| WorkerInitError::InternalError(e.into()))? {
        return Err(WorkerInitError::InternalError(buck2_error!(
            buck2_error::ErrorTag::WorkerDirectoryExists,
            "Directory for worker already exists: {:?}",
            worker_dir
        )));
    }
    // TODO(ctolliday) put these in buck-out/<iso>/workers and only use /tmp dir for sockets
    let std_redirects = StdRedirectPaths {
        stdout: worker_dir.join(FileName::unchecked_new("stdout")),
        stderr: worker_dir.join(FileName::unchecked_new("stderr")),
    };
    fs_util::create_dir_all(&worker_dir).map_err(|e| WorkerInitError::InternalError(e.into()))?;

    tracing::info!(
        "Starting worker with logs at {}:\n$ {}\n",
        worker_dir,
        args.join(" ")
    );

    let worker_env = vec![("WORKER_SOCKET", socket_path.as_os_str())]
        .into_iter()
        .map(|(k, v)| (OsString::from(k), OsString::from(v)));
    let env: Vec<(OsString, OsString)> = env.into_iter().chain(worker_env).collect();

    let (liveliness_observer, liveliness_guard) = LivelinessGuard::create();

    let spawn_fut = spawn_via_forkserver(
        forkserver,
        OsString::from(args[0].clone()),
        args[1..].iter().map(OsString::from).collect(),
        env.clone(),
        root.clone(),
        liveliness_observer,
        &std_redirects,
        &socket_path,
        graceful_shutdown_timeout_s,
        dispatcher,
    );

    let initial_delay = Duration::from_millis(50);
    let max_delay = Duration::from_millis(500);
    // Might want to make this configurable, and/or measure impact of worker initialization on critical path
    let timeout = Duration::from_mins(1);
    let (channel, check_exit) = {
        let socket_path = &socket_path;

        let connect = retrying(initial_delay, max_delay, timeout, move || {
            // TODO(ctolliday) T153604304
            // add handshake over grpc before returning a handle, to make sure the worker is responding
            get_channel_uds(socket_path)
        });

        let check_exit = async move {
            spawn_fut
                .await
                .map_err(|e| WorkerInitError::InternalError(e.into()))?
        }
        .boxed();
        futures::pin_mut!(connect);

        match futures::future::select(connect, check_exit).await {
            futures::future::Either::Left((connection_result, check_exit)) => {
                match connection_result {
                    Ok(channel) => Ok((channel, check_exit)),
                    Err(e) => Err(WorkerInitError::ConnectionTimeout(
                        timeout.as_secs_f64(),
                        e.to_string(),
                    )),
                }
            }
            futures::future::Either::Right((command_result, _)) => Err(match command_result {
                Ok(GatherOutputStatus::SpawnFailed(e)) => WorkerInitError::SpawnFailed(e),
                Ok(GatherOutputStatus::Finished { exit_code, .. }) => {
                    let stdout = fs_util::read_to_string(&std_redirects.stdout)
                        .categorize_internal()
                        .map_err(|e| WorkerInitError::InternalError(e.into()))?;
                    let stderr = fs_util::read_to_string(&std_redirects.stderr)
                        .categorize_internal()
                        .map_err(|e| WorkerInitError::InternalError(e.into()))?;
                    WorkerInitError::EarlyExit {
                        exit_code: Some(exit_code),
                        stdout,
                        stderr,
                    }
                }
                Ok(GatherOutputStatus::Cancelled | GatherOutputStatus::TimedOut(_)) => {
                    WorkerInitError::InternalError(buck2_error!(
                        buck2_error::ErrorTag::WorkerCancelled,
                        "Worker cancelled by buck"
                    ))
                }
                Err(e) => WorkerInitError::InternalError(e),
            }),
        }?
    };

    let (child_exited_observer, child_exited_guard) = LivelinessGuard::create();
    tokio::spawn(async move {
        let result = check_exit.await;
        diagnostics.exit_observed(&result);
        drop(result);
        drop(child_exited_guard);
    });

    tracing::info!("Connected to socket for spawned worker: {}", socket_path);
    let client = if streaming {
        WorkerClient::stream(channel, diagnostics)
            .await
            .map_err(|e| WorkerInitError::SpawnFailed(e.to_string()))?
    } else {
        WorkerClient::single(channel)
    };

    Ok(WorkerHandle::new(
        client,
        child_exited_observer,
        std_redirects,
        liveliness_guard,
        diagnostics,
    ))
}

type WorkerFuture = Shared<BoxFuture<'static, Result<Arc<WorkerHandle>, Arc<WorkerInitError>>>>;

/// How long the workers of a [`WorkerPool`] live.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WorkerPoolLifetime {
    /// The pool serves one command, and its workers stop when the command ends.
    Command,
    /// The pool serves every command that asks for it, and a worker stops once it has gone
    /// `idle_timeout` without an action.
    AcrossCommands { idle_timeout: Duration },
}

#[derive(Clone, Copy)]
struct WorkerPoolSettings {
    graceful_shutdown_timeout_s: Option<u32>,
    lifetime: WorkerPoolLifetime,
}

/// What a [`WorkerPool`] keeps one worker for.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum WorkerKey {
    /// A `WorkerInfo`, in a pool that serves one command.
    Id(WorkerId),
    /// A command line, environment and settings, in a pool that serves many commands: a target
    /// that is analyzed again gets a `WorkerInfo` with a new id, which starts the same worker.
    Command {
        exe: Vec<String>,
        env: Vec<(String, String)>,
        concurrency: Option<usize>,
        streaming: bool,
    },
}

impl WorkerKey {
    fn new(worker_spec: &WorkerSpec, lifetime: WorkerPoolLifetime) -> Self {
        match lifetime {
            WorkerPoolLifetime::Command => WorkerKey::Id(worker_spec.id),
            WorkerPoolLifetime::AcrossCommands { .. } => WorkerKey::Command {
                exe: worker_spec.exe.clone(),
                env: worker_spec
                    .env
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect(),
                concurrency: worker_spec.concurrency,
                streaming: worker_spec.streaming,
            },
        }
    }
}

struct PooledWorker {
    worker: WorkerFuture,
    /// The digest of the worker's input files, in a pool that serves many commands: a worker
    /// whose files changed since it started is replaced.
    inputs: Option<TrackedFileDigest>,
    last_handed_out: Instant,
}

impl PooledWorker {
    /// Whether the worker failed to start, its process has exited, or it may still be running a
    /// command that buck2 stopped waiting for.
    fn is_unusable(&self) -> bool {
        match self.worker.peek() {
            None => false,
            Some(Ok(handle)) => handle.has_exited() || handle.has_abandoned_command(),
            Some(Err(_)) => true,
        }
    }

    /// Whether a request to the worker passed its timeout unanswered. The worker is killed for
    /// it, and another request would hold that off, so the next one gets a new worker.
    fn is_to_be_killed(&self) -> bool {
        matches!(self.worker.peek(), Some(Ok(handle)) if handle.is_to_be_killed())
    }

    /// Whether no action holds the worker and none was handed it in the last `idle_timeout`.
    fn is_idle(&self, now: Instant, idle_timeout: Duration) -> bool {
        let in_use = match self.worker.peek() {
            // Still starting: an action is waiting for it.
            None => true,
            // The pool's own copy of the handle is the only one.
            Some(Ok(handle)) => Arc::strong_count(handle) > 1,
            Some(Err(_)) => false,
        };
        !in_use && now.saturating_duration_since(self.last_handed_out) > idle_timeout
    }
}

pub struct WorkerPool {
    workers: parking_lot::Mutex<BuckMutMap<WorkerKey, PooledWorker>>,
    brokers: parking_lot::Mutex<BuckMutMap<WorkerKey, Arc<HostSharingBroker>>>,
    settings: parking_lot::Mutex<WorkerPoolSettings>,
}

impl WorkerPool {
    /// A pool for one command.
    pub fn new(graceful_shutdown_timeout_s: Option<u32>) -> WorkerPool {
        tracing::info!("Creating new WorkerPool");
        Self::with_settings(WorkerPoolSettings {
            graceful_shutdown_timeout_s,
            lifetime: WorkerPoolLifetime::Command,
        })
    }

    /// A pool that serves every command that asks for it. Each command calls
    /// [`WorkerPool::begin_command`] first.
    pub fn across_commands(
        graceful_shutdown_timeout_s: Option<u32>,
        idle_timeout: Duration,
    ) -> Arc<WorkerPool> {
        tracing::info!("Creating new WorkerPool kept across commands");
        let pool = Arc::new(Self::with_settings(WorkerPoolSettings {
            graceful_shutdown_timeout_s,
            lifetime: WorkerPoolLifetime::AcrossCommands { idle_timeout },
        }));
        spawn_idle_reaper(&pool);
        pool
    }

    fn with_settings(settings: WorkerPoolSettings) -> WorkerPool {
        WorkerPool {
            workers: parking_lot::Mutex::new(BuckMutMap::default()),
            brokers: parking_lot::Mutex::new(BuckMutMap::default()),
            settings: parking_lot::Mutex::new(settings),
        }
    }

    /// Applies a command's settings to a pool kept across commands, and drops the workers that
    /// failed to start, have exited, or may still be running a command of an earlier command that
    /// buck2 stopped waiting for. The command starts them again.
    pub fn begin_command(&self, graceful_shutdown_timeout_s: Option<u32>, idle_timeout: Duration) {
        *self.settings.lock() = WorkerPoolSettings {
            graceful_shutdown_timeout_s,
            lifetime: WorkerPoolLifetime::AcrossCommands { idle_timeout },
        };
        self.workers
            .lock()
            .retain(|_, worker| !worker.is_unusable());
    }

    /// Drops the pool's handle on every worker that has been idle for longer than the pool's
    /// idle timeout. A worker stops once nothing holds it. Returns how many were dropped.
    fn evict_idle_workers(&self, now: Instant) -> usize {
        let WorkerPoolLifetime::AcrossCommands { idle_timeout } = self.settings.lock().lifetime
        else {
            return 0;
        };
        let mut evicted = Vec::new();
        self.workers.lock().retain(|key, worker| {
            let idle = worker.is_idle(now, idle_timeout);
            if idle {
                evicted.push(key.clone());
            }
            !idle
        });
        if evicted.is_empty() {
            return 0;
        }
        let mut brokers = self.brokers.lock();
        for key in &evicted {
            brokers.remove(key);
        }
        tracing::info!("Stopping {} idle persistent workers", evicted.len());
        evicted.len()
    }

    /// How often the reaper of a pool kept across commands looks for idle workers.
    fn reaper_period(&self) -> Duration {
        match self.settings.lock().lifetime {
            WorkerPoolLifetime::Command => Duration::from_secs(60),
            WorkerPoolLifetime::AcrossCommands { idle_timeout } => {
                (idle_timeout / 2).clamp(Duration::from_secs(1), Duration::from_secs(60))
            }
        }
    }

    pub fn get_worker_broker(&self, worker_spec: &WorkerSpec) -> Option<Arc<HostSharingBroker>> {
        let lifetime = self.settings.lock().lifetime;
        let mut brokers = self.brokers.lock();
        worker_spec.concurrency.map(|concurrency| {
            brokers
                .entry(WorkerKey::new(worker_spec, lifetime))
                .or_insert_with(|| {
                    Arc::new(HostSharingBroker::new(
                        HostSharingStrategy::Fifo,
                        concurrency,
                    ))
                })
                .clone()
        })
    }

    pub fn get_or_create_worker(
        &self,
        worker_spec: &WorkerSpec,
        env: impl IntoIterator<Item = (OsString, OsString)>,
        root: &AbsNormPathBuf,
        forkserver: ForkserverAccess,
        dispatcher: EventDispatcher,
    ) -> (bool, WorkerFuture) {
        let settings = *self.settings.lock();
        let key = WorkerKey::new(worker_spec, settings.lifetime);
        let inputs = match settings.lifetime {
            WorkerPoolLifetime::Command => None,
            WorkerPoolLifetime::AcrossCommands { .. } => Some(
                worker_spec
                    .input_paths
                    .input_directory()
                    .fingerprint()
                    .dupe(),
            ),
        };
        let worker_id = worker_spec.id;
        let args = worker_spec.exe.to_vec();
        let streaming = worker_spec.streaming;
        let root = root.clone();
        let env: Vec<(OsString, OsString)> = env.into_iter().collect();
        let graceful_shutdown_timeout_s = settings.graceful_shutdown_timeout_s;
        self.get_or_insert_worker(key, inputs, Instant::now(), move || {
            async move {
                match spawn_worker(
                    worker_id,
                    args,
                    env,
                    streaming,
                    &root,
                    forkserver,
                    dispatcher,
                    graceful_shutdown_timeout_s,
                )
                .await
                {
                    Ok(worker) => Ok(Arc::new(worker)),
                    Err(e) => Err(Arc::new(e)),
                }
            }
            .boxed()
            .shared()
        })
    }

    /// The worker for `key` and `inputs`, which `start` starts if the pool has none. Returns
    /// whether `start` ran.
    fn get_or_insert_worker(
        &self,
        key: WorkerKey,
        inputs: Option<TrackedFileDigest>,
        now: Instant,
        start: impl FnOnce() -> WorkerFuture,
    ) -> (bool, WorkerFuture) {
        let mut workers = self.workers.lock();
        if let Some(pooled) = workers.get_mut(&key)
            && pooled.inputs == inputs
            && !pooled.is_to_be_killed()
        {
            pooled.last_handed_out = now;
            return (false, pooled.worker.clone());
        }

        let worker = start();
        workers.insert(
            key,
            PooledWorker {
                worker: worker.clone(),
                inputs,
                last_handed_out: now,
            },
        );
        (true, worker)
    }
}

/// Stops the idle workers of `pool` periodically, until the pool is dropped.
fn spawn_idle_reaper(pool: &Arc<WorkerPool>) {
    let pool = Arc::downgrade(pool);
    tokio::spawn(async move {
        loop {
            let Some(period) = pool.upgrade().map(|pool| pool.reaper_period()) else {
                return;
            };
            tokio::time::sleep(period).await;
            let Some(pool) = pool.upgrade() else {
                return;
            };
            pool.evict_idle_workers(Instant::now());
        }
    });
}

/// Process-local, generated correlation only; not a process id or a globally unique identity.
#[derive(Clone, Copy, Dupe)]
struct WorkerDiagnostics {
    ordinal: u64,
}

impl WorkerDiagnostics {
    fn new() -> Self {
        static NEXT_ORDINAL: AtomicU64 = AtomicU64::new(1);
        Self {
            ordinal: NEXT_ORDINAL.fetch_add(1, Ordering::Relaxed),
        }
    }

    fn exit_observed(self, result: &buck2_error::Result<GatherOutputStatus>) {
        let kind = match result {
            Ok(GatherOutputStatus::Finished { exit_code, .. }) => {
                tracing::info!(
                    target: "buck2_worker_diagnostic",
                    worker_ordinal = self.ordinal,
                    event = "exit-result-observed",
                    exit_kind = "finished",
                    exit_code = *exit_code,
                    "Worker diagnostic receipt"
                );
                return;
            }
            Ok(GatherOutputStatus::SpawnFailed(_)) => WorkerExitKind::SpawnFailed,
            Ok(GatherOutputStatus::Cancelled) => WorkerExitKind::Cancelled,
            Ok(GatherOutputStatus::TimedOut(_)) => WorkerExitKind::TimedOut,
            Err(_) => WorkerExitKind::ObservationError,
        };
        tracing::info!(
            target: "buck2_worker_diagnostic",
            worker_ordinal = self.ordinal,
            event = "exit-result-observed",
            exit_kind = %kind,
            "Worker diagnostic receipt"
        );
    }

    fn handle_drop_start(self) {
        tracing::info!(
            target: "buck2_worker_diagnostic",
            worker_ordinal = self.ordinal,
            event = "handle-drop-start",
            "Worker diagnostic receipt"
        );
    }
}

#[derive(derive_more::Display)]
enum WorkerExitKind {
    #[display("spawn-failed")]
    SpawnFailed,
    #[display("cancelled")]
    Cancelled,
    #[display("timed-out")]
    TimedOut,
    #[display("observation-error")]
    ObservationError,
}

type WorkerResponseWaiters = BuckDashMap<u64, tokio::sync::oneshot::Sender<ExecuteResponseStream>>;

struct WorkerResponseReader {
    diagnostics: WorkerDiagnostics,
    sequence: u64,
}

impl WorkerResponseReader {
    fn new(diagnostics: WorkerDiagnostics) -> Self {
        Self {
            diagnostics,
            sequence: 0,
        }
    }

    fn response(
        &mut self,
        response: Result<ExecuteResponseStream, Status>,
        waiters: &WorkerResponseWaiters,
    ) {
        self.sequence += 1;
        match response {
            Ok(response) => {
                tracing::info!(
                    target: "buck2_worker_diagnostic",
                    worker_ordinal = self.diagnostics.ordinal,
                    event = "response-item-observed",
                    reader_sequence = self.sequence,
                    request_id = response.id,
                    "Worker diagnostic receipt"
                );
                match waiters.remove(&response.id) {
                    Some(waiter) => {
                        // The waiter is gone when its action was cancelled.
                        let _cancelled = waiter.1.send(response);
                    }
                    None => {
                        soft_error_or_panic!(
                            "worker_response_without_waiter",
                            buck2_error::internal_error!(
                                "Missing waiter for streaming worker response {}",
                                response.id
                            )
                        );
                    }
                };
            }
            Err(e) => {
                tracing::debug!(error = e.to_string(), "Response error in worker stream");
                if tracing::enabled!(target: "buck2_worker_diagnostic", tracing::Level::INFO) {
                    // Independent sampled observations: abandoned receivers remain registered,
                    // and the map/receivers can race either count. These are not active-job counts.
                    let registered_entries_observed = waiters.len();
                    let open_receiver_entries_observed = waiters
                        .iter()
                        .filter(|entry| !entry.value().is_closed())
                        .count();
                    tracing::info!(
                        target: "buck2_worker_diagnostic",
                        worker_ordinal = self.diagnostics.ordinal,
                        event = "response-error-observed",
                        reader_sequence = self.sequence,
                        tonic_code = e.code() as i32,
                        registered_entries_observed,
                        open_receiver_entries_observed,
                        "Worker diagnostic receipt"
                    );
                }
            }
        }
    }

    fn eof(&self) {
        tracing::info!(
            target: "buck2_worker_diagnostic",
            worker_ordinal = self.diagnostics.ordinal,
            event = "response-stream-eof-observed",
            reader_sequence = self.sequence,
            "Worker diagnostic receipt"
        );
    }
}

#[derive(derive_more::Display)]
enum WorkerRequestOutcome {
    #[display("send-failed")]
    SendFailed,
    #[display("response-returned")]
    ResponseReturned,
    #[display("response-body-missing")]
    ResponseBodyMissing,
    #[display("receive-closed")]
    ReceiveClosed,
    #[display("stream-closed")]
    StreamClosed,
    #[display("future-dropped-before-return")]
    FutureDroppedBeforeReturn,
}

/// Emits an observation only. In particular, it neither owns nor removes a waiter.
struct WorkerRequestReceipt {
    diagnostics: WorkerDiagnostics,
    id: u64,
    outcome: WorkerRequestOutcome,
}

impl WorkerRequestReceipt {
    fn new(diagnostics: WorkerDiagnostics, id: u64) -> Self {
        tracing::info!(
            target: "buck2_worker_diagnostic",
            worker_ordinal = diagnostics.ordinal,
            event = "request-wait-registered",
            request_id = id,
            "Worker diagnostic receipt"
        );
        Self {
            diagnostics,
            id,
            outcome: WorkerRequestOutcome::FutureDroppedBeforeReturn,
        }
    }
}

impl Drop for WorkerRequestReceipt {
    fn drop(&mut self) {
        tracing::info!(
            target: "buck2_worker_diagnostic",
            worker_ordinal = self.diagnostics.ordinal,
            event = "request-wait-ended",
            request_id = self.id,
            outcome = %self.outcome,
            "Worker diagnostic receipt"
        );
    }
}

#[derive(Clone)]
enum WorkerClient {
    Single(worker_client::WorkerClient<Channel>),
    Stream {
        ids: Arc<AtomicU64>,
        stream: UnboundedSender<ExecuteCommandStream>,
        stream_closed_observer: Arc<dyn LivelinessObserver>,
        waiters: Arc<WorkerResponseWaiters>,
        diagnostics: WorkerDiagnostics,
    },
}

impl WorkerClient {
    fn single(channel: Channel) -> Self {
        Self::Single(
            worker_client::WorkerClient::new(channel)
                .max_encoding_message_size(MAX_MESSAGE_SIZE_BYTES)
                .max_decoding_message_size(MAX_MESSAGE_SIZE_BYTES),
        )
    }

    async fn stream(channel: Channel, diagnostics: WorkerDiagnostics) -> Result<Self, Status> {
        let mut client = worker_streaming_client::WorkerStreamingClient::new(channel)
            .max_encoding_message_size(MAX_MESSAGE_SIZE_BYTES)
            .max_decoding_message_size(MAX_MESSAGE_SIZE_BYTES);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let stream = client
            .execute_stream(tonic::Request::new(UnboundedReceiverStream::new(rx)))
            .await?;
        let waiters: Arc<WorkerResponseWaiters> = Default::default();
        let (stream_closed_observer, stream_closed_guard) = LivelinessGuard::create();
        {
            let waiters = waiters.dupe();
            tokio::spawn(async move {
                use futures::StreamExt;

                let mut stream = stream.into_inner();
                let mut reader = WorkerResponseReader::new(diagnostics);
                while let Some(response) = stream.next().await {
                    reader.response(response, &waiters);
                }
                reader.eof();
                drop(stream_closed_guard);
            });
        }
        Ok(Self::Stream {
            ids: Default::default(),
            stream: tx,
            stream_closed_observer,
            waiters,
            diagnostics,
        })
    }

    async fn execute(&mut self, request: ExecuteCommand) -> buck2_error::Result<ExecuteResponse> {
        match self {
            Self::Single(client) => Self::execute_with_retry(client, request).await,
            Self::Stream {
                ids,
                stream,
                stream_closed_observer,
                waiters,
                diagnostics,
            } => {
                let id = ids.fetch_add(1, Ordering::Acquire);
                let req = ExecuteCommandStream {
                    request: Some(request),
                    id,
                };
                let (tx, rx) = tokio::sync::oneshot::channel();
                waiters.insert(id, tx);
                let mut receipt = WorkerRequestReceipt::new(*diagnostics, id);
                if let Err(err) = stream.send(req) {
                    receipt.outcome = WorkerRequestOutcome::SendFailed;
                    return Err(err.into());
                }
                tokio::select! {
                    // A real answer beats a stream that closed right after it.
                    biased;
                    response = rx => {
                        receipt.outcome = match &response {
                            Ok(response) if response.response.is_some() => WorkerRequestOutcome::ResponseReturned,
                            Ok(_) => WorkerRequestOutcome::ResponseBodyMissing,
                            Err(_) => WorkerRequestOutcome::ReceiveClosed,
                        };
                        // `response` is a proto3 message field, so a worker can leave it out.
                        response?.response.ok_or_else(|| {
                            buck2_error::buck2_error!(
                                ErrorTag::Tier0,
                                "Worker sent a response without a body for request {}",
                                id
                            )
                        })
                    }
                    _ = stream_closed_observer.while_alive() => {
                        receipt.outcome = WorkerRequestOutcome::StreamClosed;
                        Err(buck2_error::buck2_error!(ErrorTag::Tier0, "Stream closed while waiting for response"))
                    },
                }
            }
        }
    }

    async fn execute_with_retry(
        client: &mut worker_client::WorkerClient<Channel>,
        request: ExecuteCommand,
    ) -> buck2_error::Result<ExecuteResponse> {
        use tokio_retry::strategy::ExponentialBackoff;

        let retry_delays = ExponentialBackoff::from_millis(100)
            .max_delay(Duration::from_millis(500))
            .take(5);

        let mut last_err = None;
        for delay in std::iter::once(Duration::ZERO).chain(retry_delays) {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            match client.execute(request.clone()).await {
                Ok(response) => return Ok(response.into_inner()),
                Err(status) if status.code() == tonic::Code::Unavailable => {
                    tracing::debug!("Worker connection unavailable, retrying: {:?}", status);
                    last_err = Some(status);
                }
                Err(status) => return Err(status.into()),
            }
        }

        Err(last_err
            .expect("retry loop must have run at least once")
            .into())
    }
}

pub struct WorkerHandle {
    client: WorkerClient,
    child_exited_observer: Arc<dyn LivelinessObserver>,
    std_redirects: StdRedirectPaths,
    requests: Arc<parking_lot::Mutex<WorkerRequests>>,
    diagnostics: WorkerDiagnostics,
    /// Whether `exec_cmd` stopped waiting for a command that the worker may still be running.
    abandoned_command: AtomicBool,
}

impl WorkerHandle {
    fn new(
        client: WorkerClient,
        child_exited_observer: Arc<dyn LivelinessObserver>,
        std_redirects: StdRedirectPaths,
        liveliness_guard: LivelinessGuard,
        diagnostics: WorkerDiagnostics,
    ) -> Self {
        Self {
            client,
            child_exited_observer,
            std_redirects,
            requests: Arc::new(parking_lot::Mutex::new(WorkerRequests {
                liveliness_guard: Some(liveliness_guard),
                in_flight: 0,
                timed_out: 0,
            })),
            diagnostics,
            abandoned_command: AtomicBool::new(false),
        }
    }

    /// Whether the worker's process has exited.
    fn has_exited(&self) -> bool {
        self.child_exited_observer
            .while_alive()
            .now_or_never()
            .is_some()
    }

    /// Whether the worker may still be running a command that buck2 stopped waiting for: one
    /// that was cancelled or timed out. Only stopping the worker stops that command.
    fn has_abandoned_command(&self) -> bool {
        self.abandoned_command.load(Ordering::Relaxed)
    }

    /// Whether a request on the worker passed its timeout unanswered, so that the worker has
    /// been killed, or will be once no other request is in flight on it.
    fn is_to_be_killed(&self) -> bool {
        self.requests.lock().is_to_be_killed()
    }

    /// Counts a request that the caller is about to make, so that the worker is not killed
    /// before it is made. `None` if the worker is to be killed: the pool then starts another.
    pub fn begin_request(self: &Arc<Self>) -> Option<WorkerRequest> {
        let mut requests = self.requests.lock();
        if requests.is_to_be_killed() {
            return None;
        }
        requests.in_flight += 1;
        Some(WorkerRequest {
            worker: self.dupe(),
            in_flight: InFlightRequest {
                requests: Arc::downgrade(&self.requests),
                timed_out: false,
            },
        })
    }
}

/// The requests in flight on a worker, which decide when its process is killed. Killing it is
/// the only way to stop a request, and fails every other one.
struct WorkerRequests {
    /// Keeps the worker's process running; dropped to kill it.
    liveliness_guard: Option<LivelinessGuard>,
    /// How many requests are in flight: begun with [`WorkerHandle::begin_request`] and not yet
    /// ended, whether or not their callers still wait for them.
    in_flight: usize,
    /// How many of them have passed their timeout without an answer.
    timed_out: usize,
}

impl WorkerRequests {
    fn is_to_be_killed(&self) -> bool {
        self.timed_out > 0 || self.liveliness_guard.is_none()
    }

    /// Kills the worker's process once every request in flight on it has timed out.
    fn kill_if_all_timed_out(&mut self) {
        if self.timed_out > 0 && self.timed_out == self.in_flight {
            drop(self.liveliness_guard.take());
        }
    }
}

/// One request to a worker, from [`WorkerHandle::begin_request`] until it is dropped.
struct InFlightRequest {
    /// Weak, so that a request does not keep the worker of a dropped handle running.
    requests: Weak<parking_lot::Mutex<WorkerRequests>>,
    timed_out: bool,
}

impl InFlightRequest {
    /// The request's timeout passed without an answer. The worker is killed to stop it, once
    /// every other request in flight on it has ended or timed out as well.
    fn set_timed_out(&mut self) {
        self.timed_out = true;
        // A dropped handle has killed the worker already.
        if let Some(requests) = self.requests.upgrade() {
            let mut requests = requests.lock();
            requests.timed_out += 1;
            requests.kill_if_all_timed_out();
        }
    }
}

impl Drop for InFlightRequest {
    fn drop(&mut self) {
        if let Some(requests) = self.requests.upgrade() {
            let mut requests = requests.lock();
            requests.in_flight -= 1;
            if self.timed_out {
                requests.timed_out -= 1;
            }
            requests.kill_if_all_timed_out();
        }
    }
}

/// How a request to a worker ended.
enum WorkerRequestEnd {
    Response(buck2_error::Result<ExecuteResponse>),
    WorkerExited,
    /// The request's timeout passed without an answer, and the worker has since answered or
    /// exited.
    TimedOut(Duration),
}

/// Marks a worker as running an abandoned command when dropped before [`PendingCommand::answered`].
struct PendingCommand<'a> {
    abandoned_command: &'a AtomicBool,
    answered: bool,
}

impl PendingCommand<'_> {
    fn answered(&mut self) {
        self.answered = true;
    }
}

impl Drop for PendingCommand<'_> {
    fn drop(&mut self) {
        if !self.answered {
            self.abandoned_command.store(true, Ordering::Relaxed);
        }
    }
}

impl Drop for WorkerHandle {
    fn drop(&mut self) {
        self.diagnostics.handle_drop_start();
    }
}

#[cfg(unix)]
fn env_entries(env: &[(OsString, OsString)]) -> Vec<EnvironmentEntry> {
    use std::os::unix::ffi::OsStrExt;
    env.iter()
        .map(|(k, v)| EnvironmentEntry {
            key: k.as_bytes().into(),
            value: v.as_bytes().into(),
        })
        .collect()
}

#[cfg(not(unix))]
fn env_entries(_env: &[(OsString, OsString)]) -> Vec<EnvironmentEntry> {
    unreachable!("worker should not exist off unix")
}

/// How long buck2 waits past a command's timeout before enforcing it itself.
///
/// The worker receives the timeout unchanged and is expected to enforce it:
/// killing the command, collecting its stderr and answering with
/// `timed_out_after_s`. That response is the better diagnostic, so buck2's own
/// backstop deliberately comes second and only fires when the worker does not
/// answer at all. Short because it only has to cover a kill and a reply, not
/// the command itself.
const WORKER_TIMEOUT_GRACE: Duration = Duration::from_secs(5);

/// A request that an action is about to make to a worker. It is in flight from
/// [`WorkerHandle::begin_request`] on, so that the worker is not killed before it is made.
pub struct WorkerRequest {
    worker: Arc<WorkerHandle>,
    in_flight: InFlightRequest,
}

impl WorkerRequest {
    /// Send a command to the worker and wait for its response.
    ///
    /// A worker cannot be told to stop a command, so the request is not this
    /// call's to end: it goes on until the worker has answered or exited, or
    /// the request itself has failed, also after this call has returned early
    /// or been dropped. Until then it keeps `held`, which is what the caller
    /// holds for the command to run under: the leases over its inputs and
    /// outputs. A request that fails, as when the connection to the worker
    /// breaks, does not show that the worker has stopped running the command.
    ///
    /// Returns early, without a response, if `liveliness_observer` stops being
    /// alive (cancellation, or `--overall-timeout` expiring). The worker may
    /// then still be running the command and writing its outputs. `held`
    /// covers them where the materializer makes whoever next asks for those
    /// paths wait.
    ///
    /// If `timeout` passes without the worker enforcing it, the worker's
    /// process is killed, which fails everything else it is running, so that
    /// waits until every other request in flight on it has ended or timed
    /// out as well. This returns `TimedOut` once the worker has answered or
    /// exited: it is then no longer running the command.
    pub async fn exec_cmd(
        self,
        args: &[String],
        env: Vec<(OsString, OsString)>,
        timeout: Option<Duration>,
        liveliness_observer: &dyn LivelinessObserver,
        held: Arc<dyn Any + Send + Sync>,
    ) -> CommandResult {
        let Self {
            worker,
            mut in_flight,
        } = self;
        tracing::info!(
            "Sending worker command:\nExecuteCommand {{ argv: {:?}, env: {:?} }}\n",
            args,
            env,
        );
        let argv: Vec<Vec<u8>> = args.iter().map(|s| s.as_str().into()).collect();
        let env: Vec<EnvironmentEntry> = env_entries(&env);

        let request = ExecuteCommand {
            argv,
            env,
            // Whole seconds on the wire: round up rather than down to 0.
            timeout_s: timeout.map(|t| t.as_secs() + u64::from(t.subsec_nanos() > 0)),
        };

        // The worker has the same deadline and is expected to reach it first,
        // answering with the command's stderr. This only fires when it does not,
        // hence the grace: the result then carries no output, but a reported
        // timeout beats waiting for an answer forever. It reports the timeout
        // that was exceeded, not the grace-extended wait.
        let timeout_backstop = async move {
            match timeout {
                Some(timeout) => {
                    tokio::time::sleep(timeout.saturating_add(WORKER_TIMEOUT_GRACE)).await;
                    timeout
                }
                None => std::future::pending().await,
            }
        };

        let mut pending = PendingCommand {
            abandoned_command: &worker.abandoned_command,
            answered: false,
        };
        let mut client = worker.client.clone();
        let child_exited_observer = worker.child_exited_observer.dupe();
        // A task of its own, so that the request goes on after this call has
        // stopped waiting for it.
        let request = tokio::spawn(async move {
            let _held = held;
            let execute = client.execute(request);
            tokio::pin!(execute);
            let timeout = tokio::select! {
                // A real response beats the exit of a worker that answered first,
                // and both beat a timeout that passed at the same moment.
                biased;

                response = &mut execute => return WorkerRequestEnd::Response(response),
                _ = child_exited_observer.while_alive() => return WorkerRequestEnd::WorkerExited,
                timeout = timeout_backstop => timeout,
            };
            in_flight.set_timed_out();
            tokio::select! {
                biased;

                // A request that fails does not show that the worker has stopped
                // running the command, so only its exit does then.
                Ok(_) = &mut execute => {}
                _ = child_exited_observer.while_alive() => {}
            }
            WorkerRequestEnd::TimedOut(timeout)
        });

        let (status, stdout, stderr) = tokio::select! {
            // Ordered most-informative first, because the default random order
            // would sometimes discard the better outcome. How the request ended
            // beats everything: a real response, or worker death, which names the
            // worker's stdout/stderr logs and so says *why* the command ended;
            // this command blowing its own budget is more specific than the whole
            // run going away.
            biased;

            end = request => {
                // A request that did not run to its end says nothing of the worker.
                if end.is_ok() {
                    pending.answered();
                }
                match end {
                    Ok(WorkerRequestEnd::Response(Ok(exec_response))) => {
                        tracing::info!("Worker response:\n{:?}\n", exec_response);
                        if let Some(timeout) = exec_response.timed_out_after_s {
                            (
                                GatherOutputStatus::TimedOut(Duration::from_secs(timeout)),
                                vec![],
                                exec_response.stderr.into(),
                            )
                        } else {
                            (
                                GatherOutputStatus::Finished {
                                    exit_code: exec_response.exit_code,
                                    execution_stats: None,
                                },
                                vec![],
                                exec_response.stderr.into(),
                            )
                        }
                    }
                    Ok(WorkerRequestEnd::Response(Err(err))) => {
                        (
                            GatherOutputStatus::SpawnFailed(format!(
                                "Error sending ExecuteCommand to worker: {:?}, see worker logs:\n{}\n{}",
                                err, worker.std_redirects.stdout, worker.std_redirects.stderr,
                            )),
                            vec![],
                            vec![],
                        )
                    }
                    Ok(WorkerRequestEnd::TimedOut(timeout)) => {
                        (GatherOutputStatus::TimedOut(timeout), vec![], vec![])
                    }
                    Ok(WorkerRequestEnd::WorkerExited) => {
                        (
                            GatherOutputStatus::SpawnFailed(format!(
                                "Worker exited while running command, see worker logs:\n{}\n{}",
                                worker.std_redirects.stdout, worker.std_redirects.stderr,
                            )),
                            vec![],
                            vec![],
                        )
                    }
                    Err(err) => {
                        (
                            GatherOutputStatus::SpawnFailed(format!(
                                "Worker request did not run to its end: {err}"
                            )),
                            vec![],
                            vec![],
                        )
                    }
                }
            }
            _ = liveliness_observer.while_alive() => {
                (GatherOutputStatus::Cancelled, vec![], vec![])
            }
        };

        CommandResult {
            status,
            stdout,
            stderr,
            cgroup_result: None,
            orphan_processes: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::AtomicU32;
    use std::sync::atomic::Ordering;

    use buck2_worker_proto::ExecuteCommand;
    use buck2_worker_proto::ExecuteEvent;
    use buck2_worker_proto::ExecuteResponse;
    use buck2_worker_proto::worker_client;
    use buck2_worker_proto::worker_server::Worker;
    use buck2_worker_proto::worker_server::WorkerServer;
    use tonic::Request;
    use tonic::Response;
    use tonic::Status;
    use tonic::transport::Channel;
    use tonic::transport::Server;

    use super::WorkerClient;

    pub(super) struct MockWorker {
        pub(super) attempts: Arc<AtomicU32>,
        pub(super) fail_until: u32,
        pub(super) fail_code: tonic::Code,
    }

    #[tonic::async_trait]
    impl Worker for MockWorker {
        async fn execute(
            &self,
            _req: Request<ExecuteCommand>,
        ) -> Result<Response<ExecuteResponse>, Status> {
            let n = self.attempts.fetch_add(1, Ordering::SeqCst);
            if n < self.fail_until {
                Err(Status::new(self.fail_code, "test error"))
            } else {
                Ok(Response::new(ExecuteResponse {
                    exit_code: 0,
                    stderr: String::new(),
                    timed_out_after_s: None,
                }))
            }
        }

        async fn exec(
            &self,
            _req: Request<tonic::Streaming<ExecuteEvent>>,
        ) -> Result<Response<ExecuteResponse>, Status> {
            unimplemented!()
        }
    }

    /// Serve `worker` on a loopback port and return a client connected to it.
    pub(super) async fn start_server<W: Worker + 'static>(
        worker: W,
    ) -> (
        worker_client::WorkerClient<Channel>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            Server::builder()
                .add_service(WorkerServer::new(worker))
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
                .await
                .unwrap();
        });
        let client = worker_client::WorkerClient::connect(format!("http://{}", addr))
            .await
            .unwrap();
        (client, handle)
    }

    fn empty_request() -> ExecuteCommand {
        ExecuteCommand {
            argv: vec![],
            env: vec![],
            timeout_s: None,
        }
    }

    #[tokio::test]
    async fn test_retry_succeeds_immediately() {
        let attempts = Arc::new(AtomicU32::new(0));
        let (mut client, _server) = start_server(MockWorker {
            attempts: attempts.clone(),
            fail_until: 0,
            fail_code: tonic::Code::Unavailable,
        })
        .await;
        let result = WorkerClient::execute_with_retry(&mut client, empty_request()).await;
        assert!(result.is_ok());
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn test_retry_recovers_after_transient_unavailable() {
        let attempts = Arc::new(AtomicU32::new(0));
        let (mut client, _server) = start_server(MockWorker {
            attempts: attempts.clone(),
            fail_until: 1,
            fail_code: tonic::Code::Unavailable,
        })
        .await;
        let result = WorkerClient::execute_with_retry(&mut client, empty_request()).await;
        assert!(result.is_ok());
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn test_retry_does_not_retry_non_unavailable_errors() {
        let attempts = Arc::new(AtomicU32::new(0));
        let (mut client, _server) = start_server(MockWorker {
            attempts: attempts.clone(),
            fail_until: 100,
            fail_code: tonic::Code::Internal,
        })
        .await;
        let result = WorkerClient::execute_with_retry(&mut client, empty_request()).await;
        assert!(result.is_err());
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            1,
            "non-Unavailable errors must not be retried"
        );
    }

    #[tokio::test]
    async fn test_retry_gives_up_after_max_retries() {
        let attempts = Arc::new(AtomicU32::new(0));
        let (mut client, _server) = start_server(MockWorker {
            attempts: attempts.clone(),
            fail_until: 100,
            fail_code: tonic::Code::Unavailable,
        })
        .await;
        let result = WorkerClient::execute_with_retry(&mut client, empty_request()).await;
        assert!(result.is_err());
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            6,
            "initial attempt + 5 retries"
        );
    }
}

/// Tests that drive a [`WorkerHandle`].
///
/// Unix-only, because workers are: `spawn_via_forkserver` and `env_entries` are
/// both `unreachable!()` off unix, and `AbsNormPathBuf` rejects the `/tmp` paths
/// these use. Kept apart from `tests` so neither needs per-item `cfg` attributes.
#[cfg(all(test, unix))]
mod worker_handle_tests {
    use std::fmt::Debug;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicU32;
    use std::sync::atomic::AtomicU64;
    use std::sync::atomic::Ordering;
    use std::task::Context;
    use std::task::Poll;
    use std::time::Duration;

    use buck2_common::liveliness_observer::LivelinessGuard;
    use buck2_common::liveliness_observer::LivelinessObserver;
    use buck2_common::liveliness_observer::NoopLivelinessObserver;
    use buck2_execute_local::GatherOutputStatus;
    use buck2_execute_local::StdRedirectPaths;
    use buck2_fs::paths::abs_norm_path::AbsNormPathBuf;
    use buck2_hash::BuckMutMap;
    use buck2_worker_proto::ExecuteCommand;
    use buck2_worker_proto::ExecuteCommandStream;
    use buck2_worker_proto::ExecuteEvent;
    use buck2_worker_proto::ExecuteResponse;
    use buck2_worker_proto::ExecuteResponseStream;
    use buck2_worker_proto::worker_client;
    use buck2_worker_proto::worker_server::Worker;
    use buck2_worker_proto::worker_streaming_server::WorkerStreaming;
    use buck2_worker_proto::worker_streaming_server::WorkerStreamingServer;
    use dupe::Dupe;
    use futures::Stream;
    use futures::StreamExt;
    use futures::task::noop_waker_ref;
    use tokio::sync::Notify;
    use tonic::Request;
    use tonic::Response;
    use tonic::Status;
    use tonic::transport::Channel;
    use tonic::transport::Server;
    use tracing::Event;
    use tracing::Metadata;
    use tracing::Subscriber;
    use tracing::field::Field;
    use tracing::field::Visit;
    use tracing::span::Attributes;
    use tracing::span::Id;
    use tracing::span::Record;
    use tracing::subscriber::Interest;

    use super::WORKER_TIMEOUT_GRACE;
    use super::WorkerClient;
    use super::WorkerDiagnostics;
    use super::WorkerHandle;
    use super::WorkerRequest;
    use super::WorkerResponseReader;
    use super::WorkerResponseWaiters;
    use super::tests::MockWorker;
    use super::tests::start_server;

    /// A worker that accepts the request and then never answers — the shape that
    /// pins a buck2 command for the whole of its Sandcastle step.
    struct HangingWorker;

    #[tonic::async_trait]
    impl Worker for HangingWorker {
        async fn execute(
            &self,
            _req: Request<ExecuteCommand>,
        ) -> Result<Response<ExecuteResponse>, Status> {
            // `pending`, not `sleep`: must hang even under a paused clock.
            std::future::pending().await
        }

        async fn exec(
            &self,
            _req: Request<tonic::Streaming<ExecuteEvent>>,
        ) -> Result<Response<ExecuteResponse>, Status> {
            unimplemented!()
        }
    }

    /// A `WorkerHandle` over `client`, with a live child so the
    /// `child_exited_observer` arm of `exec_cmd` cannot fire — leaving the arm
    /// under test racing only the worker's response.
    fn worker_handle(
        client: worker_client::WorkerClient<Channel>,
    ) -> (Arc<WorkerHandle>, LivelinessGuard) {
        let (child_exited_observer, child_alive_guard) = LivelinessGuard::create();
        let (_, handle_guard) = LivelinessGuard::create();
        let path = |name: &str| {
            AbsNormPathBuf::from(format!("/tmp/buck2_worker_test/{name}")).expect("absolute path")
        };
        let handle = WorkerHandle::new(
            WorkerClient::Single(client),
            child_exited_observer,
            StdRedirectPaths {
                stdout: path("stdout"),
                stderr: path("stderr"),
            },
            handle_guard,
            WorkerDiagnostics::new(),
        );
        (Arc::new(handle), child_alive_guard)
    }

    /// A request about to be made to `handle`, which is not to be killed.
    fn request(handle: &Arc<WorkerHandle>) -> WorkerRequest {
        handle.begin_request().expect("the worker takes requests")
    }

    /// A `WorkerHandle` over `client` whose process can be killed: the observer is not alive
    /// once it has been, and it has exited once the guard is dropped.
    fn killable_worker_handle(
        client: worker_client::WorkerClient<Channel>,
    ) -> (
        Arc<WorkerHandle>,
        Arc<dyn LivelinessObserver>,
        LivelinessGuard,
    ) {
        let (child_exited_observer, child_alive_guard) = LivelinessGuard::create();
        let (killed_observer, process_guard) = LivelinessGuard::create();
        let path = |name: &str| {
            AbsNormPathBuf::from(format!("/tmp/buck2_worker_test/{name}")).expect("absolute path")
        };
        let handle = WorkerHandle::new(
            WorkerClient::Single(client),
            child_exited_observer,
            StdRedirectPaths {
                stdout: path("stdout"),
                stderr: path("stderr"),
            },
            process_guard,
            WorkerDiagnostics::new(),
        );
        (Arc::new(handle), killed_observer, child_alive_guard)
    }

    #[tokio::test]
    async fn test_exec_cmd_returns_cancelled_when_liveliness_expires() {
        // `--overall-timeout` firing (or any cancellation) must get the command
        // back. Without the liveliness arm this call never returns and the whole
        // buck2 command hangs until its caller SIGKILLs it.
        let (client, _server) = start_server(HangingWorker).await;
        let (handle, _child_alive) = worker_handle(client);

        let (cancelled_observer, guard) = LivelinessGuard::create();
        drop(guard);

        let result = request(&handle)
            .exec_cmd(&[], vec![], None, cancelled_observer.as_ref(), Arc::new(()))
            .await;

        assert!(
            matches!(result.status, GatherOutputStatus::Cancelled),
            "expected Cancelled, got {:?}",
            result.status
        );
        assert!(
            handle.has_abandoned_command(),
            "the worker may still be running the cancelled command"
        );
    }

    #[tokio::test]
    async fn test_dropping_exec_cmd_abandons_the_command() {
        // A cancelled buck2 command drops its actions' futures without reaching any `select!` arm.
        let (client, _server) = start_server(HangingWorker).await;
        let (handle, _child_alive) = worker_handle(client);
        let (observer, _alive_guard) = LivelinessGuard::create();

        let exec = request(&handle).exec_cmd(&[], vec![], None, observer.as_ref(), Arc::new(()));
        assert!(
            tokio::time::timeout(Duration::from_millis(100), exec)
                .await
                .is_err(),
            "the worker never answers"
        );
        assert!(handle.has_abandoned_command());
    }

    #[tokio::test]
    async fn test_exec_cmd_returns_the_response_while_the_observer_is_alive() {
        // The counterpart to the test above: while the command is still alive the
        // liveliness arm must not fire, and a worker that answers must have its
        // answer returned. Without this, an arm that resolved eagerly — or a
        // `while_alive()` that reported dead immediately — would pass the suite.
        let attempts = Arc::new(AtomicU32::new(0));
        let (client, _server) = start_server(MockWorker {
            attempts,
            fail_until: 0,
            fail_code: tonic::Code::Unavailable,
        })
        .await;
        let (handle, _child_alive) = worker_handle(client);

        let (observer, _alive_guard) = LivelinessGuard::create();

        let result = request(&handle)
            .exec_cmd(&[], vec![], None, observer.as_ref(), Arc::new(()))
            .await;

        assert!(
            matches!(
                result.status,
                GatherOutputStatus::Finished { exit_code: 0, .. }
            ),
            "expected the worker's response, got {:?}",
            result.status
        );
    }

    /// A worker that says when it has a request and answers it when told to.
    struct ToldWorker {
        started: Arc<Notify>,
        answer: Arc<Notify>,
    }

    #[tonic::async_trait]
    impl Worker for ToldWorker {
        async fn execute(
            &self,
            _req: Request<ExecuteCommand>,
        ) -> Result<Response<ExecuteResponse>, Status> {
            self.started.notify_one();
            self.answer.notified().await;
            Ok(Response::new(ExecuteResponse {
                exit_code: 0,
                stderr: String::new(),
                timed_out_after_s: None,
            }))
        }

        async fn exec(
            &self,
            _req: Request<tonic::Streaming<ExecuteEvent>>,
        ) -> Result<Response<ExecuteResponse>, Status> {
            unimplemented!()
        }
    }

    /// Returns once the test is the only holder of `held`.
    async fn released(held: &Arc<()>) {
        let released = async {
            while Arc::strong_count(held) > 1 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(60), released)
            .await
            .expect("the request still holds what it was given");
    }

    /// Sends `handle` a command and stops waiting for it at once, as the caller of `exec_cmd`
    /// may. Returns what the request was given to hold.
    async fn abandoned_request(handle: &Arc<WorkerHandle>) -> Arc<()> {
        let held = Arc::new(());

        let observer = NoopLivelinessObserver::create();
        let request = request(&handle).exec_cmd(&[], vec![], None, observer.as_ref(), held.dupe());
        futures::pin_mut!(request);
        assert!(futures::poll!(&mut request).is_pending());
        held
    }

    #[tokio::test]
    async fn test_abandoned_request_holds_until_the_worker_answers() {
        let started = Arc::new(Notify::new());
        let answer = Arc::new(Notify::new());
        let (client, _server) = start_server(ToldWorker {
            started: started.dupe(),
            answer: answer.dupe(),
        })
        .await;
        let (handle, _child_alive) = worker_handle(client);

        let held = abandoned_request(&handle).await;

        // The worker still gets the command, and runs it with nothing waiting for the answer.
        tokio::time::timeout(Duration::from_secs(60), started.notified())
            .await
            .expect("the worker never got the command");
        assert_eq!(Arc::strong_count(&held), 2);

        answer.notify_one();
        released(&held).await;
    }

    #[tokio::test]
    async fn test_abandoned_request_holds_until_the_worker_exits() {
        let (client, _server) = start_server(HangingWorker).await;
        let (handle, child_alive) = worker_handle(client);

        let held = abandoned_request(&handle).await;
        assert_eq!(Arc::strong_count(&held), 2);

        drop(child_alive);
        released(&held).await;
    }

    #[tokio::test]
    async fn test_cancelled_request_holds_until_the_worker_answers() {
        let started = Arc::new(Notify::new());
        let answer = Arc::new(Notify::new());
        let (client, _server) = start_server(ToldWorker {
            started: started.dupe(),
            answer: answer.dupe(),
        })
        .await;
        let (handle, _child_alive) = worker_handle(client);
        let (command_observer, command_guard) = LivelinessGuard::create();
        let held = Arc::new(());

        let request =
            request(&handle).exec_cmd(&[], vec![], None, command_observer.as_ref(), held.dupe());
        futures::pin_mut!(request);
        assert!(futures::poll!(&mut request).is_pending());
        tokio::time::timeout(Duration::from_secs(60), started.notified())
            .await
            .expect("the worker never got the command");

        drop(command_guard);
        let result = request.await;
        assert!(
            matches!(result.status, GatherOutputStatus::Cancelled),
            "expected Cancelled, got {:?}",
            result.status
        );
        // The worker goes on running the command, with nothing waiting for the answer.
        assert_eq!(Arc::strong_count(&held), 2);

        answer.notify_one();
        released(&held).await;
    }

    /// A worker that says which request it has, by its first argument, and answers the one
    /// named `answered` when told to. It never answers another.
    struct NamedWorker {
        started: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
        answer: Arc<Notify>,
    }

    #[tonic::async_trait]
    impl Worker for NamedWorker {
        async fn execute(
            &self,
            req: Request<ExecuteCommand>,
        ) -> Result<Response<ExecuteResponse>, Status> {
            let name = req.into_inner().argv.into_iter().next().unwrap_or_default();
            let answered = name == b"answered";
            // The test may have ended.
            let _ignored = self.started.send(name);
            if !answered {
                std::future::pending::<()>().await;
            }
            self.answer.notified().await;
            Ok(Response::new(ExecuteResponse {
                exit_code: 0,
                stderr: String::new(),
                timed_out_after_s: None,
            }))
        }

        async fn exec(
            &self,
            _req: Request<tonic::Streaming<ExecuteEvent>>,
        ) -> Result<Response<ExecuteResponse>, Status> {
            unimplemented!()
        }
    }

    /// A worker to send two requests: `answered`, which it answers when `answer` is notified,
    /// and another, which it never answers.
    struct TwoRequests {
        handle: Arc<WorkerHandle>,
        /// Not alive once the worker's process has been killed.
        killed: Arc<dyn LivelinessObserver>,
        /// Dropped to let the killed process exit.
        child_alive: LivelinessGuard,
        answer: Arc<Notify>,
        _server: tokio::task::JoinHandle<()>,
    }

    impl TwoRequests {
        /// The worker, and what it sends the name of each request it gets on.
        async fn new() -> (Self, tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>) {
            let (started_tx, started) = tokio::sync::mpsc::unbounded_channel();
            let answer = Arc::new(Notify::new());
            let (client, server) = start_server(NamedWorker {
                started: started_tx,
                answer: answer.dupe(),
            })
            .await;
            let (handle, killed, child_alive) = killable_worker_handle(client);
            let worker = Self {
                handle,
                killed,
                child_alive,
                answer,
                _server: server,
            };
            (worker, started)
        }

        /// Returns once `count` requests in flight on the worker have timed out.
        async fn timed_out(&self, count: usize) {
            let counted = async {
                while self.handle.requests.lock().timed_out != count {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            };
            tokio::time::timeout(Duration::from_secs(60), counted)
                .await
                .expect("the worker never had that many timed-out requests");
        }
    }

    /// Waits for the worker to have both requests.
    async fn both_started(started: &mut tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>) {
        for _ in 0..2 {
            tokio::time::timeout(Duration::from_secs(60), started.recv())
                .await
                .expect("the worker never got both commands");
        }
    }

    const TIMEOUT: Duration = Duration::from_secs(60);

    /// Lets a request's timeout and the grace after it pass at once. The clock runs again
    /// afterwards: a paused one jumps to the next timer whenever a test waits for the worker's
    /// server.
    async fn pass_timeout() {
        tokio::time::pause();
        tokio::time::advance(TIMEOUT + WORKER_TIMEOUT_GRACE).await;
        tokio::time::resume();
    }

    #[tokio::test]
    async fn test_timed_out_request_kills_the_worker_once_no_other_is_in_flight() {
        let (worker, mut started) = TwoRequests::new().await;
        let (unanswered, answered) = (["unanswered".to_owned()], ["answered".to_owned()]);
        let observer = NoopLivelinessObserver::create();

        let timed_out = request(&worker.handle).exec_cmd(
            &unanswered,
            vec![],
            Some(TIMEOUT),
            observer.as_ref(),
            Arc::new(()),
        );
        let other = request(&worker.handle).exec_cmd(
            &answered,
            vec![],
            None,
            observer.as_ref(),
            Arc::new(()),
        );
        futures::pin_mut!(timed_out);
        futures::pin_mut!(other);
        assert!(futures::poll!(&mut timed_out).is_pending());
        assert!(futures::poll!(&mut other).is_pending());
        both_started(&mut started).await;

        pass_timeout().await;
        worker.timed_out(1).await;
        assert!(
            worker.killed.is_alive().await,
            "killed the worker while another request was in flight on it"
        );
        assert!(futures::poll!(&mut timed_out).is_pending());

        worker.answer.notify_one();
        let result = other.await;
        assert!(
            matches!(
                result.status,
                GatherOutputStatus::Finished { exit_code: 0, .. }
            ),
            "expected the worker's response, got {:?}",
            result.status
        );

        // Only the timed-out request is left in flight.
        tokio::time::timeout(Duration::from_secs(60), worker.killed.while_alive())
            .await
            .expect("the worker was not killed");
        assert!(
            futures::poll!(&mut timed_out).is_pending(),
            "returned before the worker exited"
        );
        drop(worker.child_alive);
        let result = timed_out.await;
        assert!(
            matches!(result.status, GatherOutputStatus::TimedOut(d) if d == TIMEOUT),
            "expected TimedOut({TIMEOUT:?}), got {:?}",
            result.status
        );
    }

    #[tokio::test]
    async fn test_timed_out_request_answered_late_leaves_the_worker_running() {
        let (worker, mut started) = TwoRequests::new().await;
        let (unanswered, answered) = (["unanswered".to_owned()], ["answered".to_owned()]);
        let observer = NoopLivelinessObserver::create();

        let other = request(&worker.handle).exec_cmd(
            &unanswered,
            vec![],
            None,
            observer.as_ref(),
            Arc::new(()),
        );
        let timed_out = request(&worker.handle).exec_cmd(
            &answered,
            vec![],
            Some(TIMEOUT),
            observer.as_ref(),
            Arc::new(()),
        );
        futures::pin_mut!(other);
        futures::pin_mut!(timed_out);
        assert!(futures::poll!(&mut other).is_pending());
        assert!(futures::poll!(&mut timed_out).is_pending());
        both_started(&mut started).await;

        pass_timeout().await;
        worker.timed_out(1).await;

        // The worker is no longer running a command whose timeout passed.
        worker.answer.notify_one();
        let result = timed_out.await;
        assert!(
            matches!(result.status, GatherOutputStatus::TimedOut(d) if d == TIMEOUT),
            "expected TimedOut({TIMEOUT:?}), got {:?}",
            result.status
        );
        assert!(!worker.handle.is_to_be_killed());
        assert!(worker.killed.is_alive().await);
        assert!(futures::poll!(&mut other).is_pending());
    }

    #[tokio::test]
    async fn test_begun_request_holds_off_the_kill() {
        let (worker, mut started) = TwoRequests::new().await;
        let (unanswered, answered) = (["unanswered".to_owned()], ["answered".to_owned()]);
        let observer = NoopLivelinessObserver::create();

        // An action takes the worker for a request, and the timeout of another request passes
        // before the action makes its own.
        let begun = request(&worker.handle);
        let timed_out = request(&worker.handle).exec_cmd(
            &unanswered,
            vec![],
            Some(TIMEOUT),
            observer.as_ref(),
            Arc::new(()),
        );
        futures::pin_mut!(timed_out);
        assert!(futures::poll!(&mut timed_out).is_pending());
        tokio::time::timeout(Duration::from_secs(60), started.recv())
            .await
            .expect("the worker never got the command");

        pass_timeout().await;
        worker.timed_out(1).await;
        assert!(
            worker.killed.is_alive().await,
            "killed the worker that an action had taken for a request"
        );
        assert!(
            worker.handle.begin_request().is_none(),
            "another request would hold off the worker's kill"
        );

        let begun = begun.exec_cmd(&answered, vec![], None, observer.as_ref(), Arc::new(()));
        worker.answer.notify_one();
        let result = begun.await;
        assert!(
            matches!(
                result.status,
                GatherOutputStatus::Finished { exit_code: 0, .. }
            ),
            "expected the worker's response, got {:?}",
            result.status
        );
        tokio::time::timeout(Duration::from_secs(60), worker.killed.while_alive())
            .await
            .expect("the worker was not killed");
    }

    #[tokio::test]
    async fn test_answered_request_holds_nothing() {
        let (client, _server) = start_server(MockWorker {
            attempts: Arc::new(AtomicU32::new(0)),
            fail_until: 0,
            fail_code: tonic::Code::Unavailable,
        })
        .await;
        let (handle, _child_alive) = worker_handle(client);
        let (observer, _alive_guard) = LivelinessGuard::create();
        let held = Arc::new(());

        let result = request(&handle)
            .exec_cmd(&[], vec![], None, observer.as_ref(), held.dupe())
            .await;

        assert!(
            matches!(
                result.status,
                GatherOutputStatus::Finished { exit_code: 0, .. }
            ),
            "expected the worker's response, got {:?}",
            result.status
        );
        assert!(!handle.has_abandoned_command(), "the worker answered");
        assert_eq!(Arc::strong_count(&held), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn test_exec_cmd_times_out_when_worker_never_responds() {
        // `timeout_s` is only advisory to the worker, so buck2 has to enforce it
        // too — otherwise a worker that never replies (e.g. one blocked acquiring
        // a device) outlives every timeout in the stack, including the tpx
        // listing timeout that should have ended the command minutes earlier.
        let (client, _server) = start_server(HangingWorker).await;
        let (handle, killed, child_alive) = killable_worker_handle(client);
        // The process exits as soon as it is killed.
        tokio::spawn(async move {
            killed.while_alive().await;
            drop(child_alive);
        });

        let timeout = Duration::from_secs(60);
        let result = request(&handle)
            .exec_cmd(
                &[],
                vec![],
                Some(timeout),
                NoopLivelinessObserver::create().as_ref(),
                Arc::new(()),
            )
            .await;

        assert!(
            matches!(result.status, GatherOutputStatus::TimedOut(d) if d == timeout),
            "expected TimedOut({timeout:?}), got {:?}",
            result.status
        );
        assert!(
            !handle.has_abandoned_command(),
            "the worker has exited, so it is not running the command"
        );
    }

    /// Records the `timeout_s` it was handed, then answers successfully.
    struct TimeoutRecordingWorker {
        seen_timeout_s: Arc<AtomicU64>,
    }

    #[tonic::async_trait]
    impl Worker for TimeoutRecordingWorker {
        async fn execute(
            &self,
            req: Request<ExecuteCommand>,
        ) -> Result<Response<ExecuteResponse>, Status> {
            self.seen_timeout_s
                .store(req.into_inner().timeout_s.unwrap_or(0), Ordering::SeqCst);
            Ok(Response::new(ExecuteResponse {
                exit_code: 0,
                stderr: String::new(),
                timed_out_after_s: None,
            }))
        }

        async fn exec(
            &self,
            _req: Request<tonic::Streaming<ExecuteEvent>>,
        ) -> Result<Response<ExecuteResponse>, Status> {
            unimplemented!()
        }
    }

    #[tokio::test]
    async fn test_exec_cmd_sends_the_worker_the_configured_timeout() {
        // The worker enforces the timeout it is given, and buck2's backstop only
        // covers the case where it does not answer at all. So the worker has to see
        // the configured value exactly -- buck2 buys itself room by waiting longer,
        // not by asking for less.
        let seen_timeout_s = Arc::new(AtomicU64::new(0));
        let (client, _server) = start_server(TimeoutRecordingWorker {
            seen_timeout_s: seen_timeout_s.clone(),
        })
        .await;
        let (handle, _child_alive) = worker_handle(client);
        let (observer, _alive_guard) = LivelinessGuard::create();

        let timeout = Duration::from_secs(60);
        request(&handle)
            .exec_cmd(&[], vec![], Some(timeout), observer.as_ref(), Arc::new(()))
            .await;

        assert_eq!(
            seen_timeout_s.load(Ordering::SeqCst),
            timeout.as_secs(),
            "the worker must be given the timeout unchanged"
        );
    }

    type ResponseStream =
        Pin<Box<dyn Stream<Item = Result<ExecuteResponseStream, Status>> + Send + 'static>>;

    /// Answers every request with its id but no `response` body.
    struct NoBodyStreamingWorker;

    #[tonic::async_trait]
    impl WorkerStreaming for NoBodyStreamingWorker {
        type ExecuteStreamStream = ResponseStream;

        async fn execute_stream(
            &self,
            req: Request<tonic::Streaming<ExecuteCommandStream>>,
        ) -> Result<Response<Self::ExecuteStreamStream>, Status> {
            let out = req.into_inner().map(|r| {
                r.map(|c| ExecuteResponseStream {
                    response: None,
                    id: c.id,
                })
            });
            Ok(Response::new(Box::pin(out)))
        }
    }

    fn no_body_request() -> ExecuteCommand {
        ExecuteCommand {
            argv: vec![],
            env: vec![],
            timeout_s: None,
        }
    }

    async fn start_streaming_server<W: WorkerStreaming>(
        worker: W,
    ) -> (Channel, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            Server::builder()
                .add_service(WorkerStreamingServer::new(worker))
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
                .await
                .unwrap();
        });
        let channel = Channel::from_shared(format!("http://{addr}"))
            .unwrap()
            .connect()
            .await
            .unwrap();
        (channel, handle)
    }

    /// A streaming worker response without a `response` body fails the command with an error
    /// naming the request.
    #[tokio::test]
    async fn test_streaming_response_without_body_is_an_error() {
        let (channel, _server) = start_streaming_server(NoBodyStreamingWorker).await;
        let mut client = WorkerClient::stream(channel, WorkerDiagnostics::new())
            .await
            .unwrap();
        let err = client.execute(no_body_request()).await.err().unwrap();
        assert!(
            format!("{err:#}").contains("Worker sent a response without a body for request"),
            "{err:#}"
        );
    }

    async fn timeout_seen_by_worker(ms: u64) -> u64 {
        let seen_timeout_s = Arc::new(AtomicU64::new(12345));
        let (client, _server) = start_server(TimeoutRecordingWorker {
            seen_timeout_s: seen_timeout_s.clone(),
        })
        .await;
        let (handle, _child_alive) = worker_handle(client);
        let (observer, _alive_guard) = LivelinessGuard::create();
        request(&handle)
            .exec_cmd(
                &[],
                vec![],
                Some(Duration::from_millis(ms)),
                observer.as_ref(),
                Arc::new(()),
            )
            .await;
        seen_timeout_s.load(Ordering::SeqCst)
    }

    /// A timeout with a fractional second is rounded up for the worker, never down to 0.
    #[tokio::test]
    async fn test_subsecond_timeout_is_rounded_up_for_the_worker() {
        assert_eq!(timeout_seen_by_worker(1500).await, 2);
        assert_eq!(timeout_seen_by_worker(500).await, 1);
        assert_eq!(timeout_seen_by_worker(2000).await, 2);
    }

    fn test_handle(client: WorkerClient) -> (Arc<WorkerHandle>, LivelinessGuard) {
        let diagnostics = match &client {
            WorkerClient::Single(_) => WorkerDiagnostics::new(),
            WorkerClient::Stream { diagnostics, .. } => *diagnostics,
        };
        let (child_exited_observer, child_alive_guard) = LivelinessGuard::create();
        let (_, handle_guard) = LivelinessGuard::create();
        let path = |name: &str| {
            AbsNormPathBuf::from(format!("/tmp/buck2_worker_test/{name}")).expect("absolute path")
        };
        let h = WorkerHandle::new(
            client,
            child_exited_observer,
            StdRedirectPaths {
                stdout: path("stdout"),
                stderr: path("stderr"),
            },
            handle_guard,
            diagnostics,
        );
        (Arc::new(h), child_alive_guard)
    }

    #[derive(Clone, Default)]
    struct WorkerReceiptRecorder {
        events: Arc<Mutex<Vec<BuckMutMap<String, String>>>>,
        response_warnings: Arc<AtomicU32>,
        diagnostics_disabled: bool,
    }

    struct WorkerReceiptFields(BuckMutMap<String, String>);

    impl Visit for WorkerReceiptFields {
        fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
            self.0.insert(field.name().to_owned(), format!("{value:?}"));
        }

        fn record_str(&mut self, field: &Field, value: &str) {
            self.0.insert(field.name().to_owned(), value.to_owned());
        }

        fn record_u64(&mut self, field: &Field, value: u64) {
            self.0.insert(field.name().to_owned(), value.to_string());
        }

        fn record_i64(&mut self, field: &Field, value: i64) {
            self.0.insert(field.name().to_owned(), value.to_string());
        }
    }

    /// Runs `f` with `recorder` as this thread's subscriber.
    ///
    /// tracing caches each callsite's interest once, computed from the subscribers registered
    /// at the time, and while only one is registered, from the current thread's. A test that
    /// drops a `WorkerHandle` with no subscriber of its own can so be the first to reach the
    /// receipt callsite while a recorder is the only subscriber: `NoSubscriber` answers
    /// `never`, and the recorder's thread then skips the event before the recorder sees it.
    /// The process-wide fallback installed here answers `sometimes` instead, so that every
    /// event asks the thread's subscriber.
    fn recording(recorder: WorkerReceiptRecorder, f: impl FnOnce()) {
        static FALLBACK: std::sync::Once = std::sync::Once::new();
        FALLBACK.call_once(|| {
            // Another global subscriber is as good: only `NoSubscriber` answers `never`.
            let _ignored = tracing::subscriber::set_global_default(AskEveryTime);
        });
        tracing::subscriber::with_default(recorder, f);
    }

    /// Records nothing, and asks to be consulted for every event.
    struct AskEveryTime;

    impl Subscriber for AskEveryTime {
        fn register_callsite(&self, _metadata: &'static Metadata<'static>) -> Interest {
            Interest::sometimes()
        }

        fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
            false
        }

        fn new_span(&self, _span: &Attributes<'_>) -> Id {
            Id::from_u64(1)
        }

        fn record(&self, _span: &Id, _values: &Record<'_>) {}

        fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

        fn event(&self, _event: &Event<'_>) {}

        fn enter(&self, _span: &Id) {}

        fn exit(&self, _span: &Id) {}
    }

    impl Subscriber for WorkerReceiptRecorder {
        fn enabled(&self, metadata: &Metadata<'_>) -> bool {
            metadata.target() != "buck2_worker_diagnostic" || !self.diagnostics_disabled
        }

        fn new_span(&self, _span: &Attributes<'_>) -> Id {
            Id::from_u64(1)
        }

        fn record(&self, _span: &Id, _values: &Record<'_>) {}

        fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

        fn event(&self, event: &Event<'_>) {
            if event.metadata().target() == "buck2_worker_diagnostic" {
                let mut fields = WorkerReceiptFields(Default::default());
                event.record(&mut fields);
                self.events.lock().unwrap().push(fields.0);
            } else if event.metadata().target().ends_with("executors::worker")
                && event.metadata().fields().field("error").is_some()
            {
                // Count the preserved warning without visiting its freeform error field.
                self.response_warnings.fetch_add(1, Ordering::Relaxed);
            }
        }

        fn enter(&self, _span: &Id) {}

        fn exit(&self, _span: &Id) {}
    }

    #[tokio::test]
    async fn test_worker_handle_drop_receipt_is_payload_free() {
        let recorder = WorkerReceiptRecorder::default();
        recording(recorder.clone(), || {
            let channel = Channel::from_static("http://127.0.0.1:1").connect_lazy();
            let (handle, _child_alive) = test_handle(WorkerClient::single(channel));
            drop(handle);
        });
        let events = recorder.events.lock().unwrap();
        assert_eq!(events.len(), 1, "missing worker handle-drop observation");
        assert_eq!(events[0]["event"], "handle-drop-start");
        assert!(events[0].contains_key("worker_ordinal"));
        assert!(
            events[0]
                .keys()
                .all(|key| matches!(key.as_str(), "message" | "worker_ordinal" | "event"))
        );
    }

    #[test]
    fn test_worker_reader_preserves_duplicate_errors_and_eof_observations() {
        let recorder = WorkerReceiptRecorder::default();
        let diagnostics = WorkerDiagnostics::new();
        let waiters = WorkerResponseWaiters::default();
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        waiters.insert(7, tx);
        let (observer, guard) = LivelinessGuard::create_sync();
        recording(recorder.clone(), || {
            let mut reader = WorkerResponseReader::new(diagnostics);
            reader.response(Err(Status::unknown("SYNTHETIC_PRIVATE_PAYLOAD")), &waiters);
            reader.response(Err(Status::unknown("SYNTHETIC_PRIVATE_PAYLOAD")), &waiters);
            reader.eof();
            assert!(
                observer.is_alive_sync(),
                "receipt must not drop stream liveness"
            );
            assert_eq!(
                waiters.len(),
                1,
                "error observations must not remove waiters"
            );
            assert!(!waiters.get(&7).unwrap().is_closed());
        });
        drop(guard);
        assert!(!observer.is_alive_sync());
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        assert_eq!(recorder.response_warnings.load(Ordering::Relaxed), 2);
        let events = recorder.events.lock().unwrap();
        assert_eq!(events.len(), 3);
        assert_eq!(events[0]["reader_sequence"], "1");
        assert_eq!(events[1]["reader_sequence"], "2");
        assert_eq!(events[2]["reader_sequence"], "2");
        assert_eq!(events[2]["event"], "response-stream-eof-observed");
        for event in &events[..2] {
            assert_eq!(event["worker_ordinal"], diagnostics.ordinal.to_string());
            assert_eq!(
                event["tonic_code"],
                (tonic::Code::Unknown as i32).to_string()
            );
            assert_eq!(event["registered_entries_observed"], "1");
            assert_eq!(event["open_receiver_entries_observed"], "1");
            assert!(
                !event.contains_key("request_id"),
                "a stream error has no request id"
            );
            assert!(event.keys().all(|key| matches!(
                key.as_str(),
                "message"
                    | "worker_ordinal"
                    | "event"
                    | "reader_sequence"
                    | "tonic_code"
                    | "registered_entries_observed"
                    | "open_receiver_entries_observed"
            )));
        }
        assert!(
            events
                .iter()
                .flat_map(|event| event.values())
                .all(|value| !value.contains("SYNTHETIC_PRIVATE_PAYLOAD"))
        );
    }

    #[test]
    fn test_worker_reader_disabled_diagnostics_preserve_errors_and_waiters() {
        let recorder = WorkerReceiptRecorder {
            diagnostics_disabled: true,
            ..Default::default()
        };
        let waiters = WorkerResponseWaiters::default();
        let (tx, _rx) = tokio::sync::oneshot::channel();
        waiters.insert(7, tx);
        recording(recorder.clone(), || {
            let mut reader = WorkerResponseReader::new(WorkerDiagnostics::new());
            reader.response(Err(Status::unknown("SYNTHETIC_PRIVATE_PAYLOAD")), &waiters);
            reader.response(Err(Status::unknown("SYNTHETIC_PRIVATE_PAYLOAD")), &waiters);
            reader.eof();
            assert_eq!(reader.sequence, 2);
            assert_eq!(waiters.len(), 1);
            assert!(!waiters.get(&7).unwrap().is_closed());
        });
        assert!(recorder.events.lock().unwrap().is_empty());
        assert_eq!(recorder.response_warnings.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn test_worker_reader_response_receipt_is_payload_free_and_delivery_unchanged() {
        let recorder = WorkerReceiptRecorder::default();
        let diagnostics = WorkerDiagnostics::new();
        let waiters = WorkerResponseWaiters::default();
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        waiters.insert(7, tx);
        recording(recorder.clone(), || {
            let mut reader = WorkerResponseReader::new(diagnostics);
            reader.response(
                Ok(ExecuteResponseStream {
                    id: 7,
                    response: Some(ExecuteResponse {
                        exit_code: 5,
                        stderr: "SYNTHETIC_PRIVATE_PAYLOAD".to_owned(),
                        timed_out_after_s: None,
                    }),
                }),
                &waiters,
            );
            reader.eof();
        });
        let response = rx.try_recv().unwrap().response.unwrap();
        assert_eq!(response.exit_code, 5);
        assert_eq!(response.stderr, "SYNTHETIC_PRIVATE_PAYLOAD");
        assert!(waiters.is_empty());
        let events = recorder.events.lock().unwrap();
        assert_eq!(events.len(), 2);
        let event = &events[0];
        assert_eq!(event["event"], "response-item-observed");
        assert_eq!(event["worker_ordinal"], diagnostics.ordinal.to_string());
        assert_eq!(event["request_id"], "7");
        assert_eq!(event["reader_sequence"], "1");
        assert!(!event.contains_key("registered_entries_observed"));
        assert!(!event.contains_key("open_receiver_entries_observed"));
        assert!(event.keys().all(|key| matches!(
            key.as_str(),
            "message" | "worker_ordinal" | "event" | "request_id" | "reader_sequence"
        )));
        assert!(
            event
                .values()
                .all(|value| !value.contains("SYNTHETIC_PRIVATE_PAYLOAD"))
        );
    }

    #[tokio::test]
    async fn test_worker_handle_receipt_preserves_arc_and_owner_guard_lifetime() {
        let recorder = WorkerReceiptRecorder::default();
        recording(recorder.clone(), || {
            let channel = Channel::from_static("http://127.0.0.1:1").connect_lazy();
            let (child_observer, _child_guard) = LivelinessGuard::create();
            let (owner_observer, owner_guard) = LivelinessGuard::create_sync();
            let path = AbsNormPathBuf::from("/tmp/buck2_worker_test/unused".to_owned()).unwrap();
            let handle = Arc::new(WorkerHandle::new(
                WorkerClient::single(channel),
                child_observer,
                StdRedirectPaths {
                    stdout: path.clone(),
                    stderr: path,
                },
                owner_guard,
                WorkerDiagnostics::new(),
            ));
            let clone = handle.dupe();
            drop(handle);
            assert!(owner_observer.is_alive_sync());
            assert!(recorder.events.lock().unwrap().is_empty());
            drop(clone);
            assert!(!owner_observer.is_alive_sync());
        });
        let events = recorder.events.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["event"], "handle-drop-start");
    }

    struct WorkerStreamFixture {
        client: WorkerClient,
        commands: tokio::sync::mpsc::UnboundedReceiver<ExecuteCommandStream>,
        waiters: Arc<WorkerResponseWaiters>,
        stream_guard: Option<LivelinessGuard>,
    }

    impl WorkerStreamFixture {
        fn new() -> Self {
            let (stream, commands) = tokio::sync::mpsc::unbounded_channel();
            let (stream_closed_observer, stream_guard) = LivelinessGuard::create();
            let waiters: Arc<WorkerResponseWaiters> = Default::default();
            Self {
                client: WorkerClient::Stream {
                    ids: Default::default(),
                    stream,
                    stream_closed_observer,
                    waiters: waiters.dupe(),
                    diagnostics: WorkerDiagnostics::new(),
                },
                commands,
                waiters,
                stream_guard: Some(stream_guard),
            }
        }
    }

    #[test]
    fn test_worker_request_receipts_preserve_all_closed_outcomes() {
        for outcome in [
            "send-failed",
            "response-returned",
            "response-body-missing",
            "receive-closed",
            "stream-closed",
            "future-dropped-before-return",
        ] {
            let recorder = WorkerReceiptRecorder::default();
            recording(recorder.clone(), || {
                let mut fixture = WorkerStreamFixture::new();
                if outcome == "send-failed" {
                    fixture.commands.close();
                }
                let mut future = Box::pin(fixture.client.execute(no_body_request()));
                let mut context = Context::from_waker(noop_waker_ref());
                let first = future.as_mut().poll(&mut context);
                if outcome == "send-failed" {
                    assert!(matches!(first, Poll::Ready(Err(_))));
                    return;
                }
                assert!(first.is_pending());
                let command = fixture.commands.try_recv().unwrap();
                assert_eq!(command.id, 0);
                match outcome {
                    "response-returned" | "response-body-missing" => {
                        let response = (outcome == "response-returned").then(|| ExecuteResponse {
                            exit_code: 7,
                            stderr: "SYNTHETIC_PRIVATE_PAYLOAD".to_owned(),
                            timed_out_after_s: None,
                        });
                        fixture
                            .waiters
                            .remove(&0)
                            .unwrap()
                            .1
                            .send(ExecuteResponseStream { response, id: 0 })
                            .unwrap();
                        if outcome == "response-returned" {
                            // Both arms ready: the unchanged bias must still choose the response.
                            drop(fixture.stream_guard.take());
                        }
                    }
                    "receive-closed" => {
                        fixture.waiters.remove(&0);
                    }
                    "stream-closed" => {
                        drop(fixture.stream_guard.take());
                    }
                    "future-dropped-before-return" => {
                        drop(future);
                        assert_eq!(fixture.waiters.len(), 1);
                        assert!(fixture.waiters.get(&0).unwrap().is_closed());
                        return;
                    }
                    _ => unreachable!(),
                }
                let result = match future.as_mut().poll(&mut context) {
                    Poll::Ready(result) => result,
                    Poll::Pending => panic!("terminal control did not complete request"),
                };
                if outcome == "response-returned" {
                    let response = result.unwrap();
                    assert_eq!(response.exit_code, 7);
                    assert_eq!(response.stderr, "SYNTHETIC_PRIVATE_PAYLOAD");
                } else {
                    assert!(
                        result.is_err(),
                        "diagnostics must not turn failure into success"
                    );
                }
            });
            let events = recorder.events.lock().unwrap();
            let ended = events
                .iter()
                .find(|event| event["event"] == "request-wait-ended")
                .unwrap();
            assert_eq!(ended["outcome"], outcome);
            assert_eq!(ended["request_id"], "0");
            assert!(ended.keys().all(|key| matches!(
                key.as_str(),
                "message" | "worker_ordinal" | "event" | "request_id" | "outcome"
            )));
            assert!(
                events
                    .iter()
                    .flat_map(|event| event.values())
                    .all(|value| !value.contains("SYNTHETIC_PRIVATE_PAYLOAD"))
            );
        }
    }

    #[test]
    fn test_worker_cancelled_receiver_observations_do_not_clean_waiters() {
        let recorder = WorkerReceiptRecorder::default();
        recording(recorder.clone(), || {
            let mut fixture = WorkerStreamFixture::new();
            let diagnostics = match &fixture.client {
                WorkerClient::Stream { diagnostics, .. } => *diagnostics,
                _ => unreachable!(),
            };
            let mut future = Box::pin(fixture.client.execute(no_body_request()));
            let mut context = Context::from_waker(noop_waker_ref());
            assert!(future.as_mut().poll(&mut context).is_pending());
            drop(future);
            let (tx, _live_receiver) = tokio::sync::oneshot::channel();
            fixture.waiters.insert(99, tx);
            let mut reader = WorkerResponseReader::new(diagnostics);
            reader.response(
                Err(Status::unknown("SYNTHETIC_PRIVATE_PAYLOAD")),
                &fixture.waiters,
            );
            assert_eq!(
                fixture.waiters.len(),
                2,
                "no cancellation cleanup in diagnostics"
            );
        });
        let events = recorder.events.lock().unwrap();
        let error = events
            .iter()
            .find(|event| event["event"] == "response-error-observed")
            .unwrap();
        assert_eq!(error["registered_entries_observed"], "2");
        assert_eq!(error["open_receiver_entries_observed"], "1");
    }

    #[test]
    fn test_worker_clones_share_ordinal_and_instances_distinguish_request_zero() {
        let recorder = WorkerReceiptRecorder::default();
        recording(recorder.clone(), || {
            let mut first = WorkerStreamFixture::new();
            let mut cloned = first.client.clone();
            let mut second = WorkerStreamFixture::new();
            let mut context = Context::from_waker(noop_waker_ref());
            for client in [&mut first.client, &mut cloned, &mut second.client] {
                let mut future = Box::pin(client.execute(no_body_request()));
                assert!(future.as_mut().poll(&mut context).is_pending());
            }
        });
        let events = recorder.events.lock().unwrap();
        let registered: Vec<_> = events
            .iter()
            .filter(|event| event["event"] == "request-wait-registered")
            .collect();
        assert_eq!(registered.len(), 3);
        assert_eq!(
            registered[0]["worker_ordinal"],
            registered[1]["worker_ordinal"]
        );
        assert_ne!(
            registered[0]["worker_ordinal"],
            registered[2]["worker_ordinal"]
        );
        assert_eq!(registered[0]["request_id"], "0");
        assert_eq!(registered[1]["request_id"], "1");
        assert_eq!(registered[2]["request_id"], "0");
    }

    #[test]
    fn test_worker_exit_receipts_exclude_payloads_and_preserve_results() {
        let recorder = WorkerReceiptRecorder::default();
        let diagnostics = WorkerDiagnostics::new();
        let results = [
            Ok(GatherOutputStatus::Finished {
                exit_code: 7,
                execution_stats: None,
            }),
            Ok(GatherOutputStatus::SpawnFailed(
                "SYNTHETIC_PRIVATE_PAYLOAD".to_owned(),
            )),
            Ok(GatherOutputStatus::Cancelled),
            Ok(GatherOutputStatus::TimedOut(Duration::from_secs(3))),
            Err(buck2_error::buck2_error!(
                buck2_error::ErrorTag::Tier0,
                "SYNTHETIC_PRIVATE_PAYLOAD"
            )),
        ];
        recording(recorder.clone(), || {
            for result in &results {
                diagnostics.exit_observed(result);
            }
        });
        assert!(matches!(
            &results[0],
            Ok(GatherOutputStatus::Finished { exit_code: 7, .. })
        ));
        assert!(results[4].is_err());
        let events = recorder.events.lock().unwrap();
        let kinds: Vec<_> = events
            .iter()
            .map(|event| event["exit_kind"].as_str())
            .collect();
        assert_eq!(
            kinds,
            [
                "finished",
                "spawn-failed",
                "cancelled",
                "timed-out",
                "observation-error"
            ]
        );
        assert_eq!(events[0]["exit_code"], "7");
        for (index, event) in events.iter().enumerate() {
            assert_eq!(event.contains_key("exit_code"), index == 0);
            assert!(event.keys().all(|key| matches!(
                key.as_str(),
                "message" | "worker_ordinal" | "event" | "exit_kind" | "exit_code"
            )));
            assert!(
                event
                    .values()
                    .all(|value| !value.contains("SYNTHETIC_PRIVATE_PAYLOAD"))
            );
        }
    }

    /// A streaming worker that answers each request and then ends its response stream, as when
    /// the worker process exits right after writing its last answer.
    struct AnswerThenCloseWorker;

    #[tonic::async_trait]
    impl WorkerStreaming for AnswerThenCloseWorker {
        type ExecuteStreamStream = ResponseStream;

        async fn execute_stream(
            &self,
            req: Request<tonic::Streaming<ExecuteCommandStream>>,
        ) -> Result<Response<Self::ExecuteStreamStream>, Status> {
            let mut inbound = req.into_inner();
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            tokio::spawn(async move {
                if let Some(Ok(cmd)) = inbound.next().await {
                    let _unused = tx.send(Ok(ExecuteResponseStream {
                        response: Some(ExecuteResponse {
                            exit_code: 7,
                            stderr: "answer".to_owned(),
                            timed_out_after_s: None,
                        }),
                        id: cmd.id,
                    }));
                }
                // Returning drops `tx`: the response stream ends right after the answer.
            });
            Ok(Response::new(Box::pin(
                tokio_stream::wrappers::UnboundedReceiverStream::new(rx),
            )))
        }
    }

    /// Runs 40 commands against workers that answer and then close, and counts how many answers
    /// came back and how many were reported as a closed stream.
    async fn answered_and_lost() -> (usize, usize) {
        let mut answered = 0;
        let mut lost = 0;
        for _ in 0..40 {
            let (channel, _server) = start_streaming_server(AnswerThenCloseWorker).await;
            let client = WorkerClient::stream(channel, WorkerDiagnostics::new())
                .await
                .unwrap();
            let (h, _child_alive) = test_handle(client);
            let (observer, _alive) = LivelinessGuard::create();
            let r = request(&h)
                .exec_cmd(&[], vec![], None, observer.as_ref(), Arc::new(()))
                .await;
            match r.status {
                GatherOutputStatus::Finished { exit_code: 7, .. } => {
                    assert_eq!(r.stderr, b"answer");
                    answered += 1;
                }
                GatherOutputStatus::SpawnFailed(msg) => {
                    assert!(
                        msg.contains("Stream closed while waiting for response"),
                        "{msg}"
                    );
                    lost += 1;
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        (answered, lost)
    }

    /// An answer that arrives together with the end of the stream is returned.
    #[tokio::test(flavor = "current_thread")]
    async fn test_streaming_answer_kept_when_stream_closes_right_after() {
        let (answered, lost) = answered_and_lost().await;
        assert_eq!((answered, lost), (40, 0));
    }
}

/// Tests of which worker a [`WorkerPool`] hands out, and when it stops one.
#[cfg(test)]
mod worker_pool_tests {
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use std::time::Duration;
    use std::time::Instant;

    use buck2_common::cas_digest::CasDigestConfig;
    use buck2_common::file_ops::metadata::TrackedFileDigest;
    use buck2_common::liveliness_observer::LivelinessGuard;
    use buck2_execute::execute::request::WorkerId;
    use buck2_execute_local::StdRedirectPaths;
    use buck2_fs::paths::abs_norm_path::AbsNormPathBuf;
    use buck2_worker_proto::worker_client;
    use futures::FutureExt;
    use tonic::transport::Channel;

    use super::WorkerClient;
    use super::WorkerDiagnostics;
    use super::WorkerFuture;
    use super::WorkerHandle;
    use super::WorkerInitError;
    use super::WorkerKey;
    use super::WorkerPool;

    const IDLE_TIMEOUT: Duration = Duration::from_secs(60);

    fn command_key(exe: &str) -> WorkerKey {
        WorkerKey::Command {
            exe: vec![exe.to_owned()],
            env: Vec::new(),
            concurrency: None,
            streaming: false,
        }
    }

    fn digest(content: &str) -> Option<TrackedFileDigest> {
        Some(TrackedFileDigest::from_content(
            content.as_bytes(),
            CasDigestConfig::testing_default(),
        ))
    }

    /// A started worker whose process lives as long as the returned guard. Needs a Tokio runtime.
    fn started_worker() -> (WorkerFuture, LivelinessGuard) {
        let (child_exited_observer, child_alive_guard) = LivelinessGuard::create();
        let (_, handle_guard) = LivelinessGuard::create();
        let path = |name: &str| {
            AbsNormPathBuf::new(std::env::temp_dir().join("buck2_worker_test").join(name))
                .expect("absolute path")
        };
        let channel = Channel::from_static("http://[::1]:1").connect_lazy();
        let handle = WorkerHandle::new(
            WorkerClient::Single(worker_client::WorkerClient::new(channel)),
            child_exited_observer,
            StdRedirectPaths {
                stdout: path("stdout"),
                stderr: path("stderr"),
            },
            handle_guard,
            WorkerDiagnostics::new(),
        );
        let worker: WorkerFuture = futures::future::ready(Ok(Arc::new(handle)))
            .boxed()
            .shared();
        // Completes the future, as an action awaiting it does.
        drop(worker.clone().now_or_never());
        (worker, child_alive_guard)
    }

    fn failed_worker() -> WorkerFuture {
        let worker: WorkerFuture = futures::future::ready(Err(Arc::new(
            WorkerInitError::SpawnFailed("test".to_owned()),
        )))
        .boxed()
        .shared();
        drop(worker.clone().now_or_never());
        worker
    }

    fn starting_worker() -> WorkerFuture {
        futures::future::pending().boxed().shared()
    }

    fn must_not_start() -> WorkerFuture {
        panic!("the pool already has this worker")
    }

    /// Puts `worker` in `pool`, last handed out at `handed_out`.
    fn put(
        pool: &WorkerPool,
        key: WorkerKey,
        inputs: Option<TrackedFileDigest>,
        handed_out: Instant,
        worker: WorkerFuture,
    ) {
        let (started, _worker) = pool.get_or_insert_worker(key, inputs, handed_out, || worker);
        assert!(started, "the pool had no worker for the key");
    }

    #[tokio::test]
    async fn test_pool_for_one_command_keeps_one_worker_per_id() {
        let pool = WorkerPool::new(None);
        let now = Instant::now();
        let (worker, _alive) = started_worker();

        let (started, _) =
            pool.get_or_insert_worker(WorkerKey::Id(WorkerId(1)), None, now, || worker);
        assert!(started, "the pool had no worker");
        let (started, _) =
            pool.get_or_insert_worker(WorkerKey::Id(WorkerId(1)), None, now, must_not_start);
        assert!(!started, "the pool reuses the worker of `WorkerId(1)`");
        let (started, _) =
            pool.get_or_insert_worker(WorkerKey::Id(WorkerId(2)), None, now, starting_worker);
        assert!(started, "`WorkerId(2)` gets its own worker");
    }

    #[tokio::test]
    async fn test_pool_across_commands_reuses_a_worker_with_unchanged_inputs() {
        let pool = WorkerPool::across_commands(None, IDLE_TIMEOUT);
        let now = Instant::now();
        let (worker, _alive) = started_worker();

        put(&pool, command_key("tool"), digest("a"), now, worker);
        let (started, _) =
            pool.get_or_insert_worker(command_key("tool"), digest("a"), now, must_not_start);
        assert!(!started, "same command line, same input files");
    }

    #[tokio::test]
    async fn test_pool_across_commands_replaces_a_worker_whose_inputs_changed() {
        let pool = WorkerPool::across_commands(None, IDLE_TIMEOUT);
        let now = Instant::now();
        let (old, _old_alive) = started_worker();
        let (new, _new_alive) = started_worker();

        put(&pool, command_key("tool"), digest("a"), now, old);
        let (started, _) = pool.get_or_insert_worker(command_key("tool"), digest("b"), now, || new);
        assert!(started, "the command line reads changed files");
        assert_eq!(
            pool.workers.lock().len(),
            1,
            "the new worker replaces the old one"
        );
        let (started, _) =
            pool.get_or_insert_worker(command_key("tool"), digest("b"), now, must_not_start);
        assert!(!started, "the new worker serves the new files");
    }

    #[tokio::test]
    async fn test_pool_replaces_a_worker_that_is_to_be_killed() {
        let pool = WorkerPool::new(None);
        let now = Instant::now();
        let (timed_out, _timed_out_alive) = started_worker();
        let (new, _new_alive) = started_worker();

        put(
            &pool,
            WorkerKey::Id(WorkerId(1)),
            None,
            now,
            timed_out.clone(),
        );
        if let Some(Ok(handle)) = timed_out.peek() {
            handle.requests.lock().timed_out = 1;
            assert!(handle.begin_request().is_none());
        }
        let (started, _) = pool.get_or_insert_worker(WorkerKey::Id(WorkerId(1)), None, now, || new);
        assert!(started, "another request would hold off the worker's kill");
        let (started, _) =
            pool.get_or_insert_worker(WorkerKey::Id(WorkerId(1)), None, now, must_not_start);
        assert!(!started, "the new worker serves the next request");
    }

    #[tokio::test]
    async fn test_begin_command_drops_unusable_workers() {
        let pool = WorkerPool::across_commands(None, IDLE_TIMEOUT);
        let now = Instant::now();
        let (live, _live_alive) = started_worker();
        let (exited, exited_alive) = started_worker();
        drop(exited_alive);
        let (abandoned, _abandoned_alive) = started_worker();
        if let Some(Ok(handle)) = abandoned.peek() {
            handle.abandoned_command.store(true, Ordering::Relaxed);
        }

        put(&pool, command_key("live"), None, now, live);
        put(&pool, command_key("exited"), None, now, exited);
        put(&pool, command_key("abandoned"), None, now, abandoned);
        put(&pool, command_key("failed"), None, now, failed_worker());
        put(&pool, command_key("starting"), None, now, starting_worker());
        pool.begin_command(None, IDLE_TIMEOUT);

        let workers = pool.workers.lock();
        assert!(workers.contains_key(&command_key("live")));
        assert!(workers.contains_key(&command_key("starting")));
        assert!(
            !workers.contains_key(&command_key("exited")),
            "the next command starts a worker whose process exited again"
        );
        assert!(
            !workers.contains_key(&command_key("failed")),
            "the next command starts a worker that failed to start again"
        );
        assert!(
            !workers.contains_key(&command_key("abandoned")),
            "stopping the worker stops the command that an earlier command abandoned"
        );
    }

    #[tokio::test]
    async fn test_evict_idle_workers_keeps_used_and_recent_workers() {
        let pool = WorkerPool::across_commands(None, IDLE_TIMEOUT);
        let start = Instant::now();
        let (idle, _idle_alive) = started_worker();
        let (busy, _busy_alive) = started_worker();
        let (recent, _recent_alive) = started_worker();
        let busy_handle = busy
            .clone()
            .now_or_never()
            .expect("the worker started")
            .expect("the worker started");

        put(&pool, command_key("idle"), None, start, idle);
        put(&pool, command_key("busy"), None, start, busy);
        put(
            &pool,
            command_key("recent"),
            None,
            start + Duration::from_secs(110),
            recent,
        );
        put(
            &pool,
            command_key("starting"),
            None,
            start,
            starting_worker(),
        );

        assert_eq!(pool.evict_idle_workers(start + Duration::from_secs(120)), 1);
        let workers = pool.workers.lock();
        assert!(
            !workers.contains_key(&command_key("idle")),
            "idle for 120 s, past the 60 s timeout"
        );
        assert!(
            workers.contains_key(&command_key("busy")),
            "an action still holds the worker"
        );
        assert!(
            workers.contains_key(&command_key("recent")),
            "handed out 10 s ago"
        );
        assert!(
            workers.contains_key(&command_key("starting")),
            "an action waits for the worker to start"
        );
        drop(busy_handle);
    }

    #[tokio::test]
    async fn test_pool_for_one_command_stops_no_idle_worker() {
        let pool = WorkerPool::new(None);
        let start = Instant::now();
        let (worker, _alive) = started_worker();

        put(&pool, WorkerKey::Id(WorkerId(1)), None, start, worker);
        assert_eq!(
            pool.evict_idle_workers(start + Duration::from_secs(3600)),
            0,
            "the command's end stops the worker"
        );
    }
}
