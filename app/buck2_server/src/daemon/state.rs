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
use std::ops::Deref;
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::OnceLock;
use std::sync::Weak;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use allocative::Allocative;
use buck2_build_api::spawner::BuckSpawner;
use buck2_cli_proto::ClientContext;
use buck2_cli_proto::unstable_dice_dump_request::DiceDumpFormat;
use buck2_common::cancellation::CancellationScope;
use buck2_common::cas_digest::DigestAlgorithm;
use buck2_common::cas_digest::DigestAlgorithmFamily;
use buck2_common::daemon_routing::DaemonRouting;
use buck2_common::file_ops::metadata::TrackedFileDigest;
use buck2_common::ignores::ignore_set::IgnoreSet;
use buck2_common::ignores::ignore_set::compute_ignore_set;
use buck2_common::init::DaemonStartupConfig;
use buck2_common::init::SystemWarningConfig;
use buck2_common::init::Timeout;
use buck2_common::invocation_paths::InvocationPaths;
use buck2_common::invocation_paths::LeasedTenantPaths;
use buck2_common::invocation_paths::TenantPaths;
use buck2_common::io::IoProvider;
use buck2_common::io::trace::TracingIoProvider;
use buck2_common::legacy_configs::cells::BuckConfigBasedCells;
use buck2_common::legacy_configs::configs::LegacyBuckConfig;
use buck2_common::legacy_configs::key::BuckconfigKeyRef;
use buck2_common::legacy_configs::parse_buckconfig_metadata;
use buck2_common::manifold::SharedManifoldClient;
use buck2_common::sqlite::sqlite_db::SqliteDb;
use buck2_common::sqlite::sqlite_db::SqliteIdentity;
use buck2_common::tenant::TenantKey;
use buck2_common::tenant::TenantSpec;
use buck2_core::buck2_env;
use buck2_core::cells::name::CellName;
use buck2_core::execution_types::executor_config::RemoteExecutorUseCase;
use buck2_core::facebook_only;
use buck2_core::fs::project::ProjectRoot;
use buck2_core::is_open_source;
use buck2_core::rollout_percentage::RolloutPercentage;
use buck2_core::soft_error_or_panic;
use buck2_core::tag_result;
use buck2_error::BuckErrorContext;
use buck2_error::BuckErrorOptionContext;
use buck2_error::ErrorTag;
use buck2_error::buck2_error;
use buck2_events::EventSink;
use buck2_events::EventSinkWithStats;
use buck2_events::daemon_id::DaemonId;
use buck2_events::dispatch::EventDispatcher;
use buck2_events::metadata;
use buck2_events::schedule_type::SandcastleScheduleType;
use buck2_events::sink::remote;
use buck2_events::sink::tee::TeeSink;
use buck2_events::source::ChannelEventSource;
use buck2_execute::blob_store::BlobStore;
use buck2_execute::dep_file_state::DepFileStore;
use buck2_execute::digest_config::DigestConfig;
use buck2_execute::execute::blocking::BlockingExecutor;
use buck2_execute::execute::blocking::BlockingExecutorFactory;
use buck2_execute::execute::blocking::IoRequest;
use buck2_execute::execute::blocking::with_lifetime_guard;
use buck2_execute::materialize::materializer::FinalArtifactMaterialization;
use buck2_execute::materialize::materializer::Materializer;
use buck2_execute::re::client::init_induced_cache_misses;
use buck2_execute::re::invocation_re_settings::invocation_re_use_case;
use buck2_execute::re::manager::ReConnectionManager;
use buck2_execute::re::ttl_refresh::PassPresenceChecker;
use buck2_execute::re::ttl_refresh::PresenceChecker;
use buck2_execute::re::ttl_refresh::ReChecker;
use buck2_execute::re::ttl_refresh::StandaloneTtlRefreshCounters;
use buck2_execute::re::ttl_refresh::TtlRefresher;
use buck2_execute_impl::executors::local::ForkserverAccess;
use buck2_execute_impl::executors::worker::WorkerPool;
use buck2_execute_impl::materializer::clean_stale_policy::CleanStaleConfig;
use buck2_execute_impl::materializer::config::AccessTimesUpdates;
use buck2_execute_impl::materializer::config::MaterializerConfigs;
use buck2_execute_impl::materializer::core::DiskStateMaterializer;
use buck2_execute_impl::re::paranoid_download::ParanoidDownloader;
use buck2_execute_impl::sqlite::dep_file_state_db::PersistedDepFileStore;
use buck2_execute_impl::sqlite::incremental_state_db::IncrementalDbState;
use buck2_file_watcher::dep_files::DepFileCache;
use buck2_file_watcher::dep_files::create_dep_file_cache;
use buck2_file_watcher::file_watcher::FileWatcher;
use buck2_file_watcher::ignores::FileWatcherIgnores;
use buck2_fs::cwd::WorkingDirectory;
use buck2_fs::cwd::WorkingDirectoryState;
use buck2_fs::paths::abs_norm_path::AbsNormPath;
use buck2_fs::paths::abs_norm_path::AbsNormPathBuf;
use buck2_fs::paths::file_name::FileName;
use buck2_fs::paths::file_name::FileNameBuf;
use buck2_fs::paths::forward_rel_path::ForwardRelativePath;
use buck2_hash::BuckFixedSortedMap;
use buck2_hash::BuckMutMap;
use buck2_http::HttpClient;
use buck2_http::HttpClientBuilder;
use buck2_re_configuration::RemoteExecutionStaticMetadata;
use buck2_re_configuration::RemoteExecutionStaticMetadataImpl;
use buck2_resource_control::buck_cgroup_tree::BuckCgroupTree;
use buck2_resource_control::buck_cgroup_tree::read_current_cgroup;
use buck2_resource_control::memory_tracker;
use buck2_resource_control::memory_tracker::MemoryTrackerHandle;
use buck2_server_ctx::concurrency::ConcurrencyHandler;
use buck2_server_ctx::ctx::LockedPreviousCommandData;
use buck2_settings::DaemonBuckSettings;
use buck2_settings::PackageVisibilityDefaultIntersection;
use buck2_util::future::join_all;
use buck2_util::system_stats::system_memory_stats;
use buck2_util::threads::thread_spawn;
use buck2_wrapper_common::invocation_id::TraceId;
use dice::Dice;
use dice_futures::cancellation::CancellationContext;
use dupe::Dupe;
use fbinit::FacebookInit;
use futures::StreamExt;
use futures::future::BoxFuture;
use futures::future::FutureExt;
use futures::future::Shared;
use host_sharing::NamedSemaphores;
use remote::ScribeConfig;
use tokio::runtime::Handle;
use tokio::sync::Mutex;
use tokio::sync::OnceCell;
use tokio::sync::Semaphore;
use tracing::Instrument;

use crate::active_commands::ActiveCommandDropGuard;
use crate::ctx::BaseServerCommandContext;
use crate::daemon::check_working_dir;
use crate::daemon::dice::TenantDiceProvider;
use crate::daemon::disk_state::DiskStateOptions;
use crate::daemon::disk_state::delete_unknown_disk_state;
use crate::daemon::disk_state::maybe_initialize_dep_file_sqlite_db;
use crate::daemon::disk_state::maybe_initialize_incremental_sqlite_db;
use crate::daemon::disk_state::maybe_initialize_materializer_sqlite_db;
use crate::daemon::event_log::DaemonEventLogSender;
use crate::daemon::forkserver::launch_forkserver;
use crate::daemon::io_provider::create_io_provider;
use crate::daemon::panic::DaemonStatePanicDiceDump;
use crate::daemon::server::BuckdServerInitPreferences;
use crate::daemon::server::DaemonShutdown;
use crate::daemon::server::TenantDiceInputs;
use crate::daemon::server::TenantStateInitPreferences;
use crate::daemon::tenting_provider::create_tenting_acl_provider;
use crate::paging::EvictionGate;
use crate::paging::PageOutThresholds;
use crate::snapshot::BuckOutRootPhysicalSizeSampler;
use crate::snapshot::DepFileDbSizeSampler;

/// For a buckd process there is a single DaemonState created at startup and never destroyed.
#[derive(Allocative)]
pub struct DaemonState {
    #[allocative(skip)]
    fb: fbinit::FacebookInit,

    /// This holds the main data shared across different commands.
    pub(crate) data: Arc<DaemonStateData>,

    /// Our working directory.
    working_directory: WorkingDirectory,
}

#[derive(Allocative)]
pub(crate) struct PersistedDepFileCache {
    #[allocative(skip)]
    pub(crate) store: Arc<dyn DepFileStore>,

    #[allocative(skip)]
    pub(crate) db_size: Arc<DepFileDbSizeSampler>,
}

/// State scoped to one logical tenant.
///
/// A tenant owns the DICE command state for one `(project root, isolation)` pair and refers to the
/// repository services used by that state. Keeping the two levels explicit allows repository state
/// to be shared independently of tenant-specific DICE state.
#[derive(Allocative)]
pub struct TenantState {
    /// Ahead of `dice_manager`, because fields drop in this order and this one holds the
    /// generation's disk lease: an eviction waits for the lease, and must not wait for the
    /// engine's memory behind it.
    pub repo: Arc<RepoState>,

    /// Which generation of which tenant this is. Reported in command telemetry.
    pub(crate) generation: Arc<TenantGeneration>,

    pub(crate) cancellation: Arc<CancellationScope>,

    /// The DICE graph and the command concurrency state for this tenant.
    pub(crate) dice_manager: Arc<ConcurrencyHandler>,

    #[allocative(skip)]
    pub(crate) eviction_gate: Arc<EvictionGate>,
    #[allocative(skip)]
    disk_ownership: Arc<Semaphore>,
}

/// Drops its value on a thread of its own.
///
/// For a tenant generation's state and engine, where they may be the last reference. Freeing
/// them can take seconds, and longer once they have been swapped out, which is too long for a
/// thread of either runtime.
pub(crate) struct DropOnOwnThread<T: Send + 'static>(Option<T>);

impl<T: Send + 'static> DropOnOwnThread<T> {
    pub(crate) fn new(value: T) -> Self {
        Self(Some(value))
    }
}

impl<T: Send + 'static> Deref for DropOnOwnThread<T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.0.as_ref().expect("Present until dropped")
    }
}

impl<T: Send + 'static> Drop for DropOnOwnThread<T> {
    fn drop(&mut self) {
        let value = self.0.take();
        // A closure that gets no thread is dropped here, and the value with it.
        if let Err(error) = thread_spawn("buck2-tenant-drop", move || drop(value)) {
            tracing::warn!("Dropped tenant state without a thread for it: {error:#}");
        }
    }
}

/// Identity of one tenant generation.
///
/// A generation is created when a tenant joins the daemon and retired when it is evicted; a tenant
/// that returns after eviction gets a new generation. Telemetry keyed by this identity partitions
/// commands by build state the way `daemon_uuid` did while a daemon served exactly one tenant.
#[derive(Allocative)]
pub(crate) struct TenantGeneration {
    key: TenantKey,
    number: u64,
    /// `initial` for the tenant the daemon started with, `joined` for a tenant added to a running
    /// daemon, or `recreated:<what evicted the previous generation>`.
    started_reason: String,
    #[allocative(skip)]
    created: Instant,
    #[allocative(skip)]
    started_reported: AtomicBool,
}

impl TenantGeneration {
    const INITIAL_NUMBER: u64 = 1;

    fn new(key: TenantKey, number: u64, started_reason: String) -> Self {
        Self {
            key,
            number,
            started_reason,
            created: Instant::now(),
            started_reported: AtomicBool::new(false),
        }
    }

    fn initial(key: TenantKey) -> Self {
        Self::new(key, Self::INITIAL_NUMBER, "initial".to_owned())
    }

    pub(crate) fn key(&self) -> &TenantKey {
        &self.key
    }

    pub(crate) fn number(&self) -> u64 {
        self.number
    }

    pub(crate) fn created(&self) -> Instant {
        self.created
    }

    /// The reason this generation exists, returned to the first caller only. Mirrors
    /// `daemon_was_started`, which only the command that started a daemon reports.
    pub(crate) fn take_started_reason(&self) -> Option<&str> {
        (!self.started_reported.swap(true, Ordering::AcqRel))
            .then_some(self.started_reason.as_str())
    }
}

/// Services and caches associated with a repository-backed tenant.
///
/// These are nested under [`TenantState`] even while each tenant constructs a distinct instance.
/// That ownership boundary leaves room for selected repository services to be shared later.
#[derive(Allocative)]
pub struct RepoState {
    /// Stable paths used by tenant services, with the generation's ownership of the directories
    /// they name. Every clone holds that ownership, so the generation's eviction completes only
    /// once the last holder is dropped: nothing may keep an `Arc<TenantState>` beyond the
    /// commands it serves, or `kill` waits for the eviction deadline instead. Invocation cwd is
    /// not stored here.
    pub paths: LeasedTenantPaths,

    /// Synced every time we run a command.
    /// None under `--no-buckd`: the daemon serves exactly one command, so there is nothing to
    /// invalidate between commands.
    pub(crate) file_watcher: Option<Arc<dyn FileWatcher>>,

    /// Settled every time we run a command.
    pub io: Arc<dyn IoProvider>,

    /// Built from every cell's `project.ignore` when the daemon started, and not again.
    pub(crate) ignore_set: Arc<IgnoreSet>,

    /// Most materializations go through the materializer, providing a single point
    /// where the most expensive network and fs IO operations are performed. It
    /// needs access to the `ReConnectionManager` to download from RE. It must
    /// live for the entire lifetime of the daemon, in order to allow deferred
    /// materializations to work properly between distinct build commands.
    pub(crate) materializer: Arc<dyn Materializer>,

    /// Whether to consult the offline-cache buck-out dir for network action
    /// outputs prior to running them. If no cached output exists, the action
    /// (download_file, cas_artifact) will execute normally.
    ///
    /// This supports fully-offline builds, where network actions like
    /// download_file have an execution component that is inherently non-local (
    /// e.g. making a HEAD request against the remote artifact to determine if
    /// it needs to be downloaded again).
    ///
    /// This is not a general-purpose download cache. The offline cache is only
    /// populated while I/O is being traced (`buck2 debug trace-io`), so that the
    /// outputs can be included in the offline archive; it is not filled by
    /// ordinary builds. To avoid re-downloading outputs that are already on disk
    /// across daemon restarts, use `buck2.sqlite_materializer_state` instead.
    pub use_network_action_output_cache: bool,

    /// Whether a command selecting this repo should ask the client to restart the daemon after an
    /// error.
    pub restart_daemon_on_error: bool,

    /// What buck2 state to store on disk, ex. materializer state on sqlite
    pub disk_state_options: DiskStateOptions,

    #[allocative(skip)]
    pub create_unhashed_outputs_lock: Arc<Mutex<()>>,

    /// A unique identifier for the materializer state.
    pub materializer_state_identity: Option<SqliteIdentity>,

    /// Tracks data about previous command (e.g. configs)
    pub previous_command_data: Arc<LockedPreviousCommandData>,

    /// State of the Incremental Action DB for content-based hash paths
    #[allocative(skip)]
    pub incremental_db_state: Arc<IncrementalDbState>,

    /// Persisted local dep-file cache and its size sampler for this repo, if enabled.
    pub(crate) persisted_dep_file_cache: Option<PersistedDepFileCache>,

    /// Background sampler for the physical disk usage of this checkout's top-level `buck-out` root.
    #[allocative(skip)]
    pub(crate) buck_out_root_physical_size: Arc<BuckOutRootPhysicalSizeSampler>,

    /// Live local dep-file cache for this repo.
    pub dep_file_cache: Arc<dyn DepFileCache>,

    /// If enabled, paranoid RE downloads.
    pub paranoid: Option<ParanoidDownloader>,

    /// The use case this repo's own RE traffic runs under, such as the daemon's TTL refresh
    /// when it asks the CAS on this repo's behalf.
    pub(crate) re_use_case: RemoteExecutorUseCase,

