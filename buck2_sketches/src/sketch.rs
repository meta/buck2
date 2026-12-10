/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use setsketch::SetSketch;
use setsketch::SetSketchDecodeError;

/// A [`SetSketch`] built with the recommended parameters.
#[derive(Clone, Debug, Default)]
pub struct Sketch(SetSketch);

impl Sketch {
    pub fn from_inner(sketch: SetSketch) -> Self {
        Self(sketch)
    }

    pub fn inner(&self) -> &SetSketch {
        &self.0
    }

    /// Decode from a base64 string that may or may not have a version prefix.
    pub fn from_base64(encoded: &str) -> Result<Self, SetSketchDecodeError> {
        SetSketch::from_base64_maybe_versioned(encoded).map(Self)
    }

    /// Create from raw register bytes (8192 bytes = 4096 × u16).
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() != 8192 {
            return Err(format!("Expected 8192 bytes, got {}", bytes.len()));
        }
        let registers: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|chunk| u16::from_ne_bytes(*chunk))
            .collect();
        Ok(Self::from_recommended_registers(registers))
    }

    /// Serialize to raw register bytes.
    pub fn to_bytes(&self) -> Vec<u8> {
        self.0
            .get_registers()
            .iter()
            .copied()
            .flat_map(|v| v.to_ne_bytes())
            .collect()
    }

    /// Merge another sketch into this one in place.
    pub fn merge(&mut self, other: &Self) {
        self.0.merge(&other.0);
    }

    /// Return a new sketch that is the union of `self` and `other`, consuming `self`.
    pub fn union(self, other: &Self) -> Self {
        Self(self.0.union(&other.0))
    }

    /// Estimated overlap between two sketches.
    pub fn absolute_overlap(&self, other: &Self) -> f64 {
        self.0.absolute_overlap(&other.0)
    }

    /// Confidence interval for the proportion of elements in this sketch
    /// not found in `other`.
    pub fn approx_proportion_not_included(&self, other: &Self) -> (f64, f64) {
        self.0.approx_proportion_not_included(&other.0)
    }

    /// Returns the cardinality estimate as an `i64`, truncating toward zero.
    pub fn get_size_approx(&self) -> i64 {
        self.0.get_size_approx()
    }

    /// Construct from raw u16 registers using recommended parameters.
    pub fn from_recommended_registers(registers: Vec<u16>) -> Self {
        Self(SetSketch::from_recommended_registers(registers))
    }

    /// Decode from a base64 string with a required version prefix (e.g. `"V1:..."`).
    pub fn decode_base64_versioned(encoded: &str) -> Result<Self, SetSketchDecodeError> {
        SetSketch::decode_base64_versioned(encoded).map(Self)
    }

    /// Encode to a versioned base64 string (e.g. `"V1:<base64_data>"`).
    pub fn to_base64_versioned(&self) -> String {
        let registers = self.0.get_registers();
        let mut res = b"V1:".to_vec();
        let mut enc = base64::write::EncoderWriter::new(
            &mut res,
            &base64::engine::general_purpose::STANDARD_NO_PAD,
        );
        for v in registers {
            use std::io::Write;
            enc.write_all(&v.to_ne_bytes()).unwrap();
        }
        enc.finish().unwrap();
        drop(enc);
        String::from_utf8(res).unwrap()
    }
}
