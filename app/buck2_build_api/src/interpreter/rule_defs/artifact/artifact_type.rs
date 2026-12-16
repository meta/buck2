/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

#![allow(clippy::empty_enums)]

use starlark::environment::GlobalsBuilder;

use crate::interpreter::rule_defs::artifact::starlark_artifact_like::StarlarkArtifactView;

pub(crate) fn register_artifact(globals: &mut GlobalsBuilder) {
    globals.type_symbol_as::<StarlarkArtifactView>("Artifact");
}
