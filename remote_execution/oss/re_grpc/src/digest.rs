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
use std::fmt::Display;
use std::str::FromStr;
use std::sync::LazyLock;

use anyhow::Context;
use re_grpc_proto::build::bazel::remote::execution::v2::digest_function;
use regex::Regex;

#[derive(Clone, Default, PartialEq, Eq, Hash, Debug)]
pub struct TDigest {
    pub hash: String,
    pub size_in_bytes: i64,
    pub _dot_dot: (),
}

impl Display for TDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.hash, self.size_in_bytes)
    }
}

impl FromStr for TDigest {
    type Err = anyhow::Error;

    fn from_str(digest: &str) -> anyhow::Result<TDigest> {
        static DIGEST_RE: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new("^([0-9a-f]+):([0-9]+)$").expect("Failed to compile digest regex")
        });

        let matches = DIGEST_RE
            .captures(digest)
            .with_context(|| format!("Digest format not valid: {digest}"))?;
        Ok(TDigest {
            hash: matches[1].to_string(),
            size_in_bytes: matches[2].parse::<i64>().with_context(|| {
                format!("Digest size {} could not be parsed as a i64", &matches[2])
            })?,
            ..Default::default()
        })
    }
}

/// A function that digests are computed with. A [`TDigest`] holds a hash and a size and does
/// not say which function produced the hash.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DigestFunction {
    Sha1,
    Sha256,
    Blake3,
}

impl DigestFunction {
    /// The value that names the function in a request. A server tells SHA-1 and SHA-256 by
    /// the length of a hash, and they are left unnamed. A BLAKE3 hash is as long as a SHA-256
    /// one, so the server has to be told.
    pub(crate) fn to_grpc_unless_inferred(self) -> digest_function::Value {
        match self {
            DigestFunction::Sha1 | DigestFunction::Sha256 => digest_function::Value::Unknown,
            DigestFunction::Blake3 => digest_function::Value::Blake3,
        }
    }

    /// The segment that names the function in a `ByteStream` resource name, for a function
    /// that a server does not tell by the length of a hash.
    fn resource_segment(self) -> Option<&'static str> {
        match self {
            DigestFunction::Sha1 | DigestFunction::Sha256 => None,
            DigestFunction::Blake3 => Some("blake3"),
        }
    }
}

/// The digest functions of a build: at most one per hash length, which is how the function of
/// a digest is told from its hash.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DigestFunctions {
    hex40: Option<DigestFunction>,
    hex64: Option<DigestFunction>,
}

impl DigestFunctions {
    /// Of two functions with hashes of one length, the first is kept.
    pub fn new(functions: impl IntoIterator<Item = DigestFunction>) -> Self {
        let mut this = Self::default();
        for function in functions {
            let slot = match function {
                DigestFunction::Sha1 => &mut this.hex40,
                DigestFunction::Sha256 | DigestFunction::Blake3 => &mut this.hex64,
            };
            slot.get_or_insert(function);
        }
        this
    }

    /// The function `digest` was computed with, if its hash has the length of a known one.
    pub(crate) fn of(self, digest: &TDigest) -> Option<DigestFunction> {
        match digest.hash.len() {
            40 => self.hex40,
            64 => self.hex64,
            _ => None,
        }
    }

    /// The part of a `ByteStream` resource name that says which blob it is:
    /// `[compressed-]blobs/{compressor/}{digest_function/}{hash}/{size}`.
    pub(crate) fn blob_resource(self, compressor: Option<&str>, digest: &TDigest) -> String {
        let blobs = match compressor {
            Some(compressor) => format!("compressed-blobs/{compressor}"),
            None => "blobs".to_owned(),
        };
        let TDigest {
            hash,
            size_in_bytes,
            ..
        } = digest;
        match self.of(digest).and_then(DigestFunction::resource_segment) {
            Some(function) => format!("{blobs}/{function}/{hash}/{size_in_bytes}"),
            None => format!("{blobs}/{hash}/{size_in_bytes}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn digest(hash_len: usize) -> TDigest {
        TDigest {
            hash: "a".repeat(hash_len),
            size_in_bytes: 3,
            ..Default::default()
        }
    }

    #[test]
    fn test_only_a_function_that_a_server_cannot_infer_is_named() {
        let unnamed = digest_function::Value::Unknown;
        assert_eq!(DigestFunction::Sha1.to_grpc_unless_inferred(), unnamed);
        assert_eq!(DigestFunction::Sha256.to_grpc_unless_inferred(), unnamed);
        assert_eq!(
            DigestFunction::Blake3.to_grpc_unless_inferred(),
            digest_function::Value::Blake3
        );
    }

    #[test]
    fn test_the_function_of_a_digest_is_told_by_the_length_of_its_hash() {
        let functions = DigestFunctions::new([DigestFunction::Blake3, DigestFunction::Sha1]);
        assert_eq!(functions.of(&digest(64)), Some(DigestFunction::Blake3));
        assert_eq!(functions.of(&digest(40)), Some(DigestFunction::Sha1));
        assert_eq!(functions.of(&digest(8)), None);
    }

    #[test]
    fn test_the_first_function_of_a_hash_length_is_kept() {
        let functions = DigestFunctions::new([DigestFunction::Sha256, DigestFunction::Blake3]);
        assert_eq!(functions.of(&digest(64)), Some(DigestFunction::Sha256));
        assert_eq!(functions.of(&digest(40)), None);
    }

    #[test]
    fn test_blob_resource_names_blake3_only() {
        let hash = "a".repeat(64);
        let sha256 = DigestFunctions::new([DigestFunction::Sha256]);
        let blake3 = DigestFunctions::new([DigestFunction::Blake3, DigestFunction::Sha1]);

        assert_eq!(
            sha256.blob_resource(None, &digest(64)),
            format!("blobs/{hash}/3")
        );
        assert_eq!(
            sha256.blob_resource(Some("zstd"), &digest(64)),
            format!("compressed-blobs/zstd/{hash}/3")
        );
        assert_eq!(
            blake3.blob_resource(None, &digest(64)),
            format!("blobs/blake3/{hash}/3")
        );
        assert_eq!(
            blake3.blob_resource(Some("zstd"), &digest(64)),
            format!("compressed-blobs/zstd/blake3/{hash}/3")
        );
        assert_eq!(
            blake3.blob_resource(None, &digest(40)),
            format!("blobs/{}/3", "a".repeat(40))
        );
    }

    /// Only `<lowercase hex>:<decimal>` parses.
    #[test]
    fn test_from_str_rejects_junk_around_the_digest() {
        assert!("XYZabc:12:junk".parse::<TDigest>().is_err());
        assert!("ABCDEF0123:5".parse::<TDigest>().is_err());
        let digest: TDigest = "abc:12".parse().unwrap();
        assert_eq!(digest.hash, "abc");
        assert_eq!(digest.size_in_bytes, 12);
    }
}
