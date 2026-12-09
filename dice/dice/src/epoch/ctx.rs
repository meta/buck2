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
use std::future::Future;
use std::ops::Deref;
use std::pin::Pin;
use std::sync::Arc as StdArc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::task::Context;
use std::task::Poll;

use dice_error::DiceError;
use dice_error::DiceResult;
use dice_futures::cancellation::CancellationContext;
use dice_futures::owning_future::OwningFuture;
use dice_futures::spawn::spawn_dropcancel;
use dupe::Dupe;
use futures::FutureExt;
use futures::TryFutureExt;
use futures::future::BoxFuture;
use parking_lot::Mutex;
use pin_project::pin_project;

use crate::ActivationData;
use crate::LinearRecomputeDiceComputations;
use crate::api::computations::DiceComputations;
use crate::api::computations::DiceComputationsData;
use crate::api::data::DiceData;
use crate::api::invalidation_tracking::InvalidationSources;
use crate::api::invalidation_tracking::SourcesSoFar;
use crate::api::key::Key;
use crate::api::projection::ProjectionKey;
use crate::api::user_data::UserComputationData;
use crate::core::graph::revision::Revision;
use crate::deps::log::DepLog;
use crate::epoch::branches::LinearRecomputeArena;
use crate::epoch::branches::ParallelArena;
use crate::epoch::branches::ParallelBranchFuture;
use crate::epoch::evaluator::TransactionData;
use crate::epoch::evaluator::ValueDemand;
use crate::epoch::task::promise::DicePromise;
use crate::key::CowDiceKeyHashed;
use crate::key::DiceKey;
use crate::key::ParentKey;
use crate::opaque::OpaqueValue;
use crate::updater::ActiveTransactionGuard;
use crate::value::MaybeResidentComputedValue;
use crate::versions::VersionNumber;

/// Provides a `DiceTransaction` access to key computations.
pub(crate) struct TransactionCtx {
    ctx: ComputeCtx,
    live_version_guard: ActiveTransactionGuard,
}

impl Clone for TransactionCtx {
    fn clone(&self) -> Self {
        Self {
            ctx: ComputeCtx::untracked(self.ctx.transaction_data.dupe()),
            live_version_guard: self.live_version_guard.dupe(),
        }
    }
}

impl Dupe for TransactionCtx {}

impl TransactionCtx {
    pub(crate) fn new(
        transaction_data: TransactionData,
        live_version_guard: ActiveTransactionGuard,
    ) -> Self {
        Self {
            ctx: ComputeCtx::untracked(transaction_data),
            live_version_guard,
        }
    }

    pub(crate) fn get_version(&self) -> VersionNumber {
        self.ctx.get_version()
    }

    pub(crate) fn compute<'a, K>(
        &'a self,
        key: &K,
    ) -> impl Future<Output = DiceResult<&'a <K as Key>::Value>> + use<'a, K>
    where
        K: Key,
    {
        self.ctx.compute_opaque(key).map_ok(|opaque| {
            opaque
                .derive_from
                .downcast_maybe_transient::<K::Value>()
                .expect("type mismatch")
        })
    }

    pub(crate) fn as_computations(&self) -> TrackedComputations<'_> {
        TrackedComputations::root(&self.ctx)
    }
}

// Just for convenience
impl Deref for TransactionCtx {
    type Target = ComputeCtx;

    fn deref(&self) -> &Self::Target {
        &self.ctx
    }
}

