/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! What requests say of blobs besides their digests: the instance of the server that they are
//! in, and the function that their digests were computed with. Every request that says the
//! first is made here, so that none is made without the second, and none for a function that
//! the server it goes to says it does not have.

use re_grpc_proto::build::bazel::remote::execution::v2::ActionResult;
use re_grpc_proto::build::bazel::remote::execution::v2::BatchReadBlobsRequest;
use re_grpc_proto::build::bazel::remote::execution::v2::BatchUpdateBlobsRequest;
use re_grpc_proto::build::bazel::remote::execution::v2::Digest;
use re_grpc_proto::build::bazel::remote::execution::v2::ExecuteRequest;
use re_grpc_proto::build::bazel::remote::execution::v2::FindMissingBlobsRequest;
use re_grpc_proto::build::bazel::remote::execution::v2::GetActionResultRequest;
use re_grpc_proto::build::bazel::remote::execution::v2::GetCapabilitiesRequest;
use re_grpc_proto::build::bazel::remote::execution::v2::UpdateActionResultRequest;
use re_grpc_proto::build::bazel::remote::execution::v2::batch_update_blobs_request::Request;
use re_grpc_proto::build::bazel::remote::execution::v2::digest_function;
use uuid::Uuid;

use crate::client::Compressor;
use crate::digest::DigestFunction;
use crate::digest::DigestFunctions;
use crate::digest::ServerFunctions;
use crate::digest::TDigest;
use crate::digest::UnsupportedDigestFunction;

pub(crate) fn tdigest_to(tdigest: &TDigest) -> Digest {
    Digest {
        hash: tdigest.hash.clone(),
        size_bytes: tdigest.size_in_bytes,
    }
}

pub(crate) struct BlobNames {
    instance_name: Option<String>,
    digest_functions: DigestFunctions,
    servers: Servers,
}

/// What the servers that requests go to say of the digest functions that they have.
#[derive(Default)]
pub(crate) struct Servers {
    pub(crate) cas: ServerFunctions,
    pub(crate) action_cache: ServerFunctions,
    pub(crate) execution: ServerFunctions,
}

/// The digest function of the blobs that [`BlobNames::by_digest_function`] put together, as
/// the request about them is to name it.
#[derive(Clone, Copy)]
pub(crate) struct NamedFunction(i32);

impl BlobNames {
    pub(crate) fn new(instance_name: Option<String>, digest_functions: DigestFunctions) -> Self {
        BlobNames {
            instance_name,
            digest_functions,
            servers: Servers::default(),
        }
    }

    pub(crate) fn with_servers(self, servers: Servers) -> Self {
        BlobNames { servers, ..self }
    }

    fn instance_name(&self) -> String {
        self.instance_name.clone().unwrap_or_default()
    }

    /// The value of the field that names the digest function in a request about digests of
    /// `function`. A digest of no function of the build is left to the server to tell.
    fn field(function: Option<DigestFunction>) -> i32 {
        function.map_or(digest_function::Value::Unknown, DigestFunction::to_grpc) as i32
    }

    /// The value of the field that names the digest function in a request to `server` about
    /// `digest`. Fails if the server says that it does not have the function.
    fn digest_function(
        &self,
        server: &ServerFunctions,
        digest: &TDigest,
    ) -> Result<i32, UnsupportedDigestFunction> {
        let function = self.digest_functions.of(digest);
        if let Some(function) = function {
            server.check(function)?;
        }
        Ok(Self::field(function))
    }

    pub(crate) fn get_capabilities(&self) -> GetCapabilitiesRequest {
        GetCapabilitiesRequest {
            instance_name: self.instance_name(),
        }
    }

    /// A request for the result of `action`, which asks for nothing inline.
    pub(crate) fn get_action_result(
        &self,
        action: &TDigest,
    ) -> Result<GetActionResultRequest, UnsupportedDigestFunction> {
        Ok(GetActionResultRequest {
            instance_name: self.instance_name(),
            action_digest: Some(tdigest_to(action)),
            digest_function: self.digest_function(&self.servers.action_cache, action)?,
            ..Default::default()
        })
    }

