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
use std::time::Duration;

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
use crate::digest::UnsupportedDigestFunction;
use crate::error::REClientError;
use crate::error::TCode;
use crate::metadata::RemoteExecutionMetadata;
use crate::request::ActionResultRequest;
use crate::request::DownloadRequest;
use crate::request::ExecuteRequest;
use crate::request::GetDigestsTtlRequest;
use crate::request::InlinedBlobWithDigest;
use crate::request::NamedDigest;
use crate::request::NamedDigestWithPermissions;
use crate::request::UploadRequest;
use crate::request::WriteActionResultRequest;
use crate::testing::FakeServer;
use crate::testing::digest_of;

/// Blobs smaller than this go in a batch, and others in a stream.
const BATCH: usize = 1024;

const SHA1: i32 = digest_function::Value::Sha1 as i32;
const SHA256: i32 = digest_function::Value::Sha256 as i32;
const BLAKE3: i32 = digest_function::Value::Blake3 as i32;

/// A client of `server` for a build that digests with `functions`.
async fn connect(
    server: &FakeServer,
    functions: impl IntoIterator<Item = DigestFunction>,
) -> anyhow::Result<REClient> {
    let address = server.serve().await;
    connect_to(&address, &address, &address, functions).await
}

/// The configuration of a client of the engine, the CAS and the action cache at these
/// addresses.
fn options(engine: &str, cas: &str, action_cache: &str) -> Buck2OssReConfiguration {
    Buck2OssReConfiguration {
        cas_address: Some(cas.to_owned()),
        engine_address: Some(engine.to_owned()),
        action_cache_address: Some(action_cache.to_owned()),
        instance_name: Some("main".to_owned()),
        max_total_batch_size: Some(BATCH),
        max_decoding_message_size: Some(4 << 20),
        ..Default::default()
    }
}

