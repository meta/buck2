/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! A Remote Execution server in memory, for tests. As servers do, it keeps a blob under the
//! digest function that a request names, or else the one that the length of the hash implies,
//! and it checks what it is given against its digest.

use std::collections::HashMap;
use std::future;
use std::sync::Arc;
use std::sync::Mutex;

use futures::StreamExt;
use futures::TryStreamExt;
use futures::stream::BoxStream;
use prost::Message;
use re_grpc_proto::build::bazel::remote::execution::v2::ActionResult;
use re_grpc_proto::build::bazel::remote::execution::v2::BatchReadBlobsRequest;
use re_grpc_proto::build::bazel::remote::execution::v2::BatchReadBlobsResponse;
use re_grpc_proto::build::bazel::remote::execution::v2::BatchUpdateBlobsRequest;
use re_grpc_proto::build::bazel::remote::execution::v2::BatchUpdateBlobsResponse;
use re_grpc_proto::build::bazel::remote::execution::v2::CacheCapabilities;
use re_grpc_proto::build::bazel::remote::execution::v2::Digest;
use re_grpc_proto::build::bazel::remote::execution::v2::ExecuteRequest;
use re_grpc_proto::build::bazel::remote::execution::v2::ExecuteResponse;
use re_grpc_proto::build::bazel::remote::execution::v2::ExecutedActionMetadata;
use re_grpc_proto::build::bazel::remote::execution::v2::ExecutionCapabilities;
use re_grpc_proto::build::bazel::remote::execution::v2::FindMissingBlobsRequest;
use re_grpc_proto::build::bazel::remote::execution::v2::FindMissingBlobsResponse;
use re_grpc_proto::build::bazel::remote::execution::v2::GetActionResultRequest;
use re_grpc_proto::build::bazel::remote::execution::v2::GetCapabilitiesRequest;
use re_grpc_proto::build::bazel::remote::execution::v2::GetChunkMappingRequest;
use re_grpc_proto::build::bazel::remote::execution::v2::GetChunkMappingResponse;
use re_grpc_proto::build::bazel::remote::execution::v2::GetTreeRequest;
use re_grpc_proto::build::bazel::remote::execution::v2::GetTreeResponse;
use re_grpc_proto::build::bazel::remote::execution::v2::RegisterChunkMappingRequest;
use re_grpc_proto::build::bazel::remote::execution::v2::RegisterChunkMappingResponse;
use re_grpc_proto::build::bazel::remote::execution::v2::ServerCapabilities;
use re_grpc_proto::build::bazel::remote::execution::v2::SpliceBlobRequest;
use re_grpc_proto::build::bazel::remote::execution::v2::SpliceBlobResponse;
use re_grpc_proto::build::bazel::remote::execution::v2::SplitBlobRequest;
use re_grpc_proto::build::bazel::remote::execution::v2::SplitBlobResponse;
use re_grpc_proto::build::bazel::remote::execution::v2::UpdateActionResultRequest;
use re_grpc_proto::build::bazel::remote::execution::v2::WaitExecutionRequest;
use re_grpc_proto::build::bazel::remote::execution::v2::action_cache_server::ActionCache;
use re_grpc_proto::build::bazel::remote::execution::v2::action_cache_server::ActionCacheServer;
use re_grpc_proto::build::bazel::remote::execution::v2::batch_read_blobs_response;
use re_grpc_proto::build::bazel::remote::execution::v2::batch_update_blobs_response;
use re_grpc_proto::build::bazel::remote::execution::v2::capabilities_server::Capabilities;
use re_grpc_proto::build::bazel::remote::execution::v2::capabilities_server::CapabilitiesServer;
use re_grpc_proto::build::bazel::remote::execution::v2::content_addressable_storage_server::ContentAddressableStorage;
use re_grpc_proto::build::bazel::remote::execution::v2::content_addressable_storage_server::ContentAddressableStorageServer;
use re_grpc_proto::build::bazel::remote::execution::v2::digest_function;
use re_grpc_proto::build::bazel::remote::execution::v2::execution_server::Execution;
use re_grpc_proto::build::bazel::remote::execution::v2::execution_server::ExecutionServer;
use re_grpc_proto::build::bazel::semver::SemVer;
use re_grpc_proto::google::bytestream::QueryWriteStatusRequest;
use re_grpc_proto::google::bytestream::QueryWriteStatusResponse;
use re_grpc_proto::google::bytestream::ReadRequest;
use re_grpc_proto::google::bytestream::ReadResponse;
use re_grpc_proto::google::bytestream::WriteRequest;
use re_grpc_proto::google::bytestream::WriteResponse;
use re_grpc_proto::google::bytestream::byte_stream_server::ByteStream;
use re_grpc_proto::google::bytestream::byte_stream_server::ByteStreamServer;
use re_grpc_proto::google::longrunning::Operation;
use re_grpc_proto::google::longrunning::operation;
use re_grpc_proto::google::rpc::Status;
use sha1::Digest as _;
use sha1::Sha1;
use sha2::Sha256;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::Code;
use tonic::Request;
use tonic::Response;
use tonic::Streaming;
use tonic::transport::Server;

