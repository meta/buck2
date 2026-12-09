/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! The main worker thread for the dice task

use std::time::Instant;

use dice_error::cycles::CycleError;
use dice_futures::cancellation::CancellationContext;
use dice_futures::cancellation::DisableCancellationGuard;
use dupe::Dupe;
use futures::Future;
use futures::FutureExt;
use futures::StreamExt;
use futures::future::BoxFuture;
use futures::pin_mut;
use futures::stream;
use futures::stream::FuturesUnordered;
use smallvec::SmallVec;
use variant_name::VariantName;

use crate::DynKey;
use crate::api::activation_tracker::ActivationData;
use crate::api::activation_tracker::PageInPhase;
use crate::api::invalidation_tracking::InvalidationSources;
use crate::core::graph::revision::EpsilonToken;
use crate::core::graph::types::Candidate;
use crate::core::graph::types::VersionedGraphKey;
use crate::core::graph::types::VersionedGraphResult;
use crate::core::state::CoreStateHandle;
use crate::deps::graph::DepEdge;
use crate::deps::graph::SeriesParallelDeps;
use crate::deps::iterator::SeriesParallelDepsIteratorItem;
use crate::epoch::cache::ProjectionValidation;
use crate::epoch::cycles::ensure_cycle_detector_running;
use crate::epoch::evaluator::KeyEvaluationResult;
use crate::epoch::evaluator::TransactionData;
use crate::epoch::evaluator::ValueDemand;
use crate::epoch::task::PreviouslyCancelledTask;
use crate::epoch::task::dice::PreparedDiceTask;
use crate::epoch::task::dice::spawn_prepared_task;
use crate::epoch::task::promise::DicePromise;
use crate::key::DiceKey;
use crate::key::DiceKeyErased;
use crate::key::ParentKey;
use crate::value::MaybeResident;
use crate::value::MaybeResidentComputedValue;
use crate::value::ResidentComputedValue;

#[cfg(test)]
mod tests;

/// An error indicating that the worker this is running in the context of was cancelled.
pub(crate) struct WorkerCancelled;

pub(crate) type WorkerResult<T> = Result<T, WorkerCancelled>;

/// The value that a worker finishes with, and the proof that cancellation was disabled before
/// the value was decided. The value is decided when the worker writes it to the core state, or
/// when the worker takes a value that the core state or an earlier generation of the task
/// already has.
pub(crate) struct Finished {
    value: MaybeResidentComputedValue,
    _cancellation_disabled: DisableCancellationGuard,
}

impl Finished {
    /// Finishes with `value`. Fails if the worker has been cancelled.
    fn new(
        value: MaybeResidentComputedValue,
        cancellation_disabled: Option<DisableCancellationGuard>,
    ) -> WorkerResult<Self> {
        Ok(Finished {
            value,
            _cancellation_disabled: cancellation_disabled.ok_or(WorkerCancelled)?,
        })
    }
}

/// The result of running a key's computation, and the proof that cancellation was disabled when
/// the computation returned. The result is written to the core state afterwards.
pub(crate) struct Evaluated {
    pub(crate) result: KeyEvaluationResult,
    pub(crate) activation_data: ActivationData,
    cancellation_disabled: DisableCancellationGuard,
}

impl Evaluated {
    /// Fails if the worker was cancelled while the computation ran.
    pub(crate) fn new(
        cancellations: &CancellationContext,
        result: KeyEvaluationResult,
        activation_data: ActivationData,
    ) -> WorkerResult<Self> {
        Ok(Evaluated {
            result,
            activation_data,
            cancellation_disabled: cancellations
                .try_disable_cancellation()
                .ok_or(WorkerCancelled)?,
        })
    }
}

/// The worker on the spawned dice task
///
/// Manages all the handling of the results of a specific key, performing the recomputation
/// if necessary
///
/// The computation of an identical request (same key and version) is
/// automatically deduplicated, so that identical requests share the same set of
/// work. It is guaranteed that there is at most one computation in flight at a
/// time if they share the same key and version.
pub(crate) struct DiceTaskWorker {
    k: DiceKey,
    eval: TransactionData,
    mode: DiceTaskMode,
}