/// A client of the engine, the CAS and the action cache at these addresses, for a build that
/// digests with `functions`.
async fn connect_to(
    engine: &str,
    cas: &str,
    action_cache: &str,
    functions: impl IntoIterator<Item = DigestFunction>,
) -> anyhow::Result<REClient> {
    let opts = options(engine, cas, action_cache);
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

#[tokio::test]
async fn bytestream_download_resumes_after_unavailable() -> anyhow::Result<()> {
    let function = DigestFunction::Sha256;
    let data = [b'a'; BATCH]
        .into_iter()
        .chain([b'b'; BATCH])
        .chain([b'c'; BATCH])
        .chain([b'd'; BATCH])
        .collect::<Vec<_>>();
    let digest = digest_of(function, &data);

    for to_file in [true, false] {
        let server = FakeServer::new(&[function]);
        let client = connect(&server, [function]).await?;
        upload(&client, &[(&data, &digest)]).await?;
        server.fail_reads_after([
            (2 * BATCH, tonic::Status::unavailable("first interruption")),
            (BATCH, tonic::Status::unavailable("second interruption")),
        ]);

        let downloaded = if to_file {
            let directory = tempfile::tempdir()?;
            let path = directory.path().join("output");
            std::fs::write(&path, vec![b'x'; data.len() + 1])?;
            client
                .download(
                    &RemoteExecutionMetadata::default(),
                    DownloadRequest {
                        file_digests: Some(vec![NamedDigestWithPermissions {
                            named_digest: NamedDigest {
                                name: path.to_str().unwrap().to_owned(),
                                digest: digest.clone(),
                                ..Default::default()
                            },
                            ..Default::default()
                        }]),
                        ..Default::default()
                    },
                )
                .await?;
            std::fs::read(path)?
        } else {
            download(&client, &[&digest]).await?.pop().unwrap()
        };
        assert_eq!(digest_of(function, &downloaded), digest);
        assert_eq!(
            server
                .requests::<ReadRequest>("Read")
                .into_iter()
                .map(|request| request.read_offset)
                .collect::<Vec<_>>(),
            [0, 2048, 3072]
        );
    }
    Ok(())
}

#[tokio::test]
async fn bytestream_download_does_not_retry_not_found() -> anyhow::Result<()> {
    let function = DigestFunction::Sha256;
    let server = FakeServer::new(&[function]);
    let client = connect(&server, [function]).await?;
    let data = [b'a'; 2 * BATCH];
    let digest = digest_of(function, &data);
    upload(&client, &[(&data, &digest)]).await?;
    server.fail_reads_after([(BATCH, tonic::Status::not_found("blob disappeared"))]);

    let error = download(&client, &[&digest]).await.unwrap_err();
    let error = error.downcast_ref::<REClientError>().unwrap();
    assert_eq!(error.code, TCode::NOT_FOUND);
    assert_eq!(error.message, "blob disappeared");
    assert_eq!(server.requests::<ReadRequest>("Read").len(), 1);
    Ok(())
}

#[tokio::test]
async fn bytestream_rejects_wrong_resume_offset() -> anyhow::Result<()> {
    let (server, client, data, digest) = integrity_fixture().await?;
    server.reply_to_reads([
        (
            data[..BATCH].to_vec(),
            Some(tonic::Status::unavailable("interrupted")),
        ),
        (data[..BATCH].to_vec(), None),
    ]);
    assert_eq!(download(&client, &[&digest]).await?, [data]);
    assert_read_offsets(&server, &[0, 1024, 0]);
    Ok(())
}

#[tokio::test]
async fn bytestream_rejects_corrupted_resume_chunk() -> anyhow::Result<()> {
    let (server, client, data, digest) = integrity_fixture().await?;
    let mut corrupted = data[BATCH..].to_vec();
    corrupted[0] ^= 1;
    server.reply_to_reads([
        (
            data[..BATCH].to_vec(),
            Some(tonic::Status::unavailable("interrupted")),
        ),
        (corrupted, None),
    ]);
    assert_eq!(download(&client, &[&digest]).await?, [data]);
    assert_read_offsets(&server, &[0, 1024, 0]);
    Ok(())
}

#[tokio::test]
async fn bytestream_rejects_short_completed_read() -> anyhow::Result<()> {
    let (server, client, data, digest) = integrity_fixture().await?;
    server.reply_to_reads([(data[..BATCH].to_vec(), None)]);
    assert_eq!(download(&client, &[&digest]).await?, [data]);
    assert_read_offsets(&server, &[0, 0]);
    Ok(())
}

#[tokio::test]
async fn bytestream_never_publishes_corrupt_file() -> anyhow::Result<()> {
    let (server, client, mut data, digest) = integrity_fixture().await?;
    data[0] ^= 1;
    data.pop();
    let actual = digest_of(DigestFunction::Sha256, &data);
    server.reply_to_reads((0..6).map(|_| (data.clone(), None)));

    let directory = tempfile::tempdir()?;
    let path = directory.path().join("output");
    let result = client
        .download(
            &RemoteExecutionMetadata::default(),
            DownloadRequest {
                file_digests: Some(vec![NamedDigestWithPermissions {
                    named_digest: NamedDigest {
                        name: path.to_str().unwrap().to_owned(),
                        digest: digest.clone(),
                        ..Default::default()
                    },
                    ..Default::default()
                }]),
                ..Default::default()
            },
        )
        .await;
    let error = result.err().expect("accepted corrupt ByteStream data");
    let message = format!("{error:#}");
    assert!(message.contains(&format!("expected {digest}")), "{message}");
    assert!(
        message.contains(&format!(
            "read {} bytes with hash {}",
            actual.size_in_bytes, actual.hash
        )),
        "{message}"
    );
    assert_eq!(directory.path().read_dir()?.count(), 0);
    assert_read_offsets(&server, &[0, 0, 0, 0, 0]);
    Ok(())
}

async fn integrity_fixture() -> anyhow::Result<(FakeServer, REClient, Vec<u8>, TDigest)> {
    let function = DigestFunction::Sha256;
    let server = FakeServer::new(&[function]);
    let client = connect(&server, [function]).await?;
    let data = [[b'a'; BATCH], [b'b'; BATCH]].concat();
    let digest = digest_of(function, &data);
    upload(&client, &[(&data, &digest)]).await?;
    Ok((server, client, data, digest))
}

fn assert_read_offsets(server: &FakeServer, expected: &[i64]) {
    let requests = server.requests::<ReadRequest>("Read");
    assert_eq!(
        requests.iter().map(|r| r.read_offset).collect::<Vec<_>>(),
        expected
    );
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

/// The names of resources leave out SHA-256 and SHA-1, which requests name.
#[tokio::test]
async fn test_sha256_and_sha1_builds_name_their_function_in_requests() -> anyhow::Result<()> {
    for (function, named) in [
        (DigestFunction::Sha256, SHA256),
        (DigestFunction::Sha1, SHA1),
    ] {
        let server = FakeServer::new(&[DigestFunction::Sha256, DigestFunction::Sha1]);
        let client = connect(&server, [function]).await?;
        let blobs = make_every_call(&server, &client, function).await?;

        for (call, functions) in functions_named(&server) {
            assert!(functions.iter().all(|f| *f == named), "{call}");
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
        [(SHA1, 40), (BLAKE3, 64)],
    )
    .await?;
    check_two_functions(
        [DigestFunction::Sha256, DigestFunction::Sha1],
        [(SHA256, 64), (SHA1, 40)],
    )
    .await
}

async fn action_result(client: &REClient, action: &TDigest) -> anyhow::Result<()> {
    let request = ActionResultRequest {
        digest: action.clone(),
        ..Default::default()
    };
    let metadata = RemoteExecutionMetadata::default();
    client.get_action_result(&metadata, request).await?;
    Ok(())
}

async fn write_action_result(client: &REClient, action: &TDigest) -> anyhow::Result<()> {
    let request = WriteActionResultRequest {
        action_digest: action.clone(),
        ..Default::default()
    };
    let metadata = RemoteExecutionMetadata::default();
    client.write_action_result(&metadata, &request).await?;
    Ok(())
}

async fn execute(client: &REClient, action: &TDigest) -> anyhow::Result<()> {
    let request = ExecuteRequest {
        action_digest: action.clone(),
        ..Default::default()
    };
    let metadata = RemoteExecutionMetadata::default();
    let progress = client.execute_with_progress(&metadata, request).await?;
    progress.try_collect::<Vec<_>>().await?;
    Ok(())
}

/// The message of a call that the client refused to make, as the server at `address` says
/// that it does not have the digest function.
fn refused<T>(result: anyhow::Result<T>, address: &str) -> String {
    let error = result.err().expect("Should be refused");
    assert!(error.is::<UnsupportedDigestFunction>(), "{error:#}");
    let error = error.to_string();
    assert!(error.contains(address), "{error}");
    error
}

/// How many requests of `call` the server got.
fn count<T: Message + Default>(server: &FakeServer, call: &str) -> usize {
    server.requests::<T>(call).len()
}

#[tokio::test]
async fn test_a_cache_gets_no_request_for_a_function_that_it_does_not_list() -> anyhow::Result<()> {
    let server = FakeServer::new(&[DigestFunction::Sha256]).cache_only();
    let address = server.serve().await;
    let client = connect_to(&address, &address, &address, [DigestFunction::Blake3]).await?;
    let blobs = Blobs::new(DigestFunction::Blake3);
    let (small, large) = (&blobs.small_digest, &blobs.large_digest);

    let error = refused(missing(&client, &[small, large]).await, &address);
    assert!(error.contains("digest function `BLAKE3`"), "{error}");
    refused(upload(&client, &[(&blobs.small, small)]).await, &address);
    refused(upload(&client, &[(&blobs.large, large)]).await, &address);
    refused(download(&client, &[small]).await, &address);
    refused(download(&client, &[large]).await, &address);
    refused(action_result(&client, small).await, &address);
    refused(write_action_result(&client, small).await, &address);
    assert_eq!(server.calls(), ["GetCapabilities"]);

    let client = connect_to(&address, &address, &address, [DigestFunction::Sha256]).await?;
    let blobs = Blobs::new(DigestFunction::Sha256);
    upload(&client, &[(&blobs.small, &blobs.small_digest)]).await?;
    let downloaded = download(&client, &[&blobs.small_digest]).await?;
    assert_eq!(downloaded, [blobs.small.as_slice()]);
    Ok(())
}

/// A build may have a function that a cache lacks beside one that it has.
#[tokio::test]
async fn test_a_cache_takes_the_blobs_of_a_function_that_it_lists() -> anyhow::Result<()> {
    let functions = [DigestFunction::Sha1, DigestFunction::Sha256];
    let server = FakeServer::new(&[DigestFunction::Sha256]).cache_only();
    let address = server.serve().await;
    let client = connect_to(&address, &address, &address, functions).await?;
    let (sha256, sha1) = (digest_of(functions[1], b"a"), digest_of(functions[0], b"a"));

    upload(&client, &[(b"a", &sha256)]).await?;
    assert_eq!(download(&client, &[&sha256]).await?, [b"a"]);
    // A call about blobs of both functions may be for unrelated actions. The cache is asked
    // about those it may hold, and does not hold the others.
    let other = digest_of(functions[1], b"b");
    let absent = HashSet::from([sha1.clone(), other.clone()]);
    assert_eq!(missing(&client, &[&sha1, &sha256, &other]).await?, absent);
    let found = server.requests::<FindMissingBlobsRequest>("FindMissingBlobs");
    let asked: Vec<usize> = found
        .iter()
        .flat_map(|r| &r.blob_digests)
        .map(|d| d.hash.len())
        .collect();
    assert_eq!(asked, [64, 64]);
    let error = refused(upload(&client, &[(b"a", &sha1)]).await, &address);
    assert!(error.contains("digest function `SHA1`"), "{error}");
    refused(download(&client, &[&sha256, &sha1]).await, &address);

    // An empty blob is not uploaded, so it does not matter that the cache could not take it.
    let (empty, good) = (
        digest_of(functions[0], b""),
        digest_of(functions[1], b"good"),
    );
    upload(&client, &[(&b""[..], &empty), (&b"good"[..], &good)]).await?;
    assert!(server.blob(functions[1], &good).is_some());
    Ok(())
}

#[tokio::test]
async fn test_each_server_is_held_to_what_it_says_itself() -> anyhow::Result<()> {
    let function = DigestFunction::Blake3;
    // What the engine says of a cache of its own is of no account.
    let engine = FakeServer::new(&[DigestFunction::Sha256]).executing_with(&[function]);
    let cas = FakeServer::new(&[function]).cache_only();
    let action_cache = FakeServer::new(&[DigestFunction::Sha256]).cache_only();
    let addresses = (
        engine.serve().await,
        cas.serve().await,
        action_cache.serve().await,
    );
    let client = connect_to(&addresses.0, &addresses.1, &addresses.2, [function]).await?;
    for server in [&engine, &cas, &action_cache] {
        assert_eq!(server.calls(), ["GetCapabilities"]);
    }

    let action = digest_of(function, b"action");
    upload(&client, &[(b"action", &action)]).await?;
    assert!(cas.blob(function, &action).is_some());
    refused(action_result(&client, &action).await, &addresses.2);
    assert_eq!(action_cache.calls(), ["GetCapabilities"]);
    // The engine is asked, and does not find the action in a CAS of its own.
    assert!(execute(&client, &action).await.is_err());
    assert_eq!(count::<GExecuteRequest>(&engine, "Execute"), 1);
    Ok(())
}

#[tokio::test]
async fn test_a_server_is_asked_for_its_capabilities_once() -> anyhow::Result<()> {
    let function = DigestFunction::Blake3;
    let engine = FakeServer::new(&[function]).execution_only();
    let cache = FakeServer::new(&[DigestFunction::Sha256]).cache_only();
    let (engine_address, cache_address) = (engine.serve().await, cache.serve().await);
    let client = connect_to(&engine_address, &cache_address, &cache_address, [function]).await?;
    assert_eq!(engine.calls(), ["GetCapabilities"]);
    assert_eq!(cache.calls(), ["GetCapabilities"]);

    let action = digest_of(function, b"action");
    refused(
        upload(&client, &[(b"action", &action)]).await,
        &cache_address,
    );
    refused(action_result(&client, &action).await, &cache_address);

    let server = FakeServer::new(&[function]);
    connect(&server, [function]).await?;
    assert_eq!(server.calls(), ["GetCapabilities"]);
    Ok(())
}

/// A build that only uses the cache of such a server works.
#[tokio::test]
async fn test_a_server_is_not_asked_to_execute_with_a_function_that_it_does_not_execute_with()
-> anyhow::Result<()> {
    let function = DigestFunction::Blake3;
    let server = FakeServer::new(&[function]).executing_with(&[DigestFunction::Sha256]);
    let address = server.serve().await;
    let client = connect_to(&address, &address, &address, [function]).await?;
    let action = digest_of(function, b"action");
    upload(&client, &[(b"action", &action)]).await?;
    write_action_result(&client, &action).await?;
    action_result(&client, &action).await?;

    let error = refused(execute(&client, &action).await, &address);
    assert!(error.starts_with("Remote execution server"), "{error}");
    assert_eq!(count::<GExecuteRequest>(&server, "Execute"), 0);
    Ok(())
}

#[tokio::test]
async fn test_no_server_is_asked_for_its_capabilities_when_they_are_off() -> anyhow::Result<()> {
    let function = DigestFunction::Blake3;
    let server = FakeServer::new(&[DigestFunction::Sha256]).cache_only();
    let address = server.serve().await;
    let opts = Buck2OssReConfiguration {
        capabilities: Some(false),
        ..options(&address, &address, &address)
    };
    let client =
        REClientBuilder::build_and_connect(&opts, DigestFunctions::new([function])).await?;

    // The cache is then not known to lack the function: it is asked, and says so itself.
    let action = digest_of(function, b"action");
    let error = upload(&client, &[(b"action", &action)]).await.unwrap_err();
    assert!(!error.is::<UnsupportedDigestFunction>(), "{error:#}");
    assert_eq!(server.calls(), ["BatchUpdateBlobs"]);
    Ok(())
}

#[tokio::test]
async fn test_a_cache_that_does_not_give_its_capabilities_is_not_waited_for() -> anyhow::Result<()>
{
    let function = DigestFunction::Blake3;
    let engine = FakeServer::new(&[function]).execution_only();
    let cache = FakeServer::new(&[DigestFunction::Sha256]).keeping_its_capabilities_to_itself();
    let (engine_address, cache_address) = (engine.serve().await, cache.serve().await);
    let opts = options(&engine_address, &cache_address, &cache_address);
    let functions = DigestFunctions::new([function]);
    let client = REClientBuilder::connect(&opts, functions, Duration::from_millis(100)).await?;

    // The cache is then not known to lack the function: it is asked, and says so itself.
    let action = digest_of(function, b"action");
    let error = upload(&client, &[(b"action", &action)]).await.unwrap_err();
    assert!(!error.is::<UnsupportedDigestFunction>(), "{error:#}");
    assert_eq!(
        count::<BatchUpdateBlobsRequest>(&cache, "BatchUpdateBlobs"),
        1
    );
    Ok(())
}