    /// A request to keep `result` as the result of `action`.
    pub(crate) fn update_action_result(
        &self,
        action: &TDigest,
        result: ActionResult,
    ) -> Result<UpdateActionResultRequest, UnsupportedDigestFunction> {
        Ok(UpdateActionResultRequest {
            instance_name: self.instance_name(),
            action_digest: Some(tdigest_to(action)),
            action_result: Some(result),
            results_cache_policy: None,
            digest_function: self.digest_function(&self.servers.action_cache, action)?,
        })
    }

    /// A request to execute `action`, with no policies.
    pub(crate) fn execute(
        &self,
        action: &TDigest,
    ) -> Result<ExecuteRequest, UnsupportedDigestFunction> {
        Ok(ExecuteRequest {
            instance_name: self.instance_name(),
            action_digest: Some(tdigest_to(action)),
            digest_function: self.digest_function(&self.servers.execution, action)?,
            ..Default::default()
        })
    }

    /// Whether the CAS may hold the blob of `digest`: it does not say that it lacks the function.
    pub(crate) fn cas_may_hold(&self, digest: &TDigest) -> bool {
        let function = self.digest_functions.of(digest);
        function.is_none_or(|function| self.servers.cas.check(function).is_ok())
    }

    /// Groups what requests to the CAS are to carry by digest function: a request is about
    /// digests of one function. The groups, and the blobs of a group, are in the order they
    /// came in. Fails if the CAS says that it does not have the function of one of them.
    pub(crate) fn by_digest_function<T>(
        &self,
        blobs: impl IntoIterator<Item = T>,
        digest: impl Fn(&T) -> &TDigest,
    ) -> Result<Vec<(NamedFunction, Vec<T>)>, UnsupportedDigestFunction> {
        let mut groups: Vec<(Option<DigestFunction>, Vec<T>)> = Vec::new();
        for blob in blobs {
            let function = self.digest_functions.of(digest(&blob));
            match groups.iter_mut().find(|(of, _)| *of == function) {
                Some((_, group)) => group.push(blob),
                None => {
                    if let Some(function) = function {
                        self.servers.cas.check(function)?;
                    }
                    groups.push((function, vec![blob]));
                }
            }
        }
        let groups = groups.into_iter();
        Ok(groups
            .map(|(function, group)| (NamedFunction(Self::field(function)), group))
            .collect())
    }

    pub(crate) fn find_missing_blobs(
        &self,
        function: NamedFunction,
        blob_digests: Vec<Digest>,
    ) -> FindMissingBlobsRequest {
        FindMissingBlobsRequest {
            instance_name: self.instance_name(),
            blob_digests,
            digest_function: function.0,
        }
    }

    pub(crate) fn batch_update_blobs(
        &self,
        function: NamedFunction,
        requests: Vec<Request>,
    ) -> BatchUpdateBlobsRequest {
        BatchUpdateBlobsRequest {
            instance_name: self.instance_name(),
            requests,
            digest_function: function.0,
        }
    }

    pub(crate) fn batch_read_blobs(
        &self,
        function: NamedFunction,
        digests: Vec<Digest>,
        acceptable_compressors: Vec<i32>,
    ) -> BatchReadBlobsRequest {
        BatchReadBlobsRequest {
            instance_name: self.instance_name(),
            digests,
            acceptable_compressors,
            digest_function: function.0,
        }
    }

    fn resource_prefix(&self) -> String {
        match &self.instance_name {
            Some(instance_name) => format!("{instance_name}/"),
            None => String::new(),
        }
    }

    /// The part of a resource name that says which blob of the CAS it is. Fails if the CAS
    /// says that it does not have the function of `digest`.
    fn blob_resource(
        &self,
        compressor: Option<Compressor>,
        digest: &TDigest,
    ) -> Result<String, UnsupportedDigestFunction> {
        if let Some(function) = self.digest_functions.of(digest) {
            self.servers.cas.check(function)?;
        }
        let compressor = compressor.as_ref().map(Compressor::name);
        Ok(self.digest_functions.blob_resource(compressor, digest))
    }