enum DiceTaskMode {
    Lookup,
    /// A failed demand already ruled out reuse. Run the normal compute/write path directly,
    /// with the ε and the sources a lookup would have handed out. The payload is boxed because
    /// few tasks are in this mode, and the worker is part of every task's future.
    Recompute(Box<(EpsilonToken, InvalidationSources)>),
}

impl DiceTaskWorker {
    pub(crate) fn new(k: DiceKey, eval: TransactionData) -> Self {
        Self {
            k,
            eval,
            mode: DiceTaskMode::Lookup,
        }
    }

    pub(crate) fn new_recompute(
        k: DiceKey,
        eval: TransactionData,
        epsilon: EpsilonToken,
        sources: InvalidationSources,
    ) -> Self {
        Self {
            k,
            eval,
            mode: DiceTaskMode::Recompute(Box::new((epsilon, sources))),
        }
    }

    pub(crate) fn spawn<'d>(
        self,
        prepared_task: PreparedDiceTask<'d>,
        previously_cancelled_task: Option<PreviouslyCancelledTask>,
    ) -> DicePromise<'d> {
        let spawner = self.eval.user_data.spawner.dupe();
        let spawner_ctx = self.eval.user_data.dupe();

        ensure_cycle_detector_running(&self.eval);

        spawn_prepared_task(prepared_task, &*spawner, &spawner_ctx, move |handle| {
            let cancellations = handle.cancellation_ctx();
            // The future that waits for a previously cancelled generation of the task is
            // boxed. Few tasks have such a generation, and what is not boxed takes up space in
            // the future of every task.
            let previous = previously_cancelled_task.map(|previous| {
                // NOTE: important to run prevent cancellation eagerly in the sync scope to
                // prevent cancellations so that we don't cancel the current task before we
                // finish waiting for the previously cancelled task
                let awaiting_previous = cancellations.enter_critical_section();
                Box::pin(async move {
                    match previous.await_termination().await {
                        // A cancelled task can still race to completion before its
                        // cancellation lands. If the previous generation finished with a value,
                        // reuse it instead of recomputing: every generation of this task
                        // computes the same key at the same version, so the value is valid
                        // regardless of which generation produced it. Crucially, reusing it
                        // also avoids re-running the computation and so a *second* write of
                        // the same value into core state — duplicate writes aren't necessarily
                        // fatal, but they're hard to reason about, so we avoid them.
                        Some(value) => Some(Finished::new(
                            value,
                            awaiting_previous.try_disable_cancellation(),
                        )),
                        None => {
                            awaiting_previous.exit_critical_section().await;
                            None
                        }
                    }
                })
            });

            async move {
                let reused = match previous {
                    Some(previous) => previous.await,
                    None => None,
                };
                let result = match reused {
                    Some(finished) => finished,
                    None => self.do_work(cancellations).await,
                };

                if result.is_ok() {
                    self.eval.version_state.cache().note_task_completed();
                }
                handle.finished(result.map(|finished| finished.value));
            }
            .boxed()
        })
    }

    /// This is the primary flow of how a key is computed or re-computed.
    ///
    /// The future of this function is most of the one allocation that every in-flight key has:
    /// every key that is being computed, and every key that waits for one. Its size matters,
    /// so:
    ///
    /// - The steps that a worker only does once, at the end, are separate functions
    ///   (`reissue` and `write`). Their state then shares its space with the state of the other
    ///   steps instead of adding to it.
    /// - These functions return an `async` block instead of being `async fn`s, because an
    ///   `async fn` stores each of its arguments twice.
    /// - State that is large and rarely needed is boxed.
    #[expect(clippy::manual_async_fn, reason = "Save space")]
    fn do_work<'a>(
        &'a self,
        cancellations: &'a CancellationContext,
    ) -> impl Future<Output = WorkerResult<Finished>> + 'a {
        async move {
            let state_handle = &self.eval.dice.state_handle;
            let at = VersionedGraphKey::new(self.eval.version_state.get_version(), self.k);

            // handle cancelled/cache hits before sending started events
            let (candidates, epsilon, own_sources) = match &self.mode {
                DiceTaskMode::Lookup => match state_handle.lookup_key(at).await {
                    VersionedGraphResult::Match { value } => {
                        return Finished::new(value, cancellations.try_disable_cancellation());
                    }
                    VersionedGraphResult::Unknown {
                        candidates,
                        epsilon,
                        sources,
                    } => (candidates, epsilon, sources),
                },
                DiceTaskMode::Recompute(handed_out) => {
                    let (epsilon, sources) = **handed_out;
                    (SmallVec::new(), epsilon, sources)
                }
            };

            self.eval.started(self.k);
            scopeguard::defer! {
                self.eval.finished(self.k);
            };

            let mut deps_check_continuables = None;
            // The certificates are tried one after the other, in the order the state offers
            // them. One recorded under another revision of the key's untracked input cannot
            // hold here.
            for to_revalidate in candidates.iter().filter(|c| c.cert.epsilon == epsilon) {
                self.eval.check_deps_started(self.k);

                let check_deps_result = {
                    scopeguard::defer! {
                        self.eval.check_deps_finished(self.k);
                    }
                    check_dependencies(
                        &self.eval,
                        ParentKey::Some(self.k),
                        &to_revalidate.cert.deps,
                    )
                    .await
                };

                match check_deps_result {
                    CheckDependenciesResult::NoChange {
                        invalidation_sources,
                    } => {
                        return self
                            .reissue(
                                cancellations,
                                at,
                                to_revalidate,
                                invalidation_sources.merge(own_sources),
                            )
                            .await;
                    }
                    CheckDependenciesResult::NoDeps => {
                        // TODO(cjhopman): Why do we treat nodeps as deps not matching? There seems to be some
                        // implicit meaning to a node having no deps at this point, but it's unclear what that is.
                    }
                    CheckDependenciesResult::Changed { continuables } => {
                        deps_check_continuables = Some(continuables);
                    }
                }
            }

            let evaluated = {
                self.eval.compute_started(self.k);
                scopeguard::defer! {
                    self.eval.compute_finished(self.k);
                };
                self.eval
                    .evaluate(cancellations, self.k, own_sources)
                    .await?
            };

            // explicitly drop this here to make it clear that its important that we hold onto it, it
            // otherwise appears unused, but we don't want to cancel anything that it has started requesting
            // before compute finishes.
            // TODO(cjhopman): we could be polling this future, it might eagerly request deps more quickly than
            // the compute would.
            drop(deps_check_continuables);

            self.write(at, &candidates, epsilon, evaluated).await
        }
    }

    /// Reissues `certificate` at the task's version, where it was found to be valid.
    /// `sources` are the invalidation sources of the key at that version: those of the
    /// certificate's dependencies, merged with those of the key's own dirty.
    #[expect(clippy::manual_async_fn, reason = "Save space")]
    fn reissue<'a>(
        &'a self,
        cancellations: &'a CancellationContext,
        at: VersionedGraphKey,
        certificate: &'a Candidate,
        sources: InvalidationSources,
    ) -> impl Future<Output = WorkerResult<Finished>> + 'a {
        async move {
            let cancellation_disabled = cancellations
                .try_disable_cancellation()
                .ok_or(WorkerCancelled)?;
            let response = self
                .eval
                .dice
                .state_handle
                .revalidate(
                    at,
                    self.eval.storage_type(self.k),
                    certificate.dupe(),
                    sources,
                )
                .await;

            self.activated(
                self.activation_deps(certificate.cert.deps.iter_keys()),
                ActivationData::Reused,
            );
            Finished::new(response, Some(cancellation_disabled))
        }
    }

    /// Writes the result of the key's computation to the core state, and finishes with the
    /// value that the core state then has for the key. `candidates` are the certificates that
    /// the lookup returned, none of which is valid at the task's version. `epsilon` is the
    /// revision of the key's untracked input that the lookup returned.
    #[expect(clippy::manual_async_fn, reason = "Save space")]
    fn write<'a>(
        &'a self,
        at: VersionedGraphKey,
        candidates: &'a [Candidate],
        epsilon: EpsilonToken,
        evaluated: Evaluated,
    ) -> impl Future<Output = WorkerResult<Finished>> + 'a {
        async move {
            let state_handle = &self.eval.dice.state_handle;
            // Collect these now, because the dependencies are moved into the certificate below.
            let activation_deps = self.activation_deps(evaluated.result.deps.iter_keys());

            let res = {
                match evaluated.result.value.into_valid_value() {
                    Ok(value) => {
                        let key = self.eval.dice.key_index.get(self.k).dupe();
                        if !key.equality_is_always_unequal() {
                            for (i, stale) in candidates.iter().enumerate() {
                                // Several certificates may name one value.
                                if candidates[..i]
                                    .iter()
                                    .any(|c| c.cert.revision == stale.cert.revision)
                                {
                                    continue;
                                }
                                let cached = match &stale.entry {
                                    MaybeResident::Resident(cached) => {
                                        key.equality_has_prepare().then(|| cached.dupe())
                                    }
                                    // If the dependencies still match, restore the old value so
                                    // `update_computed` can compare it with the recomputed value.
                                    MaybeResident::PagedOut(data_key)
                                        if evaluated
                                            .result
                                            .deps
                                            .equal_ignoring_revisions(&stale.cert.deps) =>
                                    {
                                        Box::pin(self.hydrate_and_rehydrate(
                                            state_handle,
                                            *data_key,
                                            PageInPhase::AfterRecompute,
                                        ))
                                        .await
                                        .inspect_err(|e| self.eval.hydration_failed(self.k, e))
                                        .ok()
                                    }
                                    MaybeResident::PagedOut(_) => None,
                                };
                                if let Some(cached) = cached {
                                    cached.prepare_equality(&value);
                                }
                            }
                        }
                        state_handle
                            .update_computed(
                                at,
                                evaluated.result.storage,
                                value,
                                evaluated.result.deps.certify(),
                                epsilon,
                                evaluated.result.invalidation_sources,
                            )
                            .await
                    }
                    Err(value) => ResidentComputedValue::new_for_transient(
                        value,
                        evaluated.result.invalidation_sources,
                    ),
                }
            };

            self.activated(activation_deps, evaluated.activation_data);
            Finished::new(res.into_computed(), Some(evaluated.cancellation_disabled))
        }
    }

    /// The dependencies of the key, in the form that the transaction's activation tracker
    /// takes. `None` if the transaction has no activation tracker.
    fn activation_deps(&self, deps: impl Iterator<Item = DiceKey>) -> Option<Vec<DiceKeyErased>> {
        self.eval.user_data.activation_tracker.as_ref()?;
        let key_index = &self.eval.dice.key_index;
        Some(deps.map(|dep| key_index.get(dep).dupe()).collect())
    }

    /// Reports to the transaction's activation tracker, if there is one, that the key has its
    /// value. `deps` is what `activation_deps` returned.
    fn activated(&self, deps: Option<Vec<DiceKeyErased>>, activation_data: ActivationData) {
        if let (Some(activation_tracker), Some(deps)) =
            (&self.eval.user_data.activation_tracker, deps)
        {
            activation_tracker.key_activated(
                DynKey::ref_cast(&self.eval.dice.key_index.get(self.k)),
                &mut deps.iter().map(DynKey::ref_cast),
                activation_data,
            )
        }
    }

    /// Restore a paged-out candidate for equality comparison with the newly computed value.
    /// A failed read is reported by the caller, which continues with the already computed
    /// value. Paged-out candidates require configured storage.
    async fn hydrate_and_rehydrate(
        &self,
        state_handle: &CoreStateHandle,
        data_key: pagable::DataKey,
        phase: PageInPhase,
    ) -> anyhow::Result<crate::value::DiceValidValue> {
        let storage = self
            .eval
            .dice
            .pagable_storage
            .as_ref()
            .expect("paged-out lookup result requires DiceStorage to be configured");
        let key_dyn = self.eval.dice.key_index.get(self.k).dupe();
        let hydrate_start = Instant::now();
        let hydrated = storage.hydrate(&key_dyn, data_key).await?;
        let value = hydrated.value.dupe();
        // Forward the phase so consumers can place hydration relative to dependency and compute
        // work.
        if let Some(activation_tracker) = self.eval.user_data.activation_tracker.as_ref() {
            activation_tracker.key_paged_in(
                DynKey::ref_cast(&key_dyn),
                hydrate_start,
                hydrate_start.elapsed(),
                phase,
            );
        }
        state_handle.rehydrate(self.k, data_key, hydrated);
        Ok(value)
    }
}

