/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use allocative::Allocative;
use buck2_artifact::artifact::artifact_type::Artifact;
use buck2_build_api::dynamic_value::DynamicValue;
use buck2_build_api::interpreter::rule_defs::artifact::starlark_output_artifact::FrozenStarlarkOutputArtifact;
use buck2_build_api::interpreter::rule_defs::artifact::starlark_output_artifact::StarlarkOutputArtifact;
use buck2_build_api::interpreter::rule_defs::plugins::AnalysisPlugins;
use buck2_core::execution_types::execution::ExecutionPlatformResolution;
use buck2_hash::BuckMutInsertionSet;
use buck2_util::exact_size_iter::IterExactSize;
use derive_more::Deref;
use embed::embed;
use pagable::PagableDeserialize;
use pagable::PagableSerialize;
use starlark::any::ProvidesStaticType;
use starlark::pagable::StarlarkDeserialize;
use starlark::pagable::StarlarkDeserializeContext;
use starlark::pagable::StarlarkSerialize;
use starlark::pagable::StarlarkSerializeContext;
use starlark::values::Freeze;
use starlark::values::FreezeResult;
use starlark::values::Freezer;
use starlark::values::FrozenValueTyped;
use starlark::values::Trace;
use starlark::values::Tracer;
use starlark::values::Value;
use starlark::values::ValueOf;
use starlark::values::ValueTyped;
use starlark::values::structs::Struct;
use starlark::values::typing::StarlarkCallable;

use crate::attrs::DynamicAttrValues;
use crate::dynamic_actions_callable::FrozenStarlarkDynamicActionsCallable;

/// Both sets are build dependencies, but only the inputs passed as
/// `ArtifactValue` need a materialization request and a read lease.
#[embed(derive(Debug, Clone, Allocative))]
pub struct DynamicArtifactInputs {
    values: [Artifact],
    metadata_only: [Artifact],
}

impl DynamicArtifactInputs {
    pub fn all(&self) -> impl ExactSizeIterator<Item = &Artifact> {
        let values = self.values();
        let metadata = self.metadata_only();
        values
            .iter()
            .chain(metadata)
            .with_exact_size(values.len() + metadata.len())
    }

    pub fn to_materialize(&self) -> &[Artifact] {
        self.values()
    }
}

pub type ArtifactInputsBuilder = DynamicArtifactInputsBuilder<Vec<Artifact>, Vec<Artifact>>;

impl ArtifactInputsBuilder {
    pub fn values_only(values: Vec<Artifact>) -> Self {
        Self {
            values,
            metadata_only: Vec::new(),
        }
    }

    pub(crate) fn from_attrs(
        values: BuckMutInsertionSet<Artifact>,
        metadata: BuckMutInsertionSet<Artifact>,
    ) -> Self {
        // A callback may ask for both views, in either order. Its arguments
        // still refer to the same built value after deduplication.
        let metadata_only = metadata
            .into_iter()
            .filter(|a| !values.contains(a))
            .collect();
        Self {
            values: values.into_iter().collect(),
            metadata_only,
        }
    }
}

/// What a dynamic lambda depends on besides starlark values. Lives inside the lambda's
/// parameters' allocation, before and after freezing.
#[embed(derive(Debug, Clone, Allocative))]
pub struct DynamicLambdaStaticFields {
    #[embed]
    pub artifact_inputs: DynamicArtifactInputs,
    /// Dynamic values I depend on.
    pub dynamic_values: [DynamicValue],
    /// Execution platform inherited from the owner to use for actions
    pub execution_platform: ExecutionPlatformResolution,
}

impl StarlarkSerialize for DynamicLambdaStaticFields {
    fn starlark_serialize(&self, ctx: &mut dyn StarlarkSerializeContext) -> starlark::Result<()> {
        self.artifact_inputs().values().starlark_serialize(ctx)?;
        self.artifact_inputs()
            .metadata_only()
            .starlark_serialize(ctx)?;
        self.dynamic_values().starlark_serialize(ctx)?;
        self.execution_platform.pagable_serialize(ctx.pagable())?;
        Ok(())
    }
}

/// Deserialized as a builder, there being no value to deserialize into until it is built.
fn deserialize_static_fields<'fv>(
    ctx: &mut dyn StarlarkDeserializeContext<'_, 'fv>,
) -> starlark::Result<
    DynamicLambdaStaticFieldsBuilder<
        ArtifactInputsBuilder,
        Vec<DynamicValue>,
        ExecutionPlatformResolution,
    >,
> {
    Ok(DynamicLambdaStaticFieldsBuilder {
        artifact_inputs: ArtifactInputsBuilder {
            values: Vec::<Artifact>::starlark_deserialize(ctx)?,
            metadata_only: Vec::<Artifact>::starlark_deserialize(ctx)?,
        },
        dynamic_values: Vec::<DynamicValue>::starlark_deserialize(ctx)?,
        execution_platform: ExecutionPlatformResolution::pagable_deserialize(ctx.pagable())?,
    })
}

/// The parameters of a dynamic lambda while its analysis is still mutable, in one allocation.
#[embed(derive(Debug, Allocative))]
pub struct DynamicLambdaParamsData<'v> {
    pub attributes: Option<ValueOf<'v, Struct<'v>>>,
    pub plugins: Option<ValueTyped<'v, AnalysisPlugins<'v>>>,
    pub lambda: ValueOf<'v, StarlarkCallable>,
    pub attr_values: Option<(
        DynamicAttrValues<'v>,
        FrozenValueTyped<'v, FrozenStarlarkDynamicActionsCallable<'v>>,
    )>,
    pub outputs: [ValueTyped<'v, StarlarkOutputArtifact<'v>>],
    #[embed]
    pub static_fields: DynamicLambdaStaticFields,
}

