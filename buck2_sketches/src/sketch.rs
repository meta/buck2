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

use crate::version::SketchVersion;

/// A sketch, together with the [`SketchVersion`] it was computed with.
#[derive(Clone, Debug)]
pub struct Sketch {
    version: SketchVersion,
    sketch: SetSketch,
}

impl Default for Sketch {
    /// An empty sketch of the latest version.
    fn default() -> Self {
        let version = SketchVersion::LATEST;
        Self {
            version,
            sketch: SetSketch::new(version.params()),
        }
    }
}

impl Sketch {
    /// `sketch` must have been computed the way `version` prescribes.
    pub(crate) fn new(version: SketchVersion, sketch: SetSketch) -> Self {
        Self { version, sketch }
    }

    pub fn version(&self) -> SketchVersion {
        self.version
    }

    pub fn registers(&self) -> &[u16] {
        self.sketch.get_registers()
    }

    /// An estimate of how many distinct items were sketched or, if they were sketched with
    /// weights, of the sum of their weights.
    ///
    /// This is linear in the number of registers and not cached.
    pub fn cardinality(&self) -> f64 {
        self.sketch.cardinality()
    }

    pub fn from_registers(
        version: SketchVersion,
        registers: Vec<u16>,
    ) -> Result<Self, SketchDecodeError> {
        let params = version.params();
        if registers.len() != params.num_registers() {
            return Err(SketchDecodeError::WrongRegisterCount {
                expected: params.num_registers(),
                actual: registers.len(),
            });
        }
        Ok(Self {
            version,
            sketch: SetSketch::from_registers(params, registers),
        })
    }

    /// Decodes what [`to_base64`](Self::to_base64) encodes. Both padded and unpadded base64 are
    /// accepted.
    pub fn from_base64(encoded: &str) -> Result<Self, SketchDecodeError> {
        let (version, data) = encoded
            .split_once(':')
            .ok_or(SketchDecodeError::MissingVersionPrefix)?;
        let version: SketchVersion = version.parse()?;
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

        Self::from_registers(version, registers)
    }

    /// Create from raw register bytes (8192 bytes = 4096 × u16).
    pub fn from_bytes(version: SketchVersion, bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() != 8192 {
            return Err(format!("Expected 8192 bytes, got {}", bytes.len()));
        }
        let registers: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|chunk| u16::from_ne_bytes(*chunk))
            .collect();
        Self::from_registers(version, registers).map_err(|e| e.to_string())
    }

    /// Serialize to raw register bytes.
    pub fn to_bytes(&self) -> Vec<u8> {
        self.sketch
            .get_registers()
            .iter()
            .copied()
            .flat_map(|v| v.to_ne_bytes())
            .collect()
    }

    /// The underlying sketch, for combining it with a sketch of the given version.
    ///
    /// Sketches of different versions cannot be combined. That cannot come up while there is a
    /// single version; this match is here so that adding a second one does not compile until it
    /// is decided what combining sketches does then.
    pub(crate) fn comparable_to(&self, version: SketchVersion) -> &SetSketch {
        match (self.version, version) {
            (SketchVersion::V1, SketchVersion::V1) => &self.sketch,
        }
    }

    /// Merge another sketch into this one in place.
    pub fn merge(&mut self, other: &Self) {
        self.sketch.merge(other.comparable_to(self.version));
    }

    /// Return a new sketch that is the union of `self` and `other`, consuming `self`.
    pub fn union(mut self, other: &Self) -> Self {
        self.merge(other);
        self
    }

    /// Estimated overlap between two sketches.
    pub fn absolute_overlap(&self, other: &Self) -> f64 {
        self.sketch
            .absolute_overlap(other.comparable_to(self.version))
    }

    /// Confidence interval for the proportion of elements in this sketch
    /// not found in `other`.
    pub fn approx_proportion_not_included(&self, other: &Self) -> (f64, f64) {
        self.sketch
            .approx_proportion_not_included(other.comparable_to(self.version))
    }

    /// Returns the cardinality estimate as an `i64`, truncating toward zero.
    pub fn get_size_approx(&self) -> i64 {
        self.sketch.get_size_approx()
    }

    /// Encodes the sketch as its version, a `:`, and the base64 of the registers as
    /// native-endian `u16`s, e.g. `"V1:AAAA..."`.
    pub fn to_base64(&self) -> String {
        let registers = self.sketch.get_registers();
        let mut res = format!("{}:", self.version).into_bytes();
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

/// Errors that can occur when decoding a [`Sketch`].
#[derive(Debug)]
pub enum SketchDecodeError {
    Base64(base64::DecodeError),
    OddByteCount(usize),
    WrongRegisterCount { expected: usize, actual: usize },
    MissingVersionPrefix,
    UnknownVersion(String),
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
            Self::UnknownVersion(version) => {
                write!(f, "unknown sketch version `{}`", version)
            }
        }
    }
}

impl std::error::Error for SketchDecodeError {}

#[cfg(test)]
mod tests {
    use super::*;

    fn sketch() -> Sketch {
        Sketch::from_registers(SketchVersion::V1, (0..4096).collect()).unwrap()
    }

    #[test]
    fn test_base64_round_trips() {
        let sketch = sketch();
        let encoded = sketch.to_base64();
        assert!(encoded.starts_with("V1:"));
        let decoded = Sketch::from_base64(&encoded).unwrap();
        assert_eq!(decoded.version(), SketchVersion::V1);
        assert_eq!(decoded.registers(), sketch.registers());
    }

    #[test]
    fn test_decoding_requires_a_known_version() {
        let encoded = sketch().to_base64();
        let data = encoded.strip_prefix("V1:").unwrap();
        assert!(matches!(
            Sketch::from_base64(data),
            Err(SketchDecodeError::MissingVersionPrefix)
        ));
        assert!(matches!(
            Sketch::from_base64(&format!("V2:{data}")),
            Err(SketchDecodeError::UnknownVersion(version)) if version == "V2"
        ));
    }

    #[test]
    fn test_register_count_is_checked() {
        assert!(matches!(
            Sketch::from_registers(SketchVersion::V1, vec![0; 4095]),
            Err(SketchDecodeError::WrongRegisterCount {
                expected: 4096,
                actual: 4095
            })
        ));
    }
}
