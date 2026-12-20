/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! End-to-end tests for `Dice::page_out` and the worker's page-in step.

use std::collections::BTreeSet;
use std::future::poll_fn;
use std::ptr;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use allocative::Allocative;
use async_trait::async_trait;
use derive_more::Display;
use dice_error::DiceError;
use dice_futures::cancellation::CancellationContext;
use dice_futures::join::join_all;
use dupe::Dupe;
use futures::FutureExt;
use futures::StreamExt;
use pagable::Pagable;
use pagable::PagableDeserialize;
use pagable::PagableDeserializer;
use pagable::PagableSerialize;
use pagable::PagableSerializer;
use pagable::PartialPagableArc;
use pagable::ReadRefused;
use pagable::arc_erase::ArcErase;
use pagable::arc_erase::ArcEraseDyn;
use pagable::pagable_typetag;
use pagable::storage::data::DataKey;
use pagable::storage::data::PagableData;
use pagable::storage::in_memory::InMemoryPagableStorage;
use pagable::storage::traits::CommitFrontier;
use pagable::storage::traits::DeserializedArcCache;
use pagable::storage::traits::PagableStorage;
use pagable::storage::traits::PageOutRoot;
use pagable::storage::traits::WriteTicket;
use pagable::traits::StorageContext;
use pagable::traits::StorageState;
use tempfile::TempDir;
use tempfile::tempdir;
use tokio::sync::Notify;
use tokio::time::timeout;

use crate::BranchId;
use crate::DiceEvent;
use crate::DiceEventListener;
use crate::DiceKeyDyn;
use crate::DiceProjectionDyn;
use crate::DiceStorage;
use crate::DynKey;
use crate::EvictionPolicy;
use crate::EvictionStrategy;
use crate::PagableStorageBackend;
use crate::PageOutCancel;
use crate::PageOutPolicy;
use crate::PageOutTimes;
use crate::ReclaimOptions;
use crate::api::activation_tracker::ActivationData;
use crate::api::activation_tracker::ActivationTracker;
use crate::api::computations::DiceComputations;
use crate::api::cycles::DetectCycles;
use crate::api::invalidation_tracking::InvalidationSources;
use crate::api::key::EqualityBehavior;
use crate::api::key::Key;
use crate::api::key::NoValueSerialize;
use crate::api::key::PagableValueSerialize;
use crate::api::key::ValueSerialize;
use crate::api::projection::DiceProjectionComputations;
use crate::api::projection::ProjectionKey;
use crate::api::user_data::UserComputationData;
use crate::arc::Arc as DiceArc;
use crate::core::graph::revision::EpsilonToken;
use crate::core::graph::revision::Revision;
use crate::dice::Dice;
use crate::epoch::cache::SharedCache;
use crate::epoch::evaluator::TransactionData;
use crate::epoch::evaluator::ValueDemand;
use crate::epoch::evaluator::VersionState;
use crate::epoch::task::dice::testing_helpers::make_completed_task;
use crate::epoch::task::dice::testing_helpers::make_completed_task_with_computed_value;
use crate::key::ParentKey;
use crate::storage::KEPT_ARC_ROWS;
use crate::storage::PAGE_OUT_KEYS_IN_FLIGHT;
use crate::value::MaybeResident;
use crate::value::MaybeResidentComputedValue;
use crate::value::PageInOutcome;
use crate::value::PageInRecovery;

/// Per-test compute counter, injected via `UserComputationData` so tests don't share state.
#[derive(Clone, Dupe)]
struct ComputeCounter(Arc<AtomicUsize>);

impl ComputeCounter {
    fn new() -> Self {
        Self(Arc::new(AtomicUsize::new(0)))
    }

    fn count(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }
}

#[derive(Allocative, Clone, Dupe, Debug, Display, PartialEq, Eq, Hash, Pagable)]
#[pagable_typetag(DiceKeyDyn)]
struct PagableKey(u32);

#[async_trait]
impl Key for PagableKey {
    type Value = u64;

    async fn compute(
        &self,
        ctx: &mut DiceComputations,
        _cancellations: &CancellationContext,
    ) -> Self::Value {
        if let Ok(c) = ctx.per_transaction_data().data.get::<ComputeCounter>() {
            c.0.fetch_add(1, Ordering::SeqCst);
        }
        u64::from(self.0) * 100
    }

    fn equality_behavior() -> EqualityBehavior<Self::Value> {
        EqualityBehavior::Compare(|x, y| x == y)
    }

    fn value_serialize() -> impl ValueSerialize<Value = Self::Value> {
        PagableValueSerialize::<Self::Value>::new()
    }
}

#[derive(Allocative, Clone, Dupe, Debug, Display, PartialEq, Eq, Hash, Pagable)]
#[pagable_typetag(DiceKeyDyn)]
struct NonPagableKey(u32);

#[async_trait]
impl Key for NonPagableKey {
    type Value = u64;

    async fn compute(
        &self,
        _ctx: &mut DiceComputations,
        _cancellations: &CancellationContext,
    ) -> Self::Value {
        u64::from(self.0) * 7
    }

    fn equality_behavior() -> EqualityBehavior<Self::Value> {
        EqualityBehavior::Compare(|x, y| x == y)
    }

    fn value_serialize() -> impl ValueSerialize<Value = Self::Value> {
        NoValueSerialize::<Self::Value>::new()
    }
}

#[derive(Clone, Dupe)]
struct DeferredComputeCounts(Arc<[AtomicUsize; 6]>);

impl DeferredComputeCounts {
    fn new() -> Self {
        Self(Arc::new(std::array::from_fn(|_| AtomicUsize::new(0))))
    }

    fn increment(&self, index: usize) {
        self.0[index].fetch_add(1, Ordering::SeqCst);
    }

    fn count(&self, index: usize) -> usize {
        self.0[index].load(Ordering::SeqCst)
    }
}

#[derive(Allocative, Clone, Dupe, Debug, Display, PartialEq, Eq, Hash, Pagable)]
#[pagable_typetag(DiceKeyDyn)]
struct DeferredInput(u8);

#[async_trait]
impl Key for DeferredInput {
    type Value = u64;

    async fn compute(
        &self,
        _ctx: &mut DiceComputations,
        _cancellations: &CancellationContext,
    ) -> Self::Value {
        unreachable!("DeferredInput values are injected")
    }

    fn equality_behavior() -> EqualityBehavior<Self::Value> {
        EqualityBehavior::Compare(|x, y| x == y)
    }

    fn value_serialize() -> impl ValueSerialize<Value = Self::Value> {
        NoValueSerialize::<Self::Value>::new()
    }
}

#[derive(Allocative, Clone, Dupe, Debug, Display, PartialEq, Eq, Hash, Pagable)]
#[pagable_typetag(DiceKeyDyn)]
struct DeferredNonPagableKey(u8);

#[async_trait]
impl Key for DeferredNonPagableKey {
    type Value = u64;

    async fn compute(
        &self,
        ctx: &mut DiceComputations,
        _cancellations: &CancellationContext,
    ) -> Self::Value {
        match self.0 {
            0 => {
                ctx.compute(&DeferredInput(0))
                    .await
                    .expect("injected modulo input should compute")
                    % 2
            }
            1 => {
                if let Ok(counts) = ctx
                    .per_transaction_data()
                    .data
                    .get::<DeferredComputeCounts>()
                {
                    counts.increment(3);
                }
                ctx.compute(&DeferredPagableKey(1))
                    .await
                    .expect("pagable parent should compute")
                    * 10
            }
            2 => {
                if let Ok(counts) = ctx
                    .per_transaction_data()
                    .data
                    .get::<DeferredComputeCounts>()
                {
                    counts.increment(4);
                }
                ctx.compute(&DeferredPagableKey(0))
                    .await
                    .expect("pagable dependency should compute")
                    * 10
            }
            3 => {
                if let Ok(counts) = ctx
                    .per_transaction_data()
                    .data
                    .get::<DeferredComputeCounts>()
                {
                    counts.increment(5);
                }
                let cutoff = *ctx
                    .compute(&DeferredNonPagableKey(0))
                    .await
                    .expect("modulo input");
                cutoff * 1000
                    + ctx
                        .compute(&PagableKey(7))
                        .await
                        .expect("constant dependency")
            }
            _ => unreachable!("unknown deferred non-pagable test key"),
        }
    }

    fn equality_behavior() -> EqualityBehavior<Self::Value> {
        EqualityBehavior::Compare(|x, y| x == y)
    }

    fn value_serialize() -> impl ValueSerialize<Value = Self::Value> {
        NoValueSerialize::<Self::Value>::new()
    }
}

#[derive(Allocative, Clone, Dupe, Debug, Display, PartialEq, Eq, Hash, Pagable)]
#[pagable_typetag(DiceKeyDyn)]
struct DeferredPagableKey(u8);

#[async_trait]
impl Key for DeferredPagableKey {
    type Value = u64;

    async fn compute(
        &self,
        ctx: &mut DiceComputations,
        _cancellations: &CancellationContext,
    ) -> Self::Value {
        if let Ok(counts) = ctx
            .per_transaction_data()
            .data
            .get::<DeferredComputeCounts>()
        {
            counts.increment(usize::from(self.0));
        }

        match self.0 {
            0 => *ctx
                .compute(&DeferredNonPagableKey(0))
                .await
                .expect("modulo dependency should compute"),
            1 => {
                ctx.compute(&DeferredInput(0))
                    .await
                    .expect("injected modulo input should compute")
                    % 2
            }
            2 => {
                let selector = *ctx
                    .compute(&DeferredInput(1))
                    .await
                    .expect("injected selector should compute");
                *ctx.compute(&DeferredInput(
                    u8::try_from(selector).expect("selector should fit in u8") + 2,
                ))
                .await
                .expect("selected injected value should compute")
            }
            _ => unreachable!("unknown deferred pagable test key"),
        }
    }

    fn equality_behavior() -> EqualityBehavior<Self::Value> {
        EqualityBehavior::Compare(|x, y| x == y)
    }

    fn value_serialize() -> impl ValueSerialize<Value = Self::Value> {
        PagableValueSerialize::<Self::Value>::new()
    }
}

#[derive(Allocative, Clone, Dupe, Debug, Display, PartialEq, Eq, Hash, Pagable)]
#[pagable_typetag(DiceProjectionDyn)]
struct TimesTenProjection;

impl ProjectionKey for TimesTenProjection {
    type DeriveFromKey = DeferredPagableKey;
    type Value = u64;

    fn compute(&self, base: &u64, _ctx: &DiceProjectionComputations) -> u64 {
        base * 10
    }

    fn equality_behavior() -> EqualityBehavior<Self::Value> {
        EqualityBehavior::Compare(|x, y| x == y)
    }

    fn value_serialize() -> impl ValueSerialize<Value = Self::Value> {
        NoValueSerialize::<Self::Value>::new()
    }
}

#[derive(Allocative, Clone, Dupe, Debug, Display, PartialEq, Eq, Hash, Pagable)]
#[pagable_typetag(DiceKeyDyn)]
struct ProjectionRoot;

#[async_trait]
impl Key for ProjectionRoot {
    type Value = u64;

    async fn compute(
        &self,
        ctx: &mut DiceComputations,
        _cancellations: &CancellationContext,
    ) -> u64 {
        let base = ctx
            .compute_opaque(&DeferredPagableKey(1))
            .await
            .expect("projection base");
        ctx.projection(&base, &TimesTenProjection)
            .expect("projection")
    }

    fn equality_behavior() -> EqualityBehavior<Self::Value> {
        EqualityBehavior::Compare(|x, y| x == y)
    }

    fn value_serialize() -> impl ValueSerialize<Value = Self::Value> {
        NoValueSerialize::<Self::Value>::new()
    }
}

struct SharedArcSeed(Arc<Vec<u8>>);

/// An arc that holds arcs: a row for each, and its own.
type ArcOfArcs = Arc<Vec<Arc<Vec<u8>>>>;

struct ArcOfArcsSeed(ArcOfArcs);

#[derive(Default, Allocative)]
struct PageInTracker {
    #[allocative(skip)]
    activations: Mutex<Vec<bool>>,
    failures: AtomicUsize,
}

impl ActivationTracker for PageInTracker {
    fn key_activated(
        &self,
        key: &DynKey,
        _deps: &mut dyn Iterator<Item = &DynKey>,
        activation_data: ActivationData,
    ) {
        if key.downcast_ref::<UnreadableValidatedKey>().is_some() {
            self.activations
                .lock()
                .expect("activation lock")
                .push(matches!(activation_data, ActivationData::Reused));
        }
    }
}

impl DiceEventListener for PageInTracker {
    fn event(&self, event: DiceEvent) {
        if matches!(event, DiceEvent::HydrationFailed { .. }) {
            self.failures.fetch_add(1, Ordering::SeqCst);
        }
    }
}

struct UnreadableValueSerialize;

impl ValueSerialize for UnreadableValueSerialize {
    type Value = u64;

    fn pagable_serialize_value(
        &self,
        value: &u64,
        serializer: &mut dyn PagableSerializer,
    ) -> Option<pagable::Result<()>> {
        Some(value.pagable_serialize(serializer))
    }

    fn pagable_deserialize_value<'de, D: PagableDeserializer<'de> + ?Sized>(
        &self,
        _deserializer: &mut D,
    ) -> pagable::Result<u64> {
        // A refusal is not corrupt data: it must still reach the caller rather than starting
        // recovery. These fixtures exercise failure propagation and transient dependencies.
        Err(ReadRefused("simulated unreadable value").into())
    }
}

/// Where the reads of [`ReadTogetherKey`] values meet.
struct ReadsTogether {
    /// How many reads have started.
    started: Mutex<usize>,
    another_started: Condvar,
    /// Whether a read gave up waiting for another to start.
    read_alone: AtomicBool,
}

static READS_TOGETHER: ReadsTogether = ReadsTogether {
    started: Mutex::new(0),
    another_started: Condvar::new(),
    read_alone: AtomicBool::new(false),
};

impl ReadsTogether {
    /// Blocks the read that calls it until a second read has started, or 5 seconds are up.
    fn wait_for_another_read(&self) {
        let mut started = self.started.lock().expect("lock should not be poisoned");
        *started += 1;
        self.another_started.notify_all();
        let (_started, timed_out) = self
            .another_started
            .wait_timeout_while(started, Duration::from_secs(5), |started| *started < 2)
            .expect("lock should not be poisoned");
        if timed_out.timed_out() {
            self.read_alone.store(true, Ordering::SeqCst);
        }
    }
}

struct ReadTogetherValueSerialize;

impl ValueSerialize for ReadTogetherValueSerialize {
    type Value = u64;

    fn pagable_serialize_value(
        &self,
        value: &u64,
        serializer: &mut dyn PagableSerializer,
    ) -> Option<pagable::Result<()>> {
        Some(value.pagable_serialize(serializer))
    }

    fn pagable_deserialize_value<'de, D: PagableDeserializer<'de> + ?Sized>(
        &self,
        deserializer: &mut D,
    ) -> pagable::Result<u64> {
        READS_TOGETHER.wait_for_another_read();
        u64::pagable_deserialize(deserializer)
    }
}

/// A key whose value, read back from storage, waits for the value of another such key to be
/// read at the same time.
#[derive(Allocative, Clone, Dupe, Debug, Display, PartialEq, Eq, Hash, Pagable)]
#[pagable_typetag(DiceKeyDyn)]
struct ReadTogetherKey(u8);

#[async_trait]
impl Key for ReadTogetherKey {
    type Value = u64;

    async fn compute(
        &self,
        _ctx: &mut DiceComputations,
        _cancellations: &CancellationContext,
    ) -> u64 {
        u64::from(self.0)
    }

    fn equality_behavior() -> EqualityBehavior<u64> {
        EqualityBehavior::Compare(|x, y| x == y)
    }

    fn value_serialize() -> impl ValueSerialize<Value = u64> {
        ReadTogetherValueSerialize
    }
}

#[derive(Allocative, Clone, Dupe, Debug, Display, PartialEq, Eq, Hash, Pagable)]
#[pagable_typetag(DiceKeyDyn)]
struct UnreadablePagableKey;

#[async_trait]
impl Key for UnreadablePagableKey {
    type Value = u64;

    async fn compute(
        &self,
        ctx: &mut DiceComputations,
        _cancellations: &CancellationContext,
    ) -> u64 {
        if let Ok(counter) = ctx.per_transaction_data().data.get::<ComputeCounter>() {
            counter.0.fetch_add(1, Ordering::SeqCst);
        }
        1
    }

    fn equality_behavior() -> EqualityBehavior<u64> {
        EqualityBehavior::Compare(|x, y| x == y)
    }

    fn value_serialize() -> impl ValueSerialize<Value = u64> {
        UnreadableValueSerialize
    }
}

#[derive(Allocative, Clone, Dupe, Debug, Display, PartialEq, Eq, Hash, Pagable)]
#[pagable_typetag(DiceKeyDyn)]
struct UnreadableValidatedKey;

#[async_trait]
impl Key for UnreadableValidatedKey {
    type Value = u64;

    async fn compute(
        &self,
        ctx: &mut DiceComputations,
        _cancellations: &CancellationContext,
    ) -> u64 {
        if let Ok(counter) = ctx.per_transaction_data().data.get::<ComputeCounter>() {
            counter.0.fetch_add(1, Ordering::SeqCst);
        }
        *ctx.compute(&DeferredNonPagableKey(0))
            .await
            .expect("modulo dependency")
    }

    fn equality_behavior() -> EqualityBehavior<u64> {
        EqualityBehavior::Compare(|x, y| x == y)
    }

    fn value_serialize() -> impl ValueSerialize<Value = u64> {
        UnreadableValueSerialize
    }
}

#[derive(Allocative, Clone, Dupe, Debug, Display, PartialEq, Eq, Hash, Pagable)]
#[pagable_typetag(DiceKeyDyn)]
struct UnreadableDependencyParent;

#[async_trait]
impl Key for UnreadableDependencyParent {
    type Value = PassthroughValue;

    async fn compute(
        &self,
        ctx: &mut DiceComputations,
        _cancellations: &CancellationContext,
    ) -> PassthroughValue {
        if let Ok(counter) = ctx.per_transaction_data().data.get::<ParentComputes>() {
            counter.0.0.fetch_add(1, Ordering::SeqCst);
        }
        // This dep dirties the parent while preserving its revision, so validation
        // continues to the unreadable dependency.
        ctx.compute(&DeferredNonPagableKey(0))
            .await
            .map_err(passthrough_error)?;
        Ok(*ctx
            .compute(&UnreadablePagableKey)
            .await
            .map_err(passthrough_error)?)
    }

    fn equality_behavior() -> EqualityBehavior<PassthroughValue> {
        EqualityBehavior::Compare(passthrough_equal)
    }

    fn value_serialize() -> impl ValueSerialize<Value = PassthroughValue> {
        NoValueSerialize::new()
    }
}

#[derive(Clone, Dupe)]
struct ParentComputes(ComputeCounter);

#[derive(Clone, Dupe)]
struct GrandparentComputes(ComputeCounter);

/// Compute counts for a dependency that may fail to page in and the keys that consume it.
struct DependentCounts {
    dependency: ComputeCounter,
    parent: ComputeCounter,
    grandparent: ComputeCounter,
}

impl DependentCounts {
    fn new() -> Self {
        Self {
            dependency: ComputeCounter::new(),
            parent: ComputeCounter::new(),
            grandparent: ComputeCounter::new(),
        }
    }

    fn user_data(&self) -> UserComputationData {
        let mut data = user_data_with_counter(&self.dependency);
        data.data.set(ParentComputes(self.parent.dupe()));
        data.data.set(GrandparentComputes(self.grandparent.dupe()));
        data
    }

    fn snapshot(&self) -> (usize, usize, usize) {
        (
            self.dependency.count(),
            self.parent.count(),
            self.grandparent.count(),
        )
    }
}

/// How `ErrorPassthroughParent` obtains the value it adds to `DeferredInput(5)`.
#[derive(
    Allocative, Clone, Copy, Dupe, Debug, Display, PartialEq, Eq, Hash, Pagable
)]
enum PassthroughDep {
    /// Propagates the error from computing `UnreadablePagableKey`.
    Unreadable,
    /// Like `Unreadable`, but computes the dependency in a `spawned` task.
    SpawnedUnreadable,
}

type PassthroughValue = Result<u64, Arc<anyhow::Error>>;

fn passthrough_error(error: DiceError) -> Arc<anyhow::Error> {
    Arc::new(anyhow::Error::new(error))
}

fn passthrough_equal(x: &PassthroughValue, y: &PassthroughValue) -> bool {
    matches!((x, y), (Ok(x), Ok(y)) if x == y)
}

/// Returns the error of an unavailable dependency as its own value, as Buck2 keys do with `?`.
#[derive(Allocative, Clone, Dupe, Debug, Display, PartialEq, Eq, Hash, Pagable)]
#[pagable_typetag(DiceKeyDyn)]
struct ErrorPassthroughParent(PassthroughDep);

#[async_trait]
impl Key for ErrorPassthroughParent {
    type Value = PassthroughValue;

    async fn compute(
        &self,
        ctx: &mut DiceComputations,
        _cancellations: &CancellationContext,
    ) -> PassthroughValue {
        if let Ok(counter) = ctx.per_transaction_data().data.get::<ParentComputes>() {
            counter.0.0.fetch_add(1, Ordering::SeqCst);
        }
        let input = *ctx
            .compute(&DeferredInput(5))
            .await
            .map_err(passthrough_error)?;
        let dependency = match self.0 {
            PassthroughDep::Unreadable => *ctx
                .compute(&UnreadablePagableKey)
                .await
                .map_err(passthrough_error)?,
            PassthroughDep::SpawnedUnreadable => ctx
                .spawned(|ctx, _| {
                    async move { ctx.compute(&UnreadablePagableKey).await.copied() }.boxed()
                })
                .await
                .map_err(passthrough_error)?,
        };
        Ok(input + dependency)
    }

    fn equality_behavior() -> EqualityBehavior<PassthroughValue> {
        EqualityBehavior::Compare(passthrough_equal)
    }