use crate::digest::DigestFunction;
use crate::digest::TDigest;

/// The digest of `data` under `function`.
pub(crate) fn digest_of(function: DigestFunction, data: &[u8]) -> TDigest {
    let hash = match function {
        DigestFunction::Sha1 => hex::encode(Sha1::digest(data)),
        DigestFunction::Sha256 => hex::encode(Sha256::digest(data)),
        DigestFunction::Blake3 => blake3::hash(data).to_hex().to_string(),
    };
    TDigest {
        hash,
        size_in_bytes: data.len() as i64,
        ..Default::default()
    }
}

/// The length of a hash of `function`, in hexadecimal digits.
fn hex_len(function: DigestFunction) -> usize {
    match function {
        DigestFunction::Sha1 => 40,
        DigestFunction::Sha256 | DigestFunction::Blake3 => 64,
    }
}

/// Where the server reports that an action it was asked to execute needs blobs it does not
/// have. REAPI allows the first, and says to report a failure to run an action in the second;
/// the third is an operation's own error, which servers also use.
#[derive(Clone, Copy, Debug)]
pub(crate) enum MissingInputsReport {
    /// The status the `Execute` call fails with.
    ExecuteCall,
    /// The `status` of the `ExecuteResponse` of the finished operation.
    ExecuteResponse,
    /// The `error` of the finished operation.
    OperationError,
}

/// `google.rpc.PreconditionFailure`, from `google/rpc/error_details.proto`.
#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct PreconditionFailure {
    #[prost(message, repeated, tag = "1")]
    pub(crate) violations: Vec<Violation>,
}

/// `google.rpc.PreconditionFailure.Violation`.
#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct Violation {
    #[prost(string, tag = "1")]
    pub(crate) r#type: String,
    #[prost(string, tag = "2")]
    pub(crate) subject: String,
    #[prost(string, tag = "3")]
    pub(crate) description: String,
}

/// A `FAILED_PRECONDITION` status with `violations` as its `PreconditionFailure` detail.
pub(crate) fn precondition_failure(message: &str, violations: Vec<Violation>) -> Status {
    Status {
        code: Code::FailedPrecondition as i32,
        message: message.to_owned(),
        details: vec![prost_types::Any {
            type_url: "type.googleapis.com/google.rpc.PreconditionFailure".to_owned(),
            value: PreconditionFailure { violations }.encode_to_vec(),
        }],
    }
}

/// The `MISSING` violation that names `digest` of `function`, as REAPI writes it.
pub(crate) fn missing_violation(function: DigestFunction, digest: &TDigest) -> Violation {
    let segment = match function {
        DigestFunction::Sha1 | DigestFunction::Sha256 => "",
        DigestFunction::Blake3 => "blake3/",
    };
    Violation {
        r#type: "MISSING".to_owned(),
        subject: format!("blobs/{segment}{}/{}", digest.hash, digest.size_in_bytes),
        description: String::new(),
    }
}

