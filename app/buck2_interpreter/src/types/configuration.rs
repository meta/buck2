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
use buck2_core::configuration::data::ConfigurationData;
use derive_more::Display;
use starlark::any::ProvidesStaticType;
use starlark::starlark_simple_value;
use starlark::values::NoSerialize;
use starlark::values::StarlarkPagable;
use starlark::values::StarlarkValue;
use starlark::values::starlark_value;

#[derive(
    Debug,
    PartialEq,
    Display,
    ProvidesStaticType,
    NoSerialize,
    Allocative,
    StarlarkPagable
)]
pub struct StarlarkConfiguration(#[starlark_pagable(pagable)] pub ConfigurationData);

starlark_simple_value!(StarlarkConfiguration);

#[starlark_value(type = "Configuration")]
impl<'v> StarlarkValue<'v> for StarlarkConfiguration {
    #[starlark(attribute)]
    fn name(this: &'v StarlarkConfiguration) -> starlark::Result<&'v str> {
        Ok(this.0.short_name())
    }

    #[starlark(attribute)]
    fn hash(this: &'v StarlarkConfiguration) -> starlark::Result<&'v str> {
        Ok(this.0.output_hash().as_str())
    }
}
