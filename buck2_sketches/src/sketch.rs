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

    /// Encodes the sketch as its version, a `:`, and the unpadded base64 of
    /// [`to_bytes`](Self::to_bytes), e.g. `"V1:AAAA..."`.
    pub fn to_base64(&self) -> String {
        let mut encoded = format!("{}:", self.version);
        base64::engine::general_purpose::STANDARD_NO_PAD
            .encode_string(self.to_bytes(), &mut encoded);
        encoded
    }

    /// Decodes what [`to_base64`](Self::to_base64) encodes. Padded base64 is accepted too.
    pub fn from_base64(encoded: &str) -> Result<Self, SketchDecodeError> {
        let (version, data) = encoded
            .split_once(':')
            .ok_or(SketchDecodeError::MissingVersionPrefix)?;
        let bytes = base64::engine::general_purpose::STANDARD_NO_PAD
            .decode(data.trim())
            .map_err(SketchDecodeError::Base64)?;
        Self::from_bytes(version.parse()?, &bytes)
    }

    /// The registers as little-endian `u16`s.
    ///
    /// This and the [`version`](Self::version) make up the binary encoding of a sketch, which
    /// [`from_bytes`](Self::from_bytes) decodes. Send the version as
    /// [`SketchVersion::as_str`], and parse it on the other side.
    pub fn to_bytes(&self) -> Vec<u8> {
        self.registers()
            .iter()
            .flat_map(|register| register.to_le_bytes())
            .collect()
    }

    /// Decodes what [`to_bytes`](Self::to_bytes) encodes for a sketch of the given version.
    pub fn from_bytes(version: SketchVersion, bytes: &[u8]) -> Result<Self, SketchDecodeError> {
        let (registers, []) = bytes.as_chunks::<2>() else {
            return Err(SketchDecodeError::OddByteCount(bytes.len()));
        };
        let registers = registers
            .iter()
            .map(|register| u16::from_le_bytes(*register))
            .collect();
        Self::from_registers(version, registers)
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
    fn test_bytes_round_trip() {
        let sketch = sketch();
        let bytes = sketch.to_bytes();
        assert_eq!(bytes[..6], [0, 0, 1, 0, 2, 0]);
        assert_eq!(bytes[0x0102 * 2..][..2], [0x02, 0x01]);
        let decoded = Sketch::from_bytes(sketch.version().as_str().parse().unwrap(), &bytes);
        assert_eq!(decoded.unwrap().registers(), sketch.registers());

        assert!(matches!(
            Sketch::from_bytes(SketchVersion::V1, &bytes[1..]),
            Err(SketchDecodeError::OddByteCount(8191))
        ));
        assert!(matches!(
            Sketch::from_bytes(SketchVersion::V1, &bytes[2..]),
            Err(SketchDecodeError::WrongRegisterCount {
                expected: 4096,
                actual: 4095
            })
        ));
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
