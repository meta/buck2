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

use allocative::Allocative;
use async_trait::async_trait;
use dice::DetectCycles;
use dice::Dice;
use dice::DiceComputations;
use dice::DiceData;
use dice::DiceKeyDyn;
use dice::EqualityBehavior;
use dice::Key;
use dice::UserComputationData;
use dice_futures::cancellation::CancellationContext;
use dupe::Dupe;
use pagable::Pagable;
use pagable::pagable_typetag;
use parking_lot::Mutex;

#[derive(Debug, PartialEq)]
enum KeyType {
    DoesNotReadOpaque,
    ReadsOpaque,
    IsOpaque,
}

/// Key used in `compute_opaque`.
#[derive(
    Debug,
    derive_more::Display,
    Copy,
    Clone,
    Dupe,
    Eq,
    PartialEq,
    Hash,
    Allocative,
    Pagable
)]
#[pagable_typetag(DiceKeyDyn)]
struct IsOpaque;
/// Key which computes the opaque value, but does not read it.
#[derive(
    Debug,
    derive_more::Display,
    Copy,
    Clone,
    Dupe,
    Eq,
    PartialEq,
    Hash,
    Allocative,
    Pagable
)]
#[pagable_typetag(DiceKeyDyn)]
struct DoesNotReadOpaque;

/// Key which computes the opaque value and reads it.
#[derive(
    Debug,
    derive_more::Display,
    Copy,
    Clone,
    Dupe,
    Eq,
    PartialEq,
    Hash,
    Allocative,
    Pagable
)]
#[pagable_typetag(DiceKeyDyn)]
struct ReadsOpaque;

/// Record computations, for test.
struct ComputationsTracker {
    computations: Vec<KeyType>,
}

#[async_trait]
impl Key for IsOpaque {
    fn value_serialize() -> impl dice::ValueSerialize<Value = Self::Value> {
        dice::NoValueSerialize::<Self::Value>::new()
    }
    type Value = Arc<String>;

    async fn compute(
        &self,
        ctx: &mut DiceComputations,
        _cancellations: &CancellationContext,
    ) -> Self::Value {
        ctx.global_data()
            .get::<Arc<Mutex<ComputationsTracker>>>()
            .unwrap()
            .lock()
            .computations
            .push(KeyType::IsOpaque);

        let number = ctx.per_transaction_data().data.get::<i32>().unwrap();

        Arc::new(format!("{number}"))
    }

    fn equality_behavior() -> EqualityBehavior<Self::Value> {
        EqualityBehavior::Compare(|x, y| x == y)
    }
}

#[async_trait]
impl Key for DoesNotReadOpaque {
    type Value = Arc<String>;

    fn value_serialize() -> impl dice::ValueSerialize<Value = Self::Value> {
        dice::NoValueSerialize::<Self::Value>::new()
    }
    async fn compute(
        &self,
        ctx: &mut DiceComputations,
        _cancellations: &CancellationContext,
    ) -> Self::Value {
        ctx.global_data()
            .get::<Arc<Mutex<ComputationsTracker>>>()
            .unwrap()
            .lock()
            .computations
            .push(KeyType::DoesNotReadOpaque);

        // Compute the key but ignore it.
        let _opaque = ctx.compute_opaque(&IsOpaque).await;

        Arc::new("Aaa".to_owned())
    }

    fn equality_behavior() -> EqualityBehavior<Self::Value> {
        EqualityBehavior::Compare(|x, y| x == y)
    }
}

#[async_trait]
impl Key for ReadsOpaque {
    type Value = Arc<String>;

    fn value_serialize() -> impl dice::ValueSerialize<Value = Self::Value> {
        dice::NoValueSerialize::<Self::Value>::new()
    }
    async fn compute(
        &self,
        ctx: &mut DiceComputations,
        _cancellations: &CancellationContext,
    ) -> Self::Value {
        ctx.global_data()
            .get::<Arc<Mutex<ComputationsTracker>>>()
            .unwrap()
            .lock()
            .computations
            .push(KeyType::ReadsOpaque);

        let opaque = ctx.compute_opaque(&IsOpaque).await.unwrap();
        ctx.opaque_into_value(opaque).unwrap().dupe()
    }

    fn equality_behavior() -> EqualityBehavior<Self::Value> {
        EqualityBehavior::Compare(|x, y| x == y)
    }
}

fn transaction_data(number: i32) -> UserComputationData {
    let mut dice_data = DiceData::new();
    dice_data.set(number);
    UserComputationData {
        data: dice_data,
        ..Default::default()
    }
}

/// A key that reads the opaque value it computed depends on the opaque key.
#[tokio::test]
async fn key_reads_opaque() -> anyhow::Result<()> {
    let tracker = Arc::new(Mutex::new(ComputationsTracker {
        computations: Vec::new(),
    }));

    let dice = {
        let mut builder = Dice::builder();
        builder.set(tracker.dupe());
        builder.build(DetectCycles::Enabled)
    };
    let root = dice.new_root().await;

    let mut ctx = dice.updater_with_data(root, transaction_data(17));
    assert_eq!(
        "17",
        &**ctx.existing_state().await.compute(&ReadsOpaque).await?
    );
    assert_eq!(
        vec![KeyType::ReadsOpaque, KeyType::IsOpaque],
        tracker.lock().computations
    );

    ctx.changed([IsOpaque])?;
    let ctx = ctx.commit_with_data(transaction_data(18)).await;

    tracker.lock().computations.clear();

    // The opaque key is computed to find out whether what `ReadsOpaque` read has changed, and
    // it has.
    assert_eq!("18", &**ctx.compute(&ReadsOpaque).await?);
    assert_eq!(
        vec![KeyType::IsOpaque, KeyType::ReadsOpaque],
        tracker.lock().computations
    );

    Ok(())
}

#[tokio::test]
async fn key_does_not_read_opaque() -> anyhow::Result<()> {
    let tracker = Arc::new(Mutex::new(ComputationsTracker {
        computations: Vec::new(),
    }));

    let dice = {
        let mut builder = Dice::builder();
        builder.set(tracker.dupe());
        builder.build(DetectCycles::Enabled)
    };
    let root = dice.new_root().await;

    // Part 1: compute key which requests on opaque key, but does not use it.

    let mut ctx = dice.updater_with_data(root, transaction_data(17));

    // Both keys are computed.
    assert_eq!(
        "Aaa",
        &**ctx
            .existing_state()
            .await
            .compute(&DoesNotReadOpaque)
            .await?
    );
    assert_eq!(
        vec![KeyType::DoesNotReadOpaque, KeyType::IsOpaque],
        tracker.lock().computations
    );

    // Part 2: invalidate opaque key, and "compute" the key again.

    ctx.changed([IsOpaque])?;
    let ctx = ctx.commit().await;

    tracker.lock().computations.clear();

    // No keys are recomputed, because `Aaa` does not depend on `KeyWhichIsOpaque`.
    assert_eq!("Aaa", &**ctx.compute(&DoesNotReadOpaque).await?);
    assert_eq!(Vec::<KeyType>::new(), tracker.lock().computations);

    Ok(())
}