#[derive(Default)]
struct State {
    blobs: HashMap<(DigestFunction, String), Vec<u8>>,
    action_results: HashMap<(DigestFunction, String), ActionResult>,
    /// The blobs that executing an action needs besides the action itself, by the hash of the
    /// action.
    inputs: HashMap<String, Vec<TDigest>>,
    /// The messages of the requests so far, encoded, with the name of their call.
    requests: Vec<(&'static str, Vec<u8>)>,
}

#[derive(Clone)]
pub(crate) struct FakeServer {
    state: Arc<Mutex<State>>,
    functions: Vec<DigestFunction>,
    capabilities: ServerCapabilities,
    keeps_its_capabilities_to_itself: bool,
    missing_inputs_report: MissingInputsReport,
}

impl FakeServer {
    /// A server of version 2.11 of the API that says it has these digest functions.
    pub(crate) fn new(functions: &[DigestFunction]) -> Self {
        let digest_functions: Vec<i32> = functions
            .iter()
            .map(|function| function.to_grpc() as i32)
            .collect();
        let capabilities = ServerCapabilities {
            cache_capabilities: Some(CacheCapabilities {
                digest_functions: digest_functions.clone(),
                ..Default::default()
            }),
            execution_capabilities: Some(ExecutionCapabilities {
                digest_function: digest_functions.first().copied().unwrap_or_default(),
                digest_functions,
                exec_enabled: true,
                ..Default::default()
            }),
            low_api_version: Some(SemVer {
                major: 2,
                ..Default::default()
            }),
            high_api_version: Some(SemVer {
                major: 2,
                minor: 11,
                ..Default::default()
            }),
            ..Default::default()
        };
        FakeServer {
            state: Arc::default(),
            functions: functions.to_vec(),
            capabilities,
            keeps_its_capabilities_to_itself: false,
            missing_inputs_report: MissingInputsReport::ExecuteCall,
        }
    }

    /// The server as one that reports the inputs an action is missing in `report`.
    pub(crate) fn reporting_missing_inputs_in(mut self, report: MissingInputsReport) -> Self {
        self.missing_inputs_report = report;
        self
    }

    /// Makes executing `action` need `inputs` in the CAS, under the function of the request.
    pub(crate) fn needing(&self, action: &TDigest, inputs: &[TDigest]) {
        let mut state = self.state.lock().unwrap();
        state.inputs.insert(action.hash.clone(), inputs.to_vec());
    }

    /// Drops the blob of `digest` under `function`, as a server does when its CAS evicts or
    /// loses it.
    pub(crate) fn lose(&self, function: DigestFunction, digest: &TDigest) {
        let mut state = self.state.lock().unwrap();
        state.blobs.remove(&(function, digest.hash.clone()));
    }

    /// The server as one that is a cache and does not execute.
    pub(crate) fn cache_only(mut self) -> Self {
        self.capabilities.execution_capabilities = None;
        self
    }

    /// The server as one that says it executes actions with `functions`.
    pub(crate) fn executing_with(mut self, functions: &[DigestFunction]) -> Self {
        let functions: Vec<i32> = functions.iter().map(|f| f.to_grpc() as i32).collect();
        self.capabilities.execution_capabilities = Some(ExecutionCapabilities {
            digest_function: functions.first().copied().unwrap_or_default(),
            digest_functions: functions,
            exec_enabled: true,
            ..Default::default()
        });
        self
    }

    /// The server as one that never answers when asked for its capabilities.
    pub(crate) fn keeping_its_capabilities_to_itself(mut self) -> Self {
        self.keeps_its_capabilities_to_itself = true;
        self
    }

    /// The server as one that executes and says nothing of a cache.
    pub(crate) fn execution_only(mut self) -> Self {
        self.capabilities.cache_capabilities = None;
        self
    }

