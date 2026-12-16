/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::hash::BuildHasherDefault;
use std::hash::Hasher;

use ref_cast::RefCast;
use setsketch::SetSketcher;
use strong_hash::StrongHash;
use strong_hash::UseStrongHashing;

use crate::sketch::Sketch;
use crate::version::SketchVersion;

/// Computes a [`Sketch`] of items of type `T`.
///
/// An item is identified by what its [`StrongHash`] impl writes. Sketches of the same things are
/// therefore only comparable if they were also computed from the same type, or from types that
/// write the same bytes.
pub struct Sketcher<T> {
    version: SketchVersion,
    sketcher: SetSketcher<UseStrongHashing<T>, V1ItemHasher>,
}

impl<T: StrongHash> Sketcher<T> {
    pub fn new(version: SketchVersion) -> Self {
        let sketcher = match version {
            SketchVersion::V1 => SetSketcher::new(version.params(), BuildHasherDefault::new()),
        };
        Self { version, sketcher }
    }

    /// Adds `item` with weight 1.
    pub fn sketch(&mut self, item: &T) {
        self.sketcher.sketch(UseStrongHashing::ref_cast(item));
    }

    /// Adds `item` with the given weight.
    ///
    /// The cardinality of the sketch estimates the sum of the weights of its items. An item that
    /// is added more than once counts with the largest of its weights.
    pub fn sketch_weighted(&mut self, item: &T, weight: u64) {
        self.sketcher
            .sketch_weighted(UseStrongHashing::ref_cast(item), weight);
    }

    /// Adds everything in `other`.
    pub fn merge(&mut self, other: &Sketch) {
        self.sketcher.merge(other.comparable_to(self.version));
    }

    pub fn into_sketch(self) -> Sketch {
        Sketch::new(self.version, self.sketcher.into_sketch())
    }
}

/// How `V1` hashes items: the first eight bytes of the BLAKE3 hash of what the item writes.
#[derive(Default)]
struct V1ItemHasher(blake3::Hasher);

impl Hasher for V1ItemHasher {
    fn write(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }

    // The default implementations hash these at their native width, which would make the hash
    // platform dependent.
    fn write_usize(&mut self, i: usize) {
        self.write_u64(i as u64)
    }

    fn write_isize(&mut self, i: isize) {
        self.write_i64(i as i64)
    }

    fn finish(&self) -> u64 {
        let hash = self.0.finalize();
        let (prefix, _) = hash.as_bytes().split_first_chunk::<8>().unwrap();
        u64::from_be_bytes(*prefix)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sketches are compared across processes, machines and releases of buck2, so a given
    /// version has to keep producing exactly the same registers for the same items. If this
    /// fails, the change that made it fail needs a new [`SketchVersion`].
    #[test]
    fn test_v1_registers_do_not_change() {
        let mut sketcher = Sketcher::<u64>::new(SketchVersion::V1);
        for i in 0..1000 {
            sketcher.sketch(&i);
        }
        for i in 1..100 {
            sketcher.sketch_weighted(&(10_000 + i), i * i * 1000);
        }
        let mut strings = Sketcher::<String>::new(SketchVersion::V1);
        for i in 0..500 {
            strings.sketch_weighted(&format!("item-{i}"), 1 + i % 7);
        }
        sketcher.merge(&strings.into_sketch());

        let registers: Vec<u8> = sketcher
            .into_sketch()
            .registers()
            .iter()
            .flat_map(|register| register.to_le_bytes())
            .collect();
        assert_eq!(
            blake3::hash(&registers).to_hex().as_str(),
            "b1b4322808f6891034f114a589150e05df73cee4ea29a775c3c9340cb791ce5b"
        );
    }
}
