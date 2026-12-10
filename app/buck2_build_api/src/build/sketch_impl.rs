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
use std::hash::BuildHasherDefault;
use std::marker::PhantomData;
use std::sync::Arc;

use allocative::Allocative;
use buck2_sketches::Sketch;
use buck2_sketches::SketchVersion;
use buck2_util::strong_hasher::Blake3StrongHasher;
use dupe::Dupe;
use pagable::PagableDeserialize;
use pagable::PagableDeserializer;
use pagable::PagableSerialize;
use pagable::PagableSerializer;
use ref_cast::RefCast;
use setsketch::SetSketchParams;
use setsketch::SetSketcher;
use strong_hash::StrongHash;
use strong_hash::UseStrongHashing;

/// Trait for sketch operations, allowing for mocking in tests.
pub(crate) trait Sketcher<T> {
    fn sketch(&mut self, t: &T);
    fn sketch_weighted(&mut self, t: &T, weight: u64);
}

/// A finished sketch of items of type `T`, in the form that DICE keys return it: cheap to clone
/// and comparable.
pub struct MergeableGraphSketch<T: StrongHash> {
    sketch: Arc<Sketch>,
    _phantom: PhantomData<fn(T)>,
}

impl<T: StrongHash> fmt::Debug for MergeableGraphSketch<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MergeableGraphSketch")
            .field("version", &self.sketch.version())
            .finish_non_exhaustive()
    }
}

// Manual impl because Allocative derive adds T: Allocative bound
impl<T: StrongHash> Allocative for MergeableGraphSketch<T> {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut allocative::Visitor<'b>) {
        // sketch field skipped (TODO: implement allocative for SetSketch)
        visitor.enter_self_sized::<Self>().exit();
    }
}

impl<T: StrongHash> Clone for MergeableGraphSketch<T> {
    fn clone(&self) -> Self {
        Self {
            sketch: self.sketch.dupe(),
            _phantom: PhantomData,
        }
    }
}

impl<T: StrongHash> PagableSerialize for MergeableGraphSketch<T> {
    fn pagable_serialize(&self, serializer: &mut dyn PagableSerializer) -> pagable::Result<()> {
        self.sketch
            .version()
            .as_str()
            .pagable_serialize(serializer)?;
        self.sketch
            .inner()
            .get_registers()
            .pagable_serialize(serializer)?;
        Ok(())
    }
}

impl<'de, T: StrongHash> PagableDeserialize<'de> for MergeableGraphSketch<T> {
    fn pagable_deserialize<D: PagableDeserializer<'de> + ?Sized>(
        deserializer: &mut D,
    ) -> pagable::Result<Self> {
        let version: Box<str> = PagableDeserialize::pagable_deserialize(deserializer)?;
        let registers: Vec<u16> = PagableDeserialize::pagable_deserialize(deserializer)?;
        Ok(Self::new(Sketch::from_registers(
            version.parse()?,
            registers,
        )?))
    }
}

impl<T: StrongHash> Dupe for MergeableGraphSketch<T> {}

impl<T: StrongHash> PartialEq for MergeableGraphSketch<T> {
    fn eq(&self, other: &Self) -> bool {
        self.sketch.version() == other.sketch.version()
            && self.sketch.inner().get_registers() == other.sketch.inner().get_registers()
    }
}

impl<T: StrongHash> Eq for MergeableGraphSketch<T> {}

impl<T: StrongHash> MergeableGraphSketch<T> {
    fn new(sketch: Sketch) -> Self {
        Self {
            sketch: Arc::new(sketch),
            _phantom: PhantomData,
        }
    }

    /// Returns true if the sketch is effectively empty (all registers are zero).
    /// An empty sketch occurs when no items were sketched, and serializes to a
    /// long string of 'A's in base64. Detecting this allows callers to omit the
    /// sketch from output to avoid wasting storage.
    pub fn is_empty(&self) -> bool {
        self.sketch.inner().get_registers().iter().all(|&v| v == 0)
    }

    /// Returns the estimated cardinality of the sketched set.
    /// For unweighted sketches, this is the approximate number of distinct items.
    /// For weighted sketches, this is the approximate sum of weights.
    pub(crate) fn estimated_cardinality(&self) -> f64 {
        self.sketch.inner().cardinality()
    }

    pub fn serialize(&self) -> String {
        self.sketch.to_base64()
    }
}

/// Sketches items of type `T`, as the latest [`SketchVersion`] prescribes.
pub(crate) struct VersionedSketcher<T: StrongHash> {
    version: SketchVersion,
    sketcher: SetSketcher<UseStrongHashing<T>, Blake3StrongHasher>,
}

impl<T: StrongHash> Sketcher<T> for VersionedSketcher<T> {
    fn sketch(&mut self, t: &T) {
        self.sketcher.sketch(UseStrongHashing::ref_cast(t));
    }

    fn sketch_weighted(&mut self, t: &T, weight: u64) {
        self.sketcher
            .sketch_weighted(UseStrongHashing::ref_cast(t), weight);
    }
}

impl<T, S: Sketcher<T>> Sketcher<T> for Option<S> {
    fn sketch(&mut self, t: &T) {
        if let Some(s) = self {
            s.sketch(t);
        }
    }

    fn sketch_weighted(&mut self, t: &T, weight: u64) {
        if let Some(s) = self {
            s.sketch_weighted(t, weight);
        }
    }
}

impl<T: StrongHash> VersionedSketcher<T> {
    pub(crate) fn new() -> Self {
        let version = SketchVersion::LATEST;
        let sketcher = match version {
            SketchVersion::V1 => SetSketcher::new(
                SetSketchParams::recommended(),
                BuildHasherDefault::<Blake3StrongHasher>::new(), // We want a predictable hash here.
            ),
        };
        Self { version, sketcher }
    }

    pub(crate) fn into_mergeable_graph_sketch(self) -> MergeableGraphSketch<T> {
        MergeableGraphSketch::new(Sketch::from_inner(
            self.version,
            self.sketcher.into_sketch(),
        ))
    }

    pub(crate) fn merge(&mut self, other: &MergeableGraphSketch<T>) -> buck2_error::Result<()> {
        if self.version == other.sketch.version() {
            self.sketcher.merge(other.sketch.inner());
            Ok(())
        } else {
            Err(buck2_error::internal_error!(
                // This is currently an internal error because users cannot specify sketch version to use.
                "Set sketch version mismatch between {} and {}. Cannot merge.",
                self.version,
                other.sketch.version()
            ))
        }
    }
}