// A task that is being worked on has one allocation of this size and 12 words more, for the
// worker's future. That is 496 bytes, and jemalloc's size classes there are 448, 512 and 640.
//
// This is the size where a panic aborts, which is how the daemon is built. Where a panic
// unwinds, as in tests, the future is larger.
#[cfg(panic = "abort")]
mini_vec::size_assert::words_of_async_fn_future!(DiceTaskWorker::do_work, (_, _), 50);

/// Used for checking if dependencies have changed since the previously checked version.
async fn check_dependencies<'a>(
    eval: &'a TransactionData,
    parent_key: ParentKey,
    deps: &'a SeriesParallelDeps,
) -> CheckDependenciesResult<'a> {
    async fn drain_continuables<'a, Fut: Future<Output = CheckDependenciesResult<'a>>>(
        inner: BoxFuture<'a, ()>,
        parallel: FuturesUnordered<Fut>,
    ) {
        let parallel = parallel.map(|_| ());
        let combined = stream::select(inner.into_stream(), parallel);
        pin_mut!(combined);
        while combined.next().await.is_some() {}
    }

    fn check_dependencies_series<'a>(
        eval: &'a TransactionData,
        parent_key: ParentKey,
        deps: impl Iterator<Item = SeriesParallelDepsIteratorItem<'a>> + Send + 'a,
    ) -> BoxFuture<'a, CheckDependenciesResult<'a>> {
        let mut invalidation_sources = InvalidationSources::NONE;
        async move {
            for v in deps {
                match v {
                    SeriesParallelDepsIteratorItem::Key(edge) => {
                        match check_dependency(eval, parent_key, edge).await {
                            CheckDependencyResult::NoChange(dep_sources) => {
                                invalidation_sources.update(dep_sources);
                            }
                            CheckDependencyResult::Changed => {
                                return CheckDependenciesResult::Changed {
                                    continuables: std::future::ready(()).boxed(),
                                };
                            }
                        }
                    }
                    SeriesParallelDepsIteratorItem::Parallel(p) => {
                        let mut futures: FuturesUnordered<_> = p
                            .map(|deps| check_dependencies_series(eval, parent_key, deps).boxed())
                            .collect();

                        while let Some(v) = futures.next().await {
                            match v {
                                CheckDependenciesResult::NoChange {
                                    invalidation_sources: deps_sources,
                                } => {
                                    invalidation_sources.update(deps_sources);
                                }
                                CheckDependenciesResult::NoDeps => {}
                                CheckDependenciesResult::Changed { continuables } => {
                                    return CheckDependenciesResult::Changed {
                                        continuables: drain_continuables(continuables, futures)
                                            .boxed(),
                                    };
                                }
                            }
                        }
                    }
                }
            }
            CheckDependenciesResult::NoChange {
                invalidation_sources,
            }
        }
        .boxed()
    }

    if deps.is_empty() {
        return CheckDependenciesResult::NoDeps;
    }

    check_dependencies_series(eval, parent_key, deps.iter()).await
}

