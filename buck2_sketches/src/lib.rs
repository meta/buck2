/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! Sketches as buck2 computes them and hands them to other systems.
//!
//! [`setsketch`] implements the sketching algorithm, which leaves open the parameters of a sketch
//! and how items are hashed into it. Sketches can only be merged or compared when they agree on
//! all of that, so a [`SketchVersion`] names one such set of choices. A [`Sketcher`] computes a
//! [`Sketch`] the way a version prescribes, the sketch knows that version, and the version is
//! part of every encoding of it.

mod sketch;
mod sketcher;
mod version;

pub use sketch::Sketch;
pub use sketch::SketchDecodeError;
pub use sketcher::Sketcher;
pub use version::SketchVersion;