    /// Executor for blocking I/O against this repo's project root.
    pub blocking_executor: Arc<dyn BlockingExecutor>,

    pub buckconfig_metadata: BuckFixedSortedMap<String, String>,

    /// Tags to be logged per command.
    pub tags: Vec<String>,

    /// Config used to display system warnings
    pub system_warning_config: SystemWarningConfig,

    /// Whether to verify on each command that the Eden daemon backing this repo's `io` has not
    /// restarted underneath us. A restart invalidates cached state and file handles, so affected
    /// commands fail fast instead of hanging (`buck2.detect_eden_restart`).
    ///
    /// Repo-scoped because the identity baseline it checks against is captured per `io`, from the
    /// Eden socket named by this repo's checkout. Repos on one machine normally share an Eden
    /// daemon, so the answer is usually the same for all of them, but nothing requires that.
    pub detect_eden_restart: bool,

    /// Whether a finishing command schedules a background sweep of the local-action
    /// scratch dirs (`buck-out/<iso>/tmp*`) once the daemon is idle
    /// (`buck2.clean_scratch_on_idle`). The sweep runs through this repo's `materializer`.
    pub(crate) clean_scratch_on_idle: bool,

    /// Whether a write action's content stays off its output path, in the BlobStore's memory,
    /// until something needs the file (`buck2.defer_write_actions`). Read once, so that every
    /// command of this repo answers the same.
    pub(crate) defer_write_actions: bool,

    /// How often this repo's `materializer` refreshes TTLs (`buck2.ttl_refresh_frequency_seconds`).
    /// The daemon-wide walk over the digest interner runs at the first repo's.
    pub(crate) ttl_refresh_frequency: Duration,

    /// Resource-pressure thresholds for automatic idle page-out, selected for this tenant's
    /// isolation. `None` disables automatic idle page-out for this tenant.
    pub(crate) page_out_on_idle: Option<PageOutThresholds>,

    /// The worker pool of the commands that keep persistent workers across commands
    /// (`buck2.persistent_workers_across_commands`). The first such command creates it.
    #[allocative(skip)]
    shared_worker_pool: parking_lot::Mutex<Option<Arc<WorkerPool>>>,
}

struct TenantStateInit<'a> {
    fb: FacebookInit,
    paths: TenantPaths,
    init_ctx: &'a TenantStateInitPreferences,
    legacy_cells: &'a BuckConfigBasedCells,
    root_config: &'a LegacyBuckConfig,
    final_artifact_materialization: FinalArtifactMaterialization,
    runtime: &'a Handle,
    shared: DaemonSharedServices<'a>,
    disk_ownership: Arc<Semaphore>,
    cancellation: Arc<CancellationScope>,
    generation: Arc<TenantGeneration>,
    dice_provider: &'a TenantDiceProvider,
    /// A shared daemon's stash, outside every tenant tree.
    shared_stash: Option<&'a SharedStash>,
}

/// Where a shared daemon keeps the BlobStore's stash and what it does the stash's IO on. The
/// store keeps the executor it is given for the daemon's lifetime, and a tenant's executor holds
/// that tenant's disk lease, which its eviction waits for, so the stash gets one of the daemon's
/// own.
struct SharedStash {
    path: AbsNormPathBuf,
    blocking: Arc<dyn BlockingExecutor>,
}

struct TenantInitializationGate {
    path: String,
}

impl IoRequest for TenantInitializationGate {
    fn execute(self: Box<Self>, _project_fs: &ProjectRoot) -> buck2_error::Result<()> {
        std::fs::write(format!("{}.started", self.path), [])?;
        let released = format!("{}.release", self.path);
        while !Path::new(&released).try_exists()? {
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    }
}

struct DaemonSharedServices<'a> {
    re_client_manager: &'a Arc<ReConnectionManager>,
    blocking_executor_factory: &'a BlockingExecutorFactory,
    scribe_sink: Option<&'a Arc<dyn EventSinkWithStats>>,
    memory_tracker: Option<&'a MemoryTrackerHandle>,
    daemon_id: &'a DaemonId,
}

#[derive(Allocative)]
struct TenantStateFactory {
    dice_provider: TenantDiceProvider,
    /// Where a shared daemon keeps the BlobStore's stash: under its namespace in the state
    /// directory of the checkout that started it, like its forkserver state, so that cleaning
    /// or evicting a tenant, the first included, leaves the content other tenants are served
    /// from in place. `None` for an unshared daemon, whose stash is in its tenant's buck-out.
    #[allocative(skip)]
    shared_stash: Option<SharedStash>,
    #[allocative(skip)]
    fb: FacebookInit,
    init_ctx: TenantStateInitPreferences,
    #[allocative(skip)]
    final_artifact_materialization: FinalArtifactMaterialization,
    #[allocative(skip)]
    runtime: Handle,
}

struct TenantStateOwnership {
    disk_ownership: Arc<Semaphore>,
    cancellation: Arc<CancellationScope>,
    generation: Arc<TenantGeneration>,
    reject_materializer_state: Option<SqliteIdentity>,
}

impl TenantStateFactory {
    async fn create(
        &self,
        paths: TenantPaths,
        shared: DaemonSharedServices<'_>,
        ownership: TenantStateOwnership,
    ) -> buck2_error::Result<Arc<TenantState>> {
        let fs = paths.project_root().clone();
        let legacy_cells = BuckConfigBasedCells::parse_with_config_args(&fs, &[]).await?;
        let cells = &legacy_cells.cell_resolver;
        let root_config = &legacy_cells
            .parse_single_cell(cells.root_cell(), &fs)
            .await?;

        self.create_with_loaded_config(paths, &legacy_cells, root_config, shared, ownership)
            .await
    }

    async fn create_with_loaded_config(
        &self,
        paths: TenantPaths,
        legacy_cells: &BuckConfigBasedCells,
        root_config: &LegacyBuckConfig,
        shared: DaemonSharedServices<'_>,
        ownership: TenantStateOwnership,
    ) -> buck2_error::Result<Arc<TenantState>> {
        let TenantStateOwnership {
            disk_ownership,
            cancellation,
            generation,
            reject_materializer_state,
        } = ownership;
        let mut init_ctx = self.init_ctx.clone();
        if reject_materializer_state.is_some() {
            init_ctx.reject_materializer_state = reject_materializer_state;
        }
        TenantState::create(TenantStateInit {
            fb: self.fb,
            paths,
            init_ctx: &init_ctx,
            legacy_cells,
            root_config,
            final_artifact_materialization: self.final_artifact_materialization,
            runtime: &self.runtime,
            shared,
            disk_ownership,
            cancellation,
            generation,
            dice_provider: &self.dice_provider,
            shared_stash: self.shared_stash.as_ref(),
        })
        .await
    }
}

impl TenantState {
    async fn create(init: TenantStateInit<'_>) -> buck2_error::Result<Arc<Self>> {
        let TenantStateInit {
            fb,
            paths,
            init_ctx,
            legacy_cells,
            root_config,
            final_artifact_materialization,
            runtime,
            shared,
            disk_ownership,
            cancellation,
            generation,
            dice_provider,
            shared_stash,
        } = init;
        let paths = LeasedTenantPaths::acquire(
            paths,
            disk_ownership.dupe(),
            &cancellation,
            Duration::from_secs(10),
        )
        .await?;
        let buck_out_path = paths.buck_out_path();
        tokio::fs::create_dir_all(&buck_out_path)
            .await
            .tag(ErrorTag::InvalidBuckOut)
            .buck_error_context("Error creating buck_out_path")?;

        if !cancellation.observer().is_alive_sync() {
            return Err(buck2_error!(
                ErrorTag::Input,
                "Tenant generation was evicted during initialization"
            ));
        }

        let fs = paths.project_root().clone();
        let cells = &legacy_cells.cell_resolver;

        let digest_algorithms = digest_algorithms(&init_ctx.daemon_startup_config)?;

        let preferred_source_algorithm = init_ctx
            .daemon_startup_config
            .startup_options
            .source_digest_algorithm
            .as_deref()
            .map(|a| convert_algorithm_kind(a.parse()?))
            .transpose()
            .buck_error_context("Invalid source_digest_algorithm")?;

        let digest_config = DigestConfig::leak_new(digest_algorithms, preferred_source_algorithm)
            .buck_error_context("Error initializing DigestConfig")?;
        init_induced_cache_misses(digest_config.cas_digest_config())?;

        let mut cell_configs: BuckMutMap<CellName, _> = BuckMutMap::default();
        for (cell, _) in cells.cells() {
            let config = legacy_cells.parse_single_cell(cell, &fs).await?;
            cell_configs.insert(cell, config);
        }
        let ignore_set = Arc::new(compute_ignore_set(cells.dupe(), &cell_configs)?);
        let file_watcher_ignores = FileWatcherIgnores::new(ignore_set.dupe());

        let disk_state_options = DiskStateOptions::new(root_config)?;
        let blocking_executor = with_lifetime_guard(
            shared.blocking_executor_factory.for_project(fs.dupe()),
            paths.lease(),
            Some(cancellation.observer()),
        );

        if let Some(gate) = buck2_env!(
            "BUCK2_TEST_BLOCK_TENANT_INITIALIZATION",
            applicability = testing
        )? {
            let (isolation, gate) = gate.split_once(',').ok_or_else(|| {
                buck2_error!(
                    ErrorTag::Input,
                    "Expected isolation,path for the tenant initialization gate"
                )
            })?;
            if paths.isolation().as_str() == isolation {
                blocking_executor
                    .execute_io(
                        Box::new(TenantInitializationGate {
                            path: gate.to_owned(),
                        }),
                        CancellationContext::never_cancelled(),
                    )
                    .await?;
            }
        }

        if !cancellation.observer().is_alive_sync() {
            return Err(buck2_error!(
                ErrorTag::Input,
                "Tenant generation was evicted during initialization"
            ));
        }
        let cache_dir_path = paths.cache_dir_path();
        let valid_cache_dirs = paths.valid_cache_dirs();

        let defer_write_actions = root_config
            .parse::<RolloutPercentage>(BuckconfigKeyRef {
                section: "buck2",
                property: "defer_write_actions",
            })?
            .unwrap_or_else(RolloutPercentage::never)
            .roll();

        // RE will refresh any TTL < 1 hour, so we check twice an hour and refresh any TTL
        // < 1 hour.
        let ttl_refresh_frequency = Duration::from_secs(
            root_config
                .parse(BuckconfigKeyRef {
                    section: "buck2",
                    property: "ttl_refresh_frequency_seconds",
                })?
                .unwrap_or(1800),
        );

        let materializer_configs = {
            let update_access_times =
                AccessTimesUpdates::try_new_from_config_value(root_config.get(BuckconfigKeyRef {
                    section: "buck2",
                    property: "update_access_times",
                }))?;

            let strict_leases = root_config
                .parse(BuckconfigKeyRef {
                    section: "buck2",
                    property: "materializer_strict_leases",
                })?
                .unwrap_or(false);

            let clean_stale_config = CleanStaleConfig::from_buck_config(root_config)?;
            let readonly_outputs = root_config
                .parse::<RolloutPercentage>(BuckconfigKeyRef {
                    section: "buck2",
                    property: "readonly_outputs",
                })?
                .unwrap_or_else(RolloutPercentage::never)
                .roll();

            MaterializerConfigs {
                materialize_final_artifacts: matches!(
                    final_artifact_materialization,
                    FinalArtifactMaterialization::Enabled
                ),
                ttl_refresh_frequency,
                update_access_times,
                clean_stale_config,
                readonly_outputs,
                strict_leases,
            }
        };

        let use_eden_thrift_read = root_config
            .parse(BuckconfigKeyRef {
                section: "buck2",
                property: "use_eden_thrift_read",
            })?
            .unwrap_or(cfg!(any(target_os = "macos", target_os = "windows")));

        tracing::info!("Creating materializer...");
        let (io, _, (materializer_db, materializer_state), incremental_db_state, dep_file_db) =
            futures::future::try_join5(
                create_io_provider(
                    fb,
                    fs.dupe(),
                    root_config,
                    digest_config.cas_digest_config(),
                    init_ctx.enable_trace_io,
                    use_eden_thrift_read,
                ),
                (blocking_executor.dupe() as Arc<dyn BlockingExecutor>).execute_io_inline(|| {
                    // Using `execute_io_inline` is just out of convenience.
                    // It doesn't really matter what's used here since there's no IO-heavy
                    // operations on daemon startup.
                    delete_unknown_disk_state(&cache_dir_path, &valid_cache_dirs)
                }),
                maybe_initialize_materializer_sqlite_db(
                    &disk_state_options,
                    &paths,
                    blocking_executor.dupe() as Arc<dyn BlockingExecutor>,
                    root_config,
                    defer_write_actions,
                    digest_config,
                    init_ctx,
                    shared.daemon_id,
                ),
                maybe_initialize_incremental_sqlite_db(
                    &paths,
                    blocking_executor.dupe() as Arc<dyn BlockingExecutor>,
                    root_config,
                    shared.daemon_id,
                    digest_config,
                ),
                maybe_initialize_dep_file_sqlite_db(
                    &disk_state_options,
                    &paths,
                    blocking_executor.dupe() as Arc<dyn BlockingExecutor>,
                    root_config,
                    shared.daemon_id,
                ),
            )
            .await?;

        // The cache is opt-in and best-effort, so a store that cannot be built leaves the
        // repo running without persistence rather than failing startup.
        let persisted_dep_file_cache = dep_file_db.and_then(|dep_file_db| {
            match PersistedDepFileStore::try_new(dep_file_db, digest_config) {
                Ok(store) => {
                    let store = Arc::new(store) as Arc<dyn DepFileStore>;
                    Some(PersistedDepFileCache {
                        db_size: DepFileDbSizeSampler::start(store.dupe(), runtime),
                        store,
                    })
                }
                Err(e) => {
                    soft_error_or_panic!(
                        "dep_file_store_init",
                        buck2_error::buck2_error!(
                            buck2_error::ErrorTag::Tier0,
                            "Failed to start the persisted dep-file cache; continuing without \
                             it. {}",
                            e
                        )
                    );
                    None
                }
            }
        });
        let buck_out_root_physical_size =
            BuckOutRootPhysicalSizeSampler::start(paths.buck_out_root(), runtime);
        let incremental_db_state = Arc::new(incremental_db_state);
        let materializer_state_identity = materializer_db.as_ref().map(|d| d.identity().clone());

        let re_client_manager = shared.re_client_manager.dupe();
        // Used only to dispatch events to scribe that are not associated with a specific command
        // (ex. materializer clean up events).
        let daemon_dispatcher = if let Some(sink) = shared.scribe_sink {
            EventDispatcher::new(
                TraceId::null(),
                shared.daemon_id.dupe(),
                sink.dupe().to_event_sync(),
            )
        } else {
            EventDispatcher::null()
        };
        let tenant_stash = io
            .project_root()
            .resolve(paths.buck_out_dir())
            .join(ForwardRelativePath::unchecked_new("stash"));
        let (stash, stash_io) = match shared_stash {
            Some(shared) => {
                // Nothing refers to what an unshared daemon left in this tenant's buck-out.
                buck2_execute::blob_store::discard_stash(&tenant_stash, blocking_executor.dupe());
                (shared.path.clone(), shared.blocking.dupe())
            }
            None => (tenant_stash, blocking_executor.dupe()),
        };
        // The daemon has one stash, started empty; every tenant after the first finds it attached.
        BlobStore::global().attach_stash(stash, digest_config.cas_digest_config(), stash_io);
        let materializer: Arc<dyn Materializer> = Arc::new(DiskStateMaterializer::new(
            io.project_root().dupe(),
            digest_config,
            paths.buck_out_dir(),
            re_client_manager.dupe(),
            blocking_executor.dupe(),
            materializer_configs,
            materializer_db,
            materializer_state,
            daemon_dispatcher,
        )?);
        tracing::info!("Creating tenting ACL provider...");
        let tenting_acl_provider = create_tenting_acl_provider(fb, paths.project_root());

        tracing::info!("Constructing DICE...");
        let (dice_manager, _root, eviction_gate) = init_ctx
            .construct_dice(TenantDiceInputs {
                io: io.dupe(),
                digest_config,
                ignore_set: ignore_set.dupe(),
                root_config,
                tenting_acl_provider,
                dice_state_path: paths.dice_state_path().as_ref(),
                provider: dice_provider,
                lifetime_guard: blocking_executor.lifetime_guard(),
                memory_pressure: shared
                    .memory_tracker
                    .map(|tracker| tracker.memory_pressure()),
            })
            .await?;

        let dep_file_cache = create_dep_file_cache();
        eviction_gate.add_dep_files(&dep_file_cache);

        let file_watcher = if init_ctx.in_process
            && root_config
                .get(BuckconfigKeyRef {
                    section: "buck2",
                    property: "file_watcher",
                })
                .is_none()
        {
            None
        } else {
            tracing::info!("Creating file watcher...");
            Some(
                <dyn FileWatcher>::new(
                    fb,
                    paths.project_root(),
                    root_config,
                    file_watcher_ignores,
                    dep_file_cache.dupe(),
                )
                .with_buck_error_context(|| {
                    format!(
                        "Error creating a FileWatcher for project root `{}`",
                        paths.project_root()
                    )
                })?,
            )
        };

        // TODO(bobyf): Eagerly sync the file watcher here once the DICE commit panic is fixed.

        let use_network_action_output_cache = root_config
            .parse(BuckconfigKeyRef {
                section: "buck2",
                property: "use_network_action_output_cache",
            })?
            .unwrap_or(false);

        let detect_eden_restart = root_config
            .parse(BuckconfigKeyRef {
                section: "buck2",
                property: "detect_eden_restart",
            })?
            .unwrap_or(false);

        let paranoid = if init_ctx.daemon_startup_config.startup_options.paranoid {
            Some(ParanoidDownloader::new(
                fs.clone(),
                blocking_executor.dupe(),
                re_client_manager.dupe(),
                paths.paranoid_cache_dir(),
            ))
        } else {
            None
        };

        let remote_dep_files_enabled = root_config
            .parse(BuckconfigKeyRef {
                section: "build",
                property: "remote_dep_file_cache_enabled",
            })?
            .unwrap_or(false);

        let action_freezing_enabled = init_ctx
            .daemon_startup_config
            .startup_options
            .resource_control
            .enable_suspension;

        let evicts_on_memory_pressure = init_ctx
            .daemon_startup_config
            .startup_options
            .hydration
            .as_ref()
            .is_some_and(|hydration| hydration.eviction_policy.evicts_on_memory_pressure());
        // Under `on_memory_pressure` only the memory tracker evicts, so without one an idle
        // page-out would write rows for values that never leave memory.
        let evictions_impossible = evicts_on_memory_pressure && shared.memory_tracker.is_none();
        let page_out_on_idle = init_ctx
            .daemon_startup_config
            .idle_page_out_config_for_isolation_dir(paths.isolation())
            .filter(|_| !evictions_impossible)
            .map(|hydration| PageOutThresholds {
                min_free_disk_gb: hydration.page_out_min_free_disk_gb,
            });
        if evictions_impossible {
            tracing::info!(
                "Idle page-out disabled: `hydration.eviction_policy` is `on_memory_pressure` \
                 and this daemon has no memory tracker to see pressure with"
            );
        }

        let tags = vec![
            format!(
                "dice-sharing:{}",
                init_ctx.daemon_startup_config.startup_options.share_dice
            ),
            format!(
                "sqlite-materializer-state:{}",
                disk_state_options.sqlite_materializer_state
            ),
            format!("paranoid:{}", paranoid.is_some()),
            format!("remote-dep-files:{}", remote_dep_files_enabled),
            #[cfg(fbcode_build)]
            format!(
                "respect-file-symlinks:{}",
                re_client_manager.static_metadata().respect_file_symlinks
            ),
            format!("use-eden-thrift-read:{}", use_eden_thrift_read),
            format!("memory_tracker-enabled:{}", shared.memory_tracker.is_some()),
            format!("action-freezing-enabled:{}", action_freezing_enabled),
        ];

        let repo = Arc::new(RepoState {
            paths,
            file_watcher,
            io,
            ignore_set,
            materializer,
            use_network_action_output_cache,
            restart_daemon_on_error: root_config
                .parse::<RolloutPercentage>(BuckconfigKeyRef {
                    section: "buck2",
                    property: "restarter",
                })?
                .unwrap_or_else(RolloutPercentage::never)
                .roll(),
            disk_state_options,
            create_unhashed_outputs_lock: Arc::new(Mutex::new(())),
            materializer_state_identity,
            previous_command_data: LockedPreviousCommandData::new(),
            incremental_db_state,
            persisted_dep_file_cache,
            buck_out_root_physical_size,
            dep_file_cache,
            paranoid,
            re_use_case: invocation_re_use_case(
                root_config,
                RemoteExecutorUseCase::buck2_default(),
            )?,
            blocking_executor,
            buckconfig_metadata: parse_buckconfig_metadata(root_config),
            tags,
            system_warning_config: SystemWarningConfig::from_config(root_config)?,
            detect_eden_restart,
            defer_write_actions,
            ttl_refresh_frequency,
            clean_scratch_on_idle: root_config
                .parse::<RolloutPercentage>(BuckconfigKeyRef {
                    section: "buck2",
                    property: "clean_scratch_on_idle",
                })?
                .unwrap_or_else(RolloutPercentage::never)
                .roll(),
            page_out_on_idle,
            shared_worker_pool: parking_lot::Mutex::new(None),
        });

        #[cfg(fbcode_build)]
        {
            let root_path = std::path::PathBuf::from(repo.paths.project_root().root().as_os_str());
            if !buck2_env!("BUCK2_DISABLE_EDEN_HEALTH_CHECK", bool)?
                && detect_eden::is_eden(root_path).unwrap_or(false)
            {
                tracing::trace!("EdenFS root detected; starting health check job");
                crate::daemon::server::eden_health::edenfs_health_check(
                    fb,
                    repo.paths.project_root().dupe(),
                )
                .await;
            }
        }

        Ok(Arc::new(Self {
            repo,
            generation,
            dice_manager,
            eviction_gate,
            disk_ownership,
            cancellation,
        }))
    }