enum CheckDependencyResult {
    Changed,
    NoChange(InvalidationSources),
}

async fn check_dependency(
    eval: &TransactionData,
    parent_key: ParentKey,
    edge: DepEdge,
) -> CheckDependencyResult {
    // A projection task recomputes the projection from its base's value and cannot fail, so a
    // base that would have to be read is read here, where a failed read has an answer.
    let projection_base = match &*eval.dice.key_index.get(edge.key) {
        DiceKeyErased::Projection(proj) => Some(proj.base()),
        DiceKeyErased::Key(_) => None,
    };
    if let Some(projection_base) = projection_base {
        // The checked key waits for the base here on the projection's behalf, so the wait is
        // registered as its own: it is the one stuck if the base in turn waits on it. A cycle
        // fails this wait like the one on the dep itself below.
        let base = match eval.bring_up_to_date(projection_base, parent_key).await {
            Ok(base) => base,
            Err(CycleError { .. }) => return CheckDependencyResult::Changed,
        };
        // A demand recovery may have produced a transient base without changing the core
        // graph. Its old projection certificate is not evidence for this epoch's result.
        if base.revision().is_none() {
            return CheckDependencyResult::Changed;
        }
        if !base.has_resident_value() {
            let validation = eval
                .version_state
                .projection_validation(edge.key)
                .get_or_init(|| validate_projection_without_base(eval, edge.key))
                .await
                .dupe();
            match validation {
                ProjectionValidation::Resolved(projection) => {
                    return compare_revision(&projection, &edge);
                }
                ProjectionValidation::NeedsRecompute => {
                    if !eval
                        .page_in(ValueDemand {
                            key: projection_base,
                            parent_key,
                        })
                        .await
                        .is_ok_and(|base| base.revision().is_some())
                    {
                        // The parent's recompute must observe the base's read failure or
                        // transient recovery, rather than validate against its old projection.
                        return CheckDependencyResult::Changed;
                    }
                }
            }
        }
    }

    let dep_result = eval.bring_up_to_date(edge.key, parent_key).await;
    match dep_result {
        Ok(dep_result) => compare_revision(dep_result, &edge),
        // The dep is in a cycle with the key being checked, so no value of it is coming. The
        // recompute this leads to runs into the same cycle and reports it.
        Err(CycleError { .. }) => CheckDependencyResult::Changed,
    }
}