    /// The function of a hash in a request: the one that the request names, or else the one
    /// that the length of the hash implies.
    fn function_of(&self, named: i32, hash: &str) -> Result<DigestFunction, tonic::Status> {
        let function = if named == digest_function::Value::Unknown as i32 {
            match hash.len() {
                40 => Some(DigestFunction::Sha1),
                64 => Some(DigestFunction::Sha256),
                _ => None,
            }
        } else {
            [
                DigestFunction::Sha1,
                DigestFunction::Blake3,
                DigestFunction::Sha256,
            ]
            .into_iter()
            .find(|function| function.to_grpc() as i32 == named)
        };
        function
            .filter(|function| self.functions.contains(function))
            .filter(|function| hex_len(*function) == hash.len())
            .ok_or_else(|| {
                tonic::Status::invalid_argument(format!(
                    "Not a digest function of this server: {named} for {hash}"
                ))
            })
    }

    /// The function of the digests of a request, which says of all of them at once which
    /// function they are of: that of the first, which the others are held to.
    fn function_of_all(
        &self,
        named: i32,
        digests: &[Digest],
    ) -> Result<Option<DigestFunction>, tonic::Status> {
        let Some(first) = digests.first() else {
            return Ok(None);
        };
        let function = self.function_of(named, &first.hash)?;
        if digests
            .iter()
            .any(|digest| digest.hash.len() != hex_len(function))
        {
            return Err(tonic::Status::invalid_argument(
                "A request is about digests of one function",
            ));
        }
        Ok(Some(function))
    }

    /// The function and digest that a `ByteStream` resource name is of:
    /// `[{instance}/][uploads/{uuid}/]blobs/[{function}/]{hash}/{size}`.
    fn parse_resource(&self, name: &str) -> Result<(DigestFunction, TDigest), tonic::Status> {
        let invalid = || tonic::Status::invalid_argument(format!("Not the name of a blob: {name}"));
        let parts: Vec<&str> = name.split('/').collect();
        let blobs = parts.iter().position(|part| *part == "blobs");
        let (named, hash, size) = match &parts[blobs.ok_or_else(invalid)? + 1..] {
            [hash, size] => (digest_function::Value::Unknown, hash, size),
            ["blake3", hash, size] => (digest_function::Value::Blake3, hash, size),
            _ => return Err(invalid()),
        };
        let digest = TDigest {
            hash: (*hash).to_owned(),
            size_in_bytes: size.parse().map_err(|_| invalid())?,
            ..Default::default()
        };
        Ok((self.function_of(named as i32, hash)?, digest))
    }

    /// Serves over gRPC on this machine for as long as the test runs. Returns the address.
    pub(crate) async fn serve(&self) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("grpc://{}", listener.local_addr().unwrap());
        tokio::spawn(
            Server::builder()
                .add_service(CapabilitiesServer::new(self.clone()))
                .add_service(ContentAddressableStorageServer::new(self.clone()))
                .add_service(ActionCacheServer::new(self.clone()))
                .add_service(ExecutionServer::new(self.clone()))
                .add_service(ByteStreamServer::new(self.clone()))
                .serve_with_incoming(TcpListenerStream::new(listener)),
        );
        address
    }

    /// The blob that the server keeps under `function` and the hash of `digest`.
    pub(crate) fn blob(&self, function: DigestFunction, digest: &TDigest) -> Option<Vec<u8>> {
        let state = self.state.lock().unwrap();
        state.blobs.get(&(function, digest.hash.clone())).cloned()
    }

