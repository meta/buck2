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
use std::sync::atomic::Ordering;

use allocative::Allocative;
use async_trait::async_trait;
use buck2_artifact::actions::key::ActionIndex;
use buck2_artifact::artifact::artifact_type::Artifact;
use buck2_artifact::artifact::artifact_type::testing::BuildArtifactTestingExt;
use buck2_artifact::artifact::build_artifact::BuildArtifact;
use buck2_build_api::artifact_groups::ArtifactGroupValues;
use buck2_build_api::artifact_groups::DiceArtifactGroupValues;
use buck2_build_api::artifact_groups::calculation::EnsureTransitiveSetProjectionKey;
use buck2_common::file_ops::metadata::FileMetadata;
use buck2_common::file_ops::metadata::TrackedFileDigest;
use buck2_core::configuration::data::ConfigurationData;
use buck2_core::fs::artifact_path_resolver::ArtifactFs;
use buck2_core::fs::buck_out_path::BuckOutPathResolver;
use buck2_core::fs::project::ProjectRoot;
use buck2_core::fs::project_rel_path::ProjectRelativePathBuf;
use buck2_core::target::configured_target_label::ConfiguredTargetLabel;
use buck2_execute::artifact_value::ArtifactValue;
use buck2_execute::digest_config::DigestConfig;
use buck2_fs::paths::abs_norm_path::AbsNormPathBuf;
use buck2_interpreter_for_build::interpreter::testing::cells;
use derive_more::Display;
use dice::Dice;
use dice::DiceComputations;
use dice::EqualityBehavior;
use dice::Key;
use dice::NoValueSerialize;
use dice::PageInPhase;
use dice::ValueSerialize;
use dice_futures::cancellation::CancellationContext;
use dupe::Dupe;
use pagable::Pagable;
use pagable::pagable_typetag;
use pagable::storage::in_memory::InMemoryPagableStorage;

use crate::paging::Input;
use crate::paging::Tracker;
use crate::paging::paging_dice;
use crate::paging::user_data;

fn artifact_fs() -> ArtifactFs {
    ArtifactFs::new(
        cells(None).unwrap().1,
        BuckOutPathResolver::new(ProjectRelativePathBuf::unchecked_new(
            "buck-out/v2".to_owned(),
        )),
        ProjectRoot::new(AbsNormPathBuf::try_from(std::env::current_dir().unwrap()).unwrap())
            .unwrap(),
    )
}

/// A set holding one file, above `count` child sets each holding one file. The last two
/// digits of `version` decide the files' content, and the rest which actions build them.
fn set(version: u64, count: usize) -> ArtifactGroupValues {
    let target =
        ConfiguredTargetLabel::testing_parse("root//pkg:target", ConfigurationData::testing_new());
    let digest_config = DigestConfig::testing_default();
    let fs = artifact_fs();
    let set_of_file = |i: usize, children: Vec<ArtifactGroupValues>| {
        let artifact = Artifact::from(BuildArtifact::testing_new(
            target.dupe(),
            &format!("out/{i}"),
            ActionIndex::new((version / 100 * 1000) as u32 + i as u32),
        ));
        let value = ArtifactValue::file(FileMetadata {
            digest: TrackedFileDigest::from_content(
                format!("{}-{i}", version % 100).as_bytes(),
                digest_config.cas_digest_config(),
            ),
            is_executable: false,
        });
        ArtifactGroupValues::new(
            std::iter::once((artifact, value)).collect(),
            children,
            &fs,
            digest_config,
        )
        .unwrap()
    };
    let children = (0..count).map(|i| set_of_file(i, Vec::new())).collect();
    set_of_file(count, children)
}

#[derive(Allocative, Clone, Debug, Display, PartialEq, Eq, Hash, Pagable)]
#[pagable_typetag(dice::DiceKeyDyn)]
struct SetKey(usize);

#[async_trait]
impl Key for SetKey {
    // Exercise the projection key's actual value, equality and storage representation,
    // while controlling invalidation independently of analysis and actions.
    type Value = <EnsureTransitiveSetProjectionKey as Key>::Value;

    async fn compute(
        &self,
        ctx: &mut DiceComputations,
        _cancel: &CancellationContext,
    ) -> Self::Value {
        ctx.per_transaction_data()
            .data
            .get::<Arc<Tracker>>()
            .unwrap()
            .values_computed
            .fetch_add(1, Ordering::SeqCst);
        // Inputs with the same parity give the same content, and below 100 the same actions.
        let input = *ctx.compute(&Input).await?;
        let version = input / 100 * 100 + input % 2;
        Ok(DiceArtifactGroupValues::new(set(version, self.0)))
    }