    pub(crate) fn read_digest_function(&self, digest: &TDigest) -> Option<DigestFunction> {
        self.digest_functions.of(digest).or_else(|| {
            // Resource names without a digest function use the standard hashes by length.
            DigestFunctions::new([DigestFunction::Sha1, DigestFunction::Sha256]).of(digest)
        })
    }

    /// The `ByteStream` resource to read the blob from.
    pub(crate) fn read_resource(
        &self,
        compressor: Option<Compressor>,
        digest: &TDigest,
    ) -> Result<String, UnsupportedDigestFunction> {
        let blob = self.blob_resource(compressor, digest)?;
        Ok(format!("{}{blob}", self.resource_prefix()))
    }

    /// A `ByteStream` resource to write the blob to, with a UUID of its own.
    pub(crate) fn write_resource(
        &self,
        compressor: Option<Compressor>,
        digest: &TDigest,
    ) -> Result<String, UnsupportedDigestFunction> {
        let blob = self.blob_resource(compressor, digest)?;
        Ok(format!(
            "{}uploads/{}/{blob}",
            self.resource_prefix(),
            Uuid::new_v4(),
        ))
    }
}

#[cfg(test)]
impl BlobNames {
    /// The names of a build that digests with SHA-256.
    pub(crate) fn sha256(instance_name: Option<&str>) -> Self {
        Self::new(
            instance_name.map(str::to_owned),
            DigestFunctions::new([DigestFunction::Sha256]),
        )
    }
}

#[cfg(test)]
mod tests {
    use re_grpc_proto::build::bazel::remote::execution::v2::CacheCapabilities;
    use re_grpc_proto::build::bazel::remote::execution::v2::ExecutionCapabilities;
    use re_grpc_proto::build::bazel::remote::execution::v2::ServerCapabilities;

    use super::*;

    fn digest(hash_len: usize, size_in_bytes: i64) -> TDigest {
        TDigest {
            hash: "a".repeat(hash_len),
            size_in_bytes,
            ..Default::default()
        }
    }

    #[test]
    fn test_resource_names_of_a_blake3_blob() {
        let functions = DigestFunctions::new([DigestFunction::Blake3]);
        let names = BlobNames::new(Some("instance".to_owned()), functions);
        let digest = digest(64, 3);
        let blob = format!("blake3/{}/3", digest.hash);

        assert_eq!(
            names.read_resource(None, &digest).unwrap(),
            format!("instance/blobs/{blob}")
        );
        assert_eq!(
            names
                .read_resource(Some(Compressor::Zstd), &digest)
                .unwrap(),
            format!("instance/compressed-blobs/zstd/{blob}")
        );
        let written = names.write_resource(None, &digest).unwrap();
        assert!(written.starts_with("instance/uploads/"), "{written}");
        assert!(written.ends_with(&format!("/blobs/{blob}")), "{written}");
        let written = names.write_resource(Some(Compressor::Zstd), &digest);
        let written = written.unwrap();
        assert!(
            written.ends_with(&format!("/compressed-blobs/zstd/{blob}")),
            "{written}"
        );
    }

    #[test]
    fn test_blobs_are_grouped_by_function_in_the_order_they_came_in() {
        let functions = DigestFunctions::new([DigestFunction::Blake3, DigestFunction::Sha1]);
        let names = BlobNames::new(None, functions);
        let digests = [digest(40, 1), digest(64, 2), digest(40, 3), digest(8, 4)];

        let groups = names.by_digest_function(&digests, |digest| *digest);
        let groups = groups.unwrap();
        let sizes = |group: &Vec<&TDigest>| -> Vec<i64> {
            group.iter().map(|digest| digest.size_in_bytes).collect()
        };
        let sizes: Vec<Vec<i64>> = groups.iter().map(|(_, group)| sizes(group)).collect();
        assert_eq!(sizes, [vec![1, 3], vec![2], vec![4]]);
        let named: Vec<i32> = groups.iter().map(|(function, _)| function.0).collect();
        let sha1 = digest_function::Value::Sha1 as i32;
        let blake3 = digest_function::Value::Blake3 as i32;
        let unnamed = digest_function::Value::Unknown as i32;
        assert_eq!(named, [sha1, blake3, unnamed]);
    }