    /// The calls that the server got so far, by name, in the order they came in.
    pub(crate) fn calls(&self) -> Vec<&'static str> {
        let state = self.state.lock().unwrap();
        state.requests.iter().map(|(call, _)| *call).collect()
    }

    /// The messages of the requests of `call` so far.
    pub(crate) fn requests<T: Message + Default>(&self, call: &str) -> Vec<T> {
        let state = self.state.lock().unwrap();
        state
            .requests
            .iter()
            .filter(|(name, _)| *name == call)
            .map(|(_, message)| T::decode(message.as_slice()).unwrap())
            .collect()
    }

    fn keep(&self, call: &'static str, message: &impl Message) {
        let mut state = self.state.lock().unwrap();
        state.requests.push((call, message.encode_to_vec()));
    }

    fn unary<T: Message>(&self, call: &'static str, request: Request<T>) -> T {
        let message = request.into_inner();
        self.keep(call, &message);
        message
    }

    /// Keeps `data` if it is what `digest` says under `function`.
    fn store(
        &self,
        function: DigestFunction,
        digest: &TDigest,
        data: Vec<u8>,
    ) -> Result<(), tonic::Status> {
        let actual = digest_of(function, &data);
        if actual != *digest {
            return Err(tonic::Status::invalid_argument(format!(
                "Uploaded bytes checksum ({actual}) did not match digest ({digest})"
            )));
        }
        let mut state = self.state.lock().unwrap();
        state.blobs.insert((function, actual.hash), data);
        Ok(())
    }
}

fn from_grpc(digest: &Digest) -> TDigest {
    TDigest {
        hash: digest.hash.clone(),
        size_in_bytes: digest.size_bytes,
        ..Default::default()
    }
}

fn to_status(result: Result<(), tonic::Status>) -> Option<Status> {
    let (code, message) = match result {
        Ok(()) => (Code::Ok, String::new()),
        Err(status) => (status.code(), status.message().to_owned()),
    };
    Some(Status {
        code: code as i32,
        message,
        ..Default::default()
    })
}

/// The result of an action that says nothing but that it ran.
fn empty_action_result() -> ActionResult {
    ActionResult {
        execution_metadata: Some(ExecutedActionMetadata::default()),
        ..Default::default()
    }
}

#[tonic::async_trait]
impl Capabilities for FakeServer {
    async fn get_capabilities(
        &self,
        request: Request<GetCapabilitiesRequest>,
    ) -> Result<Response<ServerCapabilities>, tonic::Status> {
        self.unary("GetCapabilities", request);
        if self.keeps_its_capabilities_to_itself {
            return future::pending().await;
        }
        Ok(Response::new(self.capabilities.clone()))
    }
}

#[tonic::async_trait]
impl ContentAddressableStorage for FakeServer {
    type GetTreeStream = BoxStream<'static, Result<GetTreeResponse, tonic::Status>>;
    type GetChunkMappingStream = BoxStream<'static, Result<GetChunkMappingResponse, tonic::Status>>;

    async fn find_missing_blobs(
        &self,
        request: Request<FindMissingBlobsRequest>,
    ) -> Result<Response<FindMissingBlobsResponse>, tonic::Status> {
        let request = self.unary("FindMissingBlobs", request);
        let function = self.function_of_all(request.digest_function, &request.blob_digests)?;
        let digests = request
            .blob_digests
            .into_iter()
            .zip(function.into_iter().cycle());
        let missing_blob_digests = digests
            .filter(|(digest, function)| self.blob(*function, &from_grpc(digest)).is_none())
            .map(|(digest, _)| digest)
            .collect();
        Ok(Response::new(FindMissingBlobsResponse {
            missing_blob_digests,
        }))
    }

    async fn batch_update_blobs(
        &self,
        request: Request<BatchUpdateBlobsRequest>,
    ) -> Result<Response<BatchUpdateBlobsResponse>, tonic::Status> {
        let request = self.unary("BatchUpdateBlobs", request);
        let digests: Vec<Digest> = request
            .requests
            .iter()
            .map(|blob| blob.digest.clone().unwrap_or_default())
            .collect();
        let function = self.function_of_all(request.digest_function, &digests)?;
        let blobs = request.requests.into_iter().zip(digests);
        let responses = blobs
            .zip(function.into_iter().cycle())
            .map(|((blob, digest), function)| {
                let stored = self.store(function, &from_grpc(&digest), blob.data);
                batch_update_blobs_response::Response {
                    digest: Some(digest),
                    status: to_status(stored),
                }
            })
            .collect();
        Ok(Response::new(BatchUpdateBlobsResponse { responses }))
    }

