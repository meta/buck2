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
use std::slice;
use std::str::FromStr;
use std::sync::LazyLock;

use anyhow::Context;
use re_grpc_proto::build::bazel::remote::execution::v2::ServerCapabilities;
use re_grpc_proto::build::bazel::remote::execution::v2::digest_function;
use regex::Regex;
use thiserror::Error;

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
    pub(crate) fn to_grpc(self) -> digest_function::Value {
        match self {
            DigestFunction::Sha1 => digest_function::Value::Sha1,
            DigestFunction::Sha256 => digest_function::Value::Sha256,
            DigestFunction::Blake3 => digest_function::Value::Blake3,
        }
    }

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

/// A server says which digest functions it has, and the function of a digest that the build
/// has for it is not among them.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error(
    "{server} at `{address}` does not support digest function `{function}` (it supports \
     {supported}): {advice}"
)]
pub struct UnsupportedDigestFunction {
    server: &'static str,
    address: String,
    function: &'static str,
    supported: String,
    advice: String,
}

/// A list of names as messages show it.
fn bracketed(names: impl IntoIterator<Item = impl AsRef<str>>) -> String {
    let names: Vec<String> = names
        .into_iter()
        .map(|name| format!("`{}`", name.as_ref()))
        .collect();
    format!("[{}]", names.join(", "))
}

/// The digest functions that a server says it has, for its cache or for the actions that it
/// executes.
#[derive(Clone, Debug, Default)]
pub(crate) struct ServerFunctions {
    /// What the server is to the build, as an error says it.
    server: &'static str,
    address: String,
    /// None when the server does not say: it is then not known to lack any.
    functions: Vec<i32>,
}

impl ServerFunctions {
    /// Those of the cache at `address`, whose capabilities these are.
    pub(crate) fn of_cache(address: &str, capabilities: &ServerCapabilities) -> Self {
        let cache = capabilities.cache_capabilities.as_ref();
        ServerFunctions {
            server: "Remote cache",
            address: address.to_owned(),
            functions: cache.map_or_else(Vec::new, |cache| cache.digest_functions.clone()),
        }
    }

    /// Those that the server at `address`, whose capabilities these are, executes actions
    /// with.
    pub(crate) fn of_execution(address: &str, capabilities: &ServerCapabilities) -> Self {
        let execution = capabilities.execution_capabilities.as_ref();
        let functions = match execution.filter(|execution| execution.exec_enabled) {
            None => &[],
            // Older servers say which one function they execute with.
            Some(execution)
                if execution.digest_functions.is_empty()
                    && execution.digest_function != digest_function::Value::Unknown as i32 =>
            {
                slice::from_ref(&execution.digest_function)
            }
            Some(execution) => execution.digest_functions.as_slice(),
        };
        ServerFunctions {
            server: "Remote execution server",
            address: address.to_owned(),
            functions: functions.to_vec(),
        }
    }

