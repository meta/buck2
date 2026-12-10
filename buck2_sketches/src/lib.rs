/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! [`Sketch`]: a [`SetSketch`](setsketch::SetSketch) together with the encodings that buck2 writes
//! sketches in.

mod sketch;

pub use sketch::Sketch;
pub use sketch::SketchDecodeError;