impl<'d> TrackedComputations<'d> {
    /// Gets all the result of the given computation key.
    /// recorded as dependencies of the current computation for which this
    /// context is for.
    pub(crate) fn compute<'a, K>(
        &'a mut self,
        key: &K,
    ) -> impl Future<Output = DiceResult<&'d <K as Key>::Value>> + use<'a, 'd, K>
    where
        K: Key,
    {
        self.ctx_data()
            .compute_opaque(key)
            .map(move |r| r.map(|opaque| self.opaque_into_value(opaque)))
    }

    /// Like [`Self::compute`], but also returns the key allocation DICE
    /// retains for `key`. Equal keys share one allocation regardless of who
    /// requested them, so this costs an index lookup by position, not a hash.
    pub(crate) fn compute_with_key<'a, K>(
        &'a mut self,
        key: &K,
    ) -> impl Future<Output = DiceResult<(StdArc<K>, &'d <K as Key>::Value)>> + use<'a, 'd, K>
    where
        K: Key,
    {
        self.ctx_data().compute_opaque(key).map(move |r| {
            r.map(|opaque| {
                let key = self.ctx_data().canonical_key::<K>(opaque.derive_from_key);
                (key, self.opaque_into_value(opaque))
            })
        })
    }

    /// Compute "opaque" value where the value is only accessible via projections.
    /// Projections allow accessing derived results from the "opaque" value,
    /// where the dependency of reading a projection is the projection value rather
    /// than the entire opaque value.
    pub(crate) fn compute_opaque<'a, K>(
        &'a self,
        key: &K,
    ) -> impl Future<Output = DiceResult<OpaqueValue<'d, K>>> + use<'a, 'd, K>
    where
        K: Key,
    {
        self.ctx_data().compute_opaque(key)
    }

    /// The log of the computation and the number of this ctx's branch in it. `None` if the
    /// computation has no log.
    fn log(&self) -> Option<(&'d DepLog, u32)> {
        match self {
            TrackedComputations::Normal {
                compute, branch, ..
            } => {
                let compute: &'d ComputeCtx = compute;
                Some((compute.log.as_ref()?, *branch))
            }
            TrackedComputations::Linear { shared } => {
                Some((shared.compute_ctx.log.as_ref()?, shared.branch))
            }
        }
    }

    /// The number of this ctx's branch in the computation's log.
    pub(crate) fn branch(&self) -> u32 {
        match self {
            TrackedComputations::Normal { branch, .. } => *branch,
            TrackedComputations::Linear { shared } => shared.branch,
        }
    }

    /// Records `key` as a dependency of the computation. `revision` is the revision of the
    /// value that was used, or `None` if the value is transient.
    fn track(
        &mut self,
        key: DiceKey,
        revision: Option<Revision>,
        invalidation_sources: InvalidationSources,
    ) {
        if let TrackedComputations::Normal { parallel, .. } = self {
            // The ctx is being used again, so its last parallel compute has ended and the ctxs
            // of its branches can be freed.
            *parallel = None;
        }
        if let Some((log, branch)) = self.log() {
            log.tracked(branch, key, revision);
        }
        self.ctx_data().sources.update(invalidation_sources);
    }

    /// Starts one parallel branch per element, invoking each closure eagerly on a fresh branch
    /// ctx. This is the primitive that all the parallel compute APIs bottom out in; the future
    /// type is generic so that both the boxed (`BoxFuture`) and unboxed (async closure) public
    /// APIs go through here.
    pub(crate) fn compute_many<'a, Starts, G, Fut>(
        &'a mut self,
        starts: Starts,
    ) -> Vec<ParallelBranchFuture<'a, Fut>>
    where
        Starts: IntoIterator<Item = G>,
        Starts::IntoIter: ExactSizeIterator,
        G: FnOnce(&'a mut DiceComputations<'d>) -> Fut,
        Fut: Future,
    {
        let iter = starts.into_iter();
        let mut parallel = self.parallel_builder(iter.len());
        iter.map(|func| parallel.compute(func)).collect()
    }

    pub(crate) fn compute2<'a, G1, Fut1, G2, Fut2>(
        &'a mut self,
        compute1: G1,
        compute2: G2,
    ) -> (
        ParallelBranchFuture<'a, Fut1>,
        ParallelBranchFuture<'a, Fut2>,
    )
    where
        G1: FnOnce(&'a mut DiceComputations<'d>) -> Fut1,
        G2: FnOnce(&'a mut DiceComputations<'d>) -> Fut2,
        Fut1: Future,
        Fut2: Future,
    {
        let mut parallel = self.parallel_builder(2);
        (parallel.compute(compute1), parallel.compute(compute2))
    }

    pub(crate) fn compute3<'a, G1, Fut1, G2, Fut2, G3, Fut3>(
        &'a mut self,
        compute1: G1,
        compute2: G2,
        compute3: G3,
    ) -> (
        ParallelBranchFuture<'a, Fut1>,
        ParallelBranchFuture<'a, Fut2>,
        ParallelBranchFuture<'a, Fut3>,
    )
    where
        G1: FnOnce(&'a mut DiceComputations<'d>) -> Fut1,
        G2: FnOnce(&'a mut DiceComputations<'d>) -> Fut2,
        G3: FnOnce(&'a mut DiceComputations<'d>) -> Fut3,
        Fut1: Future,
        Fut2: Future,
        Fut3: Future,
    {
        let mut parallel = self.parallel_builder(3);

        (
            parallel.compute(compute1),
            parallel.compute(compute2),
            parallel.compute(compute3),
        )
    }

    pub(crate) fn with_linear_recompute<'a, Func, T>(
        &'a mut self,
        func: Func,
    ) -> impl Future<Output = T> + use<'a, 'd, Func, T>
    where
        Func: for<'x> FnOnce(LinearRecomputeDiceComputations<'x, 'a>) -> BoxFuture<'x, T>,
    {
        let shared = LinearShared {
            compute_ctx: self.ctx_data(),
            branch: self.branch(),
            branch_ctxs: LinearRecomputeArena::new(),
        };
        OwningFuture::new(shared, |shared| {
            func(LinearRecomputeDiceComputations(shared))
        })
    }

    pub fn spawned<'a, T, Compute>(
        &'a mut self,
        closure: Compute,
    ) -> impl Future<Output = T> + use<'a, 'd, Compute, T>
    where
        T: Send + 'static,
        Compute: (for<'x> FnOnce(
                &'x mut DiceComputations<'_>,
                &'x CancellationContext,
            ) -> BoxFuture<'x, T>)
            + Send
            + 'static,
    {
        let ctx_data = self.ctx_data();
        let inner_core_ctx = ComputeCtx {
            transaction_data: ctx_data.transaction_data.dupe(),
            parent_key: ctx_data.parent_key.dupe(),
            evaluation_data: Mutex::new(EvaluationData::none()),
            dependency_failed: AtomicBool::new(false),
            // The spawned task writes its own log. Its dependencies are copied into this
            // computation's log when the task has finished.
            log: ctx_data.log.is_some().then(DepLog::new),
            sources: SourcesSoFar::new(InvalidationSources::NONE),
        };

        let user_data = ctx_data.per_transaction_data();
        let spawner = user_data.spawner.dupe();
        let spawner_data = user_data.dupe();

        let task = spawn_dropcancel(
            |cancellation| {
                async move {
                    let mut ctx = TrackedComputations::root(&inner_core_ctx).into();
                    let res = closure(&mut ctx, cancellation).await;
                    let deps = inner_core_ctx.log.as_ref().map(DepLog::recorded);
                    (
                        res,
                        deps,
                        inner_core_ctx.sources.get(),
                        inner_core_ctx.dependency_failed.into_inner(),
                    )
                }
                .boxed()
            },
            &*spawner,
            spawner_data,
        );

        task.map(move |(res, deps, sources, dependency_failed)| {
            if dependency_failed {
                ctx_data.record_dependency_failure();
            }
            // The dependencies of the spawned task become dependencies of this ctx, in series.
            for edge in deps.iter().flat_map(|deps| deps.deps.iter_edges()) {
                self.track(edge.key, edge.revision, InvalidationSources::NONE);
            }
            ctx_data.sources.update(sources);

            res
        })
    }

    pub(crate) fn opaque_into_value<K: Key>(&mut self, opaque: OpaqueValue<'d, K>) -> &'d K::Value {
        let OpaqueValue {
            derive_from_key,
            derive_from,
            revision,
            invalidation_sources,
            ..
        } = opaque;

        self.track(derive_from_key, revision, invalidation_sources);

        derive_from
            .downcast_maybe_transient::<K::Value>()
            .expect("type mismatch")
    }

    pub(crate) fn get_invalidation_sources(&mut self) -> InvalidationSources {
        self.ctx_data().sources.get()
    }

    pub(crate) fn data(&self) -> DiceComputationsData {
        DiceComputationsData(ModernDiceComputationsData(
            self.ctx_data().transaction_data.dupe(),
        ))
    }
}