fn compare_revision(
    dep_result: &MaybeResidentComputedValue,
    edge: &DepEdge,
) -> CheckDependencyResult {
    // The dep has the recorded revision iff it has the value the compute observed.
    match dep_result.revision() {
        Some(current) if current == edge.revision => {
            CheckDependencyResult::NoChange(dep_result.invalidation_sources())
        }
        _ => CheckDependencyResult::Changed,
    }
}

/// Establishes a projection's result at this version from the core state alone, as the
/// projection's task would without recomputing it.
async fn validate_projection_without_base(
    eval: &TransactionData,
    key: DiceKey,
) -> ProjectionValidation {
    let v = eval.version_state.get_version();
    let state_handle = &eval.dice.state_handle;
    let (candidates, epsilon, own_sources) = match state_handle
        .lookup_key(VersionedGraphKey::new(v, key))
        .await
    {
        VersionedGraphResult::Match { value } => return ProjectionValidation::Resolved(value),
        VersionedGraphResult::Unknown {
            candidates,
            epsilon,
            sources,
        } => (candidates, epsilon, sources),
    };
    for candidate in candidates {
        if candidate.cert.epsilon != epsilon {
            continue;
        }
        let cert = candidate.cert.dupe();
        let mut invalidation_sources =
            match check_dependencies(eval, ParentKey::Some(key), &cert.deps).await {
                result @ CheckDependenciesResult::NoChange { .. } => {
                    result.unwrap_no_change_invalidation_sources()
                }
                CheckDependenciesResult::NoDeps | CheckDependenciesResult::Changed { .. } => {
                    continue;
                }
            };
        invalidation_sources.update(own_sources);
        let projection = state_handle
            .revalidate(
                VersionedGraphKey::new(v, key),
                eval.storage_type(key),
                candidate,
                invalidation_sources,
            )
            .await;
        return ProjectionValidation::Resolved(projection);
    }
    ProjectionValidation::NeedsRecompute
}