    /// Fails if the server says which digest functions it has and `function` is not among
    /// them.
    pub(crate) fn check(&self, function: DigestFunction) -> Result<(), UnsupportedDigestFunction> {
        let function = function.to_grpc();
        if self.functions.is_empty() || self.functions.contains(&(function as i32)) {
            return Ok(());
        }
        let supported = self.functions.iter().map(|function| {
            digest_function::Value::try_from(*function)
                .map_or_else(|_| function.to_string(), |f| f.as_str_name().to_owned())
        });
        let usable = [
            DigestFunction::Sha256,
            DigestFunction::Sha1,
            DigestFunction::Blake3,
        ]
        .map(DigestFunction::to_grpc);
        let usable: Vec<_> = usable
            .into_iter()
            .filter(|function| self.functions.contains(&(*function as i32)))
            .map(|function| function.as_str_name())
            .collect();
        let setting = "set `digest_algorithms` in the `[buck2]` section of `.buckconfig`";
        let advice = match usable.as_slice() {
            [] => "Buck2 has none of these".to_owned(),
            [only] => format!("{setting} to `{only}`"),
            several => format!("{setting} to one of {}", bracketed(several)),
        };
        Err(UnsupportedDigestFunction {
            server: self.server,
            address: self.address.clone(),
            function: function.as_str_name(),
            supported: bracketed(supported),
            advice,
        })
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
    use re_grpc_proto::build::bazel::remote::execution::v2::CacheCapabilities;
    use re_grpc_proto::build::bazel::remote::execution::v2::ExecutionCapabilities;

    use super::*;

    const SHA1: DigestFunction = DigestFunction::Sha1;
    const SHA256: DigestFunction = DigestFunction::Sha256;
    const BLAKE3: DigestFunction = DigestFunction::Blake3;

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

    fn server(
        cache: &[DigestFunction],
        execution: Option<&[DigestFunction]>,
    ) -> ServerCapabilities {
        let to_grpc = |functions: &[DigestFunction]| -> Vec<i32> {
            functions.iter().map(|f| f.to_grpc() as i32).collect()
        };
        ServerCapabilities {
            cache_capabilities: Some(CacheCapabilities {
                digest_functions: to_grpc(cache),
                ..Default::default()
            }),
            execution_capabilities: execution.map(|functions| ExecutionCapabilities {
                digest_functions: to_grpc(functions),
                exec_enabled: true,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn test_a_cache_is_held_to_the_functions_that_it_lists() {
        let cache = ServerFunctions::of_cache("grpc://cache", &server(&[SHA256, SHA1], None));
        assert_eq!(cache.check(SHA256), Ok(()));
        assert_eq!(cache.check(SHA1), Ok(()));
        assert_eq!(
            cache.check(BLAKE3).unwrap_err().to_string(),
            "Remote cache at `grpc://cache` does not support digest function `BLAKE3` (it \
             supports [`SHA256`, `SHA1`]): set `digest_algorithms` in the `[buck2]` section of \
             `.buckconfig` to one of [`SHA256`, `SHA1`]"
        );

        // Of the functions of a server, only those that Buck2 has are of use.
        let mut others = server(&[], None);
        let listed = &mut others.cache_capabilities.as_mut().unwrap().digest_functions;
        *listed = vec![
            digest_function::Value::Md5 as i32,
            digest_function::Value::Sha256 as i32,
        ];
        let cache = ServerFunctions::of_cache("grpc://cache", &others);
        let error = cache.check(BLAKE3).unwrap_err().to_string();
        assert!(error.contains("supports [`MD5`, `SHA256`]"), "{error}");
        assert!(error.ends_with("`.buckconfig` to `SHA256`"), "{error}");
        let listed = &mut others.cache_capabilities.as_mut().unwrap().digest_functions;
        *listed = vec![digest_function::Value::Md5 as i32];
        let cache = ServerFunctions::of_cache("grpc://cache", &others);
        let error = cache.check(BLAKE3).unwrap_err().to_string();
        assert!(error.ends_with("Buck2 has none of these"), "{error}");
    }

    #[test]
    fn test_a_server_that_does_not_say_what_it_has_is_not_held_to_anything() {
        let lists_none = ServerFunctions::of_cache("grpc://cache", &server(&[], None));
        assert_eq!(lists_none.check(BLAKE3), Ok(()));
        let no_cache = ServerFunctions::of_cache("grpc://cache", &ServerCapabilities::default());
        assert_eq!(no_cache.check(BLAKE3), Ok(()));
        assert_eq!(ServerFunctions::default().check(BLAKE3), Ok(()));

        let execution = |server: &ServerCapabilities| {
            ServerFunctions::of_execution("grpc://engine", server).check(BLAKE3)
        };
        assert_eq!(execution(&server(&[SHA256], Some(&[]))), Ok(()));
        assert_eq!(execution(&server(&[SHA256], None)), Ok(()));
        // A server that does not execute is not asked to.
        let mut disabled = server(&[BLAKE3], Some(&[SHA256]));
        disabled
            .execution_capabilities
            .as_mut()
            .unwrap()
            .exec_enabled = false;
        assert_eq!(execution(&disabled), Ok(()));
    }

    #[test]
    fn test_a_server_is_held_to_the_functions_that_it_executes_with() {
        let execution = |server: &ServerCapabilities| {
            ServerFunctions::of_execution("grpc://engine", server).check(BLAKE3)
        };

        // What its cache has does not count.
        let error = execution(&server(&[BLAKE3], Some(&[SHA256]))).unwrap_err();
        assert_eq!(
            error.to_string(),
            "Remote execution server at `grpc://engine` does not support digest function \
             `BLAKE3` (it supports [`SHA256`]): set `digest_algorithms` in the `[buck2]` \
             section of `.buckconfig` to `SHA256`"
        );
        assert_eq!(
            execution(&server(&[SHA256], Some(&[SHA256, BLAKE3]))),
            Ok(())
        );

        // A server that executes with one function says so in a field of its own, which
        // counts when it lists none.
        let mut one_function = server(&[BLAKE3], Some(&[]));
        let capabilities = one_function.execution_capabilities.as_mut().unwrap();
        capabilities.digest_function = SHA256.to_grpc() as i32;
        assert!(execution(&one_function).is_err());
        let capabilities = one_function.execution_capabilities.as_mut().unwrap();
        capabilities.digest_functions = vec![SHA256.to_grpc() as i32, BLAKE3.to_grpc() as i32];
        assert_eq!(execution(&one_function), Ok(()));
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