    fn value_serialize() -> impl ValueSerialize<Value = PassthroughValue> {
        NoValueSerialize::new()
    }
}

#[derive(Allocative, Clone, Dupe, Debug, Display, PartialEq, Eq, Hash, Pagable)]
#[pagable_typetag(DiceKeyDyn)]
struct ErrorPassthroughGrandparent(PassthroughDep);

#[async_trait]
impl Key for ErrorPassthroughGrandparent {
    type Value = PassthroughValue;

    async fn compute(
        &self,
        ctx: &mut DiceComputations,
        _cancellations: &CancellationContext,
    ) -> PassthroughValue {
        if let Ok(counter) = ctx.per_transaction_data().data.get::<GrandparentComputes>() {
            counter.0.0.fetch_add(1, Ordering::SeqCst);
        }
        ctx.compute(&ErrorPassthroughParent(self.0))
            .await
            .map_err(passthrough_error)?
            .clone()
    }

    fn equality_behavior() -> EqualityBehavior<PassthroughValue> {
        EqualityBehavior::Compare(passthrough_equal)
    }

    fn value_serialize() -> impl ValueSerialize<Value = PassthroughValue> {
        NoValueSerialize::new()
    }
}

#[derive(Allocative, Clone, Dupe, Debug, Display, PartialEq, Eq, Hash, Pagable)]
#[pagable_typetag(DiceKeyDyn)]
struct ReadableBase(u8);

#[async_trait]
impl Key for ReadableBase {
    type Value = u64;

    async fn compute(
        &self,
        ctx: &mut DiceComputations,
        _cancellations: &CancellationContext,
    ) -> u64 {
        *ctx.compute(&DeferredInput(self.0))
            .await
            .expect("injected base input")
    }

    fn equality_behavior() -> EqualityBehavior<u64> {
        EqualityBehavior::Compare(|x, y| x == y)
    }

    fn value_serialize() -> impl ValueSerialize<Value = u64> {
        PagableValueSerialize::<u64>::new()
    }
}

#[derive(Allocative, Clone, Dupe, Debug, Display, PartialEq, Eq, Hash, Pagable)]
#[pagable_typetag(DiceKeyDyn)]
struct UnreadableBase(u8);

#[async_trait]
impl Key for UnreadableBase {
    type Value = u64;

    async fn compute(
        &self,
        ctx: &mut DiceComputations,
        _cancellations: &CancellationContext,
    ) -> u64 {
        *ctx.compute(&DeferredInput(self.0))
            .await
            .expect("injected base input")
    }

    fn equality_behavior() -> EqualityBehavior<u64> {
        EqualityBehavior::Compare(|x, y| x == y)
    }

    fn value_serialize() -> impl ValueSerialize<Value = u64> {
        UnreadableValueSerialize
    }
}

#[derive(Allocative, Clone, Dupe, Debug, Display, PartialEq, Eq, Hash, Pagable)]
#[pagable_typetag(DiceProjectionDyn)]
struct ReadableParity;

impl ProjectionKey for ReadableParity {
    type DeriveFromKey = ReadableBase;
    type Value = u64;

    fn compute(&self, base: &u64, _ctx: &DiceProjectionComputations) -> u64 {
        base % 2
    }

    fn equality_behavior() -> EqualityBehavior<u64> {
        EqualityBehavior::Compare(|x, y| x == y)
    }

    fn value_serialize() -> impl ValueSerialize<Value = u64> {
        NoValueSerialize::new()
    }
}

#[derive(Allocative, Clone, Dupe, Debug, Display, PartialEq, Eq, Hash, Pagable)]
#[pagable_typetag(DiceProjectionDyn)]
struct UnreadableParity;

impl ProjectionKey for UnreadableParity {
    type DeriveFromKey = UnreadableBase;
    type Value = u64;

    fn compute(&self, base: &u64, _ctx: &DiceProjectionComputations) -> u64 {
        base % 2
    }

    fn equality_behavior() -> EqualityBehavior<u64> {
        EqualityBehavior::Compare(|x, y| x == y)
    }

    fn value_serialize() -> impl ValueSerialize<Value = u64> {
        NoValueSerialize::new()
    }
}

/// Depends on `DeferredNonPagableKey(0)`, which keeps its revision while `DeferredInput(0)` stays
/// odd, and on the parity of `DeferredInput(base)`. `id` only distinguishes otherwise identical
/// parents.
#[derive(Allocative, Clone, Dupe, Debug, Display, PartialEq, Eq, Hash, Pagable)]
#[display("{:?}", self)]
#[pagable_typetag(DiceKeyDyn)]
struct ParityParent {
    readable: bool,
    base: u8,
    id: u8,
}

#[async_trait]
impl Key for ParityParent {
    type Value = PassthroughValue;

    async fn compute(
        &self,
        ctx: &mut DiceComputations,
        _cancellations: &CancellationContext,
    ) -> PassthroughValue {
        if let Ok(counter) = ctx.per_transaction_data().data.get::<ParentComputes>() {
            counter.0.0.fetch_add(1, Ordering::SeqCst);
        }
        ctx.compute(&DeferredNonPagableKey(0))
            .await
            .map_err(passthrough_error)?;
        if self.readable {
            let base = ctx
                .compute_opaque(&ReadableBase(self.base))
                .await
                .map_err(passthrough_error)?;
            ctx.projection(&base, &ReadableParity)
                .map_err(passthrough_error)
        } else {
            let base = ctx
                .compute_opaque(&UnreadableBase(self.base))
                .await
                .map_err(passthrough_error)?;
            ctx.projection(&base, &UnreadableParity)
                .map_err(passthrough_error)
        }
    }

    fn equality_behavior() -> EqualityBehavior<PassthroughValue> {
        EqualityBehavior::Compare(passthrough_equal)
    }

    fn value_serialize() -> impl ValueSerialize<Value = PassthroughValue> {
        NoValueSerialize::new()
    }
}

#[derive(Allocative, Clone, Dupe, Debug, Display, PartialEq, Eq, Hash, Pagable)]
#[pagable_typetag(DiceKeyDyn)]
struct SharedArcKey(u32);

#[async_trait]
impl Key for SharedArcKey {
    type Value = (u32, Arc<Vec<u8>>);

    async fn compute(
        &self,
        ctx: &mut DiceComputations,
        _cancellations: &CancellationContext,
    ) -> Self::Value {
        let seed = ctx
            .per_transaction_data()
            .data
            .get::<SharedArcSeed>()
            .expect("only initial computes have a seed");
        (self.0, seed.0.dupe())
    }

    fn equality_behavior() -> EqualityBehavior<Self::Value> {
        EqualityBehavior::Compare(|x, y| x == y)
    }

    fn value_serialize() -> impl ValueSerialize<Value = Self::Value> {
        PagableValueSerialize::<Self::Value>::new()
    }
}

#[derive(Allocative, Clone, Dupe, Debug, Display, PartialEq, Eq, Hash, Pagable)]
#[pagable_typetag(DiceKeyDyn)]
struct ArcOfArcsKey(u32);

#[async_trait]
impl Key for ArcOfArcsKey {
    type Value = (u32, ArcOfArcs);

    async fn compute(
        &self,
        ctx: &mut DiceComputations,
        _cancellations: &CancellationContext,
    ) -> Self::Value {
        let seed = ctx
            .per_transaction_data()
            .data
            .get::<ArcOfArcsSeed>()
            .expect("only initial computes have a seed");
        (self.0, seed.0.dupe())
    }

    fn equality_behavior() -> EqualityBehavior<Self::Value> {
        EqualityBehavior::Compare(|x, y| x == y)
    }

    fn value_serialize() -> impl ValueSerialize<Value = Self::Value> {
        PagableValueSerialize::<Self::Value>::new()
    }
}

#[derive(Allocative, Clone, Dupe, Debug, Display, PartialEq, Eq, Hash, Pagable)]
#[pagable_typetag(DiceKeyDyn)]
struct AlwaysUnequalPagableKey;

#[async_trait]
impl Key for AlwaysUnequalPagableKey {
    type Value = u64;

    async fn compute(
        &self,
        ctx: &mut DiceComputations,
        _cancellations: &CancellationContext,
    ) -> Self::Value {
        if let Ok(counter) = ctx.per_transaction_data().data.get::<ComputeCounter>() {
            counter.0.fetch_add(1, Ordering::SeqCst);
        }

        ctx.compute(&DeferredInput(0))
            .await
            .expect("injected modulo input should compute")
            % 2
    }

    fn equality_behavior() -> EqualityBehavior<Self::Value> {
        EqualityBehavior::AlwaysUnequal
    }

    fn value_serialize() -> impl ValueSerialize<Value = Self::Value> {
        PagableValueSerialize::<Self::Value>::new()
    }
}

struct PageOutSerializationGate {
    started: Notify,
    released: Mutex<bool>,
    released_cv: Condvar,
}

impl PageOutSerializationGate {
    fn new() -> Self {
        Self {
            started: Notify::new(),
            released: Mutex::new(false),
            released_cv: Condvar::new(),
        }
    }

    async fn wait_until_started(&self) {
        timeout(Duration::from_secs(10), self.started.notified())
            .await
            .expect("page-out serialization should start");
    }

    fn block_serialization(&self) {
        self.started.notify_one();
        let mut released = self
            .released
            .lock()
            .expect("gate lock should not be poisoned");
        while !*released {
            released = self
                .released_cv
                .wait(released)
                .expect("gate lock should not be poisoned");
        }
    }

    fn release(&self) {
        *self
            .released
            .lock()
            .expect("gate lock should not be poisoned") = true;
        self.released_cv.notify_all();
    }
}

static PAGE_OUT_SERIALIZATION_GATE: Mutex<Option<Arc<PageOutSerializationGate>>> = Mutex::new(None);
static PAGE_OUT_RACE_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct InstalledPageOutSerializationGate(Arc<PageOutSerializationGate>);

impl InstalledPageOutSerializationGate {
    fn install(gate: Arc<PageOutSerializationGate>) -> Self {
        let previous = PAGE_OUT_SERIALIZATION_GATE
            .lock()
            .expect("gate lock should not be poisoned")
            .replace(gate.clone());
        assert!(
            previous.is_none(),
            "only one page-out gate may be installed"
        );
        Self(gate)
    }
}

impl Drop for InstalledPageOutSerializationGate {
    fn drop(&mut self) {
        self.0.release();
        let mut installed = PAGE_OUT_SERIALIZATION_GATE
            .lock()
            .expect("gate lock should not be poisoned");
        if installed
            .as_ref()
            .is_some_and(|gate| Arc::ptr_eq(gate, &self.0))
        {
            installed.take();
        }
    }
}

struct BlockingPagableValueSerialize;

impl ValueSerialize for BlockingPagableValueSerialize {
    type Value = u64;

    fn pagable_serialize_value(
        &self,
        value: &Self::Value,
        serializer: &mut dyn PagableSerializer,
    ) -> Option<pagable::Result<()>> {
        let gate = PAGE_OUT_SERIALIZATION_GATE
            .lock()
            .expect("gate lock should not be poisoned")
            .clone();
        if let Some(gate) = gate {
            gate.block_serialization();
        }
        Some(value.pagable_serialize(serializer))
    }

    fn pagable_deserialize_value<'de, D: PagableDeserializer<'de> + ?Sized>(
        &self,
        deserializer: &mut D,
    ) -> pagable::Result<Self::Value> {
        u64::pagable_deserialize(deserializer)
    }
}

#[derive(Clone, Dupe)]
struct DependencyComputeGate {
    started: Arc<Notify>,
    released: Arc<Notify>,
}

impl DependencyComputeGate {
    fn new() -> Self {
        Self {
            started: Arc::new(Notify::new()),
            released: Arc::new(Notify::new()),
        }
    }

    async fn wait_until_started(&self) {
        timeout(Duration::from_secs(10), self.started.notified())
            .await
            .expect("dependency recomputation should start");
    }

    fn release(&self) {
        self.released.notify_one();
    }
}

#[derive(Allocative, Clone, Dupe, Debug, Display, PartialEq, Eq, Hash, Pagable)]
#[pagable_typetag(DiceKeyDyn)]
struct PageOutRaceDependency;

#[async_trait]
impl Key for PageOutRaceDependency {
    type Value = u64;

    async fn compute(
        &self,
        ctx: &mut DiceComputations,
        _cancellations: &CancellationContext,
    ) -> Self::Value {
        if let Ok(gate) = ctx
            .per_transaction_data()
            .data
            .get::<DependencyComputeGate>()
        {
            gate.started.notify_one();
            gate.released.notified().await;
        }

        ctx.compute(&DeferredInput(0))
            .await
            .expect("injected modulo input should compute")
            % 2
    }

    fn equality_behavior() -> EqualityBehavior<Self::Value> {
        EqualityBehavior::Compare(|x, y| x == y)
    }

    fn value_serialize() -> impl ValueSerialize<Value = Self::Value> {
        NoValueSerialize::<Self::Value>::new()
    }
}

#[derive(Allocative, Clone, Dupe, Debug, Display, PartialEq, Eq, Hash, Pagable)]
#[pagable_typetag(DiceKeyDyn)]
struct PageOutRaceRoot;

#[async_trait]
impl Key for PageOutRaceRoot {
    type Value = u64;

    async fn compute(
        &self,
        ctx: &mut DiceComputations,
        _cancellations: &CancellationContext,
    ) -> Self::Value {
        *ctx.compute(&PageOutRaceDependency)
            .await
            .expect("race dependency should compute")
    }

    fn equality_behavior() -> EqualityBehavior<Self::Value> {
        EqualityBehavior::Compare(|x, y| x == y)
    }

    fn value_serialize() -> impl ValueSerialize<Value = Self::Value> {
        BlockingPagableValueSerialize
    }
}

const INJECTED_SERIALIZATION_FAILURE: &str = "injected serialization failure";

/// How many times a value of [`UnserializableKey`] has been asked to serialize.
static FAILED_SERIALIZATIONS: AtomicUsize = AtomicUsize::new(0);

struct UnserializableValue;

impl ValueSerialize for UnserializableValue {
    type Value = u64;

    fn pagable_serialize_value(
        &self,
        _value: &u64,
        _serializer: &mut dyn PagableSerializer,
    ) -> Option<pagable::Result<()>> {
        FAILED_SERIALIZATIONS.fetch_add(1, Ordering::SeqCst);
        Some(Err(anyhow::anyhow!(INJECTED_SERIALIZATION_FAILURE)))
    }

    fn pagable_deserialize_value<'de, D: PagableDeserializer<'de> + ?Sized>(
        &self,
        deserializer: &mut D,
    ) -> pagable::Result<u64> {
        u64::pagable_deserialize(deserializer)
    }
}

#[derive(Allocative, Clone, Dupe, Debug, Display, PartialEq, Eq, Hash, Pagable)]
#[pagable_typetag(DiceKeyDyn)]
struct UnserializableKey;

#[async_trait]
impl Key for UnserializableKey {
    type Value = u64;

    async fn compute(
        &self,
        _ctx: &mut DiceComputations,
        _cancellations: &CancellationContext,
    ) -> Self::Value {
        7
    }

    fn equality_behavior() -> EqualityBehavior<Self::Value> {
        EqualityBehavior::Compare(|x, y| x == y)
    }

    fn value_serialize() -> impl ValueSerialize<Value = Self::Value> {
        UnserializableValue
    }
}

/// Pages each key out once and evicts at page-out, the semantics the tests here are written
/// against.
async fn make_dice(storage: DiceStorage) -> (Arc<Dice>, BranchId) {
    make_dice_under(storage, PageOutPolicy::OncePerKey).await
}

/// [`make_dice`] paging under `policy`.
async fn make_dice_under(storage: DiceStorage, policy: PageOutPolicy) -> (Arc<Dice>, BranchId) {
    make_dice_with(
        storage,
        policy,
        EvictionPolicy::OnIdle(EvictionStrategy::Default),
    )
    .await
}

/// [`make_dice`] paging under both policies.
async fn make_dice_with(
    mut storage: DiceStorage,
    page_out: PageOutPolicy,
    eviction: EvictionPolicy,
) -> (Arc<Dice>, BranchId) {
    storage.set_page_out_policy(page_out);
    storage.set_eviction_policy(eviction);
    let mut builder = Dice::builder();
    builder.set_pagable_storage(storage);
    let dice = builder.build(DetectCycles::Disabled);
    let root = dice.new_root().await;
    (dice, root)
}

/// Computes `PagableKey(3)` at `root`, counting the computations that run in `counter`, and
/// waits for the computation to settle.
async fn compute_counted(
    dice: &Arc<Dice>,
    root: BranchId,
    counter: &ComputeCounter,
) -> anyhow::Result<u64> {
    let tx = dice
        .updater_with_data(root, user_data_with_counter(counter))
        .commit()
        .await;
    let value: u64 = *tx.compute(&PagableKey(3)).await?;
    drop(tx);
    dice.wait_for_idle().await;
    Ok(value)
}

fn user_data_with_counter(counter: &ComputeCounter) -> UserComputationData {
    let mut d = UserComputationData::new();
    d.data.set(counter.dupe());
    d
}

fn user_data_with_deferred_counts(counts: &DeferredComputeCounts) -> UserComputationData {
    let mut data = UserComputationData::new();
    data.data.set(counts.dupe());
    data
}

fn user_data_with_dependency_gate(gate: &DependencyComputeGate) -> UserComputationData {
    let mut data = UserComputationData::new();
    data.data.set(gate.dupe());
    data
}

fn page_in_count<K: Key>(dice: &Dice) -> u64 {
    dice.page_in_metrics()
        .get(K::key_type_name())
        .map_or(0, |metrics| metrics.count)
}

/// Page out, then look up the same key — should hydrate from disk, not recompute.
#[tokio::test]
async fn paged_out_value_is_hydrated_on_next_lookup() -> anyhow::Result<()> {
    let counter = ComputeCounter::new();
    let tmp = tempdir()?;
    let storage = DiceStorage::open(tmp.path(), PagableStorageBackend::Sqlite)?;
    let (dice, root) = make_dice(storage).await;

    let tx = dice
        .updater_with_data(root, user_data_with_counter(&counter))
        .commit()
        .await;
    let v1: u64 = *tx.compute(&PagableKey(7)).await?;
    assert_eq!(v1, 700);
    assert_eq!(counter.count(), 1, "first lookup should compute");
    drop(tx);

    dice.wait_for_idle().await;
    dice.page_out().await?;

    let tx = dice
        .updater_with_data(root, user_data_with_counter(&counter))
        .commit()
        .await;
    let v2: u64 = *tx.compute(&PagableKey(7)).await?;
    assert_eq!(v2, 700);
    assert_eq!(
        counter.count(),
        1,
        "second lookup should hydrate from storage, not recompute"
    );

    Ok(())
}

/// A task that asks for two paged-out values at once, as a query's traversal does, has them
/// read at the same time, not one after the other.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn values_one_task_demands_together_are_read_at_the_same_time() -> anyhow::Result<()> {
    let storage = InMemoryPagableStorage::new();
    let (dice, root) = make_dice(DiceStorage::new(storage.handle())).await;
    let tx = dice.updater(root).commit().await;
    tx.compute(&ReadTogetherKey(1)).await?;
    tx.compute(&ReadTogetherKey(2)).await?;
    drop(tx);
    dice.wait_for_idle().await;
    dice.page_out().await?;
    assert_eq!(dice.pagable_status().await.paged_out_count, 2);

    let tx = dice.updater(root).commit().await;
    let (first, second) = tokio::join!(
        tx.compute(&ReadTogetherKey(1)),
        tx.compute(&ReadTogetherKey(2))
    );
    assert_eq!((*first?, *second?), (1, 2));
    assert_eq!(page_in_count::<ReadTogetherKey>(&dice), 2);
    assert!(
        !READS_TOGETHER.read_alone.load(Ordering::SeqCst),
        "a value was read while the read of the other had not started"
    );
    Ok(())
}

/// A task that waits for many paged-out values at once, as a query over a wide target pattern
/// does, polls each wait a few times, however many the others are. tokio lets a task make 128
/// budgeted operations per poll: waits held to that budget would start at most that many reads
/// per poll of the task, and every poll would poll each wait whose read had not started.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn waits_one_task_joins_are_each_polled_a_few_times() -> anyhow::Result<()> {
    const KEYS: u32 = 8192;
    let storage = InMemoryPagableStorage::new();
    let (dice, root) = make_dice(DiceStorage::new(storage.handle())).await;
    let tx = dice.updater(root).commit().await;
    join_all((0..KEYS).map(|i| tx.compute(&PagableKey(i)))).await;
    drop(tx);
    dice.wait_for_idle().await;
    dice.page_out().await?;
    assert_eq!(dice.pagable_status().await.paged_out_count, KEYS as usize);

    let tx = dice.updater(root).commit().await;
    let polls = AtomicUsize::new(0);
    let polls = &polls;
    let values = join_all((0..KEYS).map(|i| {
        let mut wait = tx.compute(&PagableKey(i)).boxed();
        poll_fn(move |cx| {
            polls.fetch_add(1, Ordering::Relaxed);
            wait.poll_unpin(cx)
        })
    }))
    .await;

    for (i, value) in (0..KEYS).zip(values) {
        assert_eq!(*value?, u64::from(i) * 100);
    }
    assert_eq!(page_in_count::<PagableKey>(&dice), u64::from(KEYS));
    let polls = polls.load(Ordering::Relaxed);
    assert!(
        polls <= 8 * KEYS as usize,
        "{KEYS} waits were polled {polls} times"
    );
    Ok(())
}

/// A page-out drops the decoded rows, also when it has nothing to write.
#[tokio::test]
async fn page_out_purges_decoded_rows() -> anyhow::Result<()> {
    let storage = InMemoryPagableStorage::new();
    let (dice, _root) = make_dice(DiceStorage::new(storage.handle())).await;
    let handle = dice.pagable_storage_handle().unwrap();

    let row_key = storage.handle().store_data(PagableData {
        data: vec![42],
        arcs: Vec::new(),
    })?;
    let source = handle
        .fetch_recipe_by_key(row_key)?
        .reloadable(&handle)
        .expect("a fetched row is reloadable");
    drop(source.acquire(&handle)?);

    assert_eq!(dice.pagable_status().await.candidate_count, 0);
    dice.page_out().await?;
    assert!(handle.purge_decoded_rows().is_empty());

    Ok(())
}