    pub async fn spawn_dice_dump(
        &self,
        path: &Path,
        format: DiceDumpFormat,
    ) -> buck2_error::Result<()> {
        crate::daemon::dice_dump::dice_dump_spawn(self.dice_manager.unsafe_dice(), path, format)
            .await
    }
}

impl RepoState {
    /// The worker pool kept across the commands of this repo, with a command's settings applied.
    pub(crate) fn shared_worker_pool(
        &self,
        graceful_shutdown_timeout_s: Option<u32>,
        idle_timeout: Duration,
    ) -> Arc<WorkerPool> {
        let pool = self
            .shared_worker_pool
            .lock()
            .get_or_insert_with(|| {
                WorkerPool::across_commands(graceful_shutdown_timeout_s, idle_timeout)
            })
            .dupe();
        pool.begin_command(graceful_shutdown_timeout_s, idle_timeout);
        pool
    }
}

/// Tenant states known to this daemon.
///
/// Clients without an explicit identity may select the sole initialized tenant. Daemon status
/// keeps the initial tenant's metadata without retaining its disk services.
#[derive(Allocative)]
struct TenantStateRegistry {
    /// Prefer the initial tenant for snapshots while it remains alive.
    #[allocative(skip)]
    initial_state: Weak<TenantState>,
    initial_metadata: TenantStatusMetadata,
    #[allocative(skip)]
    disk_owners: StdMutex<BuckMutMap<TenantKey, Weak<Semaphore>>>,
    #[allocative(skip)]
    dice_engines: StdMutex<Vec<Weak<Dice>>>,
    tenants: Arc<StdMutex<TenantMap>>,
    #[allocative(skip)]
    next_generation: AtomicU64,
    #[allocative(skip)]
    exit: ExitGate,
    #[allocative(skip)]
    evictions: Arc<StdMutex<EvictionMap>>,
    /// What last evicted each tenant key, reported by the next generation of that tenant.
    #[allocative(skip)]
    eviction_reasons: StdMutex<BuckMutMap<TenantKey, String>>,
    /// Under daemon sharing a command must name a registered tenant generation.
    unidaemon: bool,
    #[allocative(skip)]
    runtime: Handle,
}

/// The one decision that ends a shared daemon. It commits to exit when nothing is registered and no
/// eviction is still draining, checked under the registry lock as each eviction completes. A
/// registration either lands before the commit and is served, or finds it.
#[derive(Clone, Dupe)]
struct ExitGate(Arc<ExitGateState>);

struct ExitGateState {
    tenants: Arc<StdMutex<TenantMap>>,
    /// Evictions begun and not yet settled. The daemon exits only after the last one, so it never
    /// leaves while an eviction holds a tenant's disk.
    draining: AtomicUsize,
    /// Set once, under the `tenants` lock: no tenant registers after this.
    committed: AtomicBool,
    /// Started once, when the commit is made here. A whole-daemon shutdown that commits for itself
    /// starts its own.
    shutdown: OnceLock<Weak<DaemonShutdown>>,
    /// When the registry last became empty, while it is empty. Kept under the `tenants` lock.
    vacant_since: StdMutex<Option<Instant>>,
    /// The registry's evictions, read for the bounds clients put on them.
    evictions: Arc<StdMutex<EvictionMap>>,
    /// The worker runtime, which evictions drain on. It is never shut down, so a drain outlives any
    /// request and ends only with the process.
    runtime: Handle,
}

impl Deref for ExitGate {
    type Target = ExitGateState;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl ExitGate {
    fn new(
        tenants: Arc<StdMutex<TenantMap>>,
        evictions: Arc<StdMutex<EvictionMap>>,
        runtime: Handle,
    ) -> Self {
        Self(Arc::new(ExitGateState {
            tenants,
            draining: AtomicUsize::new(0),
            committed: AtomicBool::new(false),
            shutdown: OnceLock::new(),
            vacant_since: StdMutex::new(None),
            evictions,
            runtime,
        }))
    }

    fn exiting(&self) -> bool {
        self.committed.load(Ordering::Acquire)
    }

    /// Records a change to the registry; called with the `tenants` lock held.
    fn registry_changed_locked(&self, tenants: &TenantMap) {
        let mut vacant_since = self
            .vacant_since
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match (tenants.is_empty(), *vacant_since) {
            (true, None) => *vacant_since = Some(Instant::now()),
            (false, Some(_)) => *vacant_since = None,
            _ => {}
        }
    }

    /// Commits if nothing is registered and `admit` agrees. Runs under the `tenants` lock, the only
    /// place a commit is made. Returns whether this call made it.
    fn commit_if(&self, admit: impl FnOnce() -> bool) -> bool {
        let committed_now = {
            let tenants = self
                .tenants
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            // `admit` always runs, under the lock: `settle` counts its eviction out of `draining`
            // in it, and the refusal to recreate an unshared daemon's tenant reads `draining` under
            // the same lock.
            let admitted = admit();
            if !admitted || self.exiting() || !tenants.is_empty() {
                return false;
            }
            // Installed before the daemon serves and dropped only as it exits. Committing with no
            // shutdown to start would refuse every request for good.
            let Some(shutdown) = self.shutdown.get().and_then(Weak::upgrade) else {
                tracing::error!(
                    "The registry has no shutdown to start, and does not commit to exit"
                );
                return false;
            };
            self.committed.store(true, Ordering::Release);
            shutdown
        };
        committed_now.start_after_final_tenant_eviction();
        true
    }

    /// Commits to exit when nothing has been registered for `at_least` and no running eviction is
    /// bounded by a client's budget. For a drain that never finishes: the daemon exits anyway and
    /// the shutdown watchdog ends the drain with the process. A bounded eviction is left to its
    /// bound. Returns whether this call made the commit.
    fn commit_if_vacant_for(&self, at_least: Duration) -> bool {
        self.commit_if(|| {
            self.vacant_since
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .is_some_and(|since| Instant::now() - since >= at_least)
                && !self
                    .evictions
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .values()
                    .any(|eviction| eviction.running() && eviction.watchdog.armed())
        })
    }

    /// Commits regardless of what is registered, for a whole-daemon shutdown its caller starts.
    /// Called with the `tenants` lock held so nothing registers in between.
    fn commit_locked(&self, _tenants: &TenantMap) {
        self.committed.store(true, Ordering::Release);
    }

    /// Settles an eviction: commits if nothing is registered and no other eviction is draining.
    /// Returns whether the daemon exits. Called once per eviction begun.
    fn settle(&self) -> bool {
        self.commit_if(|| self.draining.fetch_sub(1, Ordering::AcqRel) == 1);
        self.exiting()
    }
}

/// The eviction reason for a generation whose proxy was lost: the daemon's own doing, unlike a
/// client's `kill` or `clean`.
const PROXY_LOSS_EVICTION: &str = "proxy-loss";

/// Why a generation is evicted.
#[derive(Clone, Copy)]
enum EvictionCause<'a> {
    /// A client's command, named by its reason.
    Client(&'a str),
    /// The daemon's cleanup of a registration that failed, named by the registering command. Unlike
    /// a client's command, it does not stand against the generation's other registrants.
    FailedRegistration(&'a str),
    /// The daemon's own doing, on the loss of the generation's proxy. `recovery_allowed` lets the
    /// lost proxy's supervisor register a replacement once the eviction completes; nobody asked for
    /// that, and a proxy stopped on purpose forgoes it. A registration in flight is a request and
    /// is made again whatever lost the proxy.
    ProxyLoss { recovery_allowed: bool },
}

impl<'a> EvictionCause<'a> {
    fn reason(self) -> &'a str {
        match self {
            Self::Client(reason) | Self::FailedRegistration(reason) => reason,
            Self::ProxyLoss { .. } => PROXY_LOSS_EVICTION,
        }
    }

    fn recovery_allowed(self) -> bool {
        matches!(
            self,
            Self::ProxyLoss {
                recovery_allowed: true
            }
        )
    }
}

/// How long the registry may stay empty while an unbounded eviction drains before the daemon exits
/// without it. Generous, because it only matters for a drain that never finishes; a bounded
/// eviction has a client's budget instead.
const FINAL_DRAIN_TIMEOUT: Duration = Duration::from_secs(30);

/// How often a drain past its budget is checked against [`FINAL_DRAIN_TIMEOUT`].
const FINAL_DRAIN_POLL: Duration = Duration::from_secs(5);

/// [`FINAL_DRAIN_TIMEOUT`], or what a test holding an eviction open allows instead.
fn final_drain_timeout() -> Duration {
    buck2_env!(
        "BUCK2_TEST_UNIDAEMON_FINAL_DRAIN_TIMEOUT_S",
        type = u64,
        applicability = testing
    )
    .ok()
    .flatten()
    .map_or(FINAL_DRAIN_TIMEOUT, Duration::from_secs)
}

/// Why a tenant could not be reserved a generation.
pub(crate) enum ReservationFailure {
    /// The daemon has committed to exit; see [`DaemonStateData::exiting`].
    Exiting,
    Failed(buck2_error::Error),
}

impl ReservationFailure {
    pub(crate) fn into_error(self) -> buck2_error::Error {
        match self {
            Self::Exiting => buck2_error!(
                ErrorTag::Input,
                "The daemon is shutting down after its final tenant was evicted"
            ),
            Self::Failed(error) => error,
        }
    }
}

/// Why a reserved tenant could not be registered.
pub(crate) enum RegistrationFailure {
    /// The generation was evicted by the loss of its proxy before its registration completed. The
    /// tenant itself is fine and a new registration gets a fresh generation. An eviction a client
    /// asked for, by `kill` or `clean`, is reported as [`Self::Failed`], since it meant to stop the
    /// command.
    Evicted(buck2_error::Error),
    /// The tenant could not be initialized.
    Failed(buck2_error::Error),
}

/// A tenant generation in the registry whose state has not been initialized by the caller yet.
pub(crate) struct TenantReservation {
    paths: TenantPaths,
    entry: Arc<TenantStateSlot<TenantState>>,
}

impl TenantReservation {
    pub(crate) fn generation(&self) -> u64 {
        self.entry.generation
    }

