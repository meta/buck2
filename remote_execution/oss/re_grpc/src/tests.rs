/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! Tests of the client against a server, over gRPC.

use std::collections::HashSet;

use buck2_re_configuration::Buck2OssReConfiguration;
use futures::TryStreamExt;
use prost::Message;
use re_grpc_proto::build::bazel::remote::execution::v2::BatchReadBlobsRequest;
use re_grpc_proto::build::bazel::remote::execution::v2::BatchUpdateBlobsRequest;
use re_grpc_proto::build::bazel::remote::execution::v2::Digest;
use re_grpc_proto::build::bazel::remote::execution::v2::ExecuteRequest as GExecuteRequest;
use re_grpc_proto::build::bazel::remote::execution::v2::FindMissingBlobsRequest;
use re_grpc_proto::build::bazel::remote::execution::v2::GetActionResultRequest;
use re_grpc_proto::build::bazel::remote::execution::v2::UpdateActionResultRequest;
use re_grpc_proto::build::bazel::remote::execution::v2::digest_function;
use re_grpc_proto::google::bytestream::ReadRequest;
use re_grpc_proto::google::bytestream::WriteRequest;

use crate::client::REClient;
use crate::client::REClientBuilder;
use crate::digest::DigestFunction;
use crate::digest::DigestFunctions;
use crate::digest::TDigest;
use crate::metadata::RemoteExecutionMetadata;
use crate::request::ActionResultRequest;
use crate::request::DownloadRequest;
use crate::request::ExecuteRequest;
use crate::request::GetDigestsTtlRequest;
use crate::request::InlinedBlobWithDigest;
use crate::request::UploadRequest;
use crate::request::WriteActionResultRequest;
use crate::testing::FakeServer;
use crate::testing::digest_of;

/// Blobs smaller than this go in a batch, and others in a stream.
const BATCH: usize = 1024;

const UNNAMED: i32 = digest_function::Value::Unknown as i32;
const BLAKE3: i32 = digest_function::Value::Blake3 as i32;

/// A client of `server` for a build that digests with `functions`.
async fn connect(
    server: &FakeServer,
    functions: impl IntoIterator<Item = DigestFunction>,
) -> anyhow::Result<REClient> {
    let address = server.serve().await;
    let opts = Buck2OssReConfiguration {
        cas_address: Some(address.clone()),
        engine_address: Some(address.clone()),
        action_cache_address: Some(address),
        instance_name: Some("main".to_owned()),
        max_total_batch_size: Some(BATCH),
        max_decoding_message_size: Some(4 << 20),
        ..Default::default()
    };
    REClientBuilder::build_and_connect(&opts, DigestFunctions::new(functions)).await
}

async fn upload(client: &REClient, blobs: &[(&[u8], &TDigest)]) -> anyhow::Result<()> {
    let blobs = blobs
        .iter()
        .map(|(blob, digest)| InlinedBlobWithDigest {
            blob: blob.to_vec(),
            digest: (*digest).clone(),
            ..Default::default()
        })
        .collect();
    let request = UploadRequest {
        inlined_blobs_with_digest: Some(blobs),
        ..Default::default()
    };
    client
        .upload(&RemoteExecutionMetadata::default(), request)
        .await?;
    Ok(())
}

/// The blobs of `digests`, as the server has them, in that order.
async fn download(client: &REClient, digests: &[&TDigest]) -> anyhow::Result<Vec<Vec<u8>>> {
    let request = DownloadRequest {
        inlined_digests: Some(digests.iter().map(|digest| (*digest).clone()).collect()),
        ..Default::default()
    };
    let response = client
        .download(&RemoteExecutionMetadata::default(), request)
        .await?;
    let blobs = response.inlined_blobs.unwrap_or_default();
    Ok(blobs.into_iter().map(|blob| blob.blob).collect())
}

/// Those of `digests` that the server says it does not have.
async fn missing(client: &REClient, digests: &[&TDigest]) -> anyhow::Result<HashSet<TDigest>> {
    let request = GetDigestsTtlRequest {
        digests: digests.iter().map(|digest| (*digest).clone()).collect(),
        ..Default::default()
    };
    let response = client
        .get_digests_ttl(&RemoteExecutionMetadata::default(), request)
        .await?;
    let missing = response.digests_with_ttl.into_iter();
    Ok(missing
        .filter(|digest| digest.ttl == 0)
        .map(|digest| digest.digest)
        .collect())
}

/// A blob that goes in a batch and one that goes in a stream, with their digests.
struct Blobs {
    small: Vec<u8>,
    small_digest: TDigest,
    large: Vec<u8>,
    large_digest: TDigest,
}