/// After page_out + rehydrate, multiple repeated lookups stay served from memory
/// (they go through the in-memory hydrated value, not back through the storage).
#[tokio::test]
async fn rehydrated_value_stays_in_memory() -> anyhow::Result<()> {
    let counter = ComputeCounter::new();
    let tmp = tempdir()?;
    let storage = DiceStorage::open(tmp.path(), PagableStorageBackend::Sqlite)?;
    let (dice, root) = make_dice(storage).await;

    let tx = dice
        .updater_with_data(root, user_data_with_counter(&counter))
        .commit()
        .await;
    let _: u64 = *tx.compute(&PagableKey(3)).await?;
    drop(tx);

    dice.wait_for_idle().await;
    dice.page_out().await?;

    // First post-page-out lookup hydrates and rehydrates.
    let tx = dice
        .updater_with_data(root, user_data_with_counter(&counter))
        .commit()
        .await;
    let _: u64 = *tx.compute(&PagableKey(3)).await?;
    drop(tx);
    dice.wait_for_idle().await;

    // Subsequent lookups hit the in-memory hydrated node — no recompute, and no need
    // to call into storage again. We verify "no recompute" via the counter; we trust
    // that the lookup result was VersionedGraphResult::Match (not MatchPagedOut).
    for _ in 0..5 {
        let tx = dice
            .updater_with_data(root, user_data_with_counter(&counter))
            .commit()
            .await;
        let _: u64 = *tx.compute(&PagableKey(3)).await?;
        drop(tx);
    }

    assert_eq!(
        counter.count(),
        1,
        "all lookups after the initial compute should be cache hits"
    );

    Ok(())
}

#[tokio::test]
async fn exact_match_stays_paged_out_until_value_demand() -> anyhow::Result<()> {
    let counts = DeferredComputeCounts::new();
    let counter = ComputeCounter::new();
    let data = || {
        let mut data = user_data_with_deferred_counts(&counts);
        data.data.set(counter.dupe());
        data
    };
    let tmp = tempdir()?;
    let (dice, root) = make_dice(DiceStorage::open(
        tmp.path(),
        PagableStorageBackend::Sqlite,
    )?)
    .await;
    let mut updater = dice.updater_with_data(root, data());
    updater.changed_to([(DeferredInput(0), 1)])?;
    let tx = updater.commit().await;
    assert_eq!(*tx.compute(&DeferredNonPagableKey(3)).await?, 1700);
    drop(tx);
    dice.wait_for_idle().await;
    dice.page_out().await?;

    let mut updater = dice.updater_with_data(root, data());
    updater.changed_to([(DeferredInput(0), 3)])?;
    let tx = updater.commit().await;
    assert_eq!(*tx.compute(&DeferredNonPagableKey(3)).await?, 1700);
    assert_eq!(
        page_in_count::<PagableKey>(&dice),
        0,
        "validation needs only the revision"
    );
    assert_eq!(counts.count(5), 1, "the root was reused");

    let first = tx.compute(&PagableKey(7)).await?;
    let second = tx.compute(&PagableKey(7)).await?;
    assert_eq!(*first, 700);
    assert!(
        std::ptr::eq(first, second),
        "the task retains its published payload"
    );
    assert_eq!(page_in_count::<PagableKey>(&dice), 1);
    assert_eq!(
        counter.count(),
        1,
        "a successful page-in must not recompute"
    );
    Ok(())
}