impl<'a> From<TrackedComputations<'a>> for DiceComputations<'a> {
    fn from(value: TrackedComputations<'a>) -> Self {
        DiceComputations(value)
    }
}

/// The state shared by all the ctxs of one `with_linear_recompute`.
pub(crate) struct LinearShared<'d> {
    compute_ctx: &'d ComputeCtx,
    /// The log branch of the ctx that started the linear recompute. All ctxs of the linear
    /// recompute append their dependencies to this branch, in the order in which they track
    /// them.
    branch: u32,
    /// Owns the ctx of any parallel futures created from this one.
    branch_ctxs: LinearRecomputeArena,
}

impl LinearShared<'_> {
    pub(crate) fn get(&self) -> DiceComputations<'_> {
        DiceComputations(TrackedComputations::Linear { shared: self })
    }
}

/// This is used to create the ctx for each individual parallel compute (from compute_many/compute_join/compute2/etc).
pub(crate) enum ModernComputeCtxParallelBuilder<'a, 'd> {
    Normal {
        /// The ctxs of the branches, which `parallel_builder` created. `compute` hands them
        /// out in order.
        handout: std::slice::IterMut<'a, DiceComputations<'d>>,
        /// The log of the computation, if it has one.
        log: Option<&'d DepLog>,
    },
    Linear {
        shared: &'d LinearShared<'d>,
    },
}

