/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! A handle strong-hashes as the value it points to, as `Box` and `Arc` do.

use std::hash::Hasher;

use strong_hash::StrongHash;

use crate::Embed;
use crate::SelfDescribing;
use crate::ThinArc;
use crate::ThinBox;

impl<T: ?Sized + Embed + StrongHash> StrongHash for ThinArc<T> {
    fn strong_hash<H: Hasher>(&self, state: &mut H) {
        (**self).strong_hash(state);
    }
}

impl<T: ?Sized + SelfDescribing + StrongHash> StrongHash for ThinBox<T> {
    fn strong_hash<H: Hasher>(&self, state: &mut H) {
        (**self).strong_hash(state);
    }
}