    /// Attaches a registrant to the generation for as long as the registration runs.
    pub(crate) fn registrant(&self) -> Registrant {
        Registrant::attach(&self.entry)
    }

    /// Whether the generation was evicted on its proxy's loss. Read after the registrant has left,
    /// so the eviction and the registrant cannot both miss each other. An eviction that found the
    /// registrant attached leaves the generation to it. One that found it gone may recover the
    /// tenant too, through a registration that shares the next generation.
    pub(crate) fn proxy_lost(&self) -> Arc<AtomicBool> {
        self.entry.proxy_lost.dupe()
    }
}

/// A client registering a generation. Clients of one tenant may register concurrently and share
/// a generation, and a generation whose registration completed serves clients that are not
/// registering it, so a registration that does not complete may only evict a generation that
/// no registrant and no tenant state holds.
pub(crate) struct Registrant<T: Allocative = TenantState> {
    entry: Arc<TenantStateSlot<T>>,
}

impl<T: Allocative> Registrant<T> {
    fn attach(entry: &Arc<TenantStateSlot<T>>) -> Self {
        entry.registrants.fetch_add(1, Ordering::AcqRel);
        Self {
            entry: entry.clone(),
        }
    }

    /// Detaches from the generation. Returns whether it was the last registrant of a generation
    /// whose state never initialized, which nothing else will evict.
    pub(crate) fn leave(self) -> bool {
        // Ordered with the eviction's reads of `proxy_lost` and `registrants`, so one of the two
        // sees the other; see [`TenantReservation::proxy_lost`].
        let remaining = self.entry.registrants.fetch_sub(1, Ordering::SeqCst) - 1;
        remaining == 0 && self.entry.state.get().is_none()
    }
}

struct TenantStateSlot<T: Allocative> {
    spec: TenantSpec,
    generation: u64,
    identity: Arc<TenantGeneration>,
    state: OnceCell<Arc<T>>,
    disk_ownership: Arc<Semaphore>,
    cancellation: Arc<CancellationScope>,
    registrants: AtomicUsize,
    /// The generation was evicted because its proxy was lost, not by a client's command, so a
    /// registration it overtook may be made again. Shared with its eviction, which a client's
    /// command may join.
    proxy_lost: Arc<AtomicBool>,
}

impl<T: Allocative> Allocative for TenantStateSlot<T> {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut allocative::Visitor<'b>) {
        let mut visitor = visitor.enter_self_sized::<Self>();
        visitor.visit_field(allocative::Key::new("spec"), &self.spec);
        visitor.visit_field(allocative::Key::new("generation"), &self.generation);
        if let Some(state) = self.state.get() {
            visitor.visit_field(allocative::Key::new("state"), state);
        }
        visitor.exit();
    }
}

impl<T: Allocative> TenantStateSlot<T> {
    fn new(
        spec: TenantSpec,
        identity: Arc<TenantGeneration>,
        disk_ownership: Arc<Semaphore>,
        cancellation: Arc<CancellationScope>,
    ) -> Self {
        Self {
            spec,
            generation: identity.number(),
            identity,
            state: OnceCell::new(),
            disk_ownership,
            cancellation,
            registrants: AtomicUsize::new(0),
            proxy_lost: Arc::new(AtomicBool::new(false)),
        }
    }

    async fn get_or_try_init<F, Fut>(&self, init: F) -> buck2_error::Result<Arc<T>>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = buck2_error::Result<Arc<T>>>,
    {
        let _initialization = self.cancellation.register()?;
        self.state.get_or_try_init(init).await.map(Arc::clone)
    }

    fn is_initialized(&self) -> bool {
        self.state.get().is_some()
    }
}

impl TenantStateRegistry {
    /// An initialized tenant the daemon serves, if it has one: the initial tenant while it is
    /// registered, else any other.
    ///
    /// The initial tenant is matched by address, not by upgrading the weak reference: an
    /// upgrade could be the last strong reference to an evicted tenant, whose state must not
    /// drop under the registry lock.
    fn live_tenant(&self) -> Option<Arc<TenantState>> {
        let tenants = self
            .tenants
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let initial = Weak::as_ptr(&self.initial_state);
        tenants
            .values()
            .filter_map(|slot| slot.state.get())
            .find(|state| std::ptr::eq(Arc::as_ptr(state), initial))
            .or_else(|| tenants.values().find_map(|slot| slot.state.get()))
            .cloned()
    }

    async fn new(
        initial_tenant: Arc<TenantState>,
        unidaemon: bool,
        runtime: Handle,
    ) -> buck2_error::Result<Self> {
        let spec = TenantSpec::from_tenant_paths(&initial_tenant.repo.paths);
        let disk_ownership = initial_tenant.disk_ownership.clone();
        let entry = Arc::new(TenantStateSlot::new(
            spec.clone(),
            initial_tenant.generation.dupe(),
            disk_ownership.clone(),
            initial_tenant.cancellation.clone(),
        ));
        entry
            .state
            .set(initial_tenant.clone())
            .map_err(|_| buck2_error!(ErrorTag::Tier0, "Initial tenant slot should be empty"))?;
        let tenants = Arc::new(StdMutex::new(BuckMutMap::from_iter([(
            spec.key().clone(),
            entry,
        )])));
        let evictions = Arc::new(StdMutex::new(BuckMutMap::default()));
        Ok(Self {
            initial_state: Arc::downgrade(&initial_tenant),
            initial_metadata: TenantStatusMetadata::new(&initial_tenant.repo),
            exit: ExitGate::new(tenants.dupe(), evictions.dupe(), runtime.clone()),
            tenants,
            disk_owners: StdMutex::new(BuckMutMap::from_iter([(
                spec.key().clone(),
                Arc::downgrade(&disk_ownership),
            )])),
            dice_engines: StdMutex::new(vec![Arc::downgrade(
                initial_tenant.dice_manager.unsafe_dice(),
            )]),
            next_generation: AtomicU64::new(TenantGeneration::INITIAL_NUMBER + 1),
            evictions,
            eviction_reasons: StdMutex::new(BuckMutMap::default()),
            unidaemon,
            runtime,
        })
    }

    async fn get_or_create<F, Fut>(
        &self,
        spec: TenantSpec,
        allow_registration: bool,
        expected_generation: Option<u64>,
        create: F,
    ) -> buck2_error::Result<Arc<TenantState>>
    where
        F: FnOnce(Arc<Semaphore>, Arc<CancellationScope>, Arc<TenantGeneration>) -> Fut
            + Send
            + 'static,
        Fut: Future<Output = buck2_error::Result<Arc<TenantState>>> + Send + 'static,
    {
        let entry = self
            .reserve(&spec, allow_registration, expected_generation)
            .map_err(ReservationFailure::into_error)?;
        self.initialize(entry, create).await
    }