impl<'a, 'd: 'a> ModernComputeCtxParallelBuilder<'a, 'd> {
    fn compute<F, Fut>(&mut self, func: F) -> ParallelBranchFuture<'a, Fut>
    where
        // We don't actually need this closure to be `Send` and so we don't require that here, but
        // all the public APIs still do. It's unclear what we should commit to.
        F: FnOnce(&'a mut DiceComputations<'d>) -> Fut,
        Fut: Future,
    {
        match self {
            ModernComputeCtxParallelBuilder::Normal { handout, log } => {
                let ctx = handout
                    .next()
                    .expect("more branches than the ExactSizeIterator promised");
                let branch = log.map(|log| (log, ctx.0.branch()));
                ParallelBranchFuture::launch(ctx, branch, func)
            }
            // The ctxs of a linear recompute all append to the branch that started the linear
            // recompute, so these futures are not branches of the log. If one is dropped, the
            // dependencies it tracked still count.
            ModernComputeCtxParallelBuilder::Linear { shared } => ParallelBranchFuture::launch(
                shared
                    .branch_ctxs
                    .alloc(TrackedComputations::Linear { shared }.into()),
                None,
                func,
            ),
        }
    }
}

/// A holder for the user data attached to DICE.
#[derive(Clone, Dupe)]
pub struct ModernDiceComputationsData(TransactionData);

impl ModernDiceComputationsData {
    pub fn global_data(&self) -> &DiceData {
        &self.0.global_data
    }

    pub fn per_transaction_data(&self) -> &UserComputationData {
        &self.0.user_data
    }
}

/// A handle to a `ComputeCtx`, augmented with all the machinery to track the keys that are actually
/// computed as dependencies.
pub(crate) enum TrackedComputations<'a> {
    Normal {
        compute: &'a ComputeCtx,
        /// The number of this ctx's branch in the computation's log ([`DepLog`]).
        branch: u32,
        /// Owns the ctxs of the branches of this ctx's current parallel compute
        /// (`ctx.compute_many()` and so on). They are freed the next time this ctx tracks a
        /// dependency or starts a parallel compute.
        parallel: Option<ParallelArena<'a>>,
    },
    /// The ctx within a with_linear_recompute.
    Linear { shared: &'a LinearShared<'a> },
}

mini_vec::size_assert::words_of_type!(TrackedComputations<'static>, 3);

impl<'d> TrackedComputations<'d> {
    /// The ctx that a computation starts with: branch 0 of its log.
    pub(crate) fn root(compute: &'d ComputeCtx) -> Self {
        TrackedComputations::Normal {
            compute,
            branch: 0,
            parallel: None,
        }
    }
}

impl<'d> TrackedComputations<'d> {
    fn parallel_builder<'a>(&'a mut self, len: usize) -> ModernComputeCtxParallelBuilder<'a, 'd> {
        match self {
            TrackedComputations::Normal {
                compute,
                branch,
                parallel,
            } => {
                let compute: &'d ComputeCtx = compute;
                let log = compute.log.as_ref();
                let branches = match log {
                    Some(log) => log.fork(*branch, len as u32),
                    // Without a log, the branch numbers are not used.
                    None => 0..len as u32,
                };
                let group = ParallelArena::new(branches.map(|branch| {
                    TrackedComputations::Normal {
                        compute,
                        branch,
                        parallel: None,
                    }
                    .into()
                }));
                ModernComputeCtxParallelBuilder::Normal {
                    handout: parallel.insert(group).handout(),
                    log,
                }
            }
            TrackedComputations::Linear { shared } => {
                ModernComputeCtxParallelBuilder::Linear { shared }
            }
        }
    }

    pub(super) fn ctx_data(&self) -> &'d ComputeCtx {
        match self {
            TrackedComputations::Normal {
                compute: ctx_data, ..
            } => ctx_data,
            TrackedComputations::Linear { shared, .. } => shared.compute_ctx,
        }
    }

    /// Compute "projection" based on deriving value
    pub(crate) fn projection<K: Key, P: ProjectionKey<DeriveFromKey = K>>(
        &mut self,
        derive_from: &OpaqueValue<K>,
        key: &P,
    ) -> DiceResult<P::Value> {
        let (dice_key, res) = self.ctx_data().project(key, derive_from)?;
        // A projection is computed here and then stored, so its value is always resident.
        let value = res
            .resident_value()
            .expect("a projection's value is never paged out");
        self.track(dice_key, res.revision(), res.invalidation_sources());

        Ok(value
            .downcast_maybe_transient::<P::Value>()
            .expect("Type mismatch when computing key")
            .dupe())
    }

    /// Untracked data that is static for the lifetime of this branch tree.
    pub(crate) fn global_data(&self) -> &'d DiceData {
        self.ctx_data().global_data()
    }

    /// Data that is static for the lifetime of the current request context. This lifetime is
    /// the lifetime of the top-level `DiceComputation` used for all requests.
    /// The data is also specific to each request context, so multiple concurrent requests can
    /// each have their own individual data.
    pub(crate) fn per_transaction_data(&self) -> &'d UserComputationData {
        self.ctx_data().per_transaction_data()
    }

    pub(crate) fn store_evaluation_data<T: Send + Sync + 'static>(
        &self,
        value: T,
    ) -> DiceResult<()> {
        self.ctx_data().store_evaluation_data(value)
    }
}