#[derive(VariantName)]
enum CheckDependenciesResult<'a> {
    NoDeps,
    NoChange {
        invalidation_sources: InvalidationSources,
    },
    Changed {
        /// If any dep has changed, the deps checking doesn't need to be stopped, when something has
        /// changed in a dep in a parallel series we can continue to request and compute the other
        /// paths in that parallel series (and so potentially continue to request new deps).
        ///
        /// Those other checks won't be dropped/cancelled until the continuables future is dropped,
        /// and polling it will continue that deps check process.
        continuables: BoxFuture<'a, ()>,
    },
}
impl CheckDependenciesResult<'_> {
    fn unwrap_no_change_invalidation_sources(self) -> InvalidationSources {
        match self {
            Self::NoChange {
                invalidation_sources,
            } => invalidation_sources,
            _ => panic!(),
        }
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use crate::epoch::worker::CheckDependenciesResult;

    pub(crate) trait CheckDependenciesResultExt {
        fn is_changed(&self) -> bool;
    }

    impl CheckDependenciesResultExt for CheckDependenciesResult<'_> {
        fn is_changed(&self) -> bool {
            match self {
                CheckDependenciesResult::Changed { .. } => true,
                CheckDependenciesResult::NoChange { .. } => false,
                CheckDependenciesResult::NoDeps => false,
            }
        }
    }
}
