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
//! first is made here, so that none is made without the second.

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

use crate::client::Compressor;
use crate::digest::DigestFunction;
use crate::digest::DigestFunctions;
use crate::digest::TDigest;

pub(crate) fn tdigest_to(tdigest: &TDigest) -> Digest {
    Digest {
        hash: tdigest.hash.clone(),
        size_bytes: tdigest.size_in_bytes,
    }
}

pub(crate) struct BlobNames {
    instance_name: Option<String>,
    digest_functions: DigestFunctions,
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
        }
    }

    fn instance_name(&self) -> String {
        self.instance_name.clone().unwrap_or_default()
    }

    /// The value of the field that names the digest function in a request about digests of
    /// `function`. A digest of no function of the build is left to the server to tell.
    fn field(function: Option<DigestFunction>) -> i32 {
        let function = function.map_or(digest_function::Value::Unknown, |function| {
            function.to_grpc_unless_inferred()
        });
        function as i32
    }

    fn digest_function(&self, digest: &TDigest) -> i32 {
        Self::field(self.digest_functions.of(digest))
    }

    pub(crate) fn get_capabilities(&self) -> GetCapabilitiesRequest {
        GetCapabilitiesRequest {
            instance_name: self.instance_name(),
        }
    }

    /// A request for the result of `action`, which asks for nothing inline.
    pub(crate) fn get_action_result(&self, action: &TDigest) -> GetActionResultRequest {
        GetActionResultRequest {
            instance_name: self.instance_name(),
            action_digest: Some(tdigest_to(action)),
            digest_function: self.digest_function(action),
            ..Default::default()
        }
    }

    /// A request to keep a result of `action`, which is yet to say the result.
    pub(crate) fn update_action_result(&self, action: &TDigest) -> UpdateActionResultRequest {
        UpdateActionResultRequest {
            instance_name: self.instance_name(),
            action_digest: Some(tdigest_to(action)),
            action_result: None,
            results_cache_policy: None,
            digest_function: self.digest_function(action),
        }
    }

    /// A request to execute `action`, with no policies.
    pub(crate) fn execute(&self, action: &TDigest) -> ExecuteRequest {
        ExecuteRequest {
            instance_name: self.instance_name(),
            action_digest: Some(tdigest_to(action)),
            digest_function: self.digest_function(action),
            ..Default::default()
        }
    }

    /// Groups what requests are to carry by digest function: a request is about digests of
    /// one function. The groups, and the blobs of a group, are in the order they came in.
    pub(crate) fn by_digest_function<T>(
        &self,
        blobs: impl IntoIterator<Item = T>,
        digest: impl Fn(&T) -> &TDigest,
    ) -> Vec<(NamedFunction, Vec<T>)> {
        let mut groups: Vec<(Option<DigestFunction>, Vec<T>)> = Vec::new();
        for blob in blobs {
            let function = self.digest_functions.of(digest(&blob));
            match groups.iter_mut().find(|(of, _)| *of == function) {
                Some((_, group)) => group.push(blob),
                None => groups.push((function, vec![blob])),
            }
        }
        let groups = groups.into_iter();
        groups
            .map(|(function, group)| (NamedFunction(Self::field(function)), group))
            .collect()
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

    fn blob_resource(&self, compressor: Option<Compressor>, digest: &TDigest) -> String {
        self.digest_functions
            .blob_resource(compressor.as_ref().map(Compressor::name), digest)
    }

    /// The `ByteStream` resource to read the blob from.
    pub(crate) fn read_resource(&self, compressor: Option<Compressor>, digest: &TDigest) -> String {
        format!(
            "{}{}",
            self.resource_prefix(),
            self.blob_resource(compressor, digest),
        )
    }

    /// A `ByteStream` resource to write the blob to, with a UUID of its own.
    pub(crate) fn write_resource(
        &self,
        compressor: Option<Compressor>,
        digest: &TDigest,
    ) -> String {
        format!(
            "{}uploads/{}/{}",
            self.resource_prefix(),
            uuid::Uuid::new_v4(),
            self.blob_resource(compressor, digest),
        )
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
    use super::*;

    #[test]
    fn test_resource_names_of_a_blake3_blob() {
        let functions = DigestFunctions::new([DigestFunction::Blake3]);
        let names = BlobNames::new(Some("instance".to_owned()), functions);
        let digest = TDigest {
            hash: "a".repeat(64),
            size_in_bytes: 3,
            ..Default::default()
        };
        let blob = format!("blake3/{}/3", digest.hash);

        assert_eq!(
            names.read_resource(None, &digest),
            format!("instance/blobs/{blob}")
        );
        assert_eq!(
            names.read_resource(Some(Compressor::Zstd), &digest),
            format!("instance/compressed-blobs/zstd/{blob}")
        );
        let written = names.write_resource(None, &digest);
        assert!(written.starts_with("instance/uploads/"), "{written}");
        assert!(written.ends_with(&format!("/blobs/{blob}")), "{written}");
        let written = names.write_resource(Some(Compressor::Zstd), &digest);
        assert!(
            written.ends_with(&format!("/compressed-blobs/zstd/{blob}")),
            "{written}"
        );
    }

    #[test]
    fn test_blobs_are_grouped_by_function_in_the_order_they_came_in() {
        let functions = DigestFunctions::new([DigestFunction::Sha256, DigestFunction::Sha1]);
        let names = BlobNames::new(None, functions);
        let digest = |hash_len: usize, size_in_bytes| TDigest {
            hash: "a".repeat(hash_len),
            size_in_bytes,
            ..Default::default()
        };
        let digests = [digest(40, 1), digest(64, 2), digest(40, 3), digest(8, 4)];

        let groups = names.by_digest_function(&digests, |digest| *digest);
        let sizes = |group: &Vec<&TDigest>| -> Vec<i64> {
            group.iter().map(|digest| digest.size_in_bytes).collect()
        };
        let groups: Vec<Vec<i64>> = groups.iter().map(|(_, group)| sizes(group)).collect();
        assert_eq!(groups, [vec![1, 3], vec![2], vec![4]]);
    }
}