/// The base type that provides access to `.compute()` operations and stores the state needed to
/// perform those operations.
///
/// This type does not *track* those dependencies.
pub(crate) struct ComputeCtx {
    pub(crate) transaction_data: TransactionData,
    pub(crate) parent_key: ParentKey,
    // data for the entire compute of a Key, including parallel computes
    pub(crate) evaluation_data: Mutex<EvaluationData>,
    /// Whether a dependency failed to produce a value, for example because its paged-out value
    /// could not be read back. Such a failure reflects storage state rather than the recorded
    /// deps, so a result computed after observing one must not be reused by later transactions.
    pub(crate) dependency_failed: AtomicBool,
    /// The log of the computation's dependencies. `None` for the ctx of a transaction, whose
    /// dependencies are not used for anything.
    pub(crate) log: Option<DepLog>,
    /// The merged invalidation sources of all dependencies tracked so far, by any ctx of the
    /// computation.
    pub(crate) sources: SourcesSoFar,
}

impl ComputeCtx {
    /// The ctx of a transaction. Unlike the ctx of a key's computation, it has no log.
    fn untracked(transaction_data: TransactionData) -> Self {
        ComputeCtx {
            transaction_data,
            parent_key: ParentKey::None,
            evaluation_data: Mutex::new(EvaluationData::none()),
            dependency_failed: AtomicBool::new(false),
            log: None,
            sources: SourcesSoFar::new(InvalidationSources::NONE),
        }
    }

    fn record_dependency_failure(&self) {
        self.dependency_failed.store(true, Ordering::Relaxed);
    }

    /// The allocation the key index holds for an already indexed `key`.
    pub(crate) fn canonical_key<K: Key>(&self, key: DiceKey) -> StdArc<K> {
        self.transaction_data
            .dice
            .key_index
            .get(key)
            .dupe()
            .downcast::<K>()
            .expect("a key indexed as `K` is stored as `K`")
    }