    fn to_grpc(functions: &[DigestFunction]) -> Vec<i32> {
        functions.iter().map(|f| f.to_grpc() as i32).collect()
    }

    /// What a cache at `address` that lists `functions` says of the functions it has.
    fn cache(address: &str, functions: &[DigestFunction]) -> ServerFunctions {
        let capabilities = ServerCapabilities {
            cache_capabilities: Some(CacheCapabilities {
                digest_functions: to_grpc(functions),
                ..Default::default()
            }),
            ..Default::default()
        };
        ServerFunctions::of_cache(address, &capabilities)
    }

    /// What an engine that executes with `functions` says of them.
    fn engine(functions: &[DigestFunction]) -> ServerFunctions {
        let capabilities = ServerCapabilities {
            execution_capabilities: Some(ExecutionCapabilities {
                digest_functions: to_grpc(functions),
                exec_enabled: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        ServerFunctions::of_execution("grpc://engine", &capabilities)
    }

    /// A request is refused for the function of its own digests and by what its own server
    /// says, whatever the other functions of the build and the other servers.
    #[test]
    fn test_no_request_is_made_for_a_function_that_its_server_does_not_have() {
        let functions = DigestFunctions::new([DigestFunction::Sha1, DigestFunction::Sha256]);
        let (sha1, sha256, other) = (digest(40, 1), digest(64, 2), digest(8, 3));
        let names = BlobNames::new(None, functions).with_servers(Servers {
            cas: cache("grpc://cas", &[DigestFunction::Sha256]),
            action_cache: cache("grpc://ac", &[DigestFunction::Sha1]),
            execution: engine(&[DigestFunction::Sha256]),
        });
        let refused_by = |error: UnsupportedDigestFunction, server: &str, function: &str| {
            let error = error.to_string();
            assert!(error.contains(server), "{error}");
            assert!(error.contains(function), "{error}");
        };

        // The CAS.
        assert!(names.cas_may_hold(&sha256) && names.cas_may_hold(&other));
        assert!(!names.cas_may_hold(&sha1));
        assert!(names.by_digest_function([&sha256, &other], |d| *d).is_ok());
        assert!(names.read_resource(None, &sha256).is_ok());
        assert!(names.write_resource(None, &other).is_ok());
        let error = names.by_digest_function([&sha256, &sha1], |d| *d).err();
        refused_by(error.unwrap(), "Remote cache at `grpc://cas`", "`SHA1`");
        let error = names.read_resource(None, &sha1).unwrap_err();
        refused_by(error, "Remote cache at `grpc://cas`", "`SHA1`");
        let error = names.write_resource(None, &sha1).unwrap_err();
        refused_by(error, "Remote cache at `grpc://cas`", "`SHA1`");

        // The action cache.
        assert!(names.get_action_result(&sha1).is_ok());
        assert!(names.get_action_result(&other).is_ok());
        let error = names.get_action_result(&sha256).unwrap_err();
        refused_by(error, "Remote cache at `grpc://ac`", "`SHA256`");
        let result = ActionResult::default();
        assert!(names.update_action_result(&sha1, result.clone()).is_ok());
        let error = names.update_action_result(&sha256, result).unwrap_err();
        refused_by(error, "Remote cache at `grpc://ac`", "`SHA256`");

        // The engine.
        assert!(names.execute(&sha256).is_ok());
        assert!(names.execute(&other).is_ok());
        let error = names.execute(&sha1).unwrap_err();
        refused_by(
            error,
            "Remote execution server at `grpc://engine`",
            "`SHA1`",
        );
    }

    #[test]
    fn test_servers_that_do_not_say_what_they_have_get_every_request() {
        let functions = DigestFunctions::new([DigestFunction::Blake3, DigestFunction::Sha1]);
        let names = BlobNames::new(None, functions);
        for digest in [digest(40, 1), digest(64, 2)] {
            assert!(names.cas_may_hold(&digest));
            assert!(names.by_digest_function([&digest], |d| *d).is_ok());
            assert!(names.read_resource(None, &digest).is_ok());
            assert!(names.get_action_result(&digest).is_ok());
            assert!(names.execute(&digest).is_ok());
        }
    }
}