    async fn batch_read_blobs(
        &self,
        request: Request<BatchReadBlobsRequest>,
    ) -> Result<Response<BatchReadBlobsResponse>, tonic::Status> {
        let request = self.unary("BatchReadBlobs", request);
        let function = self.function_of_all(request.digest_function, &request.digests)?;
        let digests = request
            .digests
            .into_iter()
            .zip(function.into_iter().cycle());
        let responses = digests
            .map(|(digest, function)| {
                let blob = self
                    .blob(function, &from_grpc(&digest))
                    .ok_or_else(|| tonic::Status::not_found("No such blob"));
                batch_read_blobs_response::Response {
                    digest: Some(digest),
                    status: to_status(blob.as_ref().map(|_| ()).map_err(Clone::clone)),
                    data: blob.unwrap_or_default(),
                    ..Default::default()
                }
            })
            .collect();
        Ok(Response::new(BatchReadBlobsResponse { responses }))
    }

    async fn get_tree(
        &self,
        _request: Request<GetTreeRequest>,
    ) -> Result<Response<Self::GetTreeStream>, tonic::Status> {
        Err(tonic::Status::unimplemented("GetTree"))
    }

    async fn split_blob(
        &self,
        _request: Request<SplitBlobRequest>,
    ) -> Result<Response<SplitBlobResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("SplitBlob"))
    }

    async fn get_chunk_mapping(
        &self,
        _request: Request<GetChunkMappingRequest>,
    ) -> Result<Response<Self::GetChunkMappingStream>, tonic::Status> {
        Err(tonic::Status::unimplemented("GetChunkMapping"))
    }

    async fn splice_blob(
        &self,
        _request: Request<SpliceBlobRequest>,
    ) -> Result<Response<SpliceBlobResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("SpliceBlob"))
    }

    async fn register_chunk_mapping(
        &self,
        _request: Request<Streaming<RegisterChunkMappingRequest>>,
    ) -> Result<Response<RegisterChunkMappingResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("RegisterChunkMapping"))
    }
}

#[tonic::async_trait]
impl ByteStream for FakeServer {
    type ReadStream = BoxStream<'static, Result<ReadResponse, tonic::Status>>;

    async fn read(
        &self,
        request: Request<ReadRequest>,
    ) -> Result<Response<Self::ReadStream>, tonic::Status> {
        let request = self.unary("Read", request);
        let (function, digest) = self.parse_resource(&request.resource_name)?;
        let data = self
            .blob(function, &digest)
            .ok_or_else(|| tonic::Status::not_found("No such blob"))?;
        let responses = [Ok(ReadResponse { data })];
        Ok(Response::new(futures::stream::iter(responses).boxed()))
    }

    async fn write(
        &self,
        request: Request<Streaming<WriteRequest>>,
    ) -> Result<Response<WriteResponse>, tonic::Status> {
        let requests: Vec<WriteRequest> = request.into_inner().try_collect().await?;
        requests
            .iter()
            .for_each(|request| self.keep("Write", request));
        let name = requests
            .first()
            .map(|request| request.resource_name.as_str());
        let (function, digest) = self.parse_resource(name.unwrap_or_default())?;
        let data: Vec<u8> = requests
            .iter()
            .flat_map(|request| request.data.iter().copied())
            .collect();
        let committed_size = data.len() as i64;
        self.store(function, &digest, data)?;
        Ok(Response::new(WriteResponse { committed_size }))
    }

    async fn query_write_status(
        &self,
        _request: Request<QueryWriteStatusRequest>,
    ) -> Result<Response<QueryWriteStatusResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("QueryWriteStatus"))
    }
}