    /// Compute "opaque" value where the value is only accessible via projections.
    /// Projections allow accessing derived results from the "opaque" value,
    /// where the dependency of reading a projection is the projection value rather
    /// than the entire opaque value.
    pub(crate) fn compute_opaque<'d, K>(
        &'d self,
        key: &K,
    ) -> impl Future<Output = DiceResult<OpaqueValue<'d, K>>> + use<'d, K>
    where
        K: Key,
    {
        let dice_key = self
            .transaction_data
            .dice
            .key_index
            .index(CowDiceKeyHashed::key_ref(key));

        let promise = self
            .transaction_data
            .bring_up_to_date(dice_key, self.parent_key);
        ComputeOpaqueFuture {
            state: ComputeOpaqueState::UpToDate {
                promise,
                compute: self,
                key: dice_key,
            },
        }
    }

    fn page_in_opaque<'d, K: Key>(
        &'d self,
        key: DiceKey,
    ) -> BoxFuture<'d, DiceResult<OpaqueValue<'d, K>>> {
        async move {
            let value = self
                .transaction_data
                .page_in(ValueDemand {
                    key,
                    parent_key: self.parent_key,
                })
                .await
                .inspect_err(|_| self.record_dependency_failure())?;
            Ok(OpaqueValue::new(
                key,
                value.value(),
                value.revision(),
                value.invalidation_sources(),
            ))
        }
        .boxed()
    }

    /// Compute "projection" based on deriving value
    pub(super) fn project<B: Key, K: ProjectionKey<DeriveFromKey = B>>(
        &self,
        key: &K,
        base: &OpaqueValue<B>,
    ) -> DiceResult<(DiceKey, MaybeResidentComputedValue)> {
        let dice_key = self
            .transaction_data
            .dice
            .key_index
            .index(CowDiceKeyHashed::proj_ref(base.derive_from_key, key));

        let value = self.transaction_data.version_state.compute_projection(
            dice_key,
            base.derive_from,
            base.revision,
            base.invalidation_sources,
            &self.transaction_data,
        );
        self.transaction_data.record_access(dice_key);
        Ok((dice_key, value))
    }

    /// Untracked data that is static for the lifetime of this branch tree.
    pub(crate) fn global_data(&self) -> &DiceData {
        &self.transaction_data.global_data
    }

    /// Data that is static for the lifetime of the current request context. This lifetime is
    /// the lifetime of the top-level `DiceComputation` used for all requests.
    /// The data is also specific to each request context, so multiple concurrent requests can
    /// each have their own individual data.
    pub(crate) fn per_transaction_data(&self) -> &UserComputationData {
        &self.transaction_data.user_data
    }

    pub(crate) fn get_version(&self) -> VersionNumber {
        self.transaction_data.version_state.get_version()
    }

    pub(crate) fn store_evaluation_data<T: Send + Sync + 'static>(
        &self,
        value: T,
    ) -> DiceResult<()> {
        let mut evaluation_data = self.evaluation_data.lock();
        if evaluation_data.0.is_some() {
            return Err(DiceError::duplicate_activation_data());
        }
        evaluation_data.0 = Some(Box::new(value) as _);
        Ok(())
    }
}

#[pin_project(project = ComputeOpaqueStateProj)]
enum ComputeOpaqueState<'d, K: Key> {
    UpToDate {
        #[pin]
        promise: DicePromise<'d>,
        compute: &'d ComputeCtx,
        key: DiceKey,
    },
    PagingIn {
        #[pin]
        future: BoxFuture<'d, DiceResult<OpaqueValue<'d, K>>>,
    },
}

#[pin_project]
struct ComputeOpaqueFuture<'d, K: Key> {
    #[pin]
    state: ComputeOpaqueState<'d, K>,
}

impl<'d, K: Key> Future for ComputeOpaqueFuture<'d, K> {
    type Output = DiceResult<OpaqueValue<'d, K>>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        loop {
            let mut this = self.as_mut().project();
            match this.state.as_mut().project() {
                ComputeOpaqueStateProj::UpToDate {
                    promise,
                    compute,
                    key,
                } => {
                    let value = match std::task::ready!(promise.poll(cx)) {
                        Ok(value) => value,
                        Err(cycle) => {
                            // The dep goes unrecorded, as after a failed page-in, and the result
                            // computed without it must likewise not be reused.
                            compute.record_dependency_failure();
                            return Poll::Ready(Err(cycle.into()));
                        }
                    };
                    if let Ok(resident) = value.try_as_resident() {
                        compute.transaction_data.record_access(*key);
                        // Return from the poll that produced the resident value; the hot path
                        // needs neither a boxed future nor another future state transition.
                        return Poll::Ready(Ok(OpaqueValue::new(
                            *key,
                            resident.value(),
                            resident.revision(),
                            resident.invalidation_sources(),
                        )));
                    }
                    let future = compute.page_in_opaque(*key);
                    this.state.set(ComputeOpaqueState::PagingIn { future });
                }
                ComputeOpaqueStateProj::PagingIn { future } => return future.poll(cx),
            }
        }
    }
}

/// Opaque data that the key may have provided during evalution via store_evaluation_data.
pub(crate) struct EvaluationData(Option<Box<dyn Any + Send + Sync + 'static>>);

impl EvaluationData {
    pub(crate) fn none() -> Self {
        Self(None)
    }

    pub(crate) fn into_activation_data(self) -> ActivationData {
        ActivationData::Evaluated(self.0)
    }
}
