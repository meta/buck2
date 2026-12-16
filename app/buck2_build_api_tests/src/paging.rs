/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! What the tests of how a DICE value is paged out and read back share.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::time::Duration;
use std::time::Instant;

use allocative::Allocative;
use async_trait::async_trait;
use buck2_build_api::artifact_groups::ProjectionFingerprintsEnabled;
use derive_more::Display;
use dice::ActivationData;
use dice::ActivationTracker;
use dice::DetectCycles;
use dice::Dice;
use dice::DiceComputations;
use dice::DynKey;
use dice::EqualityBehavior;
use dice::EvictionPolicy;
use dice::EvictionStrategy;
use dice::Key;
use dice::NoValueSerialize;
use dice::PageInPhase;
use dice::PageOutPolicy;
use dice::UserComputationData;
use dice::ValueSerialize;
use dice_futures::cancellation::CancellationContext;
use dupe::Dupe;
use pagable::Pagable;
use pagable::pagable_typetag;
use pagable::storage::in_memory::InMemoryPagableStorage;
use starlark::pagable::DeferredFieldReadsEnabled;

/// Counts the computes of the key under test and of the key observing it, and records the
/// phase of every page-in. A test's other keys are never paged out.
#[derive(Default, Allocative)]
pub(crate) struct Tracker {
    pub(crate) values_computed: AtomicUsize,
    pub(crate) observers_computed: AtomicUsize,
    pub(crate) readers_computed: AtomicUsize,
    #[allocative(skip)]
    pub(crate) phases: Mutex<Vec<PageInPhase>>,
}

impl ActivationTracker for Tracker {
    fn key_activated(
        &self,
        _key: &DynKey,
        _deps: &mut dyn Iterator<Item = &DynKey>,
        _data: ActivationData,
    ) {
    }

    fn key_paged_in(
        &self,
        _key: &DynKey,
        _start: Instant,
        _duration: Duration,
        phase: PageInPhase,
    ) {
        self.phases.lock().unwrap().push(phase);
    }
}

/// An injected number that the key under test computes its value from.
#[derive(Allocative, Clone, Debug, Display, PartialEq, Eq, Hash, Pagable)]
#[pagable_typetag(dice::DiceKeyDyn)]
pub(crate) struct Input;

#[async_trait]
impl Key for Input {
    type Value = u64;

    async fn compute(&self, _ctx: &mut DiceComputations, _cancel: &CancellationContext) -> u64 {
        unreachable!("test input is injected")
    }

    fn equality_behavior() -> EqualityBehavior<u64> {
        EqualityBehavior::Compare(|a, b| a == b)
    }

    fn value_serialize() -> impl ValueSerialize<Value = u64> {
        NoValueSerialize::new()
    }
}

/// A DICE that pages every value out when asked to and evicts it, with the storage it pages to.
pub(crate) fn paging_dice(
    defer_reads: bool,
    projection_fingerprints: bool,
) -> (Arc<Dice>, InMemoryPagableStorage) {
    let backing = InMemoryPagableStorage::new();
    let mut storage = dice::DiceStorage::new(backing.handle());
    if defer_reads {
        storage
            .storage_context()
            .get_or_init(|| DeferredFieldReadsEnabled);
    }
    if projection_fingerprints {
        storage
            .storage_context()
            .get_or_init(|| ProjectionFingerprintsEnabled);
    }
    storage.set_page_out_policy(PageOutPolicy::OncePerValue);
    storage.set_eviction_policy(EvictionPolicy::OnIdle(EvictionStrategy::Default));
    let mut builder = Dice::builder();
    builder.set_pagable_storage(storage);
    (builder.build(DetectCycles::Disabled), backing)
}

pub(crate) fn user_data(tracker: &Arc<Tracker>) -> UserComputationData {
    let mut data = UserComputationData::new();
    data.data.set(tracker.dupe());
    data.activation_tracker = Some(tracker.dupe());
    data
}