#[tonic::async_trait]
impl ActionCache for FakeServer {
    async fn get_action_result(
        &self,
        request: Request<GetActionResultRequest>,
    ) -> Result<Response<ActionResult>, tonic::Status> {
        let request = self.unary("GetActionResult", request);
        let digest = request.action_digest.unwrap_or_default();
        let function = self.function_of(request.digest_function, &digest.hash)?;
        let state = self.state.lock().unwrap();
        state
            .action_results
            .get(&(function, digest.hash))
            .cloned()
            .map(Response::new)
            .ok_or_else(|| tonic::Status::not_found("No such action result"))
    }

    async fn update_action_result(
        &self,
        request: Request<UpdateActionResultRequest>,
    ) -> Result<Response<ActionResult>, tonic::Status> {
        let request = self.unary("UpdateActionResult", request);
        let digest = request.action_digest.unwrap_or_default();
        let function = self.function_of(request.digest_function, &digest.hash)?;
        let result = request.action_result.unwrap_or_default();
        let mut state = self.state.lock().unwrap();
        state
            .action_results
            .insert((function, digest.hash), result.clone());
        Ok(Response::new(result))
    }
}

#[tonic::async_trait]
impl Execution for FakeServer {
    type ExecuteStream = BoxStream<'static, Result<Operation, tonic::Status>>;
    type WaitExecutionStream = BoxStream<'static, Result<Operation, tonic::Status>>;

    /// Runs an action that is in the CAS under the function of the request: it is done by
    /// the time it is asked for. If the CAS lacks any of the action's inputs, the server fails
    /// it with `FAILED_PRECONDITION` and a `MISSING` violation for each, in the place it is
    /// set to report them in.
    async fn execute(
        &self,
        request: Request<ExecuteRequest>,
    ) -> Result<Response<Self::ExecuteStream>, tonic::Status> {
        let request = self.unary("Execute", request);
        let digest = request.action_digest.unwrap_or_default();
        let function = self.function_of(request.digest_function, &digest.hash)?;
        if self.blob(function, &from_grpc(&digest)).is_none() {
            return Err(tonic::Status::failed_precondition(
                "The action is not in the CAS",
            ));
        }
        let inputs = {
            let state = self.state.lock().unwrap();
            state.inputs.get(&digest.hash).cloned().unwrap_or_default()
        };
        let violations: Vec<Violation> = inputs
            .iter()
            .filter(|input| self.blob(function, input).is_none())
            .map(|input| missing_violation(function, input))
            .collect();
        let (response, error) = if violations.is_empty() {
            let response = ExecuteResponse {
                result: Some(empty_action_result()),
                ..Default::default()
            };
            (response, None)
        } else {
            let status = precondition_failure("Inputs are not in the CAS", violations);
            match self.missing_inputs_report {
                MissingInputsReport::ExecuteCall => {
                    return Err(tonic::Status::with_details(
                        Code::FailedPrecondition,
                        status.message.clone(),
                        status.encode_to_vec().into(),
                    ));
                }
                MissingInputsReport::ExecuteResponse => {
                    let response = ExecuteResponse {
                        status: Some(status),
                        ..Default::default()
                    };
                    (response, None)
                }
                MissingInputsReport::OperationError => (ExecuteResponse::default(), Some(status)),
            }
        };
        if let Some(status) = error {
            let done = Operation {
                name: "operations/1".to_owned(),
                done: true,
                result: Some(operation::Result::Error(status)),
                ..Default::default()
            };
            return Ok(Response::new(futures::stream::iter([Ok(done)]).boxed()));
        }
        let done = Operation {
            name: "operations/1".to_owned(),
            done: true,
            result: Some(operation::Result::Response(prost_types::Any {
                type_url: String::new(),
                value: response.encode_to_vec(),
            })),
            ..Default::default()
        };
        Ok(Response::new(futures::stream::iter([Ok(done)]).boxed()))
    }

    async fn wait_execution(
        &self,
        _request: Request<WaitExecutionRequest>,
    ) -> Result<Response<Self::WaitExecutionStream>, tonic::Status> {
        Err(tonic::Status::unimplemented("WaitExecution"))
    }
}