#[tokio::test]
async fn projection_pages_in_a_paged_out_base() -> anyhow::Result<()> {
    let tmp = tempdir()?;
    let (dice, root) = make_dice(DiceStorage::open(
        tmp.path(),
        PagableStorageBackend::Sqlite,
    )?)
    .await;
    let mut updater = dice.updater(root);
    updater.changed_to([(DeferredInput(0), 4)])?;
    let tx = updater.commit().await;
    assert_eq!(*tx.compute(&ProjectionRoot).await?, 0);
    drop(tx);

    // Recompute only the base, leaving the projection dirty. Its dependency check
    // must later obtain the base's payload even though that base is already valid.
    let mut updater = dice.updater(root);
    updater.changed_to([(DeferredInput(0), 7)])?;
    let tx = updater.commit().await;
    assert_eq!(*tx.compute(&DeferredPagableKey(1)).await?, 1);
    drop(tx);
    dice.wait_for_idle().await;
    dice.page_out().await?;

    let tx = dice.updater(root).commit().await;
    assert_eq!(*tx.compute(&ProjectionRoot).await?, 10);
    assert_eq!(page_in_count::<DeferredPagableKey>(&dice), 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_demands_share_nested_arcs_across_dice_keys() -> anyhow::Result<()> {
    let tmp = tempdir()?;
    let (dice, root) = make_dice(DiceStorage::open(
        tmp.path(),
        PagableStorageBackend::Sqlite,
    )?)
    .await;
    let mut data = UserComputationData::new();
    data.data.set(SharedArcSeed(Arc::new(vec![42; 16])));
    let tx = dice.updater_with_data(root, data).commit().await;
    let first = tx.compute(&SharedArcKey(1)).await?;
    let second = tx.compute(&SharedArcKey(2)).await?;
    assert!(Arc::ptr_eq(&first.1, &second.1));
    drop(tx);
    dice.wait_for_idle().await;
    dice.page_out().await?;

    // The seed and original owners are gone. Independent roots must recover the
    // shared allocation through Pagable, without a DICE page-in task coordinating them.
    let tx = dice.updater(root).commit().await;
    let (first, second) = tokio::join!(tx.compute(&SharedArcKey(1)), tx.compute(&SharedArcKey(2)));
    let (first, second) = (first?, second?);
    assert!(Arc::ptr_eq(&first.1, &second.1));
    assert_eq!(first.1.as_slice(), &[42; 16]);
    assert_eq!((first.0, second.0), (1, 2));
    Ok(())
}

/// Computes `ErrorPassthroughGrandparent(dep)` in a transaction with `changes` applied, then waits
/// for that transaction to finish.
async fn compute_passthrough(
    dice: &Arc<Dice>,
    root: BranchId,
    counts: &DependentCounts,
    dep: PassthroughDep,
    changes: impl IntoIterator<Item = (DeferredInput, u64)> + Send + Sync + 'static,
) -> anyhow::Result<PassthroughValue> {
    let mut updater = dice.updater_with_data(root, counts.user_data());
    updater.changed_to(changes)?;
    let tx = updater.commit().await;
    let value = timeout(
        Duration::from_secs(10),
        tx.compute(&ErrorPassthroughGrandparent(dep)),
    )
    .await??
    .clone();
    drop(tx);
    dice.wait_for_idle().await;
    Ok(value)
}

/// Computes the passthrough chain for `dep` with readable values, then pages them out.
async fn paged_out_passthrough(
    dep: PassthroughDep,
) -> anyhow::Result<(TempDir, Arc<Dice>, BranchId, DependentCounts)> {
    let tmp = tempdir()?;
    let (dice, root) = make_dice(DiceStorage::open(
        tmp.path(),
        PagableStorageBackend::Sqlite,
    )?)
    .await;
    let counts = DependentCounts::new();
    let value = compute_passthrough(
        &dice,
        root,
        &counts,
        dep,
        [(DeferredInput(5), 1), (DeferredInput(0), 1)],
    )
    .await?;
    assert_eq!(
        value.ok(),
        Some(2),
        "the input 1 plus the dependency's value 1"
    );
    assert_eq!(counts.snapshot(), (1, 1, 1));
    dice.page_out().await?;
    Ok((tmp, dice, root, counts))
}

fn assert_read_failure(value: &PassthroughValue, cause: &str) {
    let error = value
        .as_ref()
        .expect_err("the dependency's read failure must reach its dependents");
    assert!(
        error.chain().any(|c| c.to_string() == cause),
        "expected `{cause}` in {error:?}"
    );
}

#[tokio::test]
async fn unreadable_exact_match_dependency_is_validated_without_reading() -> anyhow::Result<()> {
    let tmp = tempdir()?;
    let (dice, root) = make_dice(DiceStorage::open(
        tmp.path(),
        PagableStorageBackend::Sqlite,
    )?)
    .await;
    let counts = DependentCounts::new();
    let mut updater = dice.updater_with_data(root, counts.user_data());
    updater.changed_to([(DeferredInput(0), 1)])?;
    let tx = updater.commit().await;
    assert_eq!(
        tx.compute(&UnreadableDependencyParent).await?.as_ref().ok(),
        Some(&1)
    );
    drop(tx);
    dice.wait_for_idle().await;
    dice.page_out().await?;

    let mut updater = dice.updater_with_data(root, counts.user_data());
    updater.changed_to([(DeferredInput(0), 3)])?;
    let tx = updater.commit().await;
    let (first, second) = timeout(Duration::from_secs(10), async {
        tokio::join!(
            tx.compute(&UnreadableDependencyParent),
            tx.compute(&UnreadableDependencyParent)
        )
    })
    .await?;
    let (first, second) = (first?, second?);
    assert_eq!(first.as_ref().ok(), Some(&1));
    assert!(std::ptr::eq(first, second));
    assert_eq!(page_in_count::<UnreadablePagableKey>(&dice), 0);
    assert_eq!(
        counts.snapshot(),
        (1, 1, 0),
        "validation reads and recomputes nothing"
    );

    let error = tx
        .compute(&UnreadablePagableKey)
        .await
        .expect_err("direct value demand must propagate the page-in error");
    assert!(
        anyhow::Error::new(error)
            .chain()
            .any(|cause| cause.to_string() == "simulated unreadable value")
    );
    Ok(())
}

const PARITY_BASE: u8 = 20;

fn readable_parent(id: u8) -> ParityParent {
    ParityParent {
        readable: true,
        base: PARITY_BASE,
        id,
    }
}

/// Commits `changes`, computes `parents` concurrently in one transaction, and waits for it to
/// finish.
async fn compute_parity_parents(
    dice: &Arc<Dice>,
    root: BranchId,
    counts: &DependentCounts,
    changes: impl IntoIterator<Item = (DeferredInput, u64)> + Send + Sync + 'static,
    parents: &[ParityParent],
) -> anyhow::Result<Vec<PassthroughValue>> {
    let mut updater = dice.updater_with_data(root, counts.user_data());
    updater.changed_to(changes)?;
    let tx = updater.commit().await;
    let values: Vec<_> = timeout(
        Duration::from_secs(10),
        futures::stream::iter(parents)
            .map(|parent| tx.compute(parent))
            .buffer_unordered(parents.len())
            .collect(),
    )
    .await?;
    let values = values
        .into_iter()
        .map(|value| value.cloned())
        .collect::<Result<_, _>>()?;
    drop(tx);
    dice.wait_for_idle().await;
    Ok(values)
}

/// Computes `parents` with every base input at 1.
async fn parity_parents(
    parents: &[ParityParent],
) -> anyhow::Result<(TempDir, Arc<Dice>, BranchId, DependentCounts)> {
    let tmp = tempdir()?;
    let (dice, root) = make_dice(DiceStorage::open(
        tmp.path(),
        PagableStorageBackend::Sqlite,
    )?)
    .await;
    let counts = DependentCounts::new();
    let inputs: Vec<_> = std::iter::once(0)
        .chain(parents.iter().map(|parent| parent.base))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|input| (DeferredInput(input), 1))
        .collect();
    let values = compute_parity_parents(&dice, root, &counts, inputs, parents).await?;
    assert!(
        values.iter().all(|value| value.as_ref().ok() == Some(&1)),
        "the parity of 1"
    );
    Ok((tmp, dice, root, counts))
}

/// Changes a base's input and recomputes the base without its dependents.
async fn change_base<K: Key<Value = u64>>(
    dice: &Arc<Dice>,
    root: BranchId,
    counts: &DependentCounts,
    base: K,
    input: u8,
    value: u64,
) -> anyhow::Result<()> {
    let mut updater = dice.updater_with_data(root, counts.user_data());
    updater.changed_to([(DeferredInput(input), value)])?;
    let tx = updater.commit().await;
    tx.compute(&base).await?;
    drop(tx);
    dice.wait_for_idle().await;
    Ok(())
}

#[tokio::test]
async fn unchanged_projection_base_is_not_read_during_validation() -> anyhow::Result<()> {
    let parents = [readable_parent(0)];
    let (_tmp, dice, root, counts) = parity_parents(&parents).await?;
    dice.page_out().await?;

    // An odd `DeferredInput(0)` makes the parent check its deps without any of them changing.
    let values =
        compute_parity_parents(&dice, root, &counts, [(DeferredInput(0), 3)], &parents).await?;
    assert_eq!(values[0].as_ref().ok(), Some(&1));
    assert_eq!(page_in_count::<ReadableBase>(&dice), 0);
    assert_eq!(
        counts.parent.count(),
        1,
        "the parent is revalidated, not recomputed"
    );
    Ok(())
}

#[tokio::test]
async fn changed_projection_base_is_read_once_and_keeps_cutoff() -> anyhow::Result<()> {
    let parents = [readable_parent(0)];
    let (_tmp, dice, root, counts) = parity_parents(&parents).await?;
    // The base changes from 1 to 3 while nothing checks its projection, which stays odd.
    change_base(
        &dice,
        root,
        &counts,
        ReadableBase(PARITY_BASE),
        PARITY_BASE,
        3,
    )
    .await?;
    dice.page_out().await?;

    let values =
        compute_parity_parents(&dice, root, &counts, [(DeferredInput(0), 3)], &parents).await?;
    assert_eq!(values[0].as_ref().ok(), Some(&1));
    assert_eq!(
        page_in_count::<ReadableBase>(&dice),
        1,
        "recomputing the projection reads the changed base"
    );
    assert_eq!(
        counts.parent.count(),
        1,
        "the projection keeps its revision, so the parent is revalidated"
    );
    Ok(())
}

#[tokio::test]
async fn changed_projection_recomputes_its_parent_after_one_read() -> anyhow::Result<()> {
    let parents = [readable_parent(0)];
    let (_tmp, dice, root, counts) = parity_parents(&parents).await?;
    change_base(
        &dice,
        root,
        &counts,
        ReadableBase(PARITY_BASE),
        PARITY_BASE,
        2,
    )
    .await?;
    dice.page_out().await?;

    let values =
        compute_parity_parents(&dice, root, &counts, [(DeferredInput(0), 3)], &parents).await?;
    assert_eq!(values[0].as_ref().ok(), Some(&0), "the parity of 2");
    assert_eq!(
        page_in_count::<ReadableBase>(&dice),
        1,
        "the parent's compute reuses the value read for validation"
    );
    assert_eq!(counts.parent.count(), 2);
    Ok(())
}

#[tokio::test]
async fn unreadable_changed_projection_base_fails_the_parent_compute() -> anyhow::Result<()> {
    let parents = [ParityParent {
        readable: false,
        base: PARITY_BASE,
        id: 0,
    }];
    let (_tmp, dice, root, counts) = parity_parents(&parents).await?;
    change_base(
        &dice,
        root,
        &counts,
        UnreadableBase(PARITY_BASE),
        PARITY_BASE,
        2,
    )
    .await?;
    dice.page_out().await?;

    // Validation treats the unreadable projection as changed, and the recompute demands the base.
    let values =
        compute_parity_parents(&dice, root, &counts, [(DeferredInput(0), 3)], &parents).await?;
    assert_read_failure(&values[0], "simulated unreadable value");
    assert_eq!(counts.parent.count(), 2);

    let values =
        compute_parity_parents(&dice, root, &counts, [(DeferredInput(0), 1)], &parents).await?;
    assert_read_failure(&values[0], "simulated unreadable value");
    assert_eq!(counts.parent.count(), 3, "the failure is not cached");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_projection_validations_read_base_once() -> anyhow::Result<()> {
    let parents: Vec<_> = (0..16).map(readable_parent).collect();
    let (_tmp, dice, root, counts) = parity_parents(&parents).await?;
    change_base(
        &dice,
        root,
        &counts,
        ReadableBase(PARITY_BASE),
        PARITY_BASE,
        2,
    )
    .await?;
    dice.page_out().await?;

    let values =
        compute_parity_parents(&dice, root, &counts, [(DeferredInput(0), 3)], &parents).await?;
    assert!(values.iter().all(|value| value.as_ref().ok() == Some(&0)));
    assert_eq!(page_in_count::<ReadableBase>(&dice), 1);
    assert_eq!(
        counts.parent.count(),
        32,
        "16 initial computes and 16 recomputes"
    );
    Ok(())
}

#[tokio::test]
async fn dependents_do_not_cache_an_unreadable_dependency_error() -> anyhow::Result<()> {
    let (_tmp, dice, root, counts) = paged_out_passthrough(PassthroughDep::Unreadable).await?;

    // Changing the parent's input makes it recompute and demand the unreadable value.
    let value = compute_passthrough(
        &dice,
        root,
        &counts,
        PassthroughDep::Unreadable,
        [(DeferredInput(5), 2)],
    )
    .await?;
    assert_read_failure(&value, "simulated unreadable value");
    assert_eq!(counts.snapshot(), (1, 2, 2));

    // Nothing the chain depends on changes, so a cached failure would be reused here.
    let value = compute_passthrough(
        &dice,
        root,
        &counts,
        PassthroughDep::Unreadable,
        [(DeferredInput(6), 1)],
    )
    .await?;
    assert_read_failure(&value, "simulated unreadable value");
    assert_eq!(
        counts.snapshot(),
        (1, 3, 3),
        "the parent and grandparent recompute; the unreadable key itself never does"
    );
    Ok(())
}

#[tokio::test]
async fn spawned_read_failure_is_not_cached() -> anyhow::Result<()> {
    let (_tmp, dice, root, counts) =
        paged_out_passthrough(PassthroughDep::SpawnedUnreadable).await?;

    let value = compute_passthrough(
        &dice,
        root,
        &counts,
        PassthroughDep::SpawnedUnreadable,
        [(DeferredInput(5), 2)],
    )
    .await?;
    assert_read_failure(&value, "simulated unreadable value");
    assert_eq!(counts.snapshot(), (1, 2, 2));

    let value = compute_passthrough(
        &dice,
        root,
        &counts,
        PassthroughDep::SpawnedUnreadable,
        [(DeferredInput(6), 1)],
    )
    .await?;
    assert_read_failure(&value, "simulated unreadable value");
    assert_eq!(counts.snapshot(), (1, 3, 3));
    Ok(())
}

#[tokio::test]
async fn equal_revisions_get_distinct_paged_out_descriptors_across_versions() -> anyhow::Result<()>
{
    let tmp = tempdir()?;
    let (dice, root) = make_dice(DiceStorage::open(
        tmp.path(),
        PagableStorageBackend::Sqlite,
    )?)
    .await;
    let counter = ComputeCounter::new();
    let initial = dice
        .updater_with_data(root, user_data_with_counter(&counter))
        .commit()
        .await;
    assert_eq!(*initial.compute(&PagableKey(1)).await?, 100);
    drop(initial);
    dice.wait_for_idle().await;
    dice.page_out().await?;

    let old = dice.updater(root).commit().await;
    let (old_state, _old_guard) = dice.testing_shared_ctx(old.0.get_version()).await;
    let old_eval = TransactionData::new(
        old_state.dupe(),
        DiceArc::new(user_data_with_counter(&counter)),
        dice.dupe(),
        dice.global_data.dupe(),
    );
    let key = dice.key_index.index_key(PagableKey(1));
    let old_value = old_eval.bring_up_to_date(key, ParentKey::None).await?;
    let old_descriptor = old_value
        .try_as_resident()
        .err()
        .expect("value was paged out");
    let copy = old_value.dupe();
    assert!(ptr::eq(
        old_descriptor,
        copy.try_as_resident().err().unwrap()
    ));

    // Only an unrelated input changes. The graph reuses the revision and serialized data.
    let mut updater = dice.updater(root);
    updater.changed_to([(DeferredInput(0), 1)])?;
    let new = updater.commit().await;
    assert_ne!(old.version(), new.version());
    let (new_state, _new_guard) = dice.testing_shared_ctx(new.0.get_version()).await;
    let new_eval = TransactionData::new(
        new_state.dupe(),
        DiceArc::new(user_data_with_counter(&counter)),
        dice.dupe(),
        dice.global_data.dupe(),
    );
    let new_value = new_eval.bring_up_to_date(key, ParentKey::None).await?;
    let new_descriptor = new_value
        .try_as_resident()
        .err()
        .expect("no demand has read the data");
    assert!(old_value.revision().is_some());
    assert_eq!(old_value.revision(), new_value.revision());
    assert_eq!(old_descriptor.data_key, new_descriptor.data_key);
    assert!(
        !ptr::eq(old_descriptor, new_descriptor),
        "paging state must not cross caches"
    );
    assert!(old_descriptor.outcome.get().is_none());
    assert!(new_descriptor.outcome.get().is_none());
    assert_eq!(counter.count(), 1, "both versions reused the graph value");

    let read = old_eval
        .page_in(ValueDemand {
            key,
            parent_key: ParentKey::None,
        })
        .await?;
    let resident = old_value
        .try_as_resident()
        .ok()
        .expect("hydrated values must be available to the resident fast path");
    assert!(ptr::eq(read.value(), resident.value()));
    assert_eq!(read.invalidation_sources(), resident.invalidation_sources());
    assert_eq!(read.revision(), resident.revision());
    assert!(copy.try_as_resident().is_ok());
    assert!(new_value.try_as_resident().is_err());
    Ok(())
}

#[tokio::test]
async fn recovery_demands_use_the_transaction_cache() {
    let dice = Dice::builder().build(DetectCycles::Disabled);
    let root = dice.new_root().await;
    let tx = dice.updater(root).commit().await;
    let key = dice.key_index.index_key(PagableKey(1));
    let new_eval = || {
        let cache = SharedCache::new();
        let value = MaybeResidentComputedValue::new(
            MaybeResident::PagedOut(DataKey::testing_new(1)),
            InvalidationSources::NONE,
            Revision::FIRST,
        );
        cache.testing_insert_task(key, make_completed_task_with_computed_value(key, value));
        TransactionData::new(
            VersionState::new(tx.0.get_version(), cache),
            DiceArc::new(UserComputationData::new()),
            dice.dupe(),
            dice.global_data.dupe(),
        )
    };
    let first_eval = new_eval();
    let second_eval = new_eval();

    // Same key, version and serialized data, but distinct cache-local recoveries.
    for (eval, recovered) in [(&first_eval, 100), (&second_eval, 200)] {
        let value = eval.bring_up_to_date(key, ParentKey::None).await.unwrap();
        let descriptor = value.try_as_resident().err().expect("paged out");
        assert!(
            descriptor
                .outcome
                .set(PageInOutcome::Recompute(PageInRecovery {
                    task: make_completed_task::<PagableKey>(key, recovered),
                    epsilon: EpsilonToken::INITIAL,
                    sources: InvalidationSources::NONE,
                }))
                .is_ok()
        );
        assert!(
            value.try_as_resident().is_err(),
            "recomputed metadata must still be resolved through recovery"
        );
    }
    for (eval, expected) in [(&first_eval, 100), (&second_eval, 200)] {
        assert_eq!(
            eval.page_in(ValueDemand {
                key,
                parent_key: ParentKey::None,
            })
            .await
            .unwrap()
            .value()
            .downcast_maybe_transient::<u64>(),
            Some(&expected)
        );
    }
}

#[tokio::test]
async fn validated_unreadable_value_fails_only_on_demand() -> anyhow::Result<()> {
    let tmp = tempdir()?;
    let (dice, root) = make_dice(DiceStorage::open(
        tmp.path(),
        PagableStorageBackend::Sqlite,
    )?)
    .await;
    let counter = ComputeCounter::new();
    let mut updater = dice.updater_with_data(root, user_data_with_counter(&counter));
    updater.changed_to([(DeferredInput(0), 1)])?;
    let tx = updater.commit().await;
    assert_eq!(*tx.compute(&UnreadableValidatedKey).await?, 1);
    drop(tx);
    dice.wait_for_idle().await;
    dice.page_out().await?;

    let mut updater = dice.updater(root);
    updater.changed_to([(DeferredInput(0), 3)])?;
    let tx = updater.commit().await;
    let tracker = Arc::new(PageInTracker::default());
    let mut data = user_data_with_counter(&counter);
    data.activation_tracker = Some(tracker.dupe());
    data.tracker = tracker.dupe();
    let (version_state, _guard) = dice.testing_shared_ctx(tx.0.get_version()).await;
    let eval = TransactionData::new(
        version_state.dupe(),
        DiceArc::new(data),
        dice.dupe(),
        dice.global_data.dupe(),
    );
    let key = dice.key_index.index_key(UnreadableValidatedKey);
    let validated = eval.bring_up_to_date(key, ParentKey::None).await?;
    assert!(validated.try_as_resident().is_err());
    assert_eq!(
        counter.count(),
        1,
        "validation must not recompute the value"
    );
    assert_eq!(
        tracker.failures.load(Ordering::SeqCst),
        0,
        "validation must not attempt a read"
    );
    assert_eq!(
        *tracker.activations.lock().expect("activation lock"),
        [true]
    );

    let error = match eval
        .page_in(ValueDemand {
            key,
            parent_key: ParentKey::None,
        })
        .await
    {
        Ok(_) => panic!("unreadable value"),
        Err(error) => error,
    };
    assert!(
        anyhow::Error::new(error)
            .chain()
            .any(|cause| cause.to_string() == "simulated unreadable value")
    );
    assert_eq!(counter.count(), 1, "a failed read must not recompute");
    assert_eq!(tracker.failures.load(Ordering::SeqCst), 1);
    assert_eq!(
        *tracker.activations.lock().expect("activation lock"),
        [true],
        "a failed read must not activate the key again"
    );
    let checked = eval.bring_up_to_date(key, ParentKey::None).await?;
    assert!(std::ptr::eq(validated, checked));
    Ok(())
}

#[tokio::test]
async fn validated_paged_out_value_is_paged_in_on_demand() -> anyhow::Result<()> {
    let counts = DeferredComputeCounts::new();
    let tmp = tempdir()?;
    let (dice, root) = make_dice(DiceStorage::open(
        tmp.path(),
        PagableStorageBackend::Sqlite,
    )?)
    .await;

    let mut updater = dice.updater_with_data(root, user_data_with_deferred_counts(&counts));
    updater.changed_to([(DeferredInput(0), 1)])?;
    let tx = updater.commit().await;
    assert_eq!(*tx.compute(&DeferredPagableKey(0)).await?, 1);
    drop(tx);

    dice.wait_for_idle().await;
    dice.page_out().await?;

    let mut updater = dice.updater_with_data(root, user_data_with_deferred_counts(&counts));
    updater.changed_to([(DeferredInput(0), 3)])?;
    let tx = updater.commit().await;
    assert_eq!(*tx.compute(&DeferredPagableKey(0)).await?, 1);

    assert_eq!(counts.count(0), 1, "the paged-out parent should be reused");
    assert_eq!(page_in_count::<DeferredPagableKey>(&dice), 1);

    Ok(())
}

#[tokio::test]
async fn validation_only_dependency_stays_paged_out_until_value_demand() {
    let counts = DeferredComputeCounts::new();
    let tmp = tempdir().expect("temporary storage directory should be created");
    let (dice, root) = make_dice(
        DiceStorage::open(tmp.path(), PagableStorageBackend::Sqlite)
            .expect("pagable storage should open"),
    )
    .await;

    let mut updater = dice.updater_with_data(root, user_data_with_deferred_counts(&counts));
    updater
        .changed_to([(DeferredInput(0), 1)])
        .expect("initial input should be injected");
    let tx = updater.commit().await;
    assert_eq!(
        *tx.compute(&DeferredNonPagableKey(2))
            .await
            .expect("validation root should compute"),
        10,
    );
    drop(tx);

    dice.wait_for_idle().await;
    dice.page_out().await.expect("page-out should succeed");

    let mut updater = dice.updater_with_data(root, user_data_with_deferred_counts(&counts));
    updater
        .changed_to([(DeferredInput(0), 3)])
        .expect("equal-output input change should be injected");
    let tx = updater.commit().await;
    assert_eq!(
        *tx.compute(&DeferredNonPagableKey(2))
            .await
            .expect("validation root should be reused"),
        10,
    );

    let validation_page_ins = page_in_count::<DeferredPagableKey>(&dice);
    assert_eq!(
        *tx.compute(&DeferredPagableKey(0))
            .await
            .expect("direct value demand should hydrate the dependency"),
        1,
    );
    let value_demand_page_ins = page_in_count::<DeferredPagableKey>(&dice);

    assert_eq!(
        counts.count(0),
        1,
        "the paged-out dependency should be reused"
    );
    assert_eq!(counts.count(4), 1, "the validation root should be reused");
    assert_eq!(
        (validation_page_ins, value_demand_page_ins),
        (0, 1),
        "only direct value demand should page in the validated dependency",
    );
}

#[tokio::test]
async fn check_deps_paged_out_skips_page_in_when_deps_change() -> anyhow::Result<()> {
    let counts = DeferredComputeCounts::new();
    let tmp = tempdir()?;
    let (dice, root) = make_dice(DiceStorage::open(
        tmp.path(),
        PagableStorageBackend::Sqlite,
    )?)
    .await;

    let mut updater = dice.updater_with_data(root, user_data_with_deferred_counts(&counts));
    updater.changed_to([
        (DeferredInput(1), 0),
        (DeferredInput(2), 7),
        (DeferredInput(3), 7),
    ])?;
    let tx = updater.commit().await;
    assert_eq!(*tx.compute(&DeferredPagableKey(2)).await?, 7);
    drop(tx);

    dice.wait_for_idle().await;
    dice.page_out().await?;

    let mut updater = dice.updater_with_data(root, user_data_with_deferred_counts(&counts));
    updater.changed_to([(DeferredInput(1), 1)])?;
    let tx = updater.commit().await;
    assert_eq!(*tx.compute(&DeferredPagableKey(2)).await?, 7);

    assert_eq!(counts.count(2), 2, "the parent should be recomputed");
    assert_eq!(
        page_in_count::<DeferredPagableKey>(&dice),
        0,
        "the old value is not needed when the dependency structure changes"
    );

    Ok(())
}

#[tokio::test]
async fn check_deps_paged_out_hydrates_to_compare_equal_recompute() -> anyhow::Result<()> {
    let counts = DeferredComputeCounts::new();
    let tmp = tempdir()?;
    let (dice, root) = make_dice(DiceStorage::open(
        tmp.path(),
        PagableStorageBackend::Sqlite,
    )?)
    .await;

    let mut updater = dice.updater_with_data(root, user_data_with_deferred_counts(&counts));
    updater.changed_to([(DeferredInput(0), 1)])?;
    let tx = updater.commit().await;
    assert_eq!(*tx.compute(&DeferredNonPagableKey(1)).await?, 10);
    drop(tx);

    dice.wait_for_idle().await;
    dice.page_out().await?;

    let mut updater = dice.updater_with_data(root, user_data_with_deferred_counts(&counts));
    updater.changed_to([(DeferredInput(0), 3)])?;
    let tx = updater.commit().await;
    assert_eq!(*tx.compute(&DeferredNonPagableKey(1)).await?, 10);

    assert_eq!(counts.count(1), 2, "the paged-out parent should recompute");
    assert_eq!(
        counts.count(3),
        1,
        "the observer should reuse the equality-verified parent"
    );
    assert_eq!(page_in_count::<DeferredPagableKey>(&dice), 1);

    Ok(())
}

#[tokio::test]
async fn always_unequal_recompute_skips_old_value_page_in() -> anyhow::Result<()> {
    let counter = ComputeCounter::new();
    let tmp = tempdir()?;
    let (dice, root) = make_dice(DiceStorage::open(
        tmp.path(),
        PagableStorageBackend::Sqlite,
    )?)
    .await;

    let mut updater = dice.updater_with_data(root, user_data_with_counter(&counter));
    updater.changed_to([(DeferredInput(0), 1)])?;
    let tx = updater.commit().await;
    assert_eq!(*tx.compute(&AlwaysUnequalPagableKey).await?, 1);
    drop(tx);

    // Exercise the resident equality path separately from the paged-out path below.
    let mut updater = dice.updater_with_data(root, user_data_with_counter(&counter));
    updater.changed_to([(DeferredInput(0), 2)])?;
    let tx = updater.commit().await;
    assert_eq!(*tx.compute(&AlwaysUnequalPagableKey).await?, 0);
    drop(tx);
    assert_eq!(
        counter.count(),
        2,
        "the key should recompute after invalidation"
    );

    dice.wait_for_idle().await;
    dice.page_out().await?;

    let mut updater = dice.updater_with_data(root, user_data_with_counter(&counter));
    updater.changed_to([(DeferredInput(0), 5)])?;
    let tx = updater.commit().await;
    assert_eq!(*tx.compute(&AlwaysUnequalPagableKey).await?, 1);

    assert_eq!(counter.count(), 3, "the paged-out key should recompute");
    assert_eq!(
        page_in_count::<AlwaysUnequalPagableKey>(&dice),
        0,
        "the old value cannot be reused and should stay paged out"
    );

    Ok(())
}

/// What `PreparedEqualityKey` was asked: `(call, cached, recomputed, on the state thread)`.
static PREPARED_EQUALITY_CALLS: std::sync::Mutex<Vec<(&str, u64, u64, bool)>> =
    std::sync::Mutex::new(Vec::new());

fn record_prepared_equality_call(call: &'static str, cached: u64, recomputed: u64) {
    let on_state_thread = std::thread::current().name() == Some("buck2-dice");
    PREPARED_EQUALITY_CALLS
        .lock()
        .unwrap()
        .push((call, cached, recomputed, on_state_thread));
}

#[derive(Allocative, Clone, Dupe, Debug, Display, PartialEq, Eq, Hash, Pagable)]
#[pagable_typetag(DiceKeyDyn)]
struct PreparedEqualityKey;

#[async_trait]
impl Key for PreparedEqualityKey {
    type Value = u64;

    async fn compute(
        &self,
        ctx: &mut DiceComputations,
        _cancellations: &CancellationContext,
    ) -> Self::Value {
        ctx.compute(&DeferredInput(0))
            .await
            .expect("injected input should compute")
            % 10
    }

    fn equality_behavior() -> EqualityBehavior<Self::Value> {
        EqualityBehavior::PrepareAndCompare {
            prepare: |cached, recomputed| {
                record_prepared_equality_call("prepare", *cached, *recomputed);
            },
            compare: |cached, recomputed| {
                record_prepared_equality_call("compare", *cached, *recomputed);
                cached == recomputed
            },
        }
    }

    fn value_serialize() -> impl ValueSerialize<Value = Self::Value> {
        PagableValueSerialize::<Self::Value>::new()
    }
}

#[tokio::test]
async fn equality_is_prepared_off_the_state_thread_before_the_comparison() -> anyhow::Result<()> {
    let tmp = tempdir()?;
    let (dice, root) = make_dice(DiceStorage::open(
        tmp.path(),
        PagableStorageBackend::Sqlite,
    )?)
    .await;
    let compute_with_input = async |input: u64| -> anyhow::Result<u64> {
        let mut updater = dice.updater_with_data(root, UserComputationData::new());
        updater.changed_to([(DeferredInput(0), input)])?;
        Ok(*updater.commit().await.compute(&PreparedEqualityKey).await?)
    };
    let take_calls = || std::mem::take(&mut *PREPARED_EQUALITY_CALLS.lock().unwrap());

    assert_eq!(compute_with_input(11).await?, 1);
    assert_eq!(
        take_calls(),
        [],
        "a first value has nothing to compare with"
    );

    assert_eq!(compute_with_input(22).await?, 2);
    assert_eq!(
        take_calls(),
        [("prepare", 1, 2, false), ("compare", 1, 2, true)],
        "a cached value in memory"
    );

    dice.wait_for_idle().await;
    dice.page_out().await?;
    assert_eq!(compute_with_input(32).await?, 2);
    assert_eq!(
        take_calls(),
        [("prepare", 2, 2, false), ("compare", 2, 2, true)],
        "a cached value read back from the store"
    );
    assert_eq!(page_in_count::<PreparedEqualityKey>(&dice), 1);

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn page_out_racing_check_deps_keeps_reused_value_hydrated() {
    let _test_lock = PAGE_OUT_RACE_TEST_LOCK.lock().await;
    let tmp = tempdir().expect("temporary directory should be created");
    let (dice, root) = make_dice(
        DiceStorage::open(tmp.path(), PagableStorageBackend::Sqlite)
            .expect("paging storage should open"),
    )
    .await;

    let mut updater = dice.updater(root);
    updater
        .changed_to([(DeferredInput(0), 1)])
        .expect("input should be injected");
    let tx = updater.commit().await;
    assert_eq!(
        *tx.compute(&PageOutRaceRoot)
            .await
            .expect("initial root should compute"),
        1
    );
    drop(tx);
    dice.wait_for_idle().await;

    let serialization_gate = Arc::new(PageOutSerializationGate::new());
    let _installed_gate = InstalledPageOutSerializationGate::install(serialization_gate.clone());
    let page_out = tokio::spawn({
        let dice = dice.clone();
        async move { dice.page_out().await }
    });
    serialization_gate.wait_until_started().await;

    let dependency_gate = DependencyComputeGate::new();
    let mut updater =
        dice.updater_with_data(root, user_data_with_dependency_gate(&dependency_gate));
    updater
        .changed_to([(DeferredInput(0), 3)])
        .expect("input should be updated");
    let tx = updater.commit().await;
    let compute = tokio::spawn(async move {
        let value = tx.compute(&PageOutRaceRoot).await?;
        anyhow::Ok(*value)
    });
    dependency_gate.wait_until_started().await;

    // The root's `CheckDeps` lookup now owns its resident value. Let the stale
    // page-out snapshot replace the graph entry before dependency validation finishes.
    serialization_gate.release();
    page_out
        .await
        .expect("page-out task should finish")
        .expect("page-out should succeed");
    assert_eq!(dice.pagable_status().await.paged_out_count, 1);

    dependency_gate.release();
    let value = match timeout(Duration::from_secs(10), compute)
        .await
        .expect("root computation should finish")
    {
        Ok(Ok(value)) => value,
        Ok(Err(error)) => panic!(
            "PagableNodeValue::expect_hydrated called on a paged-out value: \
             computation failed after the processor panic: {error:#}"
        ),
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        Err(error) => panic!("root computation task should finish: {error}"),
    };
    assert_eq!(value, 1);
}

/// A value whose page-out takes long holds up the batch of keys it is in, and no other: the
/// keys after it are paged out meanwhile.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn slow_page_out_of_one_value_does_not_hold_up_the_keys_after_it() -> anyhow::Result<()> {
    // Twice what page-out has with its workers at a time.
    const OTHER_KEYS: usize = 2 * PAGE_OUT_KEYS_IN_FLIGHT;
    if std::thread::available_parallelism().map_or(1, |n| n.get()) < 2 {
        // Page-out has one worker here, and the value held below keeps it.
        return Ok(());
    }
    // With two workers or more, a batch is at most half of what they have at a time.
    let keys_in_other_batches = OTHER_KEYS - PAGE_OUT_KEYS_IN_FLIGHT / 2;

    let _test_lock = PAGE_OUT_RACE_TEST_LOCK.lock().await;
    let storage = InMemoryPagableStorage::new();
    let (dice, root) = make_dice(DiceStorage::new(storage.handle())).await;

    let mut updater = dice.updater(root);
    updater.changed_to([(DeferredInput(0), 1)])?;
    let tx = updater.commit().await;
    tx.compute(&PageOutRaceRoot).await?;
    for key in 0..OTHER_KEYS as u32 {
        tx.compute(&PagableKey(key)).await?;
    }
    drop(tx);
    dice.wait_for_idle().await;

    let gate = Arc::new(PageOutSerializationGate::new());
    let _installed_gate = InstalledPageOutSerializationGate::install(gate.clone());
    let page_out = tokio::spawn({
        let dice = dice.clone();
        async move { dice.page_out().await }
    });
    gate.wait_until_started().await;

    timeout(Duration::from_secs(60), async {
        while dice.pagable_status().await.paged_out_count < keys_in_other_batches {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the keys of other batches should be paged out while one value is held");

    gate.release();
    page_out.await??;
    assert_eq!(dice.pagable_status().await.paged_out_count, OTHER_KEYS + 1);
    Ok(())
}

/// A worker that fails ends the page-out with its error, but not before the workers still
/// running have finished: one left running would go on writing after the page-out returned.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_page_out_returns_once_every_worker_has_finished() -> anyhow::Result<()> {
    if std::thread::available_parallelism().map_or(1, |n| n.get()) < 2 {
        // Page-out has one worker here, and the value held below keeps it.
        return Ok(());
    }

    let _test_lock = PAGE_OUT_RACE_TEST_LOCK.lock().await;
    let storage = InMemoryPagableStorage::new();
    let (dice, root) = make_dice(DiceStorage::new(storage.handle())).await;

    let mut updater = dice.updater(root);
    updater.changed_to([(DeferredInput(0), 1)])?;
    let tx = updater.commit().await;
    tx.compute(&PageOutRaceRoot).await?;
    tx.compute(&UnserializableKey).await?;
    drop(tx);
    dice.wait_for_idle().await;

    // The keys to page out come in the order of their indexes, which follows their hashes.
    // The value held below goes first, so that a worker has it before the failure stops
    // further batches. The key that fails to serialize goes last, which puts it in another
    // batch: with two workers or more a batch is at most half of the keys.
    let held_key = dice.key_index.index_key(PageOutRaceRoot);
    let failing_key = dice.key_index.index_key(UnserializableKey);
    let mut keys = dice.state_handle.keys_to_page_out().await;
    keys.sort_by_key(|(key, _)| (*key == failing_key, *key != held_key));
    let dice_storage = dice
        .pagable_storage
        .as_ref()
        .expect("the test configures pagable storage")
        .dupe();

    let gate = Arc::new(PageOutSerializationGate::new());
    let _installed_gate = InstalledPageOutSerializationGate::install(gate.clone());
    let failures_before = FAILED_SERIALIZATIONS.load(Ordering::SeqCst);
    let page_out = tokio::spawn({
        let dice = dice.clone();
        async move {
            dice_storage
                .page_out(
                    keys,
                    &dice.key_index,
                    &dice.state_handle,
                    || false,
                    Vec::new(),
                )
                .await
        }
    });
    gate.wait_until_started().await;
    timeout(Duration::from_secs(60), async {
        while FAILED_SERIALIZATIONS.load(Ordering::SeqCst) == failures_before {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("a worker should fail while the value of another is held");

    // Long enough for a page-out that did not wait for the held worker to have returned.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        !page_out.is_finished(),
        "the page-out returned while one of its workers was still running"
    );

    gate.release();
    let error = page_out
        .await?
        .expect_err("the page-out should fail with its worker's error");
    assert!(
        format!("{error:#}").contains(INJECTED_SERIALIZATION_FAILURE),
        "{error:#}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn page_out_does_not_evict_a_recomputed_value() {
    let _test_lock = PAGE_OUT_RACE_TEST_LOCK.lock().await;
    let tmp = tempdir().expect("temporary directory should be created");
    let (dice, root) = make_dice(
        DiceStorage::open(tmp.path(), PagableStorageBackend::Sqlite).expect("storage should open"),
    )
    .await;

    let mut updater = dice.updater(root);
    updater
        .changed_to([(DeferredInput(0), 1)])
        .expect("input should be updated");
    let tx = updater.commit().await;
    assert_eq!(
        *tx.compute(&PageOutRaceRoot)
            .await
            .expect("initial root should compute"),
        1
    );
    drop(tx);
    dice.wait_for_idle().await;

    let serialization_gate = Arc::new(PageOutSerializationGate::new());
    let _installed_gate = InstalledPageOutSerializationGate::install(serialization_gate.clone());
    let page_out = tokio::spawn({
        let dice = dice.clone();
        async move { dice.page_out().await }
    });
    serialization_gate.wait_until_started().await;

    let mut updater = dice.updater(root);
    updater
        .changed_to([(DeferredInput(0), 2)])
        .expect("input should be updated");
    let tx = updater.commit().await;
    assert_eq!(
        *tx.compute(&PageOutRaceRoot)
            .await
            .expect("updated root should compute"),
        0
    );
    drop(tx);

    // The serialized value is now stale. Its eviction must not replace the
    // recomputed value with the old on-disk payload.
    serialization_gate.release();
    page_out
        .await
        .expect("page-out task should finish")
        .expect("page-out should succeed");
    assert_eq!(dice.pagable_status().await.paged_out_count, 0);

    let tx = dice.updater(root).commit().await;
    assert_eq!(
        *tx.compute(&PageOutRaceRoot)
            .await
            .expect("root should remain available"),
        0
    );
}

/// Under `OnMemoryPressure` a page-out writes but evicts nothing; only an eviction on demand
/// drops the values, after which they read back.
#[tokio::test]
async fn page_out_under_memory_pressure_policy_evicts_nothing() -> anyhow::Result<()> {
    let counter = ComputeCounter::new();
    let tmp = tempdir()?;
    let (dice, root) = make_dice_with(
        DiceStorage::open(tmp.path(), PagableStorageBackend::Sqlite)?,
        PageOutPolicy::OncePerKey,
        EvictionPolicy::OnMemoryPressure(EvictionStrategy::Default),
    )
    .await;

    let value = compute_counted(&dice, root, &counter).await?;
    dice.page_out().await?;
    let counts = dice.pagable_node_counts().await;
    assert_eq!(
        (counts.paged_out, counts.backed, counts.candidates),
        (0, 1, 0),
        "a page-out under OnMemoryPressure writes without evicting"
    );
    assert_eq!(compute_counted(&dice, root, &counter).await?, value);
    assert_eq!(counter.count(), 1, "the value stayed resident");

    assert_eq!(dice.evict_backed().await, 1);
    assert_eq!(dice.pagable_node_counts().await.paged_out, 1);
    assert_eq!(compute_counted(&dice, root, &counter).await?, value);
    assert_eq!(counter.count(), 1, "an evicted value is read back");
    Ok(())
}

#[tokio::test]
async fn lru_default_retains_latest_completed_batch() -> anyhow::Result<()> {
    for policy in [
        EvictionPolicy::OnIdle(EvictionStrategy::Lru),
        EvictionPolicy::OnMemoryPressure(EvictionStrategy::Lru),
    ] {
        for active in [true, false] {
            let storage = InMemoryPagableStorage::new();
            let (dice, root) = make_dice_with(
                DiceStorage::new(storage.handle()),
                PageOutPolicy::OncePerValue,
                policy,
            )
            .await;
            for ids in [&[0, 1, 2, 3, 4, 5][..], &[1]] {
                let tx = dice.updater(root).commit().await;
                for &id in ids {
                    tx.compute(&PagableKey(id)).await?;
                }
                drop(tx);
                dice.wait_for_idle().await;
            }
            dice.page_out().await?;
            let tx = dice.updater(root).commit().await;
            tx.compute(&PagableKey(2)).await?;
            let active_tx = if active {
                Some(tx)
            } else {
                drop(tx);
                dice.wait_for_idle().await;
                None
            };

            // Keys 1 and 2 were demanded in batches 2 and 3; the other four remain in batch 1.
            // Reclaim all cold values in one pass, even though they outnumber protected values.
            // While batch 3 is active, batch 2 must also survive; once idle, only batch 3 does.
            assert_eq!(
                dice.reclaim(ReclaimOptions::default(), || false).await,
                if active { 4 } else { 5 }
            );
            assert_eq!(dice.reclaim(ReclaimOptions::default(), || false).await, 0);
            let tx = dice.updater(root).commit().await;
            tx.compute(&PagableKey(2)).await?;
            assert_eq!(page_in_count::<PagableKey>(&dice), 0);
            tx.compute(&PagableKey(1)).await?;
            assert_eq!(
                page_in_count::<PagableKey>(&dice),
                if active { 0 } else { 1 }
            );
            for key in [0, 3, 4, 5] {
                tx.compute(&PagableKey(key)).await?;
            }
            assert_eq!(
                page_in_count::<PagableKey>(&dice),
                if active { 4 } else { 5 }
            );
            drop(active_tx);
        }
    }
    Ok(())
}

#[tokio::test]
async fn lru_eviction_preserves_recent_payload_demands_without_writing() -> anyhow::Result<()> {
    let counter = ComputeCounter::new();
    let storage = InMemoryPagableStorage::new();
    let (dice, root) = make_dice_with(
        DiceStorage::new(storage.handle()),
        PageOutPolicy::OncePerValue,
        EvictionPolicy::OnMemoryPressure(EvictionStrategy::Lru),
    )
    .await;
    let tx = dice
        .updater_with_data(root, user_data_with_counter(&counter))
        .commit()
        .await;
    for key in 0..6 {
        assert_eq!(*tx.compute(&PagableKey(key)).await?, u64::from(key) * 100);
    }
    drop(tx);
    dice.wait_for_idle().await;
    dice.page_out().await?;

    let tx = dice
        .updater_with_data(root, user_data_with_counter(&counter))
        .commit()
        .await;
    tx.compute(&PagableKey(0)).await?;
    drop(tx);
    dice.wait_for_idle().await;
    let before = dice.storage_io_metrics().unwrap();

    // All five cold values are reclaimed; the latest demand batch still protects key 0.
    assert_eq!(dice.evict_backed_on_memory_pressure().await, 5);
    let counts = dice.pagable_node_counts().await;
    assert_eq!((counts.backed, counts.paged_out), (1, 5));
    assert_eq!(
        dice.storage_io_metrics().unwrap().data_keys_out,
        before.data_keys_out
    );
    let tx = dice
        .updater_with_data(root, user_data_with_counter(&counter))
        .commit()
        .await;
    assert_eq!(*tx.compute(&PagableKey(0)).await?, 0);
    assert_eq!(
        page_in_count::<PagableKey>(&dice),
        0,
        "the latest demand batch stayed resident"
    );
    for key in 1..6 {
        assert_eq!(*tx.compute(&PagableKey(key)).await?, u64::from(key) * 100);
    }
    assert_eq!(page_in_count::<PagableKey>(&dice), 5);
    assert_eq!(
        counter.count(),
        6,
        "eviction preserves the computed values on disk"
    );
    Ok(())
}

#[tokio::test]
async fn lru_transaction_batches_share_clones_and_overlapping_demand() -> anyhow::Result<()> {
    let storage = InMemoryPagableStorage::new();
    let (dice, root) = make_dice_with(
        DiceStorage::new(storage.handle()),
        PageOutPolicy::OncePerValue,
        EvictionPolicy::OnMemoryPressure(EvictionStrategy::Lru),
    )
    .await;
    let tx = dice.updater(root).commit().await;
    let version = tx.version();
    for key in 0..4 {
        tx.compute(&PagableKey(key)).await?;
    }
    drop(tx);
    dice.wait_for_idle().await;
    dice.page_out().await?;

    let first = dice.updater(root).commit().await;
    let overlapping = dice.updater(root).commit().await;
    assert_eq!(first.version(), version);
    assert_eq!(overlapping.version(), version);
    let clone = first.dupe();
    tokio::try_join!(
        first.compute(&PagableKey(0)),
        overlapping.compute(&PagableKey(1)),
    )?;
    let keys = [0, 1, 2, 3].map(|id| dice.key_index.index_key(PagableKey(id)));
    let batch = dice.key_index.last_access(keys[0]);
    assert_eq!(dice.key_index.last_access(keys[1]), batch);
    assert!(dice.key_index.last_access(keys[2]) < batch);
    clone.compute(&PagableKey(0)).await?;
    assert_eq!(dice.key_index.last_access(keys[0]), batch);
    drop(first);
    drop(overlapping);

    // Disable completed-batch retention so protection depends on the clone keeping
    // the batch active after the original transaction closes.
    assert_eq!(
        dice.reclaim(
            ReclaimOptions {
                keep_recent_batches: 0,
                ..ReclaimOptions::default()
            },
            || false,
        )
        .await,
        2
    );
    clone.compute(&PagableKey(1)).await?;
    assert_eq!(page_in_count::<PagableKey>(&dice), 0);
    drop(clone);
    dice.wait_for_idle().await;

    let next = dice.updater(root).commit().await;
    assert_eq!(
        next.version(),
        version,
        "usage batches are independent of versions"
    );
    next.compute(&PagableKey(0)).await?;
    assert!(dice.key_index.last_access(keys[0]) > batch);
    drop(next);
    dice.wait_for_idle().await;
    assert_eq!(dice.evict_backed_on_memory_pressure().await, 1);
    let tx = dice.updater(root).commit().await;
    tx.compute(&PagableKey(0)).await?;
    assert_eq!(page_in_count::<PagableKey>(&dice), 0);
    tx.compute(&PagableKey(1)).await?;
    assert_eq!(page_in_count::<PagableKey>(&dice), 1);
    Ok(())
}

#[tokio::test]
async fn lru_idle_and_empty_transactions_do_not_age_payloads() -> anyhow::Result<()> {
    let storage = InMemoryPagableStorage::new();
    let (dice, root) = make_dice_with(
        DiceStorage::new(storage.handle()),
        PageOutPolicy::OncePerValue,
        EvictionPolicy::OnMemoryPressure(EvictionStrategy::Lru),
    )
    .await;
    for id in 0..2 {
        let tx = dice.updater(root).commit().await;
        tx.compute(&PagableKey(id)).await?;
        drop(tx);
        dice.wait_for_idle().await;
    }
    dice.page_out().await?;
    let keys = [0, 1].map(|id| dice.key_index.index_key(PagableKey(id)));
    let before = keys.map(|key| dice.key_index.access_cutoff().age_bucket(key));
    let latest = dice.key_index.last_access(keys[1]);
    assert!(dice.key_index.last_access(keys[0]) < latest);

    // Cross several former timer ticks without new payload demand. Neither elapsed time,
    // metadata-only transactions nor paging maintenance may consume a usage batch.
    tokio::time::sleep(Duration::from_millis(250)).await;
    for _ in 0..20 {
        drop(dice.updater(root).commit().await);
        dice.pagable_node_counts().await;
    }
    dice.wait_for_idle().await;
    dice.page_out().await?;
    assert_eq!(
        keys.map(|key| dice.key_index.access_cutoff().age_bucket(key)),
        before,
    );
    let tx = dice.updater(root).commit().await;
    tx.compute(&PagableKey(0)).await?;
    assert_eq!(dice.key_index.last_access(keys[0]), latest + 1);
    Ok(())
}

#[tokio::test]
async fn lru_rechecks_access_after_snapshot_without_hydration() -> anyhow::Result<()> {
    let storage = InMemoryPagableStorage::new();
    let (dice, root) = make_dice_with(
        DiceStorage::new(storage.handle()),
        PageOutPolicy::OncePerValue,
        EvictionPolicy::OnMemoryPressure(EvictionStrategy::Lru),
    )
    .await;
    let tx = dice.updater(root).commit().await;
    for key in 0..2 {
        tx.compute(&PagableKey(key)).await?;
    }
    drop(tx);
    dice.wait_for_idle().await;
    dice.page_out().await?;

    let base_access_cutoff = dice.key_index.access_cutoff();
    let snapshot = dice.state_handle.backed_snapshot().await;
    let tx = dice.updater(root).commit().await;
    tx.compute(&PagableKey(0)).await?;
    drop(tx);
    dice.wait_for_idle().await;
    assert_eq!(
        dice.state_handle
            .evict_backed_batch(
                snapshot.keys,
                snapshot.cutoff,
                Some(base_access_cutoff),
                drop_permit(&dice).await,
            )
            .await
            .values,
        1,
        "an ordinary resident hit after the snapshot protects its key"
    );
    assert_eq!(page_in_count::<PagableKey>(&dice), 0);
    let tx = dice.updater(root).commit().await;
    tx.compute(&PagableKey(0)).await?;
    assert_eq!(page_in_count::<PagableKey>(&dice), 0);
    tx.compute(&PagableKey(1)).await?;
    assert_eq!(page_in_count::<PagableKey>(&dice), 1);
    Ok(())
}

#[tokio::test]
async fn lru_explicit_eviction_still_reclaims_every_backed_key() -> anyhow::Result<()> {
    let storage = InMemoryPagableStorage::new();
    let (dice, root) = make_dice_with(
        DiceStorage::new(storage.handle()),
        PageOutPolicy::OncePerValue,
        EvictionPolicy::OnMemoryPressure(EvictionStrategy::Lru),
    )
    .await;
    assert_eq!(dice.evict_backed_on_memory_pressure().await, 0);
    let tx = dice.updater(root).commit().await;
    for key in 0..3 {
        tx.compute(&PagableKey(key)).await?;
    }
    drop(tx);
    dice.wait_for_idle().await;
    dice.page_out().await?;
    assert_eq!(dice.pagable_node_counts().await.backed, 3);
    assert_eq!(dice.evict_backed().await, 3);
    assert_eq!(dice.pagable_node_counts().await.paged_out, 3);

    let tx = dice.updater(root).commit().await;
    tx.compute(&PagableKey(0)).await?;
    drop(tx);
    dice.wait_for_idle().await;
    assert_eq!(
        dice.evict_backed_on_memory_pressure().await,
        0,
        "the latest completed batch stays protected even for a singleton"
    );
    assert_eq!(
        dice.reclaim(
            ReclaimOptions {
                keep_recent_batches: 0,
                ..ReclaimOptions::default()
            },
            || false,
        )
        .await,
        1,
        "a singleton makes progress when completed-batch retention is disabled"
    );
    assert_eq!(dice.evict_backed_on_memory_pressure().await, 0);
    Ok(())
}

#[tokio::test]
async fn lru_projection_use_protects_a_previously_obtained_base() -> anyhow::Result<()> {
    let storage = InMemoryPagableStorage::new();
    let (dice, root) = make_dice_with(
        DiceStorage::new(storage.handle()),
        PageOutPolicy::OncePerValue,
        EvictionPolicy::OnMemoryPressure(EvictionStrategy::Lru),
    )
    .await;
    let mut updater = dice.updater(root);
    updater.changed_to([(DeferredInput(0), 7)])?;
    let tx = updater.commit().await;
    tx.compute(&DeferredPagableKey(1)).await?;
    for key in 0..3 {
        tx.compute(&PagableKey(key)).await?;
    }
    drop(tx);
    dice.wait_for_idle().await;
    dice.page_out().await?;

    let tx = dice.updater(root).commit().await;
    let mut ctx = tx.ctx();
    let base = ctx.compute_opaque(&DeferredPagableKey(1)).await?;
    let base_access_cutoff = dice.key_index.access_cutoff();
    let snapshot = dice.state_handle.backed_snapshot().await;
    // The opaque handle predates the sweep. Running a projection from it consumes
    // the base again without another compute_opaque or page-in call.
    assert_eq!(ctx.projection(&base, &TimesTenProjection)?, 10);
    assert_eq!(
        dice.state_handle
            .evict_backed_batch(
                snapshot.keys,
                snapshot.cutoff,
                Some(base_access_cutoff),
                drop_permit(&dice).await,
            )
            .await
            .values,
        3
    );
    drop(ctx);
    drop(tx);
    dice.wait_for_idle().await;

    let tx = dice.updater(root).commit().await;
    assert_eq!(*tx.compute(&DeferredPagableKey(1)).await?, 1);
    assert_eq!(page_in_count::<DeferredPagableKey>(&dice), 0);
    for key in 0..3 {
        tx.compute(&PagableKey(key)).await?;
    }
    assert_eq!(page_in_count::<PagableKey>(&dice), 3);
    Ok(())
}

#[tokio::test]
async fn lru_demand_protects_all_retained_revisions_of_a_key() -> anyhow::Result<()> {
    let storage = InMemoryPagableStorage::new();
    let counts = DeferredComputeCounts::new();
    let (dice, root) = make_dice_with(
        DiceStorage::new(storage.handle()),
        PageOutPolicy::OncePerValue,
        EvictionPolicy::OnMemoryPressure(EvictionStrategy::Lru),
    )
    .await;
    let mut updater = dice.updater_with_data(root, user_data_with_deferred_counts(&counts));
    updater.changed_to([(DeferredInput(0), 4)])?;
    let tx = updater.commit().await;
    assert_eq!(*tx.compute(&DeferredPagableKey(1)).await?, 0);
    let child = dice.fork(tx.version()).await;
    drop(tx);

    let mut updater = dice.updater_with_data(child, user_data_with_deferred_counts(&counts));
    updater.changed_to([(DeferredInput(0), 7)])?;
    let tx = updater.commit().await;
    assert_eq!(*tx.compute(&DeferredPagableKey(1)).await?, 1);
    for key in 0..3 {
        tx.compute(&PagableKey(key)).await?;
    }
    drop(tx);
    dice.wait_for_idle().await;
    dice.page_out().await?;
    assert_eq!(dice.pagable_node_counts().await.backed, 5);

    let tx = dice.updater(child).commit().await;
    tx.compute(&DeferredPagableKey(1)).await?;
    drop(tx);
    dice.wait_for_idle().await;
    // Both retained payloads of the recently demanded key stay resident; the
    // three unrelated cold values are reclaimed.
    assert_eq!(dice.evict_backed_on_memory_pressure().await, 3);
    for (branch, expected) in [(root, 0), (child, 1)] {
        let tx = dice
            .updater_with_data(branch, user_data_with_deferred_counts(&counts))
            .commit()
            .await;
        assert_eq!(*tx.compute(&DeferredPagableKey(1)).await?, expected);
    }
    assert_eq!(page_in_count::<DeferredPagableKey>(&dice), 0);
    assert_eq!(counts.count(1), 2);
    Ok(())
}

#[tokio::test]
async fn lru_metadata_lookups_do_not_refresh_payload_recency() -> anyhow::Result<()> {
    let storage = InMemoryPagableStorage::new();
    let (dice, root) = make_dice_with(
        DiceStorage::new(storage.handle()),
        PageOutPolicy::OncePerValue,
        EvictionPolicy::OnMemoryPressure(EvictionStrategy::Lru),
    )
    .await;
    for ids in [[0, 1], [2, 3]] {
        let tx = dice.updater(root).commit().await;
        for id in ids {
            tx.compute(&PagableKey(id)).await?;
        }
        drop(tx);
        dice.wait_for_idle().await;
    }
    dice.page_out().await?;

    {
        let tx = dice.updater(root).commit().await;
        let (version_state, _guard) = dice.testing_shared_ctx(tx.0.get_version()).await;
        let eval = TransactionData::new(
            version_state,
            DiceArc::new(UserComputationData::new()),
            dice.dupe(),
            dice.global_data.dupe(),
        );
        for id in [0, 1] {
            let key = dice.key_index.index_key(PagableKey(id));
            let before = dice.key_index.last_access(key);
            assert!(
                eval.bring_up_to_date(key, ParentKey::None)
                    .await?
                    .revision()
                    .is_some()
            );
            assert_eq!(dice.key_index.last_access(key), before);
        }
    }
    dice.wait_for_idle().await;
    assert_eq!(dice.evict_backed_on_memory_pressure().await, 2);
    let tx = dice.updater(root).commit().await;
    for key in [2, 3] {
        tx.compute(&PagableKey(key)).await?;
    }
    assert_eq!(page_in_count::<PagableKey>(&dice), 0);
    for key in [0, 1] {
        tx.compute(&PagableKey(key)).await?;
    }
    assert_eq!(page_in_count::<PagableKey>(&dice), 2);
    Ok(())
}

#[tokio::test]
async fn reclaim_respects_batch_budgets_and_cancellation_without_new_writes() -> anyhow::Result<()>
{
    for policy in [
        EvictionPolicy::OnIdle(EvictionStrategy::Lru),
        EvictionPolicy::OnMemoryPressure(EvictionStrategy::Lru),
    ] {
        let storage = InMemoryPagableStorage::new();
        let (dice, root) = make_dice_with(
            DiceStorage::new(storage.handle()),
            PageOutPolicy::OncePerValue,
            policy,
        )
        .await;
        let tx = dice.updater(root).commit().await;
        for key in 0..4 {
            tx.compute(&PagableKey(key)).await?;
        }
        drop(tx);
        dice.wait_for_idle().await;
        dice.page_out().await?;
        let before = dice.storage_io_metrics().unwrap();
        assert_eq!(dice.pagable_node_counts().await.candidates, 0);
        if policy == EvictionPolicy::OnIdle(EvictionStrategy::Lru) {
            assert_eq!(dice.evict_backed_on_memory_pressure().await, 0);
        }
        let options = ReclaimOptions {
            max_candidates: 1,
            ..ReclaimOptions::default()
        };
        assert_eq!(dice.reclaim(options, || false).await, 0);
        let tx = dice.updater(root).commit().await;
        tx.compute(&PagableKey(0)).await?;
        drop(tx);
        dice.wait_for_idle().await;
        assert_eq!(dice.reclaim(options, || true).await, 0);
        static CANCEL_CHECKS: AtomicUsize = AtomicUsize::new(0);
        fn cancel_after_start() -> bool {
            CANCEL_CHECKS.fetch_add(1, Ordering::Relaxed) != 0
        }
        CANCEL_CHECKS.store(0, Ordering::Relaxed);
        assert_eq!(dice.reclaim(options, cancel_after_start).await, 0);
        assert!(CANCEL_CHECKS.load(Ordering::Relaxed) >= 2);

        for options in [
            ReclaimOptions {
                max_duration: Duration::ZERO,
                ..options
            },
            ReclaimOptions {
                max_candidates: 0,
                ..options
            },
        ] {
            assert_eq!(dice.reclaim(options, || false).await, 0, "{options:?}");
        }
        let mut evicted = 0;
        // The rotating window must move past hot keys even when only one candidate is inspected.
        for _ in 0..12 {
            let count = dice.reclaim(options, || false).await;
            assert!(count <= 1);
            evicted += count;
        }
        assert_eq!(evicted, 3);
        assert_eq!(
            dice.storage_io_metrics().unwrap().data_keys_out,
            before.data_keys_out
        );
        let tx = dice.updater(root).commit().await;
        tx.compute(&PagableKey(0)).await?;
        assert_eq!(page_in_count::<PagableKey>(&dice), 0);
        for key in 1..4 {
            tx.compute(&PagableKey(key)).await?;
        }
        assert_eq!(page_in_count::<PagableKey>(&dice), 3);
    }
    Ok(())
}

/// A value read back from its row stays resident, backed by the row, until evicted on demand,
/// which writes nothing; the next lookup reads it back rather than recomputing it.
#[tokio::test]
async fn evict_backed_drops_read_back_values_without_a_write() -> anyhow::Result<()> {
    let counter = ComputeCounter::new();
    let tmp = tempdir()?;
    let (dice, root) = make_dice_under(
        DiceStorage::open(tmp.path(), PagableStorageBackend::Sqlite)?,
        PageOutPolicy::OncePerValue,
    )
    .await;

    let value = compute_counted(&dice, root, &counter).await?;
    dice.page_out().await?;
    assert_eq!(dice.pagable_node_counts().await.paged_out, 1);

    assert_eq!(compute_counted(&dice, root, &counter).await?, value);
    let counts = dice.pagable_node_counts().await;
    assert_eq!(
        (counts.backed, counts.candidates, counts.paged_out),
        (1, 0, 0)
    );

    let written_before = dice.storage_io_metrics().unwrap().data_keys_out;
    assert_eq!(dice.evict_backed().await, 1);
    assert_eq!(
        dice.storage_io_metrics().unwrap().data_keys_out,
        written_before
    );
    assert_eq!(dice.pagable_node_counts().await.paged_out, 1);

    assert_eq!(compute_counted(&dice, root, &counter).await?, value);
    assert_eq!(counter.count(), 1, "an evicted value is read back");
    assert_eq!(dice.evict_backed().await, 1);
    Ok(())
}

/// Eviction metrics count `evict_backed` passes and the values they drop, not what a page-out
/// evicts.
#[tokio::test]
async fn eviction_metrics_count_only_evict_backed() -> anyhow::Result<()> {
    let counter = ComputeCounter::new();
    let tmp = tempdir()?;
    let (dice, root) = make_dice_under(
        DiceStorage::open(tmp.path(), PagableStorageBackend::Sqlite)?,
        PageOutPolicy::OncePerValue,
    )
    .await;

    compute_counted(&dice, root, &counter).await?;
    let baseline = dice
        .eviction_metrics()
        .expect("pagable storage is configured");
    assert_eq!((baseline.evictions, baseline.values_evicted), (0, 0));

    dice.page_out().await?;
    assert_eq!(dice.pagable_node_counts().await.paged_out, 1);
    let after_page_out = dice.eviction_metrics().unwrap().since(baseline);
    assert_eq!(
        (after_page_out.evictions, after_page_out.values_evicted),
        (0, 0),
        "a page-out's evictions are not memory-pressure evictions"
    );

    compute_counted(&dice, root, &counter).await?;
    assert_eq!(dice.evict_backed().await, 1);
    assert_eq!(dice.evict_backed().await, 0, "nothing is left backed");
    let delta = dice.eviction_metrics().unwrap().since(baseline);
    assert_eq!(
        (delta.evictions, delta.values_evicted),
        (2, 1),
        "both passes count, including the one that found nothing to evict"
    );
    Ok(())
}

/// A value evicted again after it was read back counts as evicted both times, and as a
/// first-time eviction once.
#[tokio::test]
async fn eviction_metrics_count_a_key_as_first_evicted_once() -> anyhow::Result<()> {
    let counter = ComputeCounter::new();
    let tmp = tempdir()?;
    let (dice, root) = make_dice_under(
        DiceStorage::open(tmp.path(), PagableStorageBackend::Sqlite)?,
        PageOutPolicy::OncePerValue,
    )
    .await;

    compute_counted(&dice, root, &counter).await?;
    dice.page_out().await?;
    let evicted = || {
        let metrics = dice
            .eviction_metrics()
            .expect("pagable storage is configured");
        (metrics.values_evicted, metrics.values_first_evicted)
    };
    assert_eq!(
        evicted(),
        (0, 0),
        "what a page-out evicts is not a first-time eviction either"
    );

    compute_counted(&dice, root, &counter).await?;
    assert_eq!(dice.evict_backed().await, 1);
    assert_eq!(evicted(), (1, 1));

    compute_counted(&dice, root, &counter).await?;
    assert_eq!(dice.evict_backed().await, 1);
    assert_eq!(evicted(), (2, 1), "the key was evicted before");
    Ok(())
}

/// A recomputed value is written by the next page-out but stays resident; only an eviction on
/// demand drops it, after which it reads back.
#[tokio::test]
async fn page_out_writes_a_recomputed_value_and_keeps_it_resident() -> anyhow::Result<()> {
    let tmp = tempdir()?;
    let (dice, root) = make_dice_under(
        DiceStorage::open(tmp.path(), PagableStorageBackend::Sqlite)?,
        PageOutPolicy::OncePerValue,
    )
    .await;
    let compute_root = |dice: &Arc<Dice>, input: <DeferredInput as Key>::Value| {
        let dice = dice.dupe();
        async move {
            let mut updater = dice.updater(root);
            updater.changed_to([(DeferredInput(0), input)])?;
            let tx = updater.commit().await;
            let value = *tx.compute(&PageOutRaceRoot).await?;
            drop(tx);
            dice.wait_for_idle().await;
            anyhow::Ok(value)
        }
    };

    assert_eq!(compute_root(&dice, 1).await?, 1);
    dice.page_out().await?;
    // The recompute may read the old value back to compare against.
    assert_eq!(compute_root(&dice, 2).await?, 0);
    let counts = dice.pagable_node_counts().await;
    assert_eq!((counts.candidates, counts.backed), (1, 0));
    let page_ins = page_in_count::<PageOutRaceRoot>(&dice);

    let written_before = dice.storage_io_metrics().unwrap().data_keys_out;
    dice.page_out().await?;
    assert!(dice.storage_io_metrics().unwrap().data_keys_out > written_before);
    let counts = dice.pagable_node_counts().await;
    assert_eq!(
        (counts.candidates, counts.backed, counts.paged_out),
        (0, 1, 0)
    );
    assert_eq!(compute_root(&dice, 2).await?, 0);
    assert_eq!(page_in_count::<PageOutRaceRoot>(&dice), page_ins);

    assert_eq!(dice.evict_backed().await, 1);
    assert_eq!(compute_root(&dice, 2).await?, 0);
    assert_eq!(page_in_count::<PageOutRaceRoot>(&dice), page_ins + 1);
    Ok(())
}

/// Keys whose `value_serialize` returns `NoValueSerialize` should silently be skipped
/// by `page_out` — the node stays hydrated, lookups continue to hit the in-memory cache.
#[tokio::test]
async fn page_out_skips_no_value_serialize_keys() -> anyhow::Result<()> {
    let tmp = tempdir()?;
    let storage = DiceStorage::open(tmp.path(), PagableStorageBackend::Sqlite)?;
    let (dice, root) = make_dice(storage).await;

    let tx = dice.updater(root).commit().await;
    let v1: u64 = *tx.compute(&NonPagableKey(5)).await?;
    assert_eq!(v1, 35);
    drop(tx);

    dice.wait_for_idle().await;
    dice.page_out().await?;

    // Lookup should still succeed without panic. If page_out had paged this node out,
    // the worker would try to hydrate via `NoValueSerialize::pagable_deserialize_value`
    // which is `unimplemented!()` — that would panic. So a successful lookup confirms
    // the node was correctly skipped.
    let tx = dice.updater(root).commit().await;
    let v2: u64 = *tx.compute(&NonPagableKey(5)).await?;
    assert_eq!(v2, 35);

    Ok(())
}

/// `Dice::page_out` is a no-op when no `DiceStorage` was configured.
#[tokio::test]
async fn page_out_without_storage_is_noop() -> anyhow::Result<()> {
    let dice = Dice::builder().build(DetectCycles::Disabled);
    let _root = dice.new_root().await;
    dice.page_out().await?;
    Ok(())
}

/// `pagable_status` reports everything resident before `page_out` and the
/// pagable nodes as paged out afterwards. The `NoValueSerialize` node is skipped
/// by `page_out`, so it stays resident — exercising both buckets at once.
#[tokio::test]
async fn pagable_status_reports_resident_then_paged_out() -> anyhow::Result<()> {
    let tmp = tempdir()?;
    let storage = DiceStorage::open(tmp.path(), PagableStorageBackend::Sqlite)?;
    let (dice, root) = make_dice(storage).await;

    let tx = dice.updater(root).commit().await;
    let _: u64 = *tx.compute(&PagableKey(1)).await?;
    let _: u64 = *tx.compute(&PagableKey(2)).await?;
    let _: u64 = *tx.compute(&NonPagableKey(9)).await?;
    drop(tx);
    dice.wait_for_idle().await;

    let status = dice.pagable_status().await;
    assert_eq!(
        status.resident_count, 3,
        "all three computed nodes are resident before page_out"
    );
    assert_eq!(status.paged_out_count, 0);

    dice.page_out().await?;

    let status = dice.pagable_status().await;
    assert_eq!(
        status.paged_out_count, 2,
        "the two pagable nodes are paged out"
    );
    assert_eq!(
        status.resident_count, 1,
        "the NoValueSerialize node is skipped by page_out and stays resident"
    );

    // The per-type breakdown sums back to the same totals.
    let resident: usize = status.by_type.iter().map(|t| t.resident).sum();
    let paged_out: usize = status.by_type.iter().map(|t| t.paged_out).sum();
    assert_eq!(resident, 1);
    assert_eq!(paged_out, 2);

    Ok(())
}

/// When two key types have equal totals, `by_type` falls back to the name
/// tie-break, so its order must be deterministic (the underlying HashMap's is
/// not). Guards against a refactor dropping the tie-break.
#[tokio::test]
async fn pagable_status_by_type_is_deterministically_ordered() -> anyhow::Result<()> {
    let tmp = tempdir()?;
    let storage = DiceStorage::open(tmp.path(), PagableStorageBackend::Sqlite)?;
    let (dice, root) = make_dice(storage).await;

    let tx = dice.updater(root).commit().await;
    // Two key *types*, two resident nodes each — equal totals force the tie-break.
    let _: u64 = *tx.compute(&PagableKey(1)).await?;
    let _: u64 = *tx.compute(&PagableKey(2)).await?;
    let _: u64 = *tx.compute(&NonPagableKey(1)).await?;
    let _: u64 = *tx.compute(&NonPagableKey(2)).await?;
    drop(tx);
    dice.wait_for_idle().await;

    let status = dice.pagable_status().await;
    let names: Vec<&str> = status.by_type.iter().map(|t| t.key_type).collect();
    let mut expected = names.clone();
    expected.sort();
    assert_eq!(
        names, expected,
        "by_type with equal totals must be ordered by key type name"
    );

    Ok(())
}

/// Writes through like the in-memory store, but hands out tickets and reports
/// the frontier the test configured, so a page-out can be cancelled with some
/// of its rows "committed" and the rest not.
struct StagedCommitStorage {
    inner: Arc<dyn PagableStorage>,
    committed_before: u64,
    commits: StagedCommits,
    flushed: AtomicBool,
    discarded: AtomicBool,
    stored: Mutex<Vec<DataKey>>,
}

/// When a [`StagedCommitStorage`] reports its frontier. Until then it reports that nothing
/// has committed.
enum StagedCommits {
    Always,
    /// Once the page-out is cancelled or flushes, so that only the end of the page-out,
    /// never a periodic evictor tick, sees the frontier.
    AtEnd,
    /// Once the store is flushed, in the time a cancelled page-out gives it or at the end
    /// of the page-out: the rows are queued until then.
    ByFlush,
}

/// Rows stored by any `StagedCommitStorage`; a `PageOutCancel` is a plain
/// function, so the cancel condition reads this instead of capturing.
static STAGED_ROWS_STORED: AtomicU64 = AtomicU64::new(0);

/// Set by the cancel conditions below, or directly by a test.
static STAGED_PAGE_OUT_CANCELLED: AtomicBool = AtomicBool::new(false);

fn cancel_once_both_rows_are_stored() -> bool {
    if STAGED_ROWS_STORED.load(Ordering::SeqCst) >= 2 {
        STAGED_PAGE_OUT_CANCELLED.store(true, Ordering::SeqCst);
    }
    staged_page_out_cancelled()
}

/// The rows that page-outs of `dice` wrote for values they did not go on to page out.
fn rows_discarded(dice: &Dice) -> u64 {
    dice.storage_io_metrics()
        .expect("configured storage")
        .data_keys_discarded
}

fn cancel_once_a_row_is_stored() -> bool {
    if STAGED_ROWS_STORED.load(Ordering::SeqCst) >= 1 {
        STAGED_PAGE_OUT_CANCELLED.store(true, Ordering::SeqCst);
    }
    staged_page_out_cancelled()
}

fn staged_page_out_cancelled() -> bool {
    STAGED_PAGE_OUT_CANCELLED.load(Ordering::SeqCst)
}

impl StagedCommitStorage {
    fn new(inner: Arc<dyn PagableStorage>, committed_before: u64) -> Self {
        STAGED_ROWS_STORED.store(0, Ordering::SeqCst);
        STAGED_PAGE_OUT_CANCELLED.store(false, Ordering::SeqCst);
        Self {
            inner,
            committed_before,
            commits: StagedCommits::Always,
            flushed: AtomicBool::new(false),
            discarded: AtomicBool::new(false),
            stored: Mutex::new(Vec::new()),
        }
    }

    fn committed_at_end(inner: Arc<dyn PagableStorage>, committed_before: u64) -> Self {
        Self {
            commits: StagedCommits::AtEnd,
            ..Self::new(inner, committed_before)
        }
    }

    /// Every row commits, and none before a flush.
    fn committed_by_flush(inner: Arc<dyn PagableStorage>) -> Self {
        Self {
            commits: StagedCommits::ByFlush,
            ..Self::new(inner, u64::MAX)
        }
    }
}

#[async_trait]
impl PagableStorage for StagedCommitStorage {
    fn arc_cache(&self) -> &DeserializedArcCache {
        self.inner.arc_cache()
    }

    fn fetch_data_blocking(&self, key: &DataKey) -> anyhow::Result<Arc<PagableData>> {
        self.inner.fetch_data_blocking(key)
    }

    async fn fetch_data(&self, key: &DataKey) -> anyhow::Result<Arc<PagableData>> {
        self.inner.fetch_data(key).await
    }

    fn schedule_for_paging(&self, arc: Box<dyn ArcEraseDyn>) {
        self.inner.schedule_for_paging(arc)
    }

    fn storage_context(&self) -> &StorageContext {
        self.inner.storage_context()
    }

    fn store_data_ticketed(&self, data: PagableData) -> anyhow::Result<(DataKey, WriteTicket)> {
        if let Some(gate) = self.storage_context().get::<OrdinalStoreGate>()
            && gate.issued.fetch_add(1, Ordering::SeqCst) == 2
        {
            gate.block_third_store();
        }
        let (key, _) = self.inner.store_data_ticketed(data)?;
        self.stored.lock().expect("stored keys lock").push(key);
        let seq = STAGED_ROWS_STORED.fetch_add(1, Ordering::SeqCst) + 1;
        Ok((key, WriteTicket::new(0, seq)))
    }

    fn commit_frontier(&self) -> CommitFrontier {
        // As with the store a daemon has, the rows that were dropped read as committed.
        if self.discarded.load(Ordering::SeqCst) {
            return CommitFrontier::everything();
        }
        let flushed = self.flushed.load(Ordering::SeqCst);
        let visible = match self.commits {
            StagedCommits::Always => true,
            StagedCommits::AtEnd => staged_page_out_cancelled() || flushed,
            StagedCommits::ByFlush => flushed,
        };
        CommitFrontier::new(vec![if visible { self.committed_before } else { 0 }])
    }

    fn discard_unwritten(&self) {
        self.discarded.store(true, Ordering::SeqCst);
    }

    fn flush(&self) -> anyhow::Result<()> {
        self.flushed.store(true, Ordering::SeqCst);
        self.inner.flush()
    }

    fn flush_within(&self, _timeout: Duration) {
        self.flushed.store(true, Ordering::SeqCst);
    }

    fn release_memory(&self) {
        if let Some(probe) = self.storage_context().get::<BindingShutdownProbe>()
            && probe.active.load(Ordering::SeqCst) != 0
        {
            probe
                .caches_released_while_binding
                .store(true, Ordering::SeqCst);
        }
        self.inner.release_memory()
    }
}

#[derive(Allocative, Clone, Dupe, Debug, Display, PartialEq, Eq, Hash, Pagable)]
#[pagable_typetag(DiceKeyDyn)]
struct ArcValueKey(u32);

/// A value whose payload is an arc, so page-out writes an arc row the value's
/// row references, and binding that arc is observable on it.
#[derive(Allocative, Clone, Dupe)]
struct ArcValue(PartialPagableArc<Vec<u8>>);

/// The arcs `ArcValueKey` computed, for the test to inspect after page-out.
#[derive(Clone, Dupe, Default)]
struct ArcSink(Arc<Mutex<Vec<PartialPagableArc<Vec<u8>>>>>);

#[async_trait]
impl Key for ArcValueKey {
    type Value = ArcValue;

    async fn compute(
        &self,
        ctx: &mut DiceComputations,
        _cancellations: &CancellationContext,
    ) -> Self::Value {
        let arc = PartialPagableArc::new(vec![self.0 as u8; 32]);
        if let Ok(sink) = ctx.per_transaction_data().data.get::<ArcSink>() {
            sink.0.lock().expect("sink lock").push(arc.dupe());
        }
        ArcValue(arc)
    }

    fn equality_behavior() -> EqualityBehavior<Self::Value> {
        EqualityBehavior::Compare(|x, y| PartialPagableArc::ptr_eq(&x.0, &y.0))
    }

    fn value_serialize() -> impl ValueSerialize<Value = Self::Value> {
        ArcValueSerialize
    }
}

struct ArcValueSerialize;

impl ValueSerialize for ArcValueSerialize {
    type Value = ArcValue;

    fn pagable_serialize_value(
        &self,
        value: &Self::Value,
        serializer: &mut dyn PagableSerializer,
    ) -> Option<pagable::Result<()>> {
        Some(value.0.pagable_serialize(serializer))
    }

    fn pagable_deserialize_value<'de, D: PagableDeserializer<'de> + ?Sized>(
        &self,
        _deserializer: &mut D,
    ) -> pagable::Result<Self::Value> {
        Err(pagable::Error::msg(
            "this test never pages the value back in",
        ))
    }
}

/// The name of the threads that drop evicted values.
const DROP_THREAD_NAME: &str = "dice-drop-evicted";

/// A permit for a request to `dice`'s state thread that evicts values.
async fn drop_permit(dice: &Dice) -> crate::storage::DropPermit {
    dice.pagable_storage
        .as_ref()
        .expect("the test set up storage")
        .drop_permit()
        .await
}

/// A value whose drop is observable: it reports the thread that dropped it.
#[derive(Allocative, Clone, Dupe)]
struct DroppableValue(Arc<DroppablePayload>);

#[derive(Allocative)]
struct DroppablePayload {
    n: u64,
    #[allocative(skip)]
    dropped_on: Arc<Mutex<Vec<Option<String>>>>,
}

impl Drop for DroppablePayload {
    fn drop(&mut self) {
        self.dropped_on
            .lock()
            .expect("drops lock")
            .push(std::thread::current().name().map(str::to_owned));
    }
}

#[derive(Allocative, Clone, Dupe, Debug, Display, PartialEq, Eq, Hash, Pagable)]
#[pagable_typetag(DiceKeyDyn)]
struct DroppableKey(u32);

/// The names of the threads that dropped `DroppableKey`'s values.
#[derive(Clone, Dupe, Default)]
struct DroppedOn(Arc<Mutex<Vec<Option<String>>>>);

#[async_trait]
impl Key for DroppableKey {
    type Value = DroppableValue;

    async fn compute(
        &self,
        ctx: &mut DiceComputations,
        _cancellations: &CancellationContext,
    ) -> Self::Value {
        let dropped_on = ctx
            .per_transaction_data()
            .data
            .get::<DroppedOn>()
            .map(|sink| sink.0.dupe())
            .unwrap_or_default();
        DroppableValue(Arc::new(DroppablePayload {
            n: u64::from(self.0),
            dropped_on,
        }))
    }

    fn equality_behavior() -> EqualityBehavior<Self::Value> {
        EqualityBehavior::Compare(|x, y| x.0.n == y.0.n)
    }

    fn value_serialize() -> impl ValueSerialize<Value = Self::Value> {
        DroppableValueSerialize
    }
}

struct DroppableValueSerialize;

impl ValueSerialize for DroppableValueSerialize {
    type Value = DroppableValue;

    fn pagable_serialize_value(
        &self,
        value: &Self::Value,
        serializer: &mut dyn PagableSerializer,
    ) -> Option<pagable::Result<()>> {
        Some(value.0.n.pagable_serialize(serializer))
    }

    fn pagable_deserialize_value<'de, D: PagableDeserializer<'de> + ?Sized>(
        &self,
        deserializer: &mut D,
    ) -> pagable::Result<Self::Value> {
        Ok(DroppableValue(Arc::new(DroppablePayload {
            n: u64::pagable_deserialize(deserializer)?,
            dropped_on: Arc::default(),
        })))
    }
}

/// Page-out drops every value it evicts before it returns, and not on the state
/// thread: the caller purges the allocator on the strength of the first, and the
/// state thread would otherwise spend the page-out freeing memory.
#[tokio::test]
async fn evicted_values_are_dropped_off_the_state_thread_before_page_out_returns()
-> anyhow::Result<()> {
    let tmp = tempdir()?;
    let storage = DiceStorage::open(tmp.path(), PagableStorageBackend::Sqlite)?;
    let (dice, root) = make_dice(storage).await;
    let dropped_on = DroppedOn::default();
    let mut data = UserComputationData::new();
    data.data.set(dropped_on.dupe());
    let ctx = dice.updater_with_data(root, data).commit().await;
    for i in 0..2500 {
        ctx.compute(&DroppableKey(i)).await?;
    }
    drop(ctx);

    dice.wait_for_idle().await;
    dice.page_out().await?;

    let (dropped, on_state_thread) = {
        let dropped_on = dropped_on.0.lock().expect("drops lock");
        let on_state_thread = dropped_on
            .iter()
            .filter(|thread| thread.as_deref() == Some("buck2-dice"))
            .count();
        (dropped_on.len(), on_state_thread)
    };
    assert_eq!(
        dropped, 2500,
        "every evicted value is dropped by the time page-out returns"
    );
    assert_eq!(
        on_state_thread, 0,
        "{on_state_thread} values were dropped on the state thread"
    );

    let ctx = dice.updater(root).commit().await;
    assert_eq!(ctx.compute(&DroppableKey(7)).await?.0.n, 7);
    Ok(())
}

/// An eviction asked for outside a Tokio runtime hands its values off the state thread like
/// any other.
#[test]
fn an_eviction_outside_a_runtime_drops_its_values_off_the_state_thread() -> anyhow::Result<()> {
    let runtime = tokio::runtime::Runtime::new()?;
    let dropped_on = DroppedOn::default();
    let dice = runtime.block_on(async {
        let (dice, root) = make_dice_with(
            DiceStorage::new(InMemoryPagableStorage::new().handle()),
            PageOutPolicy::OncePerValue,
            EvictionPolicy::OnMemoryPressure(EvictionStrategy::Default),
        )
        .await;
        let mut data = UserComputationData::new();
        data.data.set(dropped_on.dupe());
        let ctx = dice.updater_with_data(root, data).commit().await;
        ctx.compute(&DroppableKey(1)).await?;
        drop(ctx);
        dice.wait_for_idle().await;
        dice.page_out().await?;
        anyhow::Ok(dice)
    })?;

    assert_eq!(futures::executor::block_on(dice.evict_backed()), 1);
    assert_eq!(
        *dropped_on.0.lock().expect("drops lock"),
        [Some(DROP_THREAD_NAME.to_owned())]
    );
    Ok(())
}

/// Under the default policies a page-out drops nothing; it is the eviction under memory
/// pressure, run while a command may be waiting on the state thread, that drops the backed
/// values, and it too hands them off the state thread and returns once they are gone.
#[tokio::test]
async fn backed_values_are_dropped_off_the_state_thread_before_eviction_returns()
-> anyhow::Result<()> {
    let tmp = tempdir()?;
    let storage = DiceStorage::open(tmp.path(), PagableStorageBackend::Sqlite)?;
    let (dice, root) = make_dice_with(
        storage,
        PageOutPolicy::OncePerValue,
        EvictionPolicy::OnMemoryPressure(EvictionStrategy::Default),
    )
    .await;
    let dropped_on = DroppedOn::default();
    let mut data = UserComputationData::new();
    data.data.set(dropped_on.dupe());
    let ctx = dice.updater_with_data(root, data).commit().await;
    for i in 0..2500 {
        ctx.compute(&DroppableKey(i)).await?;
    }
    drop(ctx);

    dice.wait_for_idle().await;
    dice.page_out().await?;
    assert_eq!(
        dropped_on.0.lock().expect("drops lock").len(),
        0,
        "a page-out under `OnMemoryPressure` keeps every value resident"
    );

    assert_eq!(dice.evict_backed().await, 2500);
    let (dropped, on_state_thread) = {
        let dropped_on = dropped_on.0.lock().expect("drops lock");
        let on_state_thread = dropped_on
            .iter()
            .filter(|thread| thread.as_deref() == Some("buck2-dice"))
            .count();
        (dropped_on.len(), on_state_thread)
    };
    assert_eq!(
        dropped, 2500,
        "every backed value is dropped by the time the eviction returns"
    );
    assert_eq!(
        on_state_thread, 0,
        "{on_state_thread} values were dropped on the state thread"
    );

    let ctx = dice.updater(root).commit().await;
    assert_eq!(ctx.compute(&DroppableKey(7)).await?.0.n, 7);
    Ok(())
}

/// A page-out is over only once the state thread has processed everything it was sent, the
/// marks of the values that could not be serialized included: its caller gives memory back
/// to the system on the strength of that.
#[tokio::test]
async fn page_out_waits_for_the_state_thread_to_catch_up() -> anyhow::Result<()> {
    let storage = DiceStorage::new(InMemoryPagableStorage::new().handle());
    let (dice, root) = make_dice(storage.dupe()).await;
    let ctx = dice.updater(root).commit().await;
    ctx.compute(&NonPagableKey(9)).await?;
    drop(ctx);
    dice.wait_for_idle().await;
    let keys = dice.state_handle.keys_to_page_out().await;
    assert_eq!(keys.len(), 1);

    let held = dice.state_handle.hold_actor();
    let page_out = storage.page_out(
        keys,
        &dice.key_index,
        &dice.state_handle,
        || false,
        Vec::new(),
    );
    tokio::pin!(page_out);
    assert!(
        timeout(Duration::from_millis(200), &mut page_out)
            .await
            .is_err(),
        "the page-out returned with the mark of its one value still queued"
    );
    drop(held);
    page_out.await?;
    Ok(())
}

/// An eviction is the state thread's from when it is requested: with the requester gone
/// before the request is processed, the values still leave the graph, are counted, and are
/// dropped off the state thread.
#[tokio::test]
async fn an_eviction_outlives_its_requester() -> anyhow::Result<()> {
    let (dice, root) = make_dice_with(
        DiceStorage::new(InMemoryPagableStorage::new().handle()),
        PageOutPolicy::OncePerValue,
        EvictionPolicy::OnMemoryPressure(EvictionStrategy::Default),
    )
    .await;
    let dropped_on = DroppedOn::default();
    let mut data = UserComputationData::new();
    data.data.set(dropped_on.dupe());
    let ctx = dice.updater_with_data(root, data).commit().await;
    ctx.compute(&DroppableKey(1)).await?;
    drop(ctx);
    dice.wait_for_idle().await;
    dice.page_out().await?;

    let snapshot = dice.state_handle.backed_snapshot().await;
    assert_eq!(snapshot.keys.len(), 1);
    let held = dice.state_handle.hold_actor();
    let requested = dice.state_handle.evict_backed_batch(
        snapshot.keys,
        snapshot.cutoff,
        None,
        drop_permit(&dice).await,
    );
    drop(requested);
    drop(held);
    dice.pagable_storage
        .as_ref()
        .expect("the test set up storage")
        .evicted_values_dropped()
        .await;

    let dropped_on = dropped_on.0.lock().expect("drops lock").clone();
    assert_eq!(dropped_on.len(), 1, "the value is dropped");
    assert_eq!(dropped_on[0].as_deref(), Some(DROP_THREAD_NAME));
    assert_eq!(dice.eviction_metrics().unwrap().values_evicted, 1);
    Ok(())
}

/// A cancelled page-out binds the arcs whose rows had committed, since a value
/// referencing them may already be evicted, and drops only the rest. The
/// value's arc row is stored first (row 1), then the value's own row (row 2);
/// the frontier says how many of them committed.
#[tokio::test]
async fn cancelled_page_out_binds_arcs_of_committed_rows() -> anyhow::Result<()> {
    let _serial = PAGE_OUT_RACE_TEST_LOCK.lock().await;
    for (committed_before, arc_bound) in [(1, false), (2, true)] {
        let backing = InMemoryPagableStorage::new();
        let storage = Arc::new(StagedCommitStorage::new(backing.handle(), committed_before));
        let (dice, root) =
            make_dice(DiceStorage::new(storage.dupe() as Arc<dyn PagableStorage>)).await;
        let sink = ArcSink::default();
        let mut data = UserComputationData::new();
        data.data.set(sink.dupe());
        let ctx = dice.updater_with_data(root, data).commit().await;
        ctx.compute(&ArcValueKey(7)).await?;
        drop(ctx);

        dice.page_out_cancellable(cancel_once_both_rows_are_stored, Vec::new())
            .await?;

        let arc = sink
            .0
            .lock()
            .expect("sink lock")
            .pop()
            .expect("computed once");
        assert!(storage.discarded.load(Ordering::SeqCst));
        assert_eq!(
            ArcErase::data_key(&arc).is_some(),
            arc_bound,
            "with rows before {committed_before} committed"
        );
    }
    Ok(())
}

#[derive(Allocative, Clone, Dupe, Debug, Display, PartialEq, Eq, Hash, Pagable)]
#[pagable_typetag(DiceKeyDyn)]
struct RoundtripArcKey(u32);

#[async_trait]
impl Key for RoundtripArcKey {
    type Value = Arc<Vec<u8>>;

    async fn compute(
        &self,
        ctx: &mut DiceComputations,
        _cancel: &CancellationContext,
    ) -> Self::Value {
        if let Ok(counter) = ctx.per_transaction_data().data.get::<ComputeCounter>() {
            counter.0.fetch_add(1, Ordering::SeqCst);
        }
        Arc::new(vec![self.0 as u8; 32])
    }

    fn equality_behavior() -> EqualityBehavior<Self::Value> {
        EqualityBehavior::Compare(|a, b| a == b)
    }

    fn value_serialize() -> impl ValueSerialize<Value = Self::Value> {
        PagableValueSerialize::new()
    }
}

#[derive(Allocative, Clone, Dupe, Debug, Display, PartialEq, Eq, Hash, Pagable)]
#[pagable_typetag(DiceKeyDyn)]
struct ThreeArcsKey;

#[async_trait]
impl Key for ThreeArcsKey {
    type Value = Arc<Vec<Arc<Vec<u8>>>>;

    async fn compute(
        &self,
        _ctx: &mut DiceComputations,
        _cancel: &CancellationContext,
    ) -> Self::Value {
        Arc::new((0..3).map(|i| Arc::new(vec![i; 32])).collect())
    }

    fn equality_behavior() -> EqualityBehavior<Self::Value> {
        EqualityBehavior::Compare(|a, b| a == b)
    }

    fn value_serialize() -> impl ValueSerialize<Value = Self::Value> {
        PagableValueSerialize::new()
    }
}

/// A page-out says when each of its steps ended, in the order they run. One that is
/// cancelled goes through the same steps and two of its own, and one with nothing to write
/// through none.
#[tokio::test]
async fn page_out_returns_when_its_steps_ended() -> anyhow::Result<()> {
    let backing = InMemoryPagableStorage::new();
    let (dice, root) = make_dice(DiceStorage::new(backing.handle())).await;
    assert_eq!(
        dice.page_out_cancellable(|| false, Vec::new()).await?,
        PageOutTimes::default(),
        "the graph has no value yet"
    );

    let tx = dice.updater(root).commit().await;
    tx.compute(&PagableKey(1)).await?;
    drop(tx);
    dice.wait_for_idle().await;

    // The first is cancelled before it writes the value, which is left for the second.
    let cancelled: [PageOutCancel; 2] = [|| true, || false];
    for cancelled in cancelled {
        let before = Instant::now();
        let times = dice.page_out_cancellable(cancelled, Vec::new()).await?;
        let of_a_cancel = [times.rows_dropped, times.cancel_committed];
        assert_eq!(of_a_cancel.map(|step| step.is_some()), [cancelled(); 2]);
        let steps = [
            times.writing_started,
            times.workers_stopped,
            times.evictor_stopped,
            times.rows_dropped,
            times.cancel_committed,
            times.rows_flushed,
            times.values_committed,
            times.arcs_dropped,
            times.finished,
        ];
        let ran: Vec<Instant> = steps.into_iter().flatten().collect();
        assert_eq!(ran.len(), if cancelled() { 9 } else { 7 }, "{times:?}");
        assert!(before <= ran[0] && ran.is_sorted(), "{times:?}");
    }
    assert_eq!(dice.pagable_node_counts().await.candidates, 0);
    Ok(())
}

/// A cancelled page-out stops at the next row, part of the way through the value it is
/// writing. That value was not found to be unpageable, so the next page-out writes it.
#[tokio::test]
async fn cancelled_page_out_stops_inside_a_value() -> anyhow::Result<()> {
    let _serial = PAGE_OUT_RACE_TEST_LOCK.lock().await;
    let backing = InMemoryPagableStorage::new();
    let storage = Arc::new(StagedCommitStorage::new(backing.handle(), u64::MAX));
    let (dice, root) = make_dice(DiceStorage::new(storage.dupe() as Arc<dyn PagableStorage>)).await;
    let tx = dice.updater(root).commit().await;
    tx.compute(&ThreeArcsKey).await?;
    drop(tx);
    dice.wait_for_idle().await;

    dice.page_out_cancellable(cancel_once_a_row_is_stored, Vec::new())
        .await?;
    assert_eq!(
        storage.stored.lock().expect("stored keys lock").len(),
        1,
        "the value has five rows: three arcs, the arc that holds them, and its own"
    );
    let counts = dice.pagable_node_counts().await;
    assert_eq!((counts.candidates, counts.paged_out), (1, 0));
    assert_eq!(
        rows_discarded(&dice),
        1,
        "the one row was written for a value that was not paged out"
    );

    dice.page_out().await?;
    let counts = dice.pagable_node_counts().await;
    assert_eq!((counts.candidates, counts.paged_out), (0, 1));
    assert_eq!(
        rows_discarded(&dice),
        1,
        "the second page-out paged out the value it wrote"
    );
    Ok(())
}

#[tokio::test]
async fn cancelled_page_out_retains_durable_root_backing() -> anyhow::Result<()> {
    let _serial = PAGE_OUT_RACE_TEST_LOCK.lock().await;
    let backing = InMemoryPagableStorage::new();
    let storage = Arc::new(StagedCommitStorage::committed_at_end(backing.handle(), 3));
    let (dice, root) = make_dice_with(
        DiceStorage::new(storage.clone()),
        PageOutPolicy::OncePerValue,
        EvictionPolicy::OnMemoryPressure(EvictionStrategy::Default),
    )
    .await;
    let counter = ComputeCounter::new();
    let tx = dice
        .updater_with_data(root, user_data_with_counter(&counter))
        .commit()
        .await;
    assert_eq!(**tx.compute(&RoundtripArcKey(7)).await?, vec![7; 32]);
    drop(tx);
    dice.wait_for_idle().await;

    dice.page_out_cancellable(cancel_once_both_rows_are_stored, Vec::new())
        .await?;
    let keys = storage.stored.lock().expect("stored keys lock").clone();
    assert_eq!(keys.len(), 2, "one arc row and one root row were written");
    for key in keys {
        storage.fetch_data(&key).await?;
    }
    let counts = dice.pagable_node_counts().await;
    assert_eq!(
        (counts.backed, counts.candidates, counts.paged_out),
        (1, 0, 0),
        "the durable root must stay resident with backing even after cancellation"
    );
    assert_eq!(rows_discarded(&dice), 0, "both rows back the root");

    let writes = dice
        .storage_io_metrics()
        .expect("configured storage")
        .data_keys_out;
    assert_eq!(dice.evict_backed().await, 1);
    let before = page_in_count::<RoundtripArcKey>(&dice);
    let tx = dice
        .updater_with_data(root, user_data_with_counter(&counter))
        .commit()
        .await;
    assert_eq!(**tx.compute(&RoundtripArcKey(7)).await?, vec![7; 32]);
    drop(tx);
    dice.wait_for_idle().await;
    assert_eq!(page_in_count::<RoundtripArcKey>(&dice), before + 1);
    assert_eq!(
        counter.count(),
        1,
        "both root and nested arc must roundtrip, not recompute"
    );
    assert_eq!(dice.storage_io_metrics().unwrap().data_keys_out, writes);
    Ok(())
}

/// Computes `PagableKey`s, each a row of its own: more of them than a page-out writes before
/// it notices that it is cancelled.
async fn compute_one_row_values(dice: &Arc<Dice>, root: BranchId) -> anyhow::Result<usize> {
    let values = 4 * std::thread::available_parallelism()?.get();
    let tx = dice.updater(root).commit().await;
    for i in 0..values {
        tx.compute(&PagableKey(i as u32)).await?;
    }
    drop(tx);
    dice.wait_for_idle().await;
    Ok(values)
}

/// A cancelled page-out gives the store a moment to commit the rows it has queued, and
/// pages out the values they are the rows of, so that the next page-out does not write them
/// again.
#[tokio::test]
async fn cancelled_page_out_commits_the_rows_it_queued() -> anyhow::Result<()> {
    let _serial = PAGE_OUT_RACE_TEST_LOCK.lock().await;
    let backing = InMemoryPagableStorage::new();
    let storage = Arc::new(StagedCommitStorage::committed_by_flush(backing.handle()));
    let (dice, root) = make_dice_with(
        DiceStorage::new(storage.clone()),
        PageOutPolicy::OncePerValue,
        EvictionPolicy::OnMemoryPressure(EvictionStrategy::Default),
    )
    .await;
    let values = compute_one_row_values(&dice, root).await?;

    dice.page_out_cancellable(cancel_once_both_rows_are_stored, Vec::new())
        .await?;

    assert!(staged_page_out_cancelled());
    let written = storage.stored.lock().expect("stored keys lock").len();
    let counts = dice.pagable_node_counts().await;
    assert_eq!(
        (counts.backed, counts.candidates),
        (written, values - written),
        "the values written are backed"
    );
    assert!(counts.candidates > 0, "the page-out stopped early");
    assert_eq!(rows_discarded(&dice), 0);
    Ok(())
}

/// How many times [`cancelled_after_some_checks`] has been asked.
static CANCEL_CHECKS: AtomicUsize = AtomicUsize::new(0);

/// How many checks [`cancelled_after_some_checks`] answers before the page-out is cancelled.
static CHECKS_BEFORE_CANCEL: AtomicUsize = AtomicUsize::new(usize::MAX);

fn cancelled_after_some_checks() -> bool {
    CANCEL_CHECKS.fetch_add(1, Ordering::SeqCst) >= CHECKS_BEFORE_CANCEL.load(Ordering::SeqCst)
}

/// The same with the store a daemon has, which commits a row when a buffer fills or at a
/// flush: a page-out that is cancelled when it has written little has every row queued.
#[tokio::test]
async fn cancelled_page_out_commits_what_the_sqlite_store_has_queued() -> anyhow::Result<()> {
    let _serial = PAGE_OUT_RACE_TEST_LOCK.lock().await;
    let tmp = tempdir()?;
    let (dice, root) = make_dice_with(
        DiceStorage::open(tmp.path(), PagableStorageBackend::Sqlite)?,
        PageOutPolicy::OncePerValue,
        EvictionPolicy::OnMemoryPressure(EvictionStrategy::Default),
    )
    .await;
    let values = compute_one_row_values(&dice, root).await?;

    // A value takes a few checks, so this is part of the way through them.
    CANCEL_CHECKS.store(0, Ordering::SeqCst);
    CHECKS_BEFORE_CANCEL.store(values, Ordering::SeqCst);
    dice.page_out_cancellable(cancelled_after_some_checks, Vec::new())
        .await?;

    let counts = dice.pagable_node_counts().await;
    assert!(counts.candidates > 0, "the page-out stopped early");
    assert!(
        counts.backed > 0,
        "the rows that the store committed in time back their values"
    );
    assert_eq!(counts.backed + counts.candidates, values);
    Ok(())
}

/// Computes values that all hold one arc, which takes [`KEPT_ARC_ROWS`] rows to write: more
/// values than a page-out writes before it notices that it is cancelled.
async fn compute_values_sharing_a_large_arc(
    dice: &Arc<Dice>,
    root: BranchId,
) -> anyhow::Result<u32> {
    let values = 4 * std::thread::available_parallelism()?.get() as u32;
    let arcs = (1..KEPT_ARC_ROWS).map(|i| Arc::new(i.to_le_bytes().to_vec()));
    let mut data = UserComputationData::new();
    data.data.set(ArcOfArcsSeed(Arc::new(arcs.collect())));
    let tx = dice.updater_with_data(root, data).commit().await;
    for i in 0..values {
        tx.compute(&ArcOfArcsKey(i)).await?;
    }
    drop(tx);
    dice.wait_for_idle().await;
    Ok(values)
}

/// The rows of the arc come before the row of any value that holds it.
fn cancel_once_the_large_arc_and_a_value_are_stored() -> bool {
    if STAGED_ROWS_STORED.load(Ordering::SeqCst) > u64::from(KEPT_ARC_ROWS) {
        STAGED_PAGE_OUT_CANCELLED.store(true, Ordering::SeqCst);
    }
    staged_page_out_cancelled()
}

/// The page-out after a cancelled one does not write again an arc that took the cancelled
/// one many rows to write: here the arc that every value holds, of which the cancelled
/// page-out wrote a few.
#[tokio::test]
async fn page_out_after_a_cancelled_one_writes_no_large_arc_again() -> anyhow::Result<()> {
    let _serial = PAGE_OUT_RACE_TEST_LOCK.lock().await;
    let backing = InMemoryPagableStorage::new();
    let storage = Arc::new(StagedCommitStorage::new(backing.handle(), u64::MAX));
    let (dice, root) = make_dice_with(
        DiceStorage::new(storage.clone()),
        PageOutPolicy::OncePerValue,
        EvictionPolicy::OnMemoryPressure(EvictionStrategy::Default),
    )
    .await;
    let values = compute_values_sharing_a_large_arc(&dice, root).await?;

    dice.page_out_cancellable(cancel_once_the_large_arc_and_a_value_are_stored, Vec::new())
        .await?;
    assert!(dice.pagable_node_counts().await.candidates > 0);

    dice.page_out().await?;
    assert_eq!(dice.pagable_node_counts().await.candidates, 0);
    assert_eq!(
        storage.stored.lock().expect("stored keys lock").len(),
        (values + KEPT_ARC_ROWS) as usize,
        "a row for each value, and the rows of the arc once"
    );
    Ok(())
}

/// An arc whose row had not committed when a cancelled page-out dropped the rows it had
/// queued is not kept, although the frontier covers the dropped rows from then on: the next
/// page-out writes the arc again.
#[tokio::test]
async fn page_out_after_a_cancelled_one_writes_a_dropped_arc_again() -> anyhow::Result<()> {
    let _serial = PAGE_OUT_RACE_TEST_LOCK.lock().await;
    let backing = InMemoryPagableStorage::new();
    // No row has committed when the page-out is cancelled.
    let storage = Arc::new(StagedCommitStorage::new(backing.handle(), 1));
    let (dice, root) = make_dice_with(
        DiceStorage::new(storage.clone()),
        PageOutPolicy::OncePerValue,
        EvictionPolicy::OnMemoryPressure(EvictionStrategy::Default),
    )
    .await;
    compute_values_sharing_a_large_arc(&dice, root).await?;

    dice.page_out_cancellable(cancel_once_the_large_arc_and_a_value_are_stored, Vec::new())
        .await?;
    dice.page_out().await?;

    let stored = storage.stored.lock().expect("stored keys lock");
    // A page-out stores the rows of the arcs it holds, then the arc's own, and then the
    // rows of the values, which refer to it.
    let arc = stored[KEPT_ARC_ROWS as usize - 1];
    assert_eq!(stored.iter().filter(|key| **key == arc).count(), 2);
    Ok(())
}

/// What a cancelled page-out keeps for the next is given up when memory is short, and the
/// next page-out writes the arc again.
#[tokio::test]
async fn memory_pressure_drops_the_arcs_of_a_cancelled_page_out() -> anyhow::Result<()> {
    let _serial = PAGE_OUT_RACE_TEST_LOCK.lock().await;
    let backing = InMemoryPagableStorage::new();
    let storage = Arc::new(StagedCommitStorage::new(backing.handle(), u64::MAX));
    let (dice, root) = make_dice_with(
        DiceStorage::new(storage.clone()),
        PageOutPolicy::OncePerValue,
        EvictionPolicy::OnMemoryPressure(EvictionStrategy::Default),
    )
    .await;
    let values = compute_values_sharing_a_large_arc(&dice, root).await?;

    dice.page_out_cancellable(cancel_once_the_large_arc_and_a_value_are_stored, Vec::new())
        .await?;
    dice.evict_backed_on_memory_pressure().await;

    dice.page_out().await?;
    assert_eq!(
        storage.stored.lock().expect("stored keys lock").len(),
        (values + 2 * KEPT_ARC_ROWS) as usize,
        "a row for each value, and the rows of the arc twice"
    );
    Ok(())
}

#[tokio::test]
async fn cancelled_page_out_does_not_back_unwritten_root() -> anyhow::Result<()> {
    let _serial = PAGE_OUT_RACE_TEST_LOCK.lock().await;
    let backing = InMemoryPagableStorage::new();
    let storage = Arc::new(StagedCommitStorage::committed_at_end(backing.handle(), 2));
    let (dice, root) = make_dice_with(
        DiceStorage::new(storage.clone()),
        PageOutPolicy::OncePerValue,
        EvictionPolicy::OnMemoryPressure(EvictionStrategy::Default),
    )
    .await;
    let tx = dice.updater(root).commit().await;
    assert_eq!(**tx.compute(&RoundtripArcKey(7)).await?, vec![7; 32]);
    drop(tx);
    dice.wait_for_idle().await;
    dice.page_out_cancellable(cancel_once_both_rows_are_stored, Vec::new())
        .await?;
    let counts = dice.pagable_node_counts().await;
    assert_eq!(
        (counts.backed, counts.candidates, counts.paged_out),
        (0, 1, 0),
        "frontier 2 covers the arc but not root ticket 2"
    );
    assert_eq!(
        rows_discarded(&dice),
        2,
        "the root was not paged out, so neither its row nor its arc's is of use"
    );
    assert_eq!(dice.evict_backed().await, 0);
    Ok(())
}

struct BindingShutdownProbe {
    started: Notify,
    block_once: AtomicBool,
    active: AtomicUsize,
    released: Mutex<bool>,
    released_cv: Condvar,
    caches_released_while_binding: AtomicBool,
}

impl StorageState for BindingShutdownProbe {}

impl BindingShutdownProbe {
    fn new() -> Self {
        Self {
            started: Notify::new(),
            block_once: AtomicBool::new(false),
            active: AtomicUsize::new(0),
            released: Mutex::new(false),
            released_cv: Condvar::new(),
            caches_released_while_binding: AtomicBool::new(false),
        }
    }

    fn release(&self) {
        *self.released.lock().expect("binding release lock") = true;
        self.released_cv.notify_all();
    }
}

fn block_first_binding(context: &StorageContext, _arc: &dyn ArcEraseDyn, _key: DataKey) {
    let probe = context
        .get::<BindingShutdownProbe>()
        .expect("installed binding probe");
    if probe.block_once.swap(true, Ordering::SeqCst) {
        return;
    }
    probe.active.fetch_add(1, Ordering::SeqCst);
    probe.started.notify_one();
    let mut released = probe.released.lock().expect("binding release lock");
    while !*released {
        released = probe
            .released_cv
            .wait(released)
            .expect("binding release wait");
    }
    probe.active.fetch_sub(1, Ordering::SeqCst);
}

struct ReleaseBindingOnDrop(Arc<BindingShutdownProbe>);

impl Drop for ReleaseBindingOnDrop {
    fn drop(&mut self) {
        self.0.release();
    }
}

/// Blocks the third store to start until released. A worker issues its stores
/// one at a time, so by then at least one arc row has been written.
struct OrdinalStoreGate {
    issued: AtomicUsize,
    started: Notify,
    released: Mutex<bool>,
    released_cv: Condvar,
}

impl StorageState for OrdinalStoreGate {}

impl OrdinalStoreGate {
    fn new() -> Self {
        Self {
            issued: AtomicUsize::new(0),
            started: Notify::new(),
            released: Mutex::new(false),
            released_cv: Condvar::new(),
        }
    }

    fn block_third_store(&self) {
        self.started.notify_one();
        let mut released = self.released.lock().expect("store release lock");
        while !*released {
            released = self.released_cv.wait(released).expect("store release wait");
        }
    }

    fn release(&self) {
        *self.released.lock().expect("store release lock") = true;
        self.released_cv.notify_all();
    }
}

struct ReleaseStoreOnDrop(Arc<OrdinalStoreGate>);

impl Drop for ReleaseStoreOnDrop {
    fn drop(&mut self) {
        self.0.release();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelled_page_out_waits_for_blocking_bind_workers() -> anyhow::Result<()> {
    let _serial = PAGE_OUT_RACE_TEST_LOCK.lock().await;
    let backing = InMemoryPagableStorage::new();
    let storage = Arc::new(StagedCommitStorage::new(backing.handle(), u64::MAX));
    let context = storage.storage_context();
    let probe = context.get_or_init(BindingShutdownProbe::new);
    let store_gate = context.get_or_init(OrdinalStoreGate::new);
    context.observe_arc_data_keys(block_first_binding);
    let _release_binding = ReleaseBindingOnDrop(probe.clone());
    let _release_store = ReleaseStoreOnDrop(store_gate.clone());
    let (dice, root) = make_dice_with(
        DiceStorage::new(storage.clone()),
        PageOutPolicy::OncePerValue,
        EvictionPolicy::OnMemoryPressure(EvictionStrategy::Default),
    )
    .await;
    // Values whose arcs keep their keys: no other arc is bound.
    let tx = dice.updater(root).commit().await;
    tx.compute(&ArcValueKey(1)).await?;
    tx.compute(&ArcValueKey(2)).await?;
    drop(tx);
    dice.wait_for_idle().await;
    let mut task = tokio::spawn({
        let dice = dice.clone();
        async move {
            dice.page_out_cancellable(staged_page_out_cancelled, Vec::new())
                .await
        }
    });
    timeout(Duration::from_secs(10), store_gate.started.notified())
        .await
        .expect("the third store must block");
    timeout(Duration::from_secs(10), probe.started.notified())
        .await
        .expect("the periodic worker must start a real blocking bind job");
    assert_eq!(probe.active.load(Ordering::SeqCst), 1);
    STAGED_PAGE_OUT_CANCELLED.store(true, Ordering::SeqCst);
    store_gate.release();

    // The binder cannot complete until this test releases its explicit gate.
    let early = timeout(Duration::from_secs(1), &mut task).await;
    probe.release();
    let completed_early = match early {
        Ok(result) => {
            result??;
            true
        }
        Err(_) => {
            timeout(Duration::from_secs(10), task).await???;
            false
        }
    };
    assert!(
        !probe.caches_released_while_binding.load(Ordering::SeqCst),
        "backend caches must not be released while detached binding still runs"
    );
    assert!(
        !completed_early,
        "page-out must await blocking bind jobs after cancellation"
    );
    assert_eq!(probe.active.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelled_page_out_does_not_back_stale_root() -> anyhow::Result<()> {
    let _serial = PAGE_OUT_RACE_TEST_LOCK.lock().await;
    let backing = InMemoryPagableStorage::new();
    let storage = Arc::new(StagedCommitStorage::committed_at_end(
        backing.handle(),
        u64::MAX,
    ));
    let (dice, root) = make_dice_with(
        DiceStorage::new(storage),
        PageOutPolicy::OncePerValue,
        EvictionPolicy::OnMemoryPressure(EvictionStrategy::Default),
    )
    .await;
    let mut updater = dice.updater(root);
    updater.changed_to([(DeferredInput(0), 1)])?;
    let tx = updater.commit().await;
    assert_eq!(*tx.compute(&PageOutRaceRoot).await?, 1);
    drop(tx);
    dice.wait_for_idle().await;
    let gate = Arc::new(PageOutSerializationGate::new());
    let _installed = InstalledPageOutSerializationGate::install(gate.clone());
    let task = tokio::spawn({
        let dice = dice.clone();
        async move {
            dice.page_out_cancellable(staged_page_out_cancelled, Vec::new())
                .await
        }
    });
    gate.wait_until_started().await;
    let mut updater = dice.updater(root);
    updater.changed_to([(DeferredInput(0), 2)])?;
    let tx = updater.commit().await;
    assert_eq!(*tx.compute(&PageOutRaceRoot).await?, 0);
    drop(tx);
    STAGED_PAGE_OUT_CANCELLED.store(true, Ordering::SeqCst);
    gate.release();
    timeout(Duration::from_secs(10), task).await???;
    let counts = dice.pagable_node_counts().await;
    assert_eq!(
        (counts.backed, counts.paged_out),
        (0, 0),
        "durable serialization of the old allocation must not back its replacement"
    );
    let root_key = dice.key_index.index_key(PageOutRaceRoot);
    assert!(
        dice.state_handle
            .keys_to_page_out()
            .await
            .iter()
            .any(|(key, _)| *key == root_key),
        "the replacement root must remain a page-out candidate"
    );
    let tx = dice.updater(root).commit().await;
    assert_eq!(*tx.compute(&PageOutRaceRoot).await?, 0);
    Ok(())
}

/// Evicts what `snapshot` names in batches of 1000 keys, as `Dice::evict_backed` does, so a
/// test can act between them. Returns how many values each batch evicted.
async fn evict_snapshot_batches(
    dice: &Dice,
    snapshot: &crate::core::graph::BackedSnapshot,
    batches: std::ops::Range<usize>,
) -> u64 {
    let mut evicted = 0;
    for keys in snapshot
        .keys
        .chunks(1000)
        .skip(batches.start)
        .take(batches.len())
    {
        evicted += dice
            .state_handle
            .evict_backed_batch(
                keys.to_vec(),
                snapshot.cutoff,
                None,
                drop_permit(dice).await,
            )
            .await
            .values;
    }
    evicted
}

struct SweepFixture {
    dice: Arc<Dice>,
    root: BranchId,
    counter: ComputeCounter,
    ordered: Vec<PagableKey>,
    _directory: TempDir,
}

impl SweepFixture {
    async fn new(count: u32) -> anyhow::Result<Self> {
        let directory = tempdir()?;
        let (dice, root) = make_dice_with(
            DiceStorage::open(directory.path(), PagableStorageBackend::Sqlite)?,
            PageOutPolicy::OncePerValue,
            EvictionPolicy::OnMemoryPressure(EvictionStrategy::Default),
        )
        .await;
        let counter = ComputeCounter::new();
        let tx = dice
            .updater_with_data(root, user_data_with_counter(&counter))
            .commit()
            .await;
        let mut ordered: Vec<_> = (0..count).map(PagableKey).collect();
        for key in &ordered {
            assert_eq!(*tx.compute(key).await?, u64::from(key.0) * 100);
        }
        drop(tx);
        dice.wait_for_idle().await;
        dice.page_out().await?;
        ordered.sort_by_key(|key| dice.key_index.index_key(key.dupe()).index);
        assert_eq!(dice.pagable_node_counts().await.backed, count as usize);
        Ok(Self {
            dice,
            root,
            counter,
            ordered,
            _directory: directory,
        })
    }

    async fn fresh_transaction(&self, epoch: u64) -> anyhow::Result<crate::DiceTransaction> {
        let mut updater = self
            .dice
            .updater_with_data(self.root, user_data_with_counter(&self.counter));
        updater.changed_to([(DeferredInput(0), epoch)])?;
        Ok(updater.commit().await)
    }
}

#[tokio::test]
async fn eviction_sweep_leaves_values_backed_after_it_starts() -> anyhow::Result<()> {
    let fixture = SweepFixture::new(2000).await?;
    let snapshot = fixture.dice.state_handle.backed_snapshot().await;
    assert_eq!(
        evict_snapshot_batches(&fixture.dice, &snapshot, 0..1).await,
        1000
    );

    let tx = fixture.fresh_transaction(1).await?;
    let before = page_in_count::<PagableKey>(&fixture.dice);
    for key in &fixture.ordered[..1000] {
        tx.compute(key).await?;
    }
    assert_eq!(page_in_count::<PagableKey>(&fixture.dice), before + 1000);
    assert_eq!(*tx.compute(&PagableKey(2000)).await?, 200000);
    drop(tx);
    fixture.dice.wait_for_idle().await;
    fixture.dice.page_out().await?;
    assert_eq!(
        evict_snapshot_batches(&fixture.dice, &snapshot, 0..2).await,
        1000,
        "readbacks and newly written values survive; the rest of the snapshot is evicted"
    );

    let tx = fixture.fresh_transaction(2).await?;
    let before = page_in_count::<PagableKey>(&fixture.dice);
    tx.compute(&fixture.ordered[0]).await?;
    tx.compute(&PagableKey(2000)).await?;
    assert_eq!(page_in_count::<PagableKey>(&fixture.dice), before);
    tx.compute(&fixture.ordered[1000]).await?;
    assert_eq!(page_in_count::<PagableKey>(&fixture.dice), before + 1);
    drop(tx);
    fixture.dice.wait_for_idle().await;
    assert_eq!(fixture.counter.count(), 2001);
    assert_eq!(
        fixture.dice.evict_backed().await,
        1002,
        "a later eviction includes everything backed since"
    );
    Ok(())
}

#[derive(Allocative, Clone, Dupe, Debug, Display, PartialEq, Eq, Hash, Pagable)]
#[pagable_typetag(DiceKeyDyn)]
struct VersionedSweepKey(u32);

#[async_trait]
impl Key for VersionedSweepKey {
    type Value = u64;

    async fn compute(&self, ctx: &mut DiceComputations, _cancel: &CancellationContext) -> u64 {
        if let Ok(counter) = ctx.per_transaction_data().data.get::<ComputeCounter>() {
            counter.0.fetch_add(1, Ordering::SeqCst);
        }
        u64::from(self.0) * 100
            + *ctx
                .compute(&DeferredInput(0))
                .await
                .expect("input was asserted")
    }

    fn equality_behavior() -> EqualityBehavior<u64> {
        EqualityBehavior::Compare(|a, b| a == b)
    }

    fn value_serialize() -> impl ValueSerialize<Value = u64> {
        PagableValueSerialize::new()
    }
}

#[tokio::test]
async fn eviction_sweep_cutoff_excludes_later_revision_on_original_key() -> anyhow::Result<()> {
    let directory = tempdir()?;
    let (dice, root) = make_dice_with(
        DiceStorage::open(directory.path(), PagableStorageBackend::Sqlite)?,
        PageOutPolicy::OncePerValue,
        EvictionPolicy::OnMemoryPressure(EvictionStrategy::Default),
    )
    .await;
    let counter = ComputeCounter::new();
    let mut updater = dice.updater_with_data(root, user_data_with_counter(&counter));
    updater.changed_to([(DeferredInput(0), 1)])?;
    let tx = updater.commit().await;
    let mut ordered: Vec<_> = (0..2000).map(VersionedSweepKey).collect();
    for key in &ordered {
        assert_eq!(*tx.compute(key).await?, u64::from(key.0) * 100 + 1);
    }
    drop(tx);
    dice.wait_for_idle().await;
    dice.page_out().await?;
    assert_eq!(dice.pagable_node_counts().await.backed, 2000);
    ordered.sort_by_key(|key| dice.key_index.index_key(key.dupe()).index);
    let snapshot = dice.state_handle.backed_snapshot().await;
    assert_eq!(evict_snapshot_batches(&dice, &snapshot, 0..1).await, 1000);
    let key = ordered[1000].dupe();
    let expected = u64::from(key.0) * 100 + 2;
    let mut updater = dice.updater_with_data(root, user_data_with_counter(&counter));
    updater.changed_to([(DeferredInput(0), 2)])?;
    let tx = updater.commit().await;
    assert_eq!(*tx.compute(&key).await?, expected);
    drop(tx);
    dice.wait_for_idle().await;
    dice.page_out().await?;
    let total = 1000 + evict_snapshot_batches(&dice, &snapshot, 1..2).await;
    assert!(
        (1999..=2000).contains(&total),
        "the old revision may have been released, never evict the new one"
    );

    let mut updater = dice.updater_with_data(root, user_data_with_counter(&counter));
    updater.changed_to([(DeferredInput(1), 1)])?;
    let tx = updater.commit().await;
    let before = page_in_count::<VersionedSweepKey>(&dice);
    assert_eq!(*tx.compute(&key).await?, expected);
    assert_eq!(
        page_in_count::<VersionedSweepKey>(&dice),
        before,
        "the later revision was backed after the snapshot"
    );
    drop(tx);
    dice.wait_for_idle().await;
    assert_eq!(
        dice.evict_backed().await,
        1,
        "the later revision is eligible in the next eviction"
    );
    let mut updater = dice.updater_with_data(root, user_data_with_counter(&counter));
    updater.changed_to([(DeferredInput(1), 2)])?;
    let tx = updater.commit().await;
    assert_eq!(*tx.compute(&key).await?, expected);
    assert_eq!(page_in_count::<VersionedSweepKey>(&dice), before + 1);
    assert_eq!(
        counter.count(),
        2001,
        "subsequent demands must hydrate or reuse, not recompute again"
    );
    Ok(())
}

/// A value that is not the graph's, for a page-out to write: the bytes, and where the key of
/// their row goes once it has committed.
struct BytesRoot {
    bytes: Arc<Vec<u8>>,
    key: Arc<Mutex<Option<DataKey>>>,
}

impl PageOutRoot for BytesRoot {
    fn serialize(&self, serializer: &mut dyn PagableSerializer) -> pagable::Result<()> {
        self.bytes.pagable_serialize(serializer)
    }

    fn committed(self: Box<Self>, key: DataKey) {
        *self.key.lock().expect("key lock") = Some(key);
    }
}

fn bytes_root(bytes: &[u8]) -> (Box<dyn PageOutRoot>, Arc<Mutex<Option<DataKey>>>) {
    let key = Arc::new(Mutex::new(None));
    let root = BytesRoot {
        bytes: Arc::new(bytes.to_vec()),
        key: key.dupe(),
    };
    (Box::new(root), key)
}

#[tokio::test]
async fn page_out_writes_its_roots_and_tells_them_their_keys() -> anyhow::Result<()> {
    let counter = ComputeCounter::new();
    let tmp = tempdir()?;
    let storage = DiceStorage::open(tmp.path(), PagableStorageBackend::Sqlite)?;
    let (dice, root) = make_dice(storage).await;
    let handle = dice.pagable_storage_handle().expect("storage is set");

    // With nothing of the graph to write.
    let (alone, alone_key) = bytes_root(b"alone");
    dice.page_out_cancellable(|| false, vec![alone]).await?;
    let key = alone_key
        .lock()
        .expect("key lock")
        .expect("the row committed");
    let read: Arc<Vec<u8>> = handle.deserialize_pagable_data(&key).await?;
    assert_eq!(*read, b"alone");

    // And with a value of the graph, which is paged out as it would be without the root.
    let tx = dice
        .updater_with_data(root, user_data_with_counter(&counter))
        .commit()
        .await;
    assert_eq!(*tx.compute(&PagableKey(7)).await?, 700);
    drop(tx);
    dice.wait_for_idle().await;
    let (with_graph, with_graph_key) = bytes_root(b"with the graph");
    dice.page_out_cancellable(|| false, vec![with_graph])
        .await?;
    let key = with_graph_key
        .lock()
        .expect("key lock")
        .expect("the row committed");
    let read: Arc<Vec<u8>> = handle.deserialize_pagable_data(&key).await?;
    assert_eq!(*read, b"with the graph");
    let tx = dice
        .updater_with_data(root, user_data_with_counter(&counter))
        .commit()
        .await;
    assert_eq!(*tx.compute(&PagableKey(7)).await?, 700);
    assert_eq!(counter.count(), 1, "read back, not recomputed");
    Ok(())
}

#[tokio::test]
async fn cancelled_page_out_drops_its_roots_untold() -> anyhow::Result<()> {
    let tmp = tempdir()?;
    let storage = DiceStorage::open(tmp.path(), PagableStorageBackend::Sqlite)?;
    let (dice, _root) = make_dice(storage).await;

    let (root, key) = bytes_root(b"never written");
    dice.page_out_cancellable(|| true, vec![root]).await?;
    assert_eq!(*key.lock().expect("key lock"), None);
    Ok(())
}