#[derive(Debug, Allocative, ProvidesStaticType)]
pub struct DynamicLambdaParams<'v>(Box<DynamicLambdaParamsData<'v>>);

impl<'v> DynamicLambdaParams<'v> {
    pub fn new(data: Box<DynamicLambdaParamsData<'v>>) -> Self {
        Self(data)
    }
}

// FIXME(jtbraun): derive once starlark's `Trace` derive reads `#[derive_fields]`.
// SAFETY: every field holding a value is traced; the static fields hold none.
unsafe impl<'v> Trace<'v> for DynamicLambdaParams<'v> {
    fn trace(&mut self, tracer: &Tracer<'v>) {
        let data = &mut *self.0;
        data.attributes.trace(tracer);
        data.plugins.trace(tracer);
        data.lambda.trace(tracer);
        data.attr_values.trace(tracer);
        data.outputs_mut().trace(tracer);
    }
}

/// The parameters of a dynamic lambda after freezing, in one allocation.
#[embed(derive(Debug, Allocative))]
pub struct FrozenDynamicLambdaParamsData<'fv> {
    attributes: Option<ValueOf<'fv, Struct<'fv>>>,
    plugins: Option<ValueTyped<'fv, AnalysisPlugins<'fv>>>,
    lambda: ValueOf<'fv, StarlarkCallable>,
    pub attr_values: Option<(
        DynamicAttrValues<'fv>,
        FrozenValueTyped<'fv, FrozenStarlarkDynamicActionsCallable<'fv>>,
    )>,
    pub outputs: [ValueTyped<'fv, FrozenStarlarkOutputArtifact<'fv>>],
    #[embed]
    pub static_fields: DynamicLambdaStaticFields,
}

#[derive(Debug, Allocative, ProvidesStaticType, Deref)]
#[deref(forward)]
pub struct FrozenDynamicLambdaParams<'fv>(Box<FrozenDynamicLambdaParamsData<'fv>>);

impl<'fv> FrozenDynamicLambdaParams<'fv> {
    pub fn attributes(&self) -> Option<ValueOf<'fv, Struct<'fv>>> {
        self.0.attributes
    }

    pub fn plugins(&self) -> Option<ValueTyped<'fv, AnalysisPlugins<'fv>>> {
        self.0.plugins
    }

    pub fn lambda(&self) -> Value<'fv> {
        self.0.lambda.to_value()
    }
}

impl<'v> Freeze<'v> for DynamicLambdaParams<'v> {
    type Frozen<'fv> = FrozenDynamicLambdaParams<'fv>;

    fn freeze<'fv>(self, freezer: &Freezer<'v, 'fv>) -> FreezeResult<Self::Frozen<'fv>> {
        let mut data = self.0;
        let outputs = data
            .outputs()
            .iter()
            .map(|output| output.freeze(freezer))
            .collect::<FreezeResult<Vec<_>>>()?;
        Ok(FrozenDynamicLambdaParams(
            FrozenDynamicLambdaParamsDataBuilder {
                attributes: data.attributes.freeze(freezer)?,
                plugins: data.plugins.freeze(freezer)?,
                lambda: data.lambda.freeze(freezer)?,
                attr_values: data.attr_values.take().freeze(freezer)?,
                outputs,
                static_fields: data.static_fields(),
            }
            .into_box(),
        ))
    }
}

impl<'fv> StarlarkSerialize for FrozenDynamicLambdaParams<'fv> {
    fn starlark_serialize(&self, ctx: &mut dyn StarlarkSerializeContext) -> starlark::Result<()> {
        let data = &*self.0;
        data.attributes.starlark_serialize(ctx)?;
        data.plugins.starlark_serialize(ctx)?;
        data.lambda.starlark_serialize(ctx)?;
        data.attr_values.starlark_serialize(ctx)?;
        data.outputs().starlark_serialize(ctx)?;
        data.static_fields().starlark_serialize(ctx)
    }
}

impl<'fv> StarlarkDeserialize<'fv> for FrozenDynamicLambdaParams<'fv> {
    fn starlark_deserialize(
        ctx: &mut dyn StarlarkDeserializeContext<'_, 'fv>,
    ) -> starlark::Result<Self> {
        Ok(Self(
            FrozenDynamicLambdaParamsDataBuilder {
                attributes: Option::<ValueOf<'fv, Struct<'fv>>>::starlark_deserialize(ctx)?,
                plugins: Option::<ValueTyped<'fv, AnalysisPlugins<'fv>>>::starlark_deserialize(
                    ctx,
                )?,
                lambda: ValueOf::<'fv, StarlarkCallable>::starlark_deserialize(ctx)?,
                attr_values: Option::<(
                    DynamicAttrValues<'fv>,
                    FrozenValueTyped<'fv, FrozenStarlarkDynamicActionsCallable<'fv>>,
                )>::starlark_deserialize(ctx)?,
                outputs:
                    Vec::<ValueTyped<'fv, FrozenStarlarkOutputArtifact<'fv>>>::starlark_deserialize(
                        ctx,
                    )?,
                static_fields: deserialize_static_fields(ctx)?,
            }
            .into_box(),
        ))
    }
}
