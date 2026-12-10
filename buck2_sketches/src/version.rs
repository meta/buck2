/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::fmt;
use std::str::FromStr;

use setsketch::SetSketchParams;

use crate::sketch::SketchDecodeError;

/// Everything that goes into computing a sketch other than the items themselves: the parameters
/// of the sketch and how items are hashed into it.
///
/// Sketches can only be merged or compared if they have the same version.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum SketchVersion {
    V1,
}

impl SketchVersion {
    /// The version to compute new sketches with.
    pub const LATEST: SketchVersion = SketchVersion::V1;

    /// The name of the version in encoded sketches.
    pub fn as_str(self) -> &'static str {
        match self {
            SketchVersion::V1 => "V1",
        }
    }

    pub(crate) fn params(self) -> &'static SetSketchParams {
        match self {
            SketchVersion::V1 => SetSketchParams::recommended(),
        }
    }
}

impl fmt::Display for SketchVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SketchVersion {
    type Err = SketchDecodeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "V1" => Ok(SketchVersion::V1),
            _ => Err(SketchDecodeError::UnknownVersion(s.to_owned())),
        }
    }
}
