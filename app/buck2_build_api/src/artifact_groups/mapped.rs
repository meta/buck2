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
use buck2_artifact::artifact::artifact_type::Artifact;
use buck2_execute::artifact_value::ArtifactValue;
use buck2_execute::digest_config::HasDigestConfig;
use buck2_execute::execute::request::MappedInputTree;
use buck2_execute::execute::request::MappedInputTreeBuilder;
use buck2_execute::execute::request::parse_mapped_path;
use derive_more::Display;
use dice::DiceComputations;
use dice::EqualityBehavior;
use dice::Key;
use dice::NoValueSerialize;
use dice::ValueSerialize;
use dice_futures::cancellation::CancellationContext;
use dupe::Dupe;
use pagable::Pagable;
use pagable::pagable_typetag;
use ref_cast::RefCast;
use smallvec::SmallVec;
use starlark::values::UnpackValue;
use starlark::values::Value;
use starlark::values::ValueOf;
use starlark::values::list_or_tuple::StarlarkListOrTuple;
use starlark::values::string::StarlarkStr;

use crate::actions::artifact::get_artifact_fs::GetArtifactFs;
use crate::actions::impls::run_action_knobs::HasRunActionKnobs;
use crate::artifact_groups::ArtifactGroup;
use crate::artifact_groups::TransitiveSetProjectionKey;
use crate::artifact_groups::calculation::EnsureTransitiveSetProjectionKey;
use crate::interpreter::rule_defs::artifact::starlark_artifact_like::StarlarkArtifactView;
use crate::interpreter::rule_defs::transitive_set::TransitiveSetProjectionKind;
use crate::interpreter::rule_defs::transitive_set::transitive_set_definition::TransitiveSetDefinitionLike;

/// Only actions that request mapped inputs depend on this key. Ordinary projection consumers
/// keep using `EnsureTransitiveSetProjectionKey` alone.
#[derive(
    Clone, Debug, Display, PartialEq, Eq, Hash, Allocative, RefCast, Pagable
)]
#[repr(transparent)]
#[pagable_typetag(dice::DiceKeyDyn)]
pub(crate) struct MappedProjectionKey(TransitiveSetProjectionKey);

// A structural replay is a valid result for unchanged dependencies. A failed
// dependency read must instead be retried on the next DICE version.
type MappedProjectionValue = Result<Option<Arc<MappedInputTree>>, ()>;

impl MappedProjectionKey {
    pub(crate) async fn stage(
        ctx: &mut DiceComputations<'_>,
        key: &TransitiveSetProjectionKey,
    ) -> Option<Arc<MappedInputTree>> {
        Self::compute_value(ctx, key).await.ok().flatten()
    }

    async fn compute_value(
        ctx: &mut DiceComputations<'_>,
        key: &TransitiveSetProjectionKey,
    ) -> MappedProjectionValue {
        ctx.compute(Self::ref_cast(key))
            .await
            .map_err(|_| ())?
            .as_ref()
            .map(|tree| tree.dupe())
            .map_err(|_| ())
    }
}

#[async_trait]
impl Key for MappedProjectionKey {
    type Value = MappedProjectionValue;

    async fn compute(
        &self,
        ctx: &mut DiceComputations,
        _cancellation: &CancellationContext,
    ) -> Self::Value {
        let projection = self.0.projection;
        // The evaluated node is a dependency in its own right: changing only a path alias
        // does not change the ordinary group values.
        let set = self.0.key.lookup(ctx).await.map_err(|_| ())?;
        let Some((inputs, local_count)) = set.by_ref(|set| -> Result<_, ()> {
            let definition = set.definition().as_ref();
            let Some((_, spec)) = definition.operations().projections.get_index(projection) else {
                return Ok(None);
            };
            if !matches!(spec.kind, TransitiveSetProjectionKind::Json) {
                return Ok(None);
            }
            let inputs = set.get_projection_sub_inputs(projection).map_err(|_| ())?;
            // Ordinary staging appends the real transitive children after the local inputs.
            // A promise or projection brought in by a row's associated artifacts is not a child.
            let Some(local_count) = inputs.len().checked_sub(set.children.len()) else {
                return Ok(None);
            };
            if !inputs[..local_count]
                .iter()
                .all(|input| matches!(input, ArtifactGroup::Artifact(_)))
            {
                return Ok(None);
            }
            Ok(Some((inputs, local_count)))
        })?
        else {
            return Ok(None);
        };

        // Reuse the exact ordinary local artifact values without walking any descendants.
        let ordinary = ctx
            .compute(EnsureTransitiveSetProjectionKey::ref_cast(&self.0))
            .await
            .map_err(|_| ())?
            .as_ref()
            .map_err(|_| ())?
            .values()
            .map_err(|_| ())?;
        let children = ctx
            .compute_join(&inputs[local_count..], async |ctx, input| match input {
                ArtifactGroup::TransitiveSetProjection(child) => {
                    Self::compute_value(ctx, &child.key).await
                }
                _ => Ok(None),
            })
            .await;
        // A filesystem configuration error must abort staging before this key returns a tree.
        // Local staging and upload resolve original paths separately.
        ctx.get_artifact_fs().await.map_err(|_| ())?;
        let digest = ctx.global_data().get_digest_config();
        let interner = &ctx
            .per_transaction_data()
            .get_run_action_knobs()
            .action_paths_interner;

        let mut builder = MappedInputTreeBuilder::new();
        if set
            .by_ref(|set| {
                insert_local_rows(
                    &mut builder,
                    set.get_projection_value(projection).ok()?,
                    &ordinary.0.values,
                )
            })
            .is_none()
        {
            return Ok(None);
        }
        for child in children {
            let Some(child) = child? else {
                return Ok(None);
            };
            if builder.merge(&child).is_err() {
                return Ok(None);
            }
        }
        Ok(builder.finish(digest, interner).ok().map(Arc::new))
    }

    fn equality_behavior() -> EqualityBehavior<Self::Value> {
        // A recomputed directory can have the same digest while its provenance has changed.
        // Reuse on unchanged dependencies; otherwise propagate the recomputation.
        EqualityBehavior::AlwaysUnequal
    }

    fn validity(value: &Self::Value) -> bool {
        value.is_ok()
    }

    fn value_serialize() -> impl ValueSerialize<Value = Self::Value> {
        NoValueSerialize::<Self::Value>::new()
    }
}

fn insert_local_rows<'v>(
    builder: &mut MappedInputTreeBuilder,
    node: Option<Value<'v>>,
    values: &[(Artifact, ArtifactValue)],
) -> Option<()> {
    type Row<'v> = (
        <StarlarkArtifactView<'v> as UnpackValue<'v>>::Type,
        StarlarkStr,
    );
    type Rows<'v> = ValueOf<'v, StarlarkListOrTuple<'v, Row<'v>>>;

    let Some(node) = node else {
        return values.is_empty().then_some(());
    };
    let rows = Rows::unpack_value_err(node).ok()?;
    let mut seen = SmallVec::<[bool; 8]>::from_elem(false, values.len());
    for row in rows.try_items::<(StarlarkArtifactView<'v>, &str)>() {
        let (artifact, path) = row.ok()?;
        let artifact = artifact.non_promise_artifact().ok()?;
        if path.is_empty() {
            return None;
        }
        let path = parse_mapped_path(path)?;
        let (index, (_, value)) = values
            .iter()
            .enumerate()
            .find(|(_, (a, _))| a == &artifact)?;
        builder.insert(&artifact, path, value).ok()?;
        seen[index] = true;
    }
    (!seen.contains(&false)).then_some(())
}