    /// The completion of every eviction of an earlier generation of the tenant that is still
    /// running.
    fn pending_evictions(
        &self,
        key: &TenantKey,
        before_generation: u64,
    ) -> Vec<Shared<BoxFuture<'static, ()>>> {
        let evictions = self
            .evictions
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        running_evictions(&evictions, key)
            .filter(|(generation, _)| *generation < before_generation)
            .map(|(_, eviction)| eviction.completed.clone())
            .collect()
    }

    /// An unshared daemon serves one tenant and does not recreate it. Once evicted, the tenant
    /// leaves with the eviction and the next command starts a daemon of its own. Called with the
    /// `tenants` lock held.
    fn refuse_recreation_locked(
        &self,
        tenants: &TenantMap,
        key: &TenantKey,
    ) -> Result<(), ReservationFailure> {
        if !self.unidaemon
            && !tenants.contains_key(key)
            && self.exit.draining.load(Ordering::Acquire) > 0
        {
            return Err(ReservationFailure::Failed(buck2_error!(
                ErrorTag::Input,
                "The daemon is shutting down: its tenant was evicted"
            )));
        }
        Ok(())
    }

    /// The registry's entry for the tenant, created with a new generation if it has none. The
    /// entry's state is initialized by [`Self::initialize`].
    fn reserve(
        &self,
        spec: &TenantSpec,
        allow_registration: bool,
        expected_generation: Option<u64>,
    ) -> Result<Arc<TenantStateSlot<TenantState>>, ReservationFailure> {
        let key = spec.key().clone();
        let entry = {
            let mut tenants = self
                .tenants
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.refuse_if_exiting()?;
            self.refuse_recreation_locked(&tenants, &key)?;
            if self.unidaemon && !allow_registration {
                let current = tenants.get(&key).ok_or_else(|| {
                    ReservationFailure::Failed(buck2_error!(
                        ErrorTag::Input,
                        "Tenant requires registration"
                    ))
                })?;
                if expected_generation != Some(current.generation) {
                    return Err(ReservationFailure::Failed(buck2_error!(
                        ErrorTag::Input,
                        "Command addressed an evicted tenant generation"
                    )));
                }
            }
            let entry = tenants
                .entry(key)
                .or_insert_with(|| self.new_slot_locked(spec))
                .clone();
            self.exit.registry_changed_locked(&tenants);
            entry
        };
        Self::check_spec(&entry, spec)?;
        Ok(entry)
    }

    fn refuse_if_exiting(&self) -> Result<(), ReservationFailure> {
        if self.exit.exiting() {
            return Err(ReservationFailure::Exiting);
        }
        Ok(())
    }

    fn check_spec(
        entry: &TenantStateSlot<TenantState>,
        spec: &TenantSpec,
    ) -> Result<(), ReservationFailure> {
        if entry.spec != *spec {
            return Err(ReservationFailure::Failed(buck2_error!(
                ErrorTag::Input,
                "Tenant key `{:?}` was requested with conflicting specifications",
                spec.key()
            )));
        }
        Ok(())
    }

    /// A slot for a new generation of the tenant; called with the `tenants` lock held.
    fn new_slot_locked(&self, spec: &TenantSpec) -> Arc<TenantStateSlot<TenantState>> {
        let key = spec.key().clone();
        let generation = self.next_generation.fetch_add(1, Ordering::Relaxed);
        // Taken here: the reason names the eviction this generation replaces. A later generation
        // joining a vacated slot is a plain join.
        let started_reason = match self
            .eviction_reasons
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&key)
        {
            Some(evicted_by) => format!("recreated:{evicted_by}"),
            None => "joined".to_owned(),
        };
        let mut owners = self
            .disk_owners
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        owners.retain(|_, gate| gate.strong_count() != 0);
        let disk_ownership = owners.get(&key).and_then(Weak::upgrade).unwrap_or_else(|| {
            let gate = Arc::new(Semaphore::new(1));
            owners.insert(key.clone(), Arc::downgrade(&gate));
            gate
        });
        Arc::new(TenantStateSlot::new(
            spec.clone(),
            Arc::new(TenantGeneration::new(key, generation, started_reason)),
            disk_ownership,
            Arc::new(CancellationScope::new()),
        ))
    }

    /// Evicts generation `generation` of the tenant, if it is the current one, and reserves the
    /// next under the same lock. The tenant is never absent from the registry, so an exit decided
    /// meanwhile cannot end the daemon under it, and an eviction of the tenant meanwhile takes the
    /// next generation too.
    fn replace_generation(
        &self,
        spec: &TenantSpec,
        generation: u64,
        reason: &str,
    ) -> Result<(Option<TenantEviction>, Arc<TenantStateSlot<TenantState>>), ReservationFailure>
    {
        let key = spec.key();
        let mut tenants = self
            .tenants
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut evictions = self
            .evictions
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        self.refuse_if_exiting()?;
        self.refuse_recreation_locked(&tenants, key)?;
        if let Some(current) = tenants.get(key) {
            Self::check_spec(current, spec)?;
        }
        let eviction = match tenants.get(key) {
            Some(current) if current.generation == generation => {
                let entry = tenants
                    .remove(key)
                    .expect("should be present: it was found under the lock");
                // The next generation is reserved below, so the registry is never left empty.
                Some(self.evict_entry_locked(
                    &mut evictions,
                    entry,
                    EvictionCause::Client(reason),
                    false,
                ))
            }
            _ => None,
        };
        let entry = tenants
            .entry(key.clone())
            .or_insert_with(|| self.new_slot_locked(spec))
            .clone();
        self.exit.registry_changed_locked(&tenants);
        Ok((eviction, entry))
    }

    /// Waits for the entry's tenant state, initializing it if no one has.
    async fn initialize<F, Fut>(
        &self,
        entry: Arc<TenantStateSlot<TenantState>>,
        create: F,
    ) -> buck2_error::Result<Arc<TenantState>>
    where
        F: FnOnce(Arc<Semaphore>, Arc<CancellationScope>, Arc<TenantGeneration>) -> Fut
            + Send
            + 'static,
        Fut: Future<Output = buck2_error::Result<Arc<TenantState>>> + Send + 'static,
    {
        let key = entry.spec.key().clone();
        let state = entry
            .get_or_try_init(|| async {
                let disk_ownership = entry.disk_ownership.clone();
                let cancellation = entry.cancellation.clone();
                let identity = entry.identity.dupe();
                let (initialize, _) = entry.cancellation.spawn(&self.runtime, move |context| {
                    context
                        .critical_section(move || create(disk_ownership, cancellation, identity))
                        .boxed()
                });
                let state = initialize.await.map_err(|error| {
                    buck2_error!(
                        ErrorTag::Input,
                        "Tenant generation was evicted during initialization: {error}"
                    )
                })??;
                let actual_key = TenantKey::from_tenant_paths(&state.repo.paths);
                if actual_key != key {
                    return Err(buck2_error!(
                        buck2_error::ErrorTag::Input,
                        "Constructed tenant key `{:?}` did not match requested key `{:?}`",
                        actual_key,
                        key
                    ));
                }
                let mut engines = self
                    .dice_engines
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                engines.retain(|engine| engine.strong_count() != 0);
                engines.push(Arc::downgrade(state.dice_manager.unsafe_dice()));
                Ok(state)
            })
            .await?;
        let tenants = self
            .tenants
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !tenants
            .get(&key)
            .is_some_and(|registered| Arc::ptr_eq(registered, &entry))
        {
            return Err(buck2_error!(
                ErrorTag::Input,
                "Tenant generation was evicted during initialization"
            ));
        }
        Ok(state)
    }

    fn status_tenant(&self) -> Option<Arc<TenantState>> {
        self.initial_state.upgrade().or_else(|| {
            self.tenants
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .values()
                .find_map(|entry| entry.state.get().cloned())
        })
    }

    fn legacy_tenant(&self) -> Option<Arc<TenantState>> {
        let tenants = self
            .tenants
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let initialized_tenant_count = Self::count_initialized(&tenants);
        (initialized_tenant_count == 1)
            .then(|| {
                tenants
                    .values()
                    .find_map(|entry| entry.state.get().map(Arc::clone))
            })
            .flatten()
    }

    fn count_initialized(tenants: &TenantMap) -> usize {
        tenants
            .values()
            .filter(|entry| entry.is_initialized())
            .count()
    }

    fn initialized_count(&self) -> usize {
        Self::count_initialized(
            &self
                .tenants
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        )
    }

    fn evict_generation(
        &self,
        key: &TenantKey,
        expected: Option<u64>,
        reason: &str,
    ) -> Option<TenantEviction> {
        self.evict_generation_impl(key, expected, EvictionCause::Client(reason))
    }

    /// Evicts generation `expected` of a tenant whose registration failed, if it is still current,
    /// joining an eviction already under way.
    fn evict_failed_generation(
        &self,
        key: &TenantKey,
        expected: u64,
        reason: &str,
    ) -> Option<TenantEviction> {
        self.evict_generation_impl(
            key,
            Some(expected),
            EvictionCause::FailedRegistration(reason),
        )
    }

    /// Evicts the tenant's generation, `expected` or the current one, joining an eviction already
    /// under way.
    fn evict_generation_impl(
        &self,
        key: &TenantKey,
        expected: Option<u64>,
        cause: EvictionCause,
    ) -> Option<TenantEviction> {
        let mut tenants = self
            .tenants
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut evictions = self
            .evictions
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let under_way = match expected {
            Some(expected) => evictions.get(&(key.clone(), expected)),
            // A request for the current generation of a tenant that has none means the latest one
            // still being evicted, if any.
            None if !tenants.contains_key(key) => running_evictions(&evictions, key)
                .max_by_key(|(generation, _)| *generation)
                .map(|(_, eviction)| eviction),
            None => None,
        };
        if let Some(eviction) = under_way {
            // A completed eviction's marks have already been read; a fenced request still
            // reports it.
            if eviction.running() {
                if !cause.recovery_allowed() {
                    eviction.recovery_allowed.store(false, Ordering::Release);
                }
                if let EvictionCause::Client(_) = cause {
                    eviction.proxy_lost.store(false, Ordering::Release);
                }
            }
            return Some(eviction.clone());
        }
        if let Some(expected) = expected
            && !tenants
                .get(key)
                .is_some_and(|entry| entry.generation == expected)
        {
            return None;
        }
        let entry = tenants.remove(key)?;
        self.exit.registry_changed_locked(&tenants);
        let empties_registry = tenants.is_empty();
        Some(self.evict_entry_locked(&mut evictions, entry, cause, empties_registry))
    }

    /// Evicts `entry`, which the caller removed from `tenants` under the lock it still holds.
    fn evict_entry_locked(
        &self,
        evictions: &mut EvictionMap,
        entry: Arc<TenantStateSlot<TenantState>>,
        cause: EvictionCause,
        empties_registry: bool,
    ) -> TenantEviction {
        let key = entry.spec.key().clone();
        self.record_eviction_reason(&key, cause.reason());
        if let EvictionCause::ProxyLoss { .. } = cause {
            entry.proxy_lost.store(true, Ordering::SeqCst);
        }
        entry.cancellation.cancel();
        if let Some(state) = entry.state.get() {
            state.dice_manager.retire();
        }
        // A generation that never finished initializing has no tenant to give back. One still being
        // registered is its registrant's to register again: that client gets the failure and
        // decides whether to retry.
        let recovery_allowed = cause.recovery_allowed()
            && entry.state.get().is_some()
            && entry.registrants.load(Ordering::SeqCst) == 0;
        let watchdog = Arc::new(super::proxies::TenantEvictionWatchdog::default());
        let proxy_lost = entry.proxy_lost.dupe();
        let eviction = TenantEviction {
            generation: entry.generation,
            empties_registry,
            completed: Self::finish_eviction(vec![entry], Some(watchdog.dupe()), self.exit.dupe()),
            started: Instant::now(),
            watchdog,
            recovery_allowed: Arc::new(AtomicBool::new(recovery_allowed)),
            proxy_lost,
        };
        evictions.retain(|_, previous| previous.running());
        evictions.insert((key, eviction.generation), eviction.clone());
        eviction
    }

    /// Must be called with the `tenants` lock held so a replacement cannot register in between.
    fn record_eviction_reason(&self, key: &TenantKey, reason: &str) {
        self.eviction_reasons
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(key.clone(), reason.to_owned());
    }

    fn evict_project(
        &self,
        project_root: &AbsNormPath,
        isolation: Option<&FileName>,
        reason: &str,
    ) -> ProjectTenantEviction {
        let started = Instant::now();
        let mut tenants = self
            .tenants
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut evictions = self
            .evictions
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut generations = Vec::new();
        let mut evicted = Vec::new();
        let in_project = |key: &TenantKey| {
            key.project_root() == project_root
                && isolation.is_none_or(|isolation| key.isolation() == isolation)
        };
        tenants.retain(|key, entry| {
            let matches = in_project(key);
            if matches {
                self.record_eviction_reason(key, reason);
                entry.cancellation.cancel();
                evicted.push(entry.clone());
                if let Some(state) = entry.state.get() {
                    state.dice_manager.retire();
                }
                generations.push(entry.generation);
            }
            !matches
        });
        self.exit.registry_changed_locked(&tenants);
        generations.sort_unstable();
        // The evictions are recorded per generation like any other, so that a registration of
        // one of these tenants waits for them and a fenced request for a generation joins them.
        // No request of its own bounds a project eviction; a fenced request for one of its
        // generations arms the shared watchdog with its budget, which then bounds the whole
        // eviction.
        let watchdog = Arc::new(super::proxies::TenantEvictionWatchdog::default());
        let keys: Vec<_> = evicted
            .iter()
            .map(|entry| {
                (
                    entry.spec.key().clone(),
                    entry.generation,
                    entry.proxy_lost.dupe(),
                )
            })
            .collect();
        evictions.retain(|_, previous| previous.running());
        // The project's evictions already under way count as this client's too, so no lost proxy's
        // generation is recovered, and no registration they overtook is made again.
        let mut under_way = Vec::new();
        for ((key, _), eviction) in evictions.iter() {
            if in_project(key) {
                eviction.recovery_allowed.store(false, Ordering::Release);
                eviction.proxy_lost.store(false, Ordering::Release);
                under_way.push(eviction.completed.clone());
            }
        }
        // Nothing evicted means nothing to settle: a project with no tenant here does not decide
        // the daemon's exit. The project's eviction completes together with the evictions already
        // under way; each generation keeps its own record.
        let empties_registry = !evicted.is_empty() && tenants.is_empty();
        let completed = if evicted.is_empty() {
            futures::future::ready(()).boxed().shared()
        } else {
            Self::finish_eviction(evicted, Some(watchdog.dupe()), self.exit.dupe())
        };
        under_way.push(completed.clone());
        let project_completed = join_all(under_way).map(|_| ()).boxed().shared();
        for (key, generation, proxy_lost) in keys {
            evictions.insert(
                (key, generation),
                TenantEviction {
                    generation,
                    empties_registry,
                    completed: completed.clone(),
                    started,
                    watchdog: watchdog.dupe(),
                    recovery_allowed: Arc::new(AtomicBool::new(false)),
                    proxy_lost,
                },
            );
        }
        ProjectTenantEviction {
            generations,
            completed: project_completed,
        }
    }

    fn evict_all(&self, reason: &str) -> Vec<TenantEviction> {
        let started = Instant::now();
        let mut tenants = self
            .tenants
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut evictions = self
            .evictions
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        self.exit.commit_locked(&tenants);
        for (key, entry) in tenants.drain() {
            self.record_eviction_reason(&key, reason);
            entry.cancellation.cancel();
            if let Some(state) = entry.state.get() {
                state.dice_manager.retire();
            }
            let watchdog = Arc::new(super::proxies::TenantEvictionWatchdog::default());
            let proxy_lost = entry.proxy_lost.dupe();
            evictions.insert(
                (key, entry.generation),
                TenantEviction {
                    generation: entry.generation,
                    empties_registry: true,
                    // Bounded by the shutdown its caller starts.
                    completed: Self::finish_eviction(
                        vec![entry],
                        Some(watchdog.dupe()),
                        self.exit.dupe(),
                    ),
                    started,
                    watchdog,
                    recovery_allowed: Arc::new(AtomicBool::new(false)),
                    proxy_lost,
                },
            );
        }
        evictions
            .values()
            .map(|eviction| {
                eviction.recovery_allowed.store(false, Ordering::Release);
                eviction.clone()
            })
            .collect()
    }

    /// Cancels the generations, waits for their work to stop, then lets the daemon decide whether
    /// it exits. If it continues, the generations' proxies are told to exit. If it exits, the
    /// proxies are left to notice it gone, so a client waiting on a proxy also waits for the
    /// daemon.
    fn finish_eviction(
        entries: Vec<Arc<TenantStateSlot<TenantState>>>,
        watchdog: Option<Arc<super::proxies::TenantEvictionWatchdog>>,
        exit: ExitGate,
    ) -> Shared<BoxFuture<'static, ()>> {
        let scopes = entries
            .iter()
            .map(|entry| entry.cancellation.clone())
            .collect::<Vec<_>>();
        let gate = buck2_env!(
            "BUCK2_TEST_UNIDAEMON_EVICTION_GATE",
            applicability = testing
        )
        .ok()
        .flatten()
        .and_then(|gate| gate.split_once(','))
        .filter(|(isolation, _)| {
            entries
                .iter()
                .any(|entry| entry.spec.key().isolation().as_str() == *isolation)
        })
        .map(|(_, path)| path.to_owned());
        let proxies: Vec<_> = entries
            .iter()
            .map(|entry| {
                (
                    entry.spec.key().project_root().to_string(),
                    entry.spec.key().isolation().to_string(),
                    entry.generation,
                )
            })
            .collect();
        // Under the caller's `tenants` lock, so no commit is decided between the tenant leaving the
        // registry and its eviction counting as draining.
        exit.draining.fetch_add(1, Ordering::AcqRel);
        let runtime = exit.runtime.clone();
        let drained = runtime.spawn(async move {
            if let Some(gate) = gate {
                tokio::fs::write(format!("{gate}.started"), b"evicting")
                    .await
                    .expect("publish eviction test marker");
                while !std::path::Path::new(&format!("{gate}.release")).exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
            // The generations' work refers to their state too. Waiting for it first makes
            // the references given up below the last ones, so that the state is dropped
            // there and not by whichever task ends last.
            futures::stream::iter(scopes.clone())
                .map(|scope| async move { scope.wait_for_spawned().await })
                .buffer_unordered(16)
                .collect::<Vec<_>>()
                .await;
            // This releases the generations' disk leases part of the way through: a
            // `TenantState` drops what holds its lease first. The rest is memory, which the
            // eviction does not wait for.
            drop(DropOnOwnThread::new(entries));
            futures::stream::iter(scopes)
                .map(|scope| async move { scope.wait().await })
                .buffer_unordered(16)
                .collect::<Vec<_>>()
                .await;
        });
        // On its own task: a drain that panics must still leave the daemon exiting when nothing is
        // registered, instead of lingering with no tenant.
        let settled = runtime.spawn(async move {
            let mut drained = drained;
            // A drain past its budget does not keep a tenantless daemon alive. Once nothing has
            // been registered for the budget, the daemon exits without the drain and the shutdown
            // watchdog ends it with the process. With a tenant registered the drain goes on, and
            // the eviction settles when it finishes.
            let outcome = loop {
                match tokio::time::timeout(FINAL_DRAIN_POLL, &mut drained).await {
                    Ok(outcome) => break outcome,
                    Err(_) => {
                        if exit.commit_if_vacant_for(final_drain_timeout()) {
                            tracing::warn!(
                                "Tenant eviction outlasted its budget; the daemon exits without it"
                            );
                            if let Some(watchdog) = watchdog {
                                watchdog.complete();
                            }
                            return;
                        }
                    }
                }
            };
            if let Err(error) = outcome {
                tracing::warn!("Tenant cancellation cleanup did not finish: {error:#}");
            }
            let retire_proxies = !exit.settle();
            if let (true, Some(retire)) = (retire_proxies, super::proxies::RETIRE_PROXY.get()) {
                if let Err(error) = tokio::task::spawn_blocking(move || {
                    for (project_root, isolation, generation) in &proxies {
                        retire(project_root, isolation, *generation);
                    }
                })
                .await
                {
                    tracing::warn!("Proxy retirement did not finish: {error:#}");
                }
            }
            if let Some(watchdog) = watchdog {
                watchdog.complete();
            }
        });
        settled
            .map(|result| {
                // A task that panicked is reported here, not to whoever waits for the eviction.
                if let Err(error) = result {
                    tracing::warn!("Tenant eviction did not settle: {error:#}");
                }
            })
            .boxed()
            .shared()
    }

    fn list(&self) -> Vec<TenantStateInfo> {
        let tenants = self
            .tenants
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut result: Vec<_> = tenants
            .values()
            .map(|entry| TenantStateInfo {
                key: entry.spec.key().clone(),
                generation: entry.generation,
                initialized: entry.is_initialized(),
                pending_registrations: entry.registrants.load(Ordering::Acquire),
            })
            .collect();
        result.sort_by(|a, b| {
            a.key
                .project_root()
                .as_os_str()
                .cmp(b.key.project_root().as_os_str())
                .then_with(|| a.key.isolation().as_str().cmp(b.key.isolation().as_str()))
        });
        result
    }
}

#[derive(Allocative)]
pub(crate) struct TenantStatusMetadata {
    pub paths: TenantPaths,
    pub io_provider: String,
    pub trace_io_enabled: bool,
    pub materializer_state_identity: Option<SqliteIdentity>,
}

impl TenantStatusMetadata {
    fn new(repo: &RepoState) -> Self {
        Self {
            // Status outlives evicted generations and must not delay their replacement.
            paths: repo.paths.without_lease(),
            io_provider: repo.io.name().to_owned(),
            trace_io_enabled: TracingIoProvider::from_io(&*repo.io).is_some(),
            materializer_state_identity: repo.materializer_state_identity.clone(),
        }
    }
}

pub struct TenantStateInfo {
    pub key: TenantKey,
    pub generation: u64,
    pub initialized: bool,
    /// Registrations of the generation that have not completed.
    pub pending_registrations: usize,
}

type TenantMap = BuckMutMap<TenantKey, Arc<TenantStateSlot<TenantState>>>;
type EvictionMap = BuckMutMap<(TenantKey, u64), TenantEviction>;