impl Blobs {
    fn new(function: DigestFunction) -> Self {
        let small = b"small".to_vec();
        let large = vec![7; 4 * BATCH];
        Blobs {
            small_digest: digest_of(function, &small),
            large_digest: digest_of(function, &large),
            small,
            large,
        }
    }
}

/// Makes every call that carries a digest, for a build that digests with `function`: asks
/// for two blobs, stores them and reads them back, stores and reads the result of an action,
/// and executes it.
async fn make_every_call(
    server: &FakeServer,
    client: &REClient,
    function: DigestFunction,
) -> anyhow::Result<Blobs> {
    let blobs = Blobs::new(function);
    let digests = [&blobs.small_digest, &blobs.large_digest];
    let metadata = RemoteExecutionMetadata::default();

    assert_eq!(missing(client, &digests).await?.len(), 2);
    upload(
        client,
        &[
            (&blobs.small, &blobs.small_digest),
            (&blobs.large, &blobs.large_digest),
        ],
    )
    .await?;
    assert_eq!(
        server.blob(function, &blobs.small_digest).as_ref(),
        Some(&blobs.small)
    );
    assert_eq!(
        server.blob(function, &blobs.large_digest).as_ref(),
        Some(&blobs.large)
    );
    assert!(missing(client, &digests).await?.is_empty());
    assert_eq!(
        download(client, &digests).await?,
        [blobs.small.clone(), blobs.large.clone()]
    );

    // The small blob stands for an action: the server only looks for it in the CAS.
    let action = blobs.small_digest.clone();
    let write = WriteActionResultRequest {
        action_digest: action.clone(),
        ..Default::default()
    };
    client.write_action_result(&metadata, &write).await?;
    let read = ActionResultRequest {
        digest: action.clone(),
        ..Default::default()
    };
    client.get_action_result(&metadata, read).await?;
    let execute = ExecuteRequest {
        action_digest: action,
        ..Default::default()
    };
    let progress = client.execute_with_progress(&metadata, execute).await?;
    let progress: Vec<_> = progress.try_collect().await?;
    assert!(progress.iter().any(|p| p.execute_response.is_some()));

    Ok(blobs)
}

/// The value that names the digest function in each request that the server got, by call.
/// A call that the server did not get fails the test.
fn functions_named(server: &FakeServer) -> Vec<(&'static str, Vec<i32>)> {
    fn of<T: Message + Default>(
        server: &FakeServer,
        call: &'static str,
        function: impl Fn(&T) -> i32,
    ) -> (&'static str, Vec<i32>) {
        let requests = server.requests::<T>(call);
        assert!(!requests.is_empty(), "No {call} request");
        (call, requests.iter().map(function).collect())
    }

    vec![
        of(server, "FindMissingBlobs", |r: &FindMissingBlobsRequest| {
            r.digest_function
        }),
        of(server, "BatchUpdateBlobs", |r: &BatchUpdateBlobsRequest| {
            r.digest_function
        }),
        of(server, "BatchReadBlobs", |r: &BatchReadBlobsRequest| {
            r.digest_function
        }),
        of(server, "GetActionResult", |r: &GetActionResultRequest| {
            r.digest_function
        }),
        of(
            server,
            "UpdateActionResult",
            |r: &UpdateActionResultRequest| r.digest_function,
        ),
        of(server, "Execute", |r: &GExecuteRequest| r.digest_function),
    ]
}

/// The names of the `ByteStream` resources that the server was asked to write and to read.
fn resources(server: &FakeServer) -> (Vec<String>, Vec<String>) {
    let written = server.requests::<WriteRequest>("Write").into_iter();
    let read = server.requests::<ReadRequest>("Read").into_iter();
    (
        written.map(|request| request.resource_name).collect(),
        read.map(|request| request.resource_name).collect(),
    )
}

#[tokio::test]
async fn test_a_blake3_build_names_blake3_in_every_request() -> anyhow::Result<()> {
    let server = FakeServer::new(&[DigestFunction::Sha256, DigestFunction::Blake3]);
    let client = connect(&server, [DigestFunction::Blake3]).await?;
    let blobs = make_every_call(&server, &client, DigestFunction::Blake3).await?;

    for (call, functions) in functions_named(&server) {
        assert!(functions.iter().all(|f| *f == BLAKE3), "{call}");
    }

    let blob = format!(
        "blobs/blake3/{}/{}",
        blobs.large_digest.hash, blobs.large_digest.size_in_bytes
    );
    let (written, read) = resources(&server);
    assert!(!written.is_empty());
    for name in written {
        assert!(name.starts_with("main/uploads/"), "{name}");
        assert!(name.ends_with(&format!("/{blob}")), "{name}");
    }
    assert_eq!(read, [format!("main/{blob}")]);
    Ok(())
}