    fn equality_behavior() -> EqualityBehavior<Self::Value> {
        EnsureTransitiveSetProjectionKey::equality_behavior()
    }

    fn value_serialize() -> impl ValueSerialize<Value = Self::Value> {
        EnsureTransitiveSetProjectionKey::value_serialize()
    }
}

#[derive(Allocative, Clone, Debug, Display, PartialEq, Eq, Hash, Pagable)]
#[pagable_typetag(dice::DiceKeyDyn)]
struct Observer(usize);

#[async_trait]
impl Key for Observer {
    type Value = bool;

    async fn compute(&self, ctx: &mut DiceComputations, _cancel: &CancellationContext) -> bool {
        ctx.per_transaction_data()
            .data
            .get::<Arc<Tracker>>()
            .unwrap()
            .observers_computed
            .fetch_add(1, Ordering::SeqCst);
        ctx.compute(&SetKey(self.0)).await.unwrap().is_ok()
    }

    fn equality_behavior() -> EqualityBehavior<bool> {
        EqualityBehavior::Compare(|a, b| a == b)
    }

    fn value_serialize() -> impl ValueSerialize<Value = bool> {
        NoValueSerialize::new()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn equal_set_that_was_never_paged_out_does_not_reach_its_dependent() -> anyhow::Result<()> {
    let (dice, _backing) = paging_dice(false, true);
    let root = dice.new_root().await;
    let tracker = Arc::new(Tracker::default());

    // A set with no children: `set` builds its children anew each time, where DICE would
    // keep those of a real projection.
    let mut updater = dice.updater_with_data(root, user_data(&tracker));
    updater.changed_to([(Input, 1)])?;
    let tx = updater.commit().await;
    assert!(*tx.compute(&Observer(0)).await?);
    drop(tx);

    // 3 % 2 == 1 % 2: the set is rebuilt with the same contents.
    let mut updater = dice.updater_with_data(root, user_data(&tracker));
    updater.changed_to([(Input, 3)])?;
    let tx = updater.commit().await;
    assert!(*tx.compute(&Observer(0)).await?);
    assert_eq!(tracker.values_computed.load(Ordering::SeqCst), 2);
    assert_eq!(
        tracker.observers_computed.load(Ordering::SeqCst),
        1,
        "an equal set should not reach its dependent"
    );
    drop(tx);

    // 2 % 2 != 3 % 2: a different set does reach the dependent.
    let mut updater = dice.updater_with_data(root, user_data(&tracker));
    updater.changed_to([(Input, 2)])?;
    let tx = updater.commit().await;
    assert!(*tx.compute(&Observer(0)).await?);
    assert_eq!(tracker.values_computed.load(Ordering::SeqCst), 3);
    assert_eq!(tracker.observers_computed.load(Ordering::SeqCst), 2);
    Ok(())
}

/// A DICE with `SetKey(count)` computed for input 1 and paged out.
async fn paged_out_set(
    defer_reads: bool,
    projection_fingerprints: bool,
    count: usize,
) -> anyhow::Result<(Arc<Dice>, Arc<Tracker>, InMemoryPagableStorage)> {
    let (dice, backing) = paging_dice(defer_reads, projection_fingerprints);
    let root = dice.new_root().await;
    let tracker = Arc::new(Tracker::default());
    let mut updater = dice.updater_with_data(root, user_data(&tracker));
    updater.changed_to([(Input, 1)])?;
    let tx = updater.commit().await;
    assert!(*tx.compute(&Observer(count)).await?);
    drop(tx);
    dice.wait_for_idle().await;
    dice.page_out().await?;
    assert_eq!(dice.pagable_node_counts().await.paged_out, 1);
    Ok((dice, tracker, backing))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn set_equality_after_eviction_does_not_restore_the_set() -> anyhow::Result<()> {
    check_set_equality(true).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn set_equality_with_eager_field_reads() -> anyhow::Result<()> {
    check_set_equality(false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn paged_out_set_is_read_back_when_used() -> anyhow::Result<()> {
    let count = 100;
    let (dice, tracker, _backing) = paged_out_set(true, true, count).await?;
    let root = dice.new_root().await;

    let before = dice.storage_io_metrics().unwrap();
    let mut updater = dice.updater_with_data(root, user_data(&tracker));
    updater.changed_to([(Input, 1)])?;
    let tx = updater.commit().await;
    let cached = tx.compute(&SetKey(count)).await?.as_ref().unwrap();
    let paged_in = dice.storage_io_metrics().unwrap();
    assert_eq!(
        paged_in.data_keys_in - before.data_keys_in,
        1,
        "paging the value in should read only the row holding the fingerprint"
    );

    assert!(cached.values().unwrap().iter().eq(set(1, count).iter()));
    let used = dice.storage_io_metrics().unwrap().data_keys_in;
    assert!(
        used > paged_in.data_keys_in + count as u64,
        "using the value should read the set below it"
    );
    assert_eq!(cached.values().unwrap().iter().count(), count + 1);
    assert_eq!(
        dice.storage_io_metrics().unwrap().data_keys_in,
        used,
        "the set should be read once"
    );
    Ok(())
}

async fn check_set_equality(defer_reads: bool) -> anyhow::Result<()> {
    let count = 100;
    let (dice, tracker, _backing) = paged_out_set(defer_reads, true, count).await?;
    let root = dice.new_root().await;

    // 3 % 2 == 1 % 2: the set is recomputed to an equal value.
    let before = dice.storage_io_metrics().unwrap();
    let mut updater = dice.updater_with_data(root, user_data(&tracker));
    updater.changed_to([(Input, 3)])?;
    let tx = updater.commit().await;
    assert!(*tx.compute(&Observer(count)).await?);
    assert_eq!(tracker.values_computed.load(Ordering::SeqCst), 2);
    assert_eq!(
        tracker.observers_computed.load(Ordering::SeqCst),
        1,
        "an equal set should not reach its dependent"
    );
    assert_eq!(
        *tracker.phases.lock().unwrap(),
        [PageInPhase::AfterRecompute]
    );
    let after = dice.storage_io_metrics().unwrap();
    if defer_reads {
        assert_eq!(
            after.data_keys_in - before.data_keys_in,
            1,
            "equality should read only the row holding the fingerprint: before={before:?} after={after:?}"
        );
        // The fingerprint, and a byte saying that it is there.
        assert_eq!(after.bytes_in - before.bytes_in, 17);
    } else {
        assert!(after.data_keys_in - before.data_keys_in > count as u64);
    }

    // Whichever of the two equal values DICE kept holds the set that was just computed.
    let cached = tx.compute(&SetKey(count)).await?.as_ref().unwrap();
    assert!(cached.values().unwrap().iter().eq(set(1, count).iter()));
    assert_eq!(
        dice.storage_io_metrics().unwrap().data_keys_in,
        after.data_keys_in,
        "using the value should not read back a set equal to one in memory"
    );
    drop(tx);

    // 2 % 2 != 3 % 2: a different set does reach the dependent.
    let mut updater = dice.updater_with_data(root, user_data(&tracker));
    updater.changed_to([(Input, 2)])?;
    let tx = updater.commit().await;
    assert!(*tx.compute(&Observer(count)).await?);
    assert_eq!(tracker.values_computed.load(Ordering::SeqCst), 3);
    assert_eq!(tracker.observers_computed.load(Ordering::SeqCst), 2);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn set_with_the_same_content_from_other_actions_reaches_its_dependent() -> anyhow::Result<()>
{
    let count = 100;
    let (dice, tracker, _backing) = paged_out_set(true, true, count).await?;
    let root = dice.new_root().await;

    // The same files as input 1 gave, each built by another action.
    let mut updater = dice.updater_with_data(root, user_data(&tracker));
    updater.changed_to([(Input, 101)])?;
    let tx = updater.commit().await;
    assert!(*tx.compute(&Observer(count)).await?);
    assert_eq!(tracker.values_computed.load(Ordering::SeqCst), 2);
    assert_eq!(
        tracker.observers_computed.load(Ordering::SeqCst),
        2,
        "a set of other artifacts should reach its dependent"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn equal_set_read_back_without_fingerprints_is_compared_in_memory() -> anyhow::Result<()> {
    let count = 100;
    let (dice, tracker, _backing) = paged_out_set(true, false, count).await?;
    let root = dice.new_root().await;

    // 3 % 2 == 1 % 2: the set is recomputed to an equal value. With no fingerprints the two
    // are compared by their children's identity, and those are other allocations.
    let mut updater = dice.updater_with_data(root, user_data(&tracker));
    updater.changed_to([(Input, 3)])?;
    let tx = updater.commit().await;
    assert!(*tx.compute(&Observer(count)).await?);
    assert_eq!(tracker.values_computed.load(Ordering::SeqCst), 2);
    assert_eq!(tracker.observers_computed.load(Ordering::SeqCst), 2);
    Ok(())
}