/// The evictions of the tenant still running, by generation.
fn running_evictions<'a>(
    evictions: &'a EvictionMap,
    key: &'a TenantKey,
) -> impl Iterator<Item = (u64, &'a TenantEviction)> + 'a {
    evictions
        .iter()
        .filter(move |((evicted, _), eviction)| evicted == key && eviction.running())
        .map(|((_, generation), eviction)| (*generation, eviction))
}

/// An eviction under way. Whether the daemon exits after it is the registry's call once `completed`
/// resolves; see [`DaemonStateData::exiting`].
#[derive(Clone)]
pub struct TenantEviction {
    pub generation: u64,
    /// The eviction began with nothing else registered. It ends the daemon unless a tenant
    /// registers before it completes.
    pub empties_registry: bool,
    pub(crate) completed: Shared<BoxFuture<'static, ()>>,
    pub(crate) started: Instant,
    pub(crate) watchdog: Arc<super::proxies::TenantEvictionWatchdog>,
    pub(crate) recovery_allowed: Arc<AtomicBool>,
    /// The evicted generation's flag, cleared by a client's command that joins the eviction.
    pub(crate) proxy_lost: Arc<AtomicBool>,
}

impl TenantEviction {
    /// Whether the eviction has not completed.
    pub(crate) fn running(&self) -> bool {
        self.completed.clone().now_or_never().is_none()
    }
}

/// The evictions of a project's tenants. Whether the daemon exits after them is the registry's call
/// once `completed` resolves; see [`DaemonStateData::exiting`].
pub struct ProjectTenantEviction {
    pub generations: Vec<u64>,
    pub(crate) completed: Shared<BoxFuture<'static, ()>>,
}

/// The command that evicted a tenant, as reported by the tenant's next generation.
fn eviction_reason(client_context: &ClientContext) -> &str {
    if client_context.command_name.is_empty() {
        "unknown"
    } else {
        &client_context.command_name
    }
}

fn tenant_paths_from_client_context(
    client_context: &ClientContext,
) -> buck2_error::Result<Option<TenantPaths>> {
    let Some(identity) = &client_context.tenant_identity else {
        return Ok(None);
    };

    let project_root = AbsNormPathBuf::try_from(identity.project_root.clone())
        .buck_error_context("Invalid tenant project root in client context")?;
    let isolation = FileNameBuf::try_from(identity.isolation.clone())
        .buck_error_context("Invalid tenant isolation in client context")?;
    Ok(Some(TenantPaths::new(
        ProjectRoot::new_unchecked(project_root),
        isolation,
    )))
}

/// Asks the CAS under the use case of whichever tenant the daemon serves at the time of the
/// pass. The walk over the digest interner is the daemon's, not a tenant's: a shared daemon
/// outlives the tenant it started with.
struct LiveTenantPresenceChecker {
    data: Arc<OnceLock<Weak<DaemonStateData>>>,
}

impl PresenceChecker for LiveTenantPresenceChecker {
    fn begin_pass(&self) -> Box<dyn PassPresenceChecker> {
        let data = self.data.get().and_then(Weak::upgrade);
        let tenant = data
            .as_ref()
            .and_then(|data| Some((data, data.tenants.live_tenant()?)));
        match tenant {
            Some((data, tenant)) => {
                ReChecker::new(data.re_client_manager.dupe(), tenant.repo.re_use_case).begin_pass()
            }
            None => Box::new(NoTenantPresenceChecker),
        }
    }
}

/// A pass between tenants: the daemon is starting or draining, and the walk tries again next
/// time.
struct NoTenantPresenceChecker;

#[async_trait::async_trait]
impl PassPresenceChecker for NoTenantPresenceChecker {
    async fn check(
        &self,
        _digests: Vec<TrackedFileDigest>,
    ) -> buck2_error::Result<Vec<buck2_execute::re::presence::Presence>> {
        Err(buck2_error!(
            ErrorTag::Tier0,
            "The daemon serves no tenant to ask the CAS through"
        ))
    }
}

/// DaemonStateData is the main shared data across all commands and repos. It's lazily initialized
/// on the first command that requires it.
#[derive(Allocative)]
pub struct DaemonStateData {
    tenants: TenantStateRegistry,
    tenant_state_factory: TenantStateFactory,

    /// The daemon's RE connection, shared by the commands of every tenant so that they use one
    /// RE client: constructing an RE client reconfigures logging for the whole process, taking
    /// it away from any other that is live. The connection is open while a command of any
    /// tenant holds it, and closed once none does.
    pub(crate) re_client_manager: Arc<ReConnectionManager>,

    /// Daemon-wide scheduling resources for repo-scoped blocking executors.
    pub blocking_executor_factory: Arc<BlockingExecutorFactory>,

    pub(crate) forkserver: ForkserverAccess,

    #[allocative(skip)]
    pub scribe_sink: Option<Arc<dyn EventSinkWithStats>>,

    pub start_time: Instant,

    /// Http client used for materializer and RunAction implementations.
    pub http_client: HttpClient,

    /// Spawner
    pub spawner: Arc<BuckSpawner>,

    /// Tracks memory usage. Used to make scheduling decisions.
    #[allocative(skip)]
    pub memory_tracker: Option<MemoryTrackerHandle>,

    /// A unique identifier for this instance of the daemon
    pub daemon_id: DaemonId,

    /// The CI job identity this daemon serves, exported to actions so that clients they run
    /// find this daemon.
    pub user_version: Option<String>,

    /// Cgroup path of the process that launched this daemon before Buck moved the daemon into its
    /// managed cgroup.
    pub daemon_originating_cgroup: Option<String>,

    /// Semaphores for running actions locally. These need to be shared across commands.
    #[allocative(skip)]
    pub named_semaphores_for_run_actions: Arc<NamedSemaphores>,

    /// Effective `package_visibility.default_intersection`, fixed for the daemon's
    /// lifetime (sourced from the daemon's Buck Settings).
    pub(crate) package_visibility_default_intersection: PackageVisibilityDefaultIntersection,

    /// Counters of the TTL refresher that walks the file digest interner. The refresher itself
    /// is a task on the daemon's runtime and lives as long as it does.
    pub(crate) standalone_ttl_refresh: Arc<StandaloneTtlRefreshCounters>,
}

// SAFETY: `_assert_send_sync` requires every field to be `Send + Sync`. Spelled out
// so that auto-trait proofs for command futures stop here; see `dice::DiceComputations`.
unsafe impl Send for DaemonStateData {}
unsafe impl Sync for DaemonStateData {}

fn _assert_send_sync(
    DaemonStateData {
        tenants,
        tenant_state_factory,
        re_client_manager,
        blocking_executor_factory,
        forkserver,
        scribe_sink,
        start_time,
        http_client,
        spawner,
        memory_tracker,
        daemon_id,
        user_version,
        daemon_originating_cgroup,
        named_semaphores_for_run_actions,
        package_visibility_default_intersection,
        standalone_ttl_refresh,
    }: &DaemonStateData,
) {
    fn assert<T: Send + Sync>(_: &T) {}
    assert(tenants);
    assert(tenant_state_factory);
    assert(re_client_manager);
    assert(blocking_executor_factory);
    assert(forkserver);
    assert(scribe_sink);
    assert(start_time);
    assert(http_client);
    assert(spawner);
    assert(memory_tracker);
    assert(daemon_id);
    assert(user_version);
    assert(daemon_originating_cgroup);
    assert(named_semaphores_for_run_actions);
    assert(package_visibility_default_intersection);
    assert(standalone_ttl_refresh);
}

impl DaemonStateData {
    pub(crate) fn daemon_buck_settings(&self) -> &DaemonBuckSettings {
        self.tenant_state_factory
            .init_ctx
            .daemon_startup_config
            .daemon_buck_settings()
    }

    /// How clients select this daemon, fixed at startup.
    pub(crate) fn routing(&self) -> &DaemonRouting {
        &self
            .tenant_state_factory
            .init_ctx
            .daemon_startup_config
            .startup_options
            .routing
    }

    /// The metadata of an initialized tenant generation.
    pub(crate) fn proxy_metadata(
        &self,
        context: &ClientContext,
        generation: u64,
    ) -> buck2_error::Result<TenantStatusMetadata> {
        let paths = tenant_paths_from_client_context(context)?
            .internal_error("Tenant metadata requires an identity")?;
        let key = TenantKey::from_tenant_paths(&paths);
        let tenants = self
            .tenants
            .tenants
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let slot = tenants
            .get(&key)
            .filter(|slot| slot.generation == generation)
            .internal_error("Tenant generation changed")?;
        let state = slot
            .state
            .get()
            .internal_error("Tenant is not initialized")?;
        Ok(TenantStatusMetadata::new(&state.repo))
    }

    fn repo_shared_services(&self) -> DaemonSharedServices<'_> {
        DaemonSharedServices {
            re_client_manager: &self.re_client_manager,
            blocking_executor_factory: &self.blocking_executor_factory,
            scribe_sink: self.scribe_sink.as_ref(),
            memory_tracker: self.memory_tracker.as_ref(),
            daemon_id: &self.daemon_id,
        }
    }

    /// Select or initialize the tenant addressed by a client command.
    pub async fn tenant_for_client_context(
        self: &Arc<Self>,
        client_context: &ClientContext,
    ) -> buck2_error::Result<Arc<TenantState>> {
        self.tenant_for_client_context_impl(client_context, false, None)
            .await
    }

    async fn tenant_for_client_context_impl(
        self: &Arc<Self>,
        client_context: &ClientContext,
        register: bool,
        reject_materializer_state: Option<SqliteIdentity>,
    ) -> buck2_error::Result<Arc<TenantState>> {
        let Some(paths) = tenant_paths_from_client_context(client_context)? else {
            return self.tenant_for_legacy_client();
        };
        let spec = TenantSpec::from_tenant_paths(&paths);
        let data = self.dupe();

        self.tenants
            .get_or_create(
                spec,
                register,
                client_context.tenant_generation,
                move |disk_ownership, cancellation, generation| async move {
                    data.tenant_state_factory
                        .create(
                            paths,
                            data.repo_shared_services(),
                            TenantStateOwnership {
                                disk_ownership,
                                cancellation,
                                generation,
                                reject_materializer_state,
                            },
                        )
                        .await
                },
            )
            .await
    }

    /// The paths of the tenant a client command addresses, without setting that tenant up.
    pub(crate) fn tenant_paths_for_client_context(
        &self,
        client_context: &ClientContext,
    ) -> buck2_error::Result<TenantPaths> {
        match tenant_paths_from_client_context(client_context)? {
            Some(paths) => Ok(paths),
            None => Ok(self.tenant_for_legacy_client()?.repo.paths.without_lease()),
        }
    }

    /// Select a tenant for an RPC added before requests carried a client context.
    pub async fn tenant_for_optional_client_context(
        self: &Arc<Self>,
        client_context: Option<&ClientContext>,
    ) -> buck2_error::Result<Arc<TenantState>> {
        match client_context {
            Some(client_context) => self.tenant_for_client_context(client_context).await,
            None => self.tenant_for_legacy_client(),
        }
    }

    /// Gives the tenant addressed by a registering client its generation without initializing
    /// it, so that the generation can be published before the initialization that a kill of it
    /// has to wait for.
    pub(crate) fn reserve_tenant_for_client_context(
        &self,
        client_context: &ClientContext,
    ) -> Result<TenantReservation, ReservationFailure> {
        let paths = tenant_paths_from_client_context(client_context)
            .and_then(|paths| paths.internal_error("Tenant registration requires an identity"))
            .map_err(ReservationFailure::Failed)?;
        let spec = TenantSpec::from_tenant_paths(&paths);
        let entry = self.tenants.reserve(&spec, true, None)?;
        Ok(TenantReservation { paths, entry })
    }

    /// Waits until earlier generations of a reserved tenant have finished being evicted, which
    /// includes their proxies having exited and released the tenant's directory.
    pub(crate) async fn wait_for_earlier_evictions(&self, reservation: &TenantReservation) {
        let pending = self
            .tenants
            .pending_evictions(reservation.entry.spec.key(), reservation.generation());
        join_all(pending).await;
    }

    /// Initializes a reserved tenant and returns its generation.
    pub(crate) async fn register_reserved_tenant(
        self: &Arc<Self>,
        reservation: TenantReservation,
        reject_materializer_state: Option<SqliteIdentity>,
    ) -> Result<u64, RegistrationFailure> {
        let TenantReservation { paths, entry } = reservation;
        // Whether the daemon evicted the generation on its proxy's loss before initialization
        // returned. The eviction cancels initialization, which then fails or is thrown away.
        let reserved = entry.dupe();
        let evicted_by_proxy_loss = move || reserved.proxy_lost.load(Ordering::Acquire);
        let data = self.dupe();
        let initialized = self
            .tenants
            .initialize(
                entry,
                move |disk_ownership, cancellation, generation| async move {
                    data.tenant_state_factory
                        .create(
                            paths,
                            data.repo_shared_services(),
                            TenantStateOwnership {
                                disk_ownership,
                                cancellation,
                                generation,
                                reject_materializer_state,
                            },
                        )
                        .await
                },
            )
            .await;
        let state = match initialized {
            Ok(state) => state,
            Err(error) if evicted_by_proxy_loss() => {
                return Err(RegistrationFailure::Evicted(error));
            }
            Err(error) => return Err(RegistrationFailure::Failed(error)),
        };
        let key = TenantKey::from_tenant_paths(&state.repo.paths);
        let tenants = self
            .tenants
            .tenants
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let overtaken = |error: buck2_error::Error| {
            if evicted_by_proxy_loss() {
                RegistrationFailure::Evicted(error)
            } else {
                RegistrationFailure::Failed(error)
            }
        };
        let Some(slot) = tenants.get(&key) else {
            return Err(overtaken(buck2_error!(
                ErrorTag::Input,
                "Tenant was evicted during registration"
            )));
        };
        if !slot
            .state
            .get()
            .is_some_and(|registered| Arc::ptr_eq(registered, &state))
        {
            return Err(overtaken(buck2_error!(
                ErrorTag::Input,
                "Tenant generation changed during registration"
            )));
        }
        Ok(slot.generation)
    }

    pub(crate) fn evict_all_tenants(&self, reason: &str) -> Vec<TenantEviction> {
        self.tenants.evict_all(reason)
    }

    /// Tenants whose state is ready to serve commands.
    pub fn initialized_tenant_count(&self) -> usize {
        self.tenants.initialized_count()
    }

    fn tenant_for_legacy_client(&self) -> buck2_error::Result<Arc<TenantState>> {
        self.tenants.legacy_tenant().ok_or_else(|| {
            buck2_error!(
                ErrorTag::Input,
                "Client did not provide a tenant identity after the daemon began serving multiple tenants"
            )
        })
    }

    /// A live tenant for daemon snapshots that do not carry a tenant identity.
    pub fn status_tenant(&self) -> Option<Arc<TenantState>> {
        self.tenants.status_tenant()
    }

    pub(crate) fn initial_tenant_metadata(&self) -> &TenantStatusMetadata {
        &self.tenants.initial_metadata
    }

    pub(crate) async fn wait_for_dice_idle(&self) {
        let engines = self
            .tenants
            .dice_engines
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .filter_map(Weak::upgrade)
            .collect::<Vec<_>>();
        futures::stream::iter(engines)
            .map(|dice| async move { dice.wait_for_idle().await })
            .buffer_unordered(16)
            .collect::<Vec<_>>()
            .await;
    }

    pub fn evict_tenant_generation(
        &self,
        client_context: &ClientContext,
        generation: Option<u64>,
    ) -> buck2_error::Result<Option<TenantEviction>> {
        let paths = tenant_paths_from_client_context(client_context)?
            .internal_error("Tenant eviction requires an identity")?;
        Ok(self.tenants.evict_generation(
            &TenantKey::from_tenant_paths(&paths),
            generation,
            eviction_reason(client_context),
        ))
    }

    /// Evicts the generation whose registration by `client_context` failed; see
    /// [`EvictionCause::FailedRegistration`].
    pub(crate) fn evict_failed_tenant_generation(
        &self,
        client_context: &ClientContext,
        generation: u64,
    ) -> buck2_error::Result<Option<TenantEviction>> {
        let paths = tenant_paths_from_client_context(client_context)?
            .internal_error("Tenant eviction requires an identity")?;
        Ok(self.tenants.evict_failed_generation(
            &TenantKey::from_tenant_paths(&paths),
            generation,
            eviction_reason(client_context),
        ))
    }

    /// Whether the daemon has committed to exit. Nothing registers after this, and evictions under
    /// way leave their proxies to exit with the daemon.
    pub fn exiting(&self) -> bool {
        self.tenants.exit.exiting()
    }

    /// Installs the shutdown the registry starts when it commits to exit.
    pub(crate) fn on_exit_committed(&self, shutdown: Weak<DaemonShutdown>) {
        if self.tenants.exit.shutdown.set(shutdown).is_err() {
            tracing::warn!("The exit shutdown was already installed");
        }
    }

    /// Evicts generation `generation` of the tenant, if it is still current, and reserves the next
    /// in the same step, so the tenant is never absent from the registry.
    pub(crate) fn replace_tenant_generation(
        &self,
        client_context: &ClientContext,
        generation: u64,
    ) -> Result<(Option<TenantEviction>, TenantReservation), ReservationFailure> {
        let paths = tenant_paths_from_client_context(client_context)
            .and_then(|paths| paths.internal_error("Tenant replacement requires an identity"))
            .map_err(ReservationFailure::Failed)?;
        let spec = TenantSpec::from_tenant_paths(&paths);
        let (eviction, entry) =
            self.tenants
                .replace_generation(&spec, generation, eviction_reason(client_context))?;
        Ok((eviction, TenantReservation { paths, entry }))
    }

    pub fn evict_tenant_after_proxy_loss(
        &self,
        context: &ClientContext,
        generation: u64,
        recovery_allowed: bool,
    ) -> buck2_error::Result<Option<TenantEviction>> {
        let paths = tenant_paths_from_client_context(context)?
            .internal_error("Proxy eviction requires an identity")?;
        Ok(self.tenants.evict_generation_impl(
            &TenantKey::from_tenant_paths(&paths),
            Some(generation),
            EvictionCause::ProxyLoss { recovery_allowed },
        ))
    }

    pub fn tenant_generation_for_client_context(
        &self,
        context: &ClientContext,
    ) -> buck2_error::Result<Option<u64>> {
        let paths = tenant_paths_from_client_context(context)?
            .internal_error("Tenant lookup requires an identity")?;
        Ok(self
            .tenants
            .tenants
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&TenantKey::from_tenant_paths(&paths))
            .map(|entry| entry.generation))
    }

    pub fn evict_project_tenants_for_client_context(
        &self,
        client_context: &ClientContext,
        isolation: Option<FileNameBuf>,
    ) -> buck2_error::Result<ProjectTenantEviction> {
        let paths = tenant_paths_from_client_context(client_context)?.ok_or_else(|| {
            buck2_error!(
                ErrorTag::Input,
                "Repository tenant eviction requires an explicit tenant identity"
            )
        })?;
        Ok(self.tenants.evict_project(
            paths.project_root().root(),
            isolation.as_deref(),
            eviction_reason(client_context),
        ))
    }

    pub fn tenants(&self) -> Vec<TenantStateInfo> {
        self.tenants.list()
    }

    pub fn dice_dump(&self, path: &Path, format: DiceDumpFormat) -> buck2_error::Result<()> {
        crate::daemon::dice_dump::dice_dump(
            self.status_tenant()
                .internal_error("No live tenant is available for DICE dump")?
                .dice_manager
                .unsafe_dice(),
            path,
            format,
        )
    }
}

