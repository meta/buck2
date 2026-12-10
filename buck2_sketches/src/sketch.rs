/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use base64::Engine;
use setsketch::SetSketch;
use setsketch::SetSketchParams;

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
    pub fn from_base64(encoded: &str) -> Result<Self, SketchDecodeError> {
        match encoded.split_once(':') {
            Some((_version, data)) => Self::from_unversioned_base64(data),
            None => Self::from_unversioned_base64(encoded),
        }
    }

    /// Decodes base64 of the registers as native-endian `u16`s. Both padded and unpadded base64
    /// are accepted.
    fn from_unversioned_base64(data: &str) -> Result<Self, SketchDecodeError> {
        let params = SetSketchParams::recommended();
        let bytes = base64::engine::general_purpose::STANDARD_NO_PAD
            .decode(data.trim())
            .map_err(SketchDecodeError::Base64)?;

        if bytes.len() % 2 != 0 {
            return Err(SketchDecodeError::OddByteCount(bytes.len()));
        }

        let registers: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|chunk| u16::from_ne_bytes(*chunk))
            .collect();

        if registers.len() != params.num_registers() {
            return Err(SketchDecodeError::WrongRegisterCount {
                expected: params.num_registers(),
                actual: registers.len(),
            });
        }

        Ok(Self(SetSketch::from_registers(params, registers)))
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
    pub fn decode_base64_versioned(encoded: &str) -> Result<Self, SketchDecodeError> {
        let (_version, data) = encoded
            .split_once(':')
            .ok_or(SketchDecodeError::MissingVersionPrefix)?;
        Self::from_unversioned_base64(data)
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

/// Errors that can occur when decoding a [`Sketch`] from base64.
#[derive(Debug)]
pub enum SketchDecodeError {
    Base64(base64::DecodeError),
    OddByteCount(usize),
    WrongRegisterCount { expected: usize, actual: usize },
    MissingVersionPrefix,
}

impl std::fmt::Display for SketchDecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Base64(e) => write!(f, "base64 decode error: {}", e),
            Self::OddByteCount(n) => {
                write!(f, "invalid sketch data: byte count {} must be even", n)
            }
            Self::WrongRegisterCount { expected, actual } => {
                write!(
                    f,
                    "wrong number of registers: expected {}, got {}",
                    expected, actual
                )
            }
            Self::MissingVersionPrefix => {
                write!(f, "expected versioned format \"<version>:<base64_data>\"")
            }
        }
    }
}

impl std::error::Error for SketchDecodeError {}