#[tokio::test]
async fn test_sha256_and_sha1_builds_name_no_function() -> anyhow::Result<()> {
    for function in [DigestFunction::Sha256, DigestFunction::Sha1] {
        let server = FakeServer::new(&[DigestFunction::Sha256, DigestFunction::Sha1]);
        let client = connect(&server, [function]).await?;
        let blobs = make_every_call(&server, &client, function).await?;

        for (call, functions) in functions_named(&server) {
            assert!(functions.iter().all(|f| *f == UNNAMED), "{call}");
        }

        let blob = format!(
            "blobs/{}/{}",
            blobs.large_digest.hash, blobs.large_digest.size_in_bytes
        );
        let (written, read) = resources(&server);
        assert!(!written.is_empty());
        for name in written {
            assert!(name.starts_with("main/uploads/"), "{name}");
            assert!(name.ends_with(&format!("/{blob}")), "{name}");
        }
        assert_eq!(read, [format!("main/{blob}")]);
    }
    Ok(())
}

/// The value that names the digest function in each of `requests`, with the length of the
/// hashes that it is about. A request with hashes of two lengths fails the test.
fn functions_and_lengths<T>(
    requests: &[T],
    function: impl Fn(&T) -> i32,
    digests: impl Fn(&T) -> Vec<Digest>,
) -> Vec<(i32, usize)> {
    let of_request = |request: &T| {
        let lengths: HashSet<usize> = digests(request).iter().map(|d| d.hash.len()).collect();
        assert_eq!(lengths.len(), 1, "A request with hashes of two lengths");
        (function(request), lengths.into_iter().next().unwrap())
    };
    let mut all: Vec<_> = requests.iter().map(of_request).collect();
    all.sort();
    all
}

/// A build may have a function per hash length, and a request is about digests of one
/// function. `expected` is, for each kind of request, the value that names the function
/// and the length of the hashes of each of the two requests.
async fn check_two_functions(
    functions: [DigestFunction; 2],
    expected: [(i32, usize); 2],
) -> anyhow::Result<()> {
    let server = FakeServer::new(&functions);
    let client = connect(&server, functions).await?;
    let contents: [&[u8]; 2] = [b"of the first function", b"of the second"];
    let first = digest_of(functions[0], contents[0]);
    let second = digest_of(functions[1], contents[1]);
    let digests = [&first, &second];

    assert_eq!(missing(&client, &digests).await?.len(), 2);
    upload(&client, &[(contents[0], &first), (contents[1], &second)]).await?;
    assert_eq!(server.blob(functions[0], &first).unwrap(), contents[0]);
    assert_eq!(server.blob(functions[1], &second).unwrap(), contents[1]);
    assert_eq!(download(&client, &digests).await?, contents);
    let reversed = download(&client, &[&second, &first]).await?;
    assert_eq!(reversed, [contents[1], contents[0]]);

    let found = server.requests::<FindMissingBlobsRequest>("FindMissingBlobs");
    let found = functions_and_lengths(&found, |r| r.digest_function, |r| r.blob_digests.clone());
    assert_eq!(found, expected, "FindMissingBlobs");

    let updated = server.requests::<BatchUpdateBlobsRequest>("BatchUpdateBlobs");
    let updated = functions_and_lengths(
        &updated,
        |r| r.digest_function,
        |r| r.requests.iter().filter_map(|b| b.digest.clone()).collect(),
    );
    assert_eq!(updated, expected, "BatchUpdateBlobs");

    let read = server.requests::<BatchReadBlobsRequest>("BatchReadBlobs");
    let read = functions_and_lengths(&read[..2], |r| r.digest_function, |r| r.digests.clone());
    assert_eq!(read, expected, "BatchReadBlobs");
    Ok(())
}

#[tokio::test]
async fn test_blobs_of_two_functions_go_in_separate_requests() -> anyhow::Result<()> {
    check_two_functions(
        [DigestFunction::Blake3, DigestFunction::Sha1],
        [(UNNAMED, 40), (BLAKE3, 64)],
    )
    .await?;
    // A server tells both of these by the length of a hash, and tells once for a request.
    check_two_functions(
        [DigestFunction::Sha256, DigestFunction::Sha1],
        [(UNNAMED, 40), (UNNAMED, 64)],
    )
    .await
}
