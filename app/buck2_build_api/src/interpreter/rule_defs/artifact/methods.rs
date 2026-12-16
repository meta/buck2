/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use buck2_core::deferred::base_deferred_key::BaseDeferredKey;
use buck2_core::provider::label::ConfiguredProvidersLabel;
use buck2_core::provider::label::ProvidersName;
use buck2_interpreter::types::configured_providers_label::StarlarkConfiguredProvidersLabel;
use dupe::Dupe;
use starlark::environment::MemberTable;
use starlark::values::Heap;
use starlark::values::StringValue;
use starlark::values::TypeOf;
use starlark::values::ValueOf;
use starlark::values::none::NoneOr;
use starlark::values::string::AllocStrConcat;

use crate::interpreter::rule_defs::artifact::starlark_artifact::StarlarkArtifact;
use crate::interpreter::rule_defs::artifact::starlark_artifact_like::ArtifactOrOutputArtifact;
use crate::interpreter::rule_defs::artifact::starlark_artifact_like::StarlarkArtifactView;
use crate::interpreter::rule_defs::artifact::starlark_declared_artifact::StarlarkDeclaredArtifact;
use crate::interpreter::rule_defs::artifact::starlark_promise_artifact::StarlarkPromiseArtifact;

pub enum EitherStarlarkInputArtifact<'v> {
    Artifact(StarlarkArtifact),
    DeclaredArtifact(StarlarkDeclaredArtifact<'v>),
    PromiseArtifact(StarlarkPromiseArtifact),
}

impl<'v> EitherStarlarkInputArtifact<'v> {
    pub(crate) fn alloc(self, heap: Heap<'v>) -> ValueOf<'v, StarlarkArtifactView<'v>> {
        match self {
            Self::Artifact(x) => heap.alloc(x),
            Self::DeclaredArtifact(x) => heap.alloc(x),
            Self::PromiseArtifact(x) => heap.alloc(x),
        }
    }
}

/// What an `Artifact` and an `OutputArtifact` both have. Each type's block names this table and
/// holds the type's own methods.
#[starlark_methods]
pub(crate) static ANY_ARTIFACT_METHODS: MemberTable<
    TypeOf<'static, ArtifactOrOutputArtifact<'static>>,
> = {
    /// The base name of this artifact. e.g. for an artifact at `foo/bar`, this is `bar`
    #[starlark(attribute)]
    fn basename<'v>(
        this: ArtifactOrOutputArtifact<'v>,
        heap: Heap<'v>,
    ) -> starlark::Result<StringValue<'v>> {
        Ok(this
            .as_artifact_like()
            .with_filename(&|filename| heap.alloc(filename.as_str()))?)
    }

    /// The file extension of this artifact. e.g. for an artifact at foo/bar.sh,
    /// this is `.sh`. If no extension is present, `""` is returned.
    #[starlark(attribute)]
    fn extension<'v>(
        this: ArtifactOrOutputArtifact<'v>,
        heap: Heap<'v>,
    ) -> starlark::Result<StringValue<'v>> {
        Ok(this
            .as_artifact_like()
            .with_filename(&|filename| match filename.extension() {
                None => heap.alloc(""),
                Some(x) => heap.alloc(AllocStrConcat(".", x)),
            })?)
    }

    /// Whether the artifact represents a source file
    #[starlark(attribute)]
    fn is_source<'v>(this: ArtifactOrOutputArtifact<'v>) -> starlark::Result<bool> {
        Ok(this.as_artifact_like().is_source()?)
    }

    /// The `Label` of the rule that originally created this artifact. May also be None in
    /// the case of source files, or if the artifact has not be used in an action, or if the
    /// action was not created by a rule.
    #[starlark(attribute)]
    fn owner<'v>(
        this: ArtifactOrOutputArtifact<'v>,
        heap: Heap<'v>,
    ) -> starlark::Result<NoneOr<ValueOf<'v, StarlarkConfiguredProvidersLabel>>> {
        match this.as_artifact_like().owner()? {
            None => Ok(NoneOr::None),
            Some(BaseDeferredKey::TargetLabel(target)) => Ok(NoneOr::Other(ValueOf::alloc(
                heap,
                StarlarkConfiguredProvidersLabel::new(ConfiguredProvidersLabel::new(
                    target.dupe(),
                    ProvidersName::Default,
                )),
            ))),
            Some(BaseDeferredKey::AnonTarget(_) | BaseDeferredKey::BxlLabel(_)) => Ok(NoneOr::None),
        }
    }

    /// The interesting part of the path, relative to somewhere in the output directory.
    /// For an artifact declared as `foo/bar`, this is `foo/bar`.
    #[starlark(attribute)]
    fn short_path<'v>(
        this: ArtifactOrOutputArtifact<'v>,
        heap: Heap<'_>,
    ) -> starlark::Result<StringValue<'v>> {
        Ok(this
            .as_artifact_like()
            .with_short_path(&|short_path| heap.alloc(short_path.as_str()))?)
    }
};