impl DaemonStatePanicDiceDump for DaemonStateData {
    fn dice_dump(&self, path: &Path, format: DiceDumpFormat) -> buck2_error::Result<()> {
        self.dice_dump(path, format)
    }
}

impl DaemonState {
    pub(crate) async fn new(
        fb: fbinit::FacebookInit,
        paths: InvocationPaths,
        init_ctx: BuckdServerInitPreferences,
        rt: &Handle,
        final_artifact_materialization: FinalArtifactMaterialization,
        working_directory: WorkingDirectory,
        cgroup_tree: Option<BuckCgroupTree>,
        daemon_id: DaemonId,
        user_version: Option<String>,
    ) -> Result<Self, buck2_error::Error> {
        let data = Self::init_data(
            fb,
            paths,
            init_ctx,
            rt,
            final_artifact_materialization,
            cgroup_tree,
            daemon_id,
            user_version,
        )
        .await
        .map_err(|e| {
            e.context("Error initializing DaemonStateData")
                .tag([ErrorTag::DaemonStateInitFailed])
        })?;

        crate::daemon::panic::initialize(data.dupe());

        tracing::info!("Daemon state is ready.");

        let state = DaemonState {
            fb,
            data,
            working_directory,
        };
        Ok(state)
    }

    // Creates the initial DaemonStateData.
    // Starts up the watchman query.
    async fn init_data(
        fb: fbinit::FacebookInit,
        paths: InvocationPaths,
        init_ctx: BuckdServerInitPreferences,
        rt: &Handle,
        final_artifact_materialization: FinalArtifactMaterialization,
        cgroup_tree: Option<BuckCgroupTree>,
        daemon_id: DaemonId,
        user_version: Option<String>,
    ) -> buck2_error::Result<Arc<DaemonStateData>> {
        if buck2_env!(
            "BUCK2_TEST_INIT_DAEMON_ERROR",
            bool,
            applicability = testing
        )? {
            // TODO(minglunli): Errors here don't actually make it to invocation records which should be fixed
            return Err(buck2_error::buck2_error!(
                ErrorTag::TestOnly,
                "Injected init daemon error"
            ));
        }

        let daemon_state_data_rt = rt.clone();
        // Owned, because tenant construction happens in the spawned initialization future.
        let tenant_state_rt = rt.clone();
        let init_fut = async move {
            let invocation_paths = paths;
            let paths = invocation_paths.tenant_paths();
            let fs = paths.project_root().clone();

            tracing::info!("Reading config...");
            let legacy_cells = BuckConfigBasedCells::parse_with_config_args(&fs, &[]).await?;

            tracing::info!("Starting...");

            let cells = &legacy_cells.cell_resolver;
            let root_config = &legacy_cells
                .parse_single_cell(cells.root_cell(), &fs)
                .await?;

            let buffer_size = root_config
                .parse(BuckconfigKeyRef {
                    section: "buck2",
                    property: "event_log_buffer_size",
                })?
                .unwrap_or(10000);
            let retry_backoff = Duration::from_millis(
                root_config
                    .parse(BuckconfigKeyRef {
                        section: "buck2",
                        property: "event_log_retry_backoff_duration_ms",
                    })?
                    .unwrap_or(500),
            );
            let retry_attempts = root_config
                .parse(BuckconfigKeyRef {
                    section: "buck2",
                    property: "event_log_retry_attempts",
                })?
                .unwrap_or(5);
            let message_batch_size = root_config.parse(BuckconfigKeyRef {
                section: "buck2",
                property: "event_log_message_batch_size",
            })?;
            tracing::info!("Initializing scribe sink...");
            let scribe_sink = Self::init_scribe_sink(
                fb,
                ScribeConfig {
                    buffer_size,
                    retry_backoff,
                    retry_attempts,
                    message_batch_size,
                    thrift_timeout: Duration::from_secs(1),
                },
            )
            .buck_error_context("failed to init scribe sink")?;

            let blocking_executor_factory = Arc::new(BlockingExecutorFactory::create()?);

            let http_client = http_client_from_startup_config(&init_ctx.daemon_startup_config)
                .await
                .buck_error_context("Error creating HTTP client")?
                .build();

            tracing::info!("Creating memory tracker...");
            // The daemon's own resource-control events, those of no command, go to Scribe under
            // one trace id for the daemon's life.
            let daemon_heartbeat_dispatcher = match &scribe_sink {
                Some(sink) => EventDispatcher::new(
                    TraceId::new(),
                    daemon_id.dupe(),
                    sink.dupe().to_event_sync(),
                ),
                None => EventDispatcher::null(),
            };
            let resource_control_enabled = cgroup_tree.is_some();
            let daemon_start_dispatcher = daemon_heartbeat_dispatcher.dupe();
            let memory_tracker = memory_tracker::create_memory_tracker(
                cgroup_tree,
                &init_ctx
                    .daemon_startup_config
                    .startup_options
                    .resource_control,
                &daemon_id,
                daemon_heartbeat_dispatcher,
            )
            .await?;

            // The forkserver creates its state directory recursively, so it does not depend on
            // the materializer creating buck-out first. One daemon-global forkserver serves every
            // repo; requests carry an absolute cwd.
            tracing::info!("Launching forkserver...");
            let forkserver = launch_forkserver(
                &invocation_paths,
                memory_tracker.as_ref().map(|m| &m.cgroup_tree),
                &invocation_paths.isolation,
            )
            .await?;

            let (init_ctx, daemon_originating_cgroup) = init_ctx.split();
            if scribe_sink.is_some() {
                let daemon_id = daemon_id.dupe();
                let daemon_originating_cgroup = daemon_originating_cgroup.clone();
                let repository = root_config
                    .get(BuckconfigKeyRef {
                        section: "log",
                        property: "repository",
                    })
                    .map(str::to_owned);
                let isolation_dir = invocation_paths.isolation.as_str().to_owned();
                tokio::task::spawn_blocking(move || {
                    let daemon_start = build_daemon_start_event(
                        &daemon_id,
                        DaemonStartInfo {
                            cgroup_path: read_current_cgroup(),
                            daemon_originating_cgroup,
                            repository,
                            isolation_dir,
                            resource_control_enabled,
                        },
                    );
                    daemon_start_dispatcher.instant_event(Box::new(daemon_start));
                });
            }
            let unidaemon = init_ctx
                .daemon_startup_config
                .startup_options
                .routing
                .is_shared();
            // Configured from the tenant the daemon starts with: every tenant of a daemon
            // configures RE the same way, which is part of what selects the daemon.
            // TODO(rafaelc): merge configs from all cells once they are consistent
            let re_client_manager = Arc::new(ReConnectionManager::new(
                fb,
                false,
                10,
                Arc::new(RemoteExecutionStaticMetadata::from_legacy_config(
                    root_config,
                )?),
                Some(invocation_paths.re_logs_dir()?),
                invocation_paths.daemon_working_dir()?,
                init_ctx.daemon_startup_config.startup_options.paranoid,
                digest_algorithms(&init_ctx.daemon_startup_config)?,
            ));
            let shared_stash = unidaemon
                .then(|| -> buck2_error::Result<_> {
                    Ok(SharedStash {
                        path: invocation_paths.stash_dir()?,
                        blocking: blocking_executor_factory
                            .for_project(invocation_paths.project_root().clone()),
                    })
                })
                .transpose()?;
            let tenant_state_factory = TenantStateFactory {
                shared_stash,
                dice_provider: TenantDiceProvider::new(
                    init_ctx.daemon_startup_config.startup_options.share_dice,
                    invocation_paths
                        .shared_dice_state_path(&daemon_id.to_string())?
                        .to_path_buf(),
                ),
                fb,
                init_ctx,
                final_artifact_materialization,
                runtime: tenant_state_rt,
            };
            let generation = Arc::new(TenantGeneration::initial(TenantKey::from_tenant_paths(
                &paths,
            )));
            let tenant = tenant_state_factory
                .create_with_loaded_config(
                    paths,
                    &legacy_cells,
                    root_config,
                    DaemonSharedServices {
                        re_client_manager: &re_client_manager,
                        blocking_executor_factory: &blocking_executor_factory,
                        scribe_sink: scribe_sink.as_ref(),
                        memory_tracker: memory_tracker.as_ref(),
                        daemon_id: &daemon_id,
                    },
                    TenantStateOwnership {
                        disk_ownership: Arc::new(Semaphore::new(1)),
                        cancellation: Arc::new(CancellationScope::new()),
                        generation,
                        reject_materializer_state: None,
                    },
                )
                .await?;

            // One walk over the process-wide digest interner, at the first tenant's cadence
            // and through the RE connection of whichever tenant is live when a pass runs: the
            // BlobStore's, which refreshes CAS TTLs and drops what nothing holds.
            let daemon_state_data = Arc::new(OnceLock::new());
            let standalone_ttl_refresh = BlobStore::global().start_refresh(
                TtlRefresher::new(Arc::new(LiveTenantPresenceChecker {
                    data: daemon_state_data.dupe(),
                })),
                tenant.repo.ttl_refresh_frequency,
            );

            let package_visibility_default_intersection = tenant_state_factory
                .init_ctx
                .daemon_startup_config
                .daemon_buck_settings()
                .package_visibility
                .default_intersection();
            let tenants =
                TenantStateRegistry::new(tenant, unidaemon, tenant_state_factory.runtime.clone())
                    .await?;
            let data = Arc::new(DaemonStateData {
                tenants,
                tenant_state_factory,
                re_client_manager,
                blocking_executor_factory,
                forkserver,
                scribe_sink,
                start_time: std::time::Instant::now(),
                http_client,
                spawner: Arc::new(BuckSpawner::new(daemon_state_data_rt)),
                memory_tracker,
                daemon_id: daemon_id.dupe(),
                user_version,
                daemon_originating_cgroup,
                named_semaphores_for_run_actions: Arc::new(NamedSemaphores::new()),
                package_visibility_default_intersection,
                standalone_ttl_refresh,
            });
            let _ignored = daemon_state_data.set(Arc::downgrade(&data));
            Ok(data)
        };
        let daemon_listener_span = tracing::Span::current();
        rt.spawn(init_fut.instrument(daemon_listener_span)).await?
    }

    fn init_scribe_sink(
        fb: FacebookInit,
        config: ScribeConfig,
    ) -> buck2_error::Result<Option<Arc<dyn EventSinkWithStats>>> {
        facebook_only();
        remote::new_remote_event_sink_if_enabled(fb, config)
            .map(|maybe_scribe| maybe_scribe.map(|scribe| Arc::new(scribe) as _))
    }

    /// The source of a command's events for its client, and the dispatcher that sends them
    /// there, to Scribe, and to `event_log` if the daemon writes one of the command.
    pub(crate) async fn prepare_events(
        &self,
        trace_id: TraceId,
        event_log: Option<DaemonEventLogSender>,
    ) -> buck2_error::Result<(ChannelEventSource, EventDispatcher)> {
        // facebook only: logging events to Scribe.
        facebook_only();
        let (events, sink) = buck2_events::create_source_sink_pair();
        let data = self.data();
        let mut sink: Arc<dyn EventSink> = Arc::new(sink);
        if let Some(event_log) = event_log {
            sink = Arc::new(event_log.tee(sink));
        }
        if let Some(scribe_sink) = data.scribe_sink.dupe() {
            sink = Arc::new(TeeSink::new(scribe_sink.to_event_sync(), sink));
        }
        let dispatcher = EventDispatcher::new(trace_id, self.data.daemon_id.dupe(), sink);
        Ok((events, dispatcher))
    }

    /// Prepares a ServerCommandContext for processing a complex command (that accesses the dice computation graph, for example).
    ///
    /// This initializes (if necessary) the shared daemon state and syncs the watchman query (to flush any recent filesystem events).
    pub async fn prepare_command(
        &self,
        tenant: Arc<TenantState>,
        dispatcher: EventDispatcher,
        drop_guard: ActiveCommandDropGuard,
    ) -> buck2_error::Result<BaseServerCommandContext> {
        let data = self.data();
        let repo = &tenant.repo;

        dispatcher.instant_event(buck2_data::RestartConfiguration {
            enable_restarter: repo.restart_daemon_on_error,
        });

        tag_result!(
            "eden_not_connected",
            check_working_dir::check_working_dir(),
            daemon_in_memory_state_is_corrupted: true,
            task: false
        )?;

        self.validate_cwd()
            .buck_error_context("Error validating working directory")?;

        self.validate_buck_out_mount(&repo.paths)
            .buck_error_context("Error validating buck-out mount")?;

        dispatcher.instant_event(buck2_data::TagEvent {
            tags: repo.tags.clone(),
        });

        // Sync any FS changes and invalidate DICE state if necessary.  Get the Eden
        // version of the underlying system in parallel if available, and fail fast if the
        // Eden daemon restarted underneath us (which leaves cached state and file handles
        // stale and would otherwise surface as a silent hang).
        let verify_eden_identity = async {
            if repo.detect_eden_restart {
                repo.io.verify_eden_identity().await
            } else {
                Ok(())
            }
        };
        let (_, eden_version, ()) = futures::future::try_join3(
            repo.io.settle(),
            repo.io.eden_version(),
            verify_eden_identity,
        )
        .await?;

        dispatcher.instant_event(buck2_data::IoProviderInfo { eden_version });

        Ok(BaseServerCommandContext {
            _fb: self.fb,
            events: dispatcher,
            tenant,
            daemon: data.dupe(),
            manifold_client: SharedManifoldClient::new(),
            _drop_guard: drop_guard,
        })
    }

    pub fn data(&self) -> Arc<DaemonStateData> {
        self.data.dupe()
    }

    pub fn validate_cwd(&self) -> buck2_error::Result<()> {
        let res = self
            .working_directory
            .state()
            .and_then(|state| match state {
                WorkingDirectoryState::Current => Ok(()),
                WorkingDirectoryState::Replaced => Err(buck2_error!(
                    buck2_error::ErrorTag::DaemonStaleWorkingDir,
                    "Buck appears to be running in a stale working directory. \
                     This will likely lead to failed or slow builds. \
                     To remediate, restart Buck2."
                )),
                WorkingDirectoryState::Deleted => Err(buck2_error!(
                    buck2_error::ErrorTag::IsolationDirDeleted,
                    "Buck's working directory `{}` was deleted while the daemon was running. \
                     To remediate, restart Buck2.",
                    self.working_directory.path()
                )),
            });

        tag_result!(
            "stale_cwd",
            res,
            daemon_in_memory_state_is_corrupted: true,
            task: false
        )?;

        Ok(())
    }

