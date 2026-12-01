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
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use allocative::Allocative;
use async_trait::async_trait;
use derivative::Derivative;
use derive_more::Display;
use dice_futures::cancellation::CancellationContext;
use dupe::Dupe;
use pagable::DeferredReadFailures;
use pagable::PagablePanic;
use pagable::pagable_typetag;
use pagable::storage::in_memory::InMemoryPagableStorage;

use crate::DiceKeyDyn;
use crate::DiceStorage;
use crate::EqualityBehavior;
use crate::UserComputationData;
use crate::api::computations::DiceComputations;
use crate::api::cycles::DetectCycles;
use crate::api::key::Key;
use crate::api::key::NoValueSerialize;
use crate::api::key::ValueSerialize;
use crate::dice::Dice;

#[tokio::test]
async fn invalid_results_are_not_cached() -> anyhow::Result<()> {
    #[derive(Clone, Dupe, Debug, Display, Derivative, Allocative, PagablePanic)]
    #[derivative(Hash, PartialEq, Eq)]
    #[display("{:?}", self)]
    #[pagable_typetag(DiceKeyDyn)]
    struct AlwaysTransient(#[derivative(PartialEq = "ignore", Hash = "ignore")] Arc<AtomicBool>);

    #[async_trait]
    impl Key for AlwaysTransient {
        type Value = usize;

        async fn compute(
            &self,
            _ctx: &mut DiceComputations,
            _cancellations: &CancellationContext,
        ) -> Self::Value {
            self.0.store(true, Ordering::SeqCst);
            1
        }

        fn equality_behavior() -> EqualityBehavior<Self::Value> {
            EqualityBehavior::Compare(|x, y| x == y)
        }

        fn validity(_x: &Self::Value) -> bool {
            false
        }

        fn value_serialize() -> impl ValueSerialize<Value = Self::Value> {
            NoValueSerialize::<Self::Value>::new()
        }
    }

    let dice = Dice::builder().build(DetectCycles::Enabled);
    let root = dice.new_root().await;
    let is_ran = Arc::new(AtomicBool::new(false));
    {
        let ctx = dice.updater(root).commit().await;
        ctx.compute(&AlwaysTransient(is_ran.dupe())).await?;
        assert!(is_ran.load(Ordering::SeqCst));

        // same ctx, so should reuse the result and
        is_ran.store(false, Ordering::SeqCst);
        ctx.compute(&AlwaysTransient(is_ran.dupe())).await?;
        assert!(!is_ran.load(Ordering::SeqCst));

        // simultaneously ctx should also re-use the result
        let ctx1 = dice.updater(root).commit().await;
        is_ran.store(false, Ordering::SeqCst);
        ctx1.compute(&AlwaysTransient(is_ran.dupe())).await?;
        assert!(!is_ran.load(Ordering::SeqCst));
    }

    {
        // new context should re-run
        let ctx = dice.updater(root).commit().await;
        is_ran.store(false, Ordering::SeqCst);
        ctx.compute(&AlwaysTransient(is_ran.dupe())).await?;
        assert!(is_ran.load(Ordering::SeqCst));

        // same ctx, so should reuse the result and
        is_ran.store(false, Ordering::SeqCst);
        ctx.compute(&AlwaysTransient(is_ran.dupe())).await?;
        assert!(!is_ran.load(Ordering::SeqCst));
    }

    Ok(())
}

#[tokio::test]
async fn demo_with_transient() -> anyhow::Result<()> {
    #[derive(Clone, Dupe, Debug, Display, Derivative, Allocative, PagablePanic)]
    #[derivative(Hash, PartialEq, Eq)]
    #[display("{:?}", self)]
    #[pagable_typetag(DiceKeyDyn)]
    struct MaybeTransient(
        usize,
        #[derivative(PartialEq = "ignore", Hash = "ignore")] Arc<AtomicBool>,
    );

    #[async_trait]
    impl Key for MaybeTransient {
        type Value = Result<usize, bool>;

        async fn compute(
            &self,
            ctx: &mut DiceComputations,
            _cancellations: &CancellationContext,
        ) -> Self::Value {
            if self.0 == 0 {
                if !self.1.load(Ordering::SeqCst) {
                    Err(true)
                } else {
                    Ok(1)
                }
            } else {
                let mut sum = 0;
                for i in 0..self.0 {
                    if let Ok(v) = ctx
                        .compute(&MaybeTransient(i, self.1.dupe()))
                        .await
                        .unwrap()
                    {
                        sum += v;
                    } else {
                        return Err(false);
                    }
                }
                Ok(sum)
            }
        }

        fn equality_behavior() -> EqualityBehavior<Self::Value> {
            EqualityBehavior::Compare(|x, y| x == y)
        }

        fn validity(x: &Self::Value) -> bool {
            // intermediate nodes won't be directly invalid, but rely on the children to
            // propagate transient-ness
            if let Err(x) = x { !*x } else { true }
        }

        fn value_serialize() -> impl ValueSerialize<Value = Self::Value> {
            NoValueSerialize::<Self::Value>::new()
        }
    }

    let dice = Dice::builder().build(DetectCycles::Enabled);
    let root = dice.new_root().await;

    let ctx = dice.updater(root).commit().await;
    let validity = Arc::new(AtomicBool::new(false));

    assert!(
        ctx.compute(&MaybeTransient(10, validity.dupe()))
            .await?
            .is_err(),
    );

    validity.store(true, Ordering::SeqCst);
    assert!(
        ctx.compute(&MaybeTransient(10, validity.dupe()))
            .await?
            .is_err(),
    );

    drop(ctx);

    let ctx = dice.updater(root).commit().await;
    assert_eq!(
        ctx.compute(&MaybeTransient(10, validity.dupe()))
            .await?
            .clone(),
        Ok(512)
    );

    Ok(())
}

/// Computes while a read of a deferred field fails or not, to a failure or not, and counts
/// how often it is computed.
#[derive(Clone, Dupe, Debug, Display, Derivative, Allocative, PagablePanic)]
#[derivative(Hash, PartialEq, Eq)]
#[display("{:?}", self)]
#[pagable_typetag(DiceKeyDyn)]
struct ComputesDuringRead {
    read_fails: bool,
    fails: bool,
    #[derivative(PartialEq = "ignore", Hash = "ignore")]
    computes: Arc<AtomicUsize>,
}

#[async_trait]
impl Key for ComputesDuringRead {
    type Value = Result<usize, ()>;

    async fn compute(
        &self,
        ctx: &mut DiceComputations,
        _cancellations: &CancellationContext,
    ) -> Self::Value {
        self.computes.fetch_add(1, Ordering::SeqCst);
        if self.read_fails {
            ctx.per_transaction_data()
                .data
                .get::<Arc<DeferredReadFailures>>()
                .expect("the test sets it")
                .record_error("a field", &anyhow::anyhow!("no row"));
        }
        if self.fails {
            // Nothing about the error says that a read failed.
            Err(())
        } else {
            Ok(1)
        }
    }

    fn equality_behavior() -> EqualityBehavior<Self::Value> {
        EqualityBehavior::Compare(|x, y| x == y)
    }

    fn value_serialize() -> impl ValueSerialize<Value = Self::Value> {
        NoValueSerialize::<Self::Value>::new()
    }
}

#[tokio::test]
async fn failure_computed_while_a_deferred_read_failed_is_not_cached() -> anyhow::Result<()> {
    let backing = InMemoryPagableStorage::new();
    let storage = DiceStorage::new(backing.handle());
    let failures = storage
        .storage_context()
        .get_or_init(DeferredReadFailures::default);
    let mut builder = Dice::builder();
    builder.set_pagable_storage(storage);
    let dice = builder.build(DetectCycles::Enabled);
    let root = dice.new_root().await;
    for (read_fails, fails, computes_in_two_transactions) in
        [(true, true, 2), (false, true, 1), (true, false, 1)]
    {
        let computes = Arc::new(AtomicUsize::new(0));
        let key = ComputesDuringRead {
            read_fails,
            fails,
            computes: computes.dupe(),
        };
        for _ in 0..2 {
            let mut data = UserComputationData::new();
            data.data.set(failures.dupe());
            let ctx = dice.updater_with_data(root, data).commit().await;
            assert_eq!(ctx.compute(&key).await?.is_err(), fails);
            // The transaction that computed the key reuses what it computed either way.
            assert_eq!(ctx.compute(&key).await?.is_err(), fails);
        }
        assert_eq!(
            computes.load(Ordering::SeqCst),
            computes_in_two_transactions,
            "read_fails: {read_fails}, fails: {fails}"
        );
    }
    Ok(())
}
