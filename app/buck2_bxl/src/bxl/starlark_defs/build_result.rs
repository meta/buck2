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
use buck2_build_api::bxl::build_result::BxlBuildResult;
use starlark::starlark_simple_value;
use starlark::values::Heap;
use starlark::values::NoSerialize;
use starlark::values::ProvidesStaticType;
use starlark::values::StarlarkValue;
use starlark::values::ValueOf;
use starlark::values::ValueTyped;
use starlark::values::none::NoneOr;
use starlark::values::starlark_value;

use crate::bxl::starlark_defs::context::build::StarlarkFailedArtifactIterable;
use crate::bxl::starlark_defs::context::build::StarlarkProvidersArtifactIterable;

/// Starlark object for `StarlarkBuildResult` (which is not Starlark value).
#[derive(
    Clone,
    Debug,
    derive_more::Display,
    ProvidesStaticType,
    NoSerialize,
    Allocative,
    starlark::StarlarkPagableUnsupported
)]
pub(crate) struct StarlarkBxlBuildResult(pub(crate) BxlBuildResult);

starlark_simple_value!(StarlarkBxlBuildResult);

/// The result of building in bxl.
#[starlark_value(type = "bxl.BuildResult")]
impl<'v> StarlarkValue<'v> for StarlarkBxlBuildResult {
    /// Returns an optional iterable of artifacts that was successfully built.
    ///
    /// Sample usage:
    /// ```python
    /// def _impl(ctx):
    ///     outputs = {}
    ///     for target, value in ctx.build(ctx.cli_args.target).items():
    ///         ctx.output.print(value.artifacts())
    /// ```
    #[starlark(method)]
    fn artifacts(
        this: ValueTyped<'v, StarlarkBxlBuildResult>,
        heap: Heap<'v>,
    ) -> starlark::Result<NoneOr<ValueOf<'v, StarlarkProvidersArtifactIterable<'v>>>> {
        match &this.as_ref().0 {
            BxlBuildResult::None => Ok(NoneOr::None),
            BxlBuildResult::Built { .. } => Ok(NoneOr::Other(ValueOf::alloc(
                heap,
                StarlarkProvidersArtifactIterable(this.to_value()),
            ))),
        }
    }

    /// Returns an optional of iterable of artifacts that failed to be built.
    ///
    /// Sample usage:
    /// ```python
    /// def _impl(ctx):
    ///     outputs = {}
    ///     for target, value in ctx.build(ctx.cli_args.target).items():
    ///         ctx.output.print(value.failures())
    /// ```
    #[starlark(method)]
    fn failures(
        this: ValueTyped<'v, StarlarkBxlBuildResult>,
        heap: Heap<'v>,
    ) -> starlark::Result<NoneOr<ValueOf<'v, StarlarkFailedArtifactIterable<'v>>>> {
        match &this.as_ref().0 {
            BxlBuildResult::None => Ok(NoneOr::None),
            BxlBuildResult::Built { .. } => Ok(NoneOr::Other(ValueOf::alloc(
                heap,
                StarlarkFailedArtifactIterable(this.to_value()),
            ))),
        }
    }
}