    pub fn validate_buck_out_mount(&self, paths: &TenantPaths) -> buck2_error::Result<()> {
        #[cfg(fbcode_build)]
        {
            use buck2_core::warn_user;
            use buck2_fs::error::IoResultExt;
            use buck2_fs::fs_util;

            let project_root = paths.project_root().root();
            if !detect_eden::is_eden(project_root.to_path_buf())? {
                return Ok(());
            }

            let buck_out_root = project_root.join(TenantPaths::buck_out_dir_prefix());

            if let Some(buck_out_root_meta) = fs_util::symlink_metadata_if_exists(buck_out_root)? {
                // If buck-out is a symlink, we'll be happy with that.
                if buck_out_root_meta.is_symlink() {
                    return Ok(());
                }

                // If we are on UNIX, then buck-out could also be on a different device from the repo.
                // We don't check which kind of device, we just assume it's not mounted completely
                // wrong.
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;

                    let project_device = fs_util::symlink_metadata(project_root)
                        .categorize_internal()?
                        .dev();
                    let buck_out_device = buck_out_root_meta.dev();

                    if project_device != buck_out_device {
                        return Ok(());
                    }
                }
            }

            warn_user!(
                "eden_buck_out",
                buck2_error::buck2_error!(
                    buck2_error::ErrorTag::Environment,
                    "Buck is running in an Eden repository, but `buck-out` is not redirected. \
                     This will likely lead to failed or slow builds. \
                     To remediate, run `eden redirect fixup`."
                )
            );
        }
        #[cfg(not(fbcode_build))]
        {
            let _paths = paths;
        }

        Ok(())
    }
}

/// The algorithms the daemon digests content with, which its startup configuration decides:
/// every tenant of a daemon digests the same way.
fn digest_algorithms(
    startup_config: &DaemonStartupConfig,
) -> buck2_error::Result<Vec<DigestAlgorithm>> {
    let default_digest_algorithm = buck2_env!(
        "BUCK_DEFAULT_DIGEST_ALGORITHM",
        type = DigestAlgorithmFamily,
        applicability = testing
    )?;

    let default_digest_algorithm = default_digest_algorithm.unwrap_or_else(|| {
        if is_open_source() {
            DigestAlgorithmFamily::Sha256
        } else {
            DigestAlgorithmFamily::Sha1
        }
    });

    startup_config
        .startup_options
        .digest_algorithms
        .as_ref()
        .map(|algos| {
            algos
                .split(',')
                .map(DigestAlgorithmFamily::from_str)
                .collect::<Result<_, _>>()
        })
        .transpose()
        .buck_error_context("Invalid digest_algorithms")?
        .unwrap_or_else(|| vec![default_digest_algorithm])
        .into_iter()
        .map(convert_algorithm_kind)
        .collect()
}

fn convert_algorithm_kind(kind: DigestAlgorithmFamily) -> buck2_error::Result<DigestAlgorithm> {
    buck2_error::Ok(match kind {
        DigestAlgorithmFamily::Sha1 => DigestAlgorithm::Sha1,
        DigestAlgorithmFamily::Sha256 => DigestAlgorithm::Sha256,
        DigestAlgorithmFamily::Blake3 => DigestAlgorithm::Blake3,
        DigestAlgorithmFamily::Blake3Keyed => {
            #[cfg(fbcode_build)]
            {
                DigestAlgorithm::Blake3Keyed
            }

            #[cfg(not(fbcode_build))]
            {
                // We probably should just add it as a separate buckconfig, there is
                // zero reason not to.
                return Err(buck2_error::buck2_error!(
                    buck2_error::ErrorTag::Input,
                    "{} is not supported in the open source build",
                    kind
                ));
            }
        }
    })
}

/// Sensible defaults for http client when building from a DaemonStartupConfig.
const DEFAULT_MAX_REDIRECTS: usize = 10;
const DEFAULT_CONNECT_TIMEOUT_MS: u64 = 5000;
const DEFAULT_READ_TIMEOUT_MS: u64 = 10000;

/// Customize an http client based on http.* legacy buckconfigs.
async fn http_client_from_startup_config(
    config: &DaemonStartupConfig,
) -> buck2_error::Result<HttpClientBuilder> {
    let http = &config.startup_options.http;
    let mut builder = if is_open_source() {
        HttpClientBuilder::oss().await?
    } else {
        HttpClientBuilder::internal().await?
    };
    #[cfg(fbcode_build)]
    builder
        .with_internal_proxy_from_env(&http.proxy_env_allowlist)
        .await?;
    builder.with_max_redirects(http.max_redirects.unwrap_or(DEFAULT_MAX_REDIRECTS));
    builder.with_http2(http.http2);
    builder.with_max_concurrent_requests(http.max_concurrent_requests);

    match http.connect_timeout() {
        Timeout::Value(d) => {
            builder.with_connect_timeout(Some(d));
        }
        Timeout::Default => {
            builder.with_connect_timeout(Some(Duration::from_millis(DEFAULT_CONNECT_TIMEOUT_MS)));
        }
        _ => {}
    }
    match http.read_timeout() {
        Timeout::Value(d) => {
            builder.with_read_timeout(Some(d));
        }
        Timeout::Default => {
            builder.with_read_timeout(Some(Duration::from_millis(DEFAULT_READ_TIMEOUT_MS)));
        }
        _ => {}
    }
    match http.write_timeout() {
        Timeout::Value(d) => {
            builder.with_write_timeout(Some(d));
        }
        Timeout::Default | Timeout::NoTimeout => {}
    }

    Ok(builder)
}

struct DaemonStartInfo {
    cgroup_path: Option<String>,
    daemon_originating_cgroup: Option<String>,
    repository: Option<String>,
    isolation_dir: String,
    resource_control_enabled: bool,
}

fn build_daemon_start_event(
    daemon_id: &DaemonId,
    info: DaemonStartInfo,
) -> buck2_data::DaemonStart {
    let mut event_metadata = metadata::collect(daemon_id);
    if let Ok(schedule_type) = SandcastleScheduleType::new() {
        if let Some(schedule_type_str) = schedule_type.as_str() {
            event_metadata.insert("schedule_type".to_owned(), schedule_type_str.to_owned());
        }
    }
    buck2_data::DaemonStart {
        metadata: event_metadata,
        pid: Some(std::process::id()),
        cgroup_path: info.cgroup_path,
        daemon_originating_cgroup: info.daemon_originating_cgroup,
        repository: info.repository,
        isolation_dir: Some(info.isolation_dir),
        system_total_memory_bytes: Some(system_memory_stats()),
        resource_control_enabled: info.resource_control_enabled,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    use buck2_cli_proto::TenantIdentity;
    use buck2_common::legacy_configs::configs::testing::parse;
    use buck2_fs::paths::abs_norm_path::AbsNormPathBuf;
    use buck2_fs::paths::file_name::FileNameBuf;
    use buck2_settings::DaemonBuckSettings;
    use indoc::indoc;

    use super::*;

    fn tenant_spec() -> TenantSpec {
        let project_root = if cfg!(windows) {
            "C:\\project"
        } else {
            "/project"
        };
        TenantSpec::from_tenant_paths(&TenantPaths::new(
            ProjectRoot::new_unchecked(
                AbsNormPathBuf::try_from(project_root.to_owned())
                    .expect("test project root should be absolute and normalized"),
            ),
            FileNameBuf::try_from("v2".to_owned()).expect("test isolation should be a file name"),
        ))
    }

    fn test_slot() -> TenantStateSlot<usize> {
        let spec = tenant_spec();
        let generation = Arc::new(TenantGeneration::initial(spec.key().clone()));
        TenantStateSlot::new(
            spec,
            generation,
            Arc::new(Semaphore::new(1)),
            Arc::new(CancellationScope::new()),
        )
    }

    #[tokio::test]
    async fn tenant_entry_initializes_once() -> buck2_error::Result<()> {
        let entry = test_slot();
        let init_count = AtomicUsize::new(0);
        let first = entry.get_or_try_init(|| async {
            init_count.fetch_add(1, Ordering::Relaxed);
            tokio::task::yield_now().await;
            Ok(Arc::new(1))
        });
        let second = entry.get_or_try_init(|| async {
            init_count.fetch_add(1, Ordering::Relaxed);
            Ok(Arc::new(2))
        });

        let (first, second) = tokio::join!(first, second);
        let first = first?;
        let second = second?;
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(init_count.load(Ordering::Relaxed), 1);
        Ok(())
    }

    #[tokio::test]
    async fn last_registrant_of_an_uninitialized_generation_evicts_it() -> buck2_error::Result<()> {
        let entry = Arc::new(test_slot());
        let first = Registrant::attach(&entry);
        let second = Registrant::attach(&entry);
        assert!(!first.leave(), "another client is still registering");
        assert!(second.leave(), "the last registrant leaves nothing behind");

        let registrant = Registrant::attach(&entry);
        entry.get_or_try_init(|| async { Ok(Arc::new(1)) }).await?;
        assert!(
            !registrant.leave(),
            "an initialized generation serves clients that are not registering it"
        );
        Ok(())
    }

    #[tokio::test]
    async fn tenant_entry_retries_failed_initialization() -> buck2_error::Result<()> {
        let entry = test_slot();
        let first = entry
            .get_or_try_init(|| async {
                Err(buck2_error!(
                    buck2_error::ErrorTag::Input,
                    "injected initialization failure"
                ))
            })
            .await;
        assert!(first.is_err());
        assert!(!entry.is_initialized());

        let state = entry.get_or_try_init(|| async { Ok(Arc::new(1)) }).await?;
        assert_eq!(*state, 1);
        assert!(entry.is_initialized());
        Ok(())
    }

    #[test]
    fn tenant_paths_from_client_identity() -> buck2_error::Result<()> {
        let project_root = if cfg!(windows) {
            "C:\\project"
        } else {
            "/project"
        };
        let client_context = ClientContext {
            tenant_identity: Some(TenantIdentity {
                project_root: project_root.to_owned(),
                isolation: "v2".to_owned(),
            }),
            ..Default::default()
        };

        let paths = tenant_paths_from_client_context(&client_context)?
            .expect("the client supplied a tenant identity");
        assert_eq!(paths.project_root().to_string(), project_root);
        assert_eq!(paths.isolation().as_str(), "v2");
        Ok(())
    }

    #[test]
    fn missing_client_identity_uses_compatibility_fallback() -> buck2_error::Result<()> {
        assert!(tenant_paths_from_client_context(&ClientContext::default())?.is_none());
        Ok(())
    }

    #[test]
    fn invalid_client_project_root_is_rejected() {
        let client_context = ClientContext {
            tenant_identity: Some(TenantIdentity {
                project_root: "relative".to_owned(),
                isolation: "v2".to_owned(),
            }),
            ..Default::default()
        };

        assert!(tenant_paths_from_client_context(&client_context).is_err());
    }

    #[test]
    fn invalid_client_isolation_is_rejected() {
        let project_root = if cfg!(windows) {
            "C:\\project"
        } else {
            "/project"
        };
        let client_context = ClientContext {
            tenant_identity: Some(TenantIdentity {
                project_root: project_root.to_owned(),
                isolation: "nested/isolation".to_owned(),
            }),
            ..Default::default()
        };

        assert!(tenant_paths_from_client_context(&client_context).is_err());
    }

    #[tokio::test]
    async fn test_from_startup_config_defaults_internal() -> buck2_error::Result<()> {
        buck2_certs::certs::maybe_setup_cryptography();
        let builder =
            http_client_from_startup_config(&DaemonStartupConfig::testing_empty()).await?;
        assert_eq!(DEFAULT_MAX_REDIRECTS, builder.max_redirects().unwrap());
        assert_eq!(
            builder.supports_vpnless(),
            buck2_certs::certs::supports_vpnless()
        );
        assert_eq!(
            Some(Duration::from_millis(DEFAULT_CONNECT_TIMEOUT_MS)),
            builder.connect_timeout()
        );
        assert_eq!(
            Some(Duration::from_millis(DEFAULT_READ_TIMEOUT_MS)),
            builder.read_timeout()
        );
        assert_eq!(None, builder.write_timeout());

        Ok(())
    }

    #[tokio::test]
    async fn test_from_startup_config_overrides() -> buck2_error::Result<()> {
        buck2_certs::certs::maybe_setup_cryptography();
        let config = parse(
            &[(
                "config",
                indoc!(
                    r#"
                    [http]
                    max_redirects = 5
                    connect_timeout_ms = 10
                    write_timeout_ms = 5
                    "#
                ),
            )],
            "config",
        )?;
        let startup_config =
            DaemonStartupConfig::new(&config, &DaemonBuckSettings::default(), false)?;
        let builder = http_client_from_startup_config(&startup_config).await?;
        assert_eq!(5, builder.max_redirects().unwrap());
        assert_eq!(Some(Duration::from_millis(10)), builder.connect_timeout());
        assert_eq!(
            Some(Duration::from_millis(DEFAULT_READ_TIMEOUT_MS)),
            builder.read_timeout()
        );
        assert_eq!(Some(Duration::from_millis(5)), builder.write_timeout());

        Ok(())
    }

    #[tokio::test]
    async fn test_from_startup_config_zero_for_unset() -> buck2_error::Result<()> {
        buck2_certs::certs::maybe_setup_cryptography();
        let config = parse(
            &[(
                "config",
                indoc!(
                    r#"
                    [http]
                    connect_timeout_ms = 0
                    "#,
                ),
            )],
            "config",
        )?;
        let startup_config =
            DaemonStartupConfig::new(&config, &DaemonBuckSettings::default(), false)?;
        let builder = http_client_from_startup_config(&startup_config).await?;
        assert_eq!(None, builder.connect_timeout());
        assert_eq!(
            Some(Duration::from_millis(DEFAULT_READ_TIMEOUT_MS)),
            builder.read_timeout()
        );
        assert_eq!(None, builder.write_timeout());

        Ok(())
    }

    #[test]
    fn test_build_daemon_start_event() {
        let daemon_id = DaemonId::new();
        let event = build_daemon_start_event(
            &daemon_id,
            DaemonStartInfo {
                cgroup_path: Some(
                    "/sys/fs/cgroup/buck2_daemon.fbsource.v2.test/allprocs/daemon".to_owned(),
                ),
                daemon_originating_cgroup: Some("/sys/fs/cgroup/user/session".to_owned()),
                repository: Some("fbsource".to_owned()),
                isolation_dir: "v2".to_owned(),
                resource_control_enabled: true,
            },
        );

        assert_eq!(
            event.metadata.get("daemon_uuid").map(String::as_str),
            Some(daemon_id.to_string().as_str())
        );
        let sys_info = metadata::system_info();
        assert_eq!(
            event.metadata.get("hostname").map(String::as_str),
            sys_info.hostname.as_deref()
        );
        assert_eq!(
            event.metadata.get("username").map(String::as_str),
            sys_info.username.as_deref()
        );
        assert_eq!(event.pid, Some(std::process::id()));
        assert_eq!(
            event.cgroup_path.as_deref(),
            Some("/sys/fs/cgroup/buck2_daemon.fbsource.v2.test/allprocs/daemon")
        );
        assert_eq!(
            event.daemon_originating_cgroup.as_deref(),
            Some("/sys/fs/cgroup/user/session")
        );
        assert_eq!(event.repository.as_deref(), Some("fbsource"));
        assert_eq!(event.isolation_dir.as_deref(), Some("v2"));
        assert!(event.system_total_memory_bytes.is_some());
        assert!(event.resource_control_enabled);
    }
}
