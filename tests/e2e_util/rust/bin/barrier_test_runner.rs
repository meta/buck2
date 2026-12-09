/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! Minimal deterministic test runner for e2e tests that need exact `execute2` RPC ordering across
//! concurrent `buck2 test` sessions.
//!
//! Each invocation runs `--first`, signals `<barrier-dir>/<role>.ready` once `execute2` returns
//! (so the daemon's `TestSession` holds the first execution's lease), waits for
//! `<barrier-dir>/<peer-role>.ready`, and then runs `--second`.

use std::net::SocketAddr;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use async_trait::async_trait;
use buck2_error::BuckErrorContext;
use buck2_error::BuckErrorOptionContext;
use buck2_error::internal_error;
use buck2_grpc::DuplexChannel;
use buck2_hash::BuckFixedSortedMap;
use buck2_test_api::data::ArgValue;
use buck2_test_api::data::ArgValueContent;
use buck2_test_api::data::DeclaredOutput;
use buck2_test_api::data::ExecuteResponse;
use buck2_test_api::data::ExecutionStatus;
use buck2_test_api::data::ExternalRunnerSpec;
use buck2_test_api::data::ExternalRunnerSpecValue;
use buck2_test_api::data::Output;
use buck2_test_api::data::OutputName;
use buck2_test_api::data::RemoteStorageConfig;
use buck2_test_api::data::RequiredLocalResources;
use buck2_test_api::data::TestResult;
use buck2_test_api::data::TestStage;
use buck2_test_api::data::TestStatus;
use buck2_test_api::grpc::TestOrchestratorClient;
use buck2_test_api::grpc::spawn_executor_server;
use buck2_test_api::protocol::TestExecutor;
use futures::StreamExt;
use futures::channel::mpsc;
use host_sharing::HostSharingRequirements;
use tokio::net::TcpStream;

const OUT_DIR_NAME: &str = "out_dir";

struct Config {
    executor_addr: SocketAddr,
    orchestrator_addr: SocketAddr,
    first: String,
    second: String,
    role: String,
    peer_role: String,
    barrier_dir: PathBuf,
    verify_first_output_isolated: bool,
}

impl Config {
    /// Parses required flags from `argv`, ignoring unrelated flags Buck2 injects for TPX (such
    /// as `--buck-trace-id`).
    fn parse() -> buck2_error::Result<Self> {
        let mut executor_addr = None;
        let mut orchestrator_addr = None;
        let mut first = None;
        let mut second = None;
        let mut role = None;
        let mut peer_role = None;
        let mut barrier_dir = None;
        let mut verify_first_output_isolated = false;

        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--executor-addr" => {
                    let val = args
                        .next()
                        .internal_error("Missing value for --executor-addr")?;
                    executor_addr =
                        Some(val.parse().map_err(|e| {
                            internal_error!("Invalid --executor-addr `{val}`: {e}")
                        })?);
                }
                "--orchestrator-addr" => {
                    let val = args
                        .next()
                        .internal_error("Missing value for --orchestrator-addr")?;
                    orchestrator_addr = Some(val.parse().map_err(|e| {
                        internal_error!("Invalid --orchestrator-addr `{val}`: {e}")
                    })?);
                }
                "--first" => {
                    first = Some(args.next().internal_error("Missing value for --first")?);
                }
                "--second" => {
                    second = Some(args.next().internal_error("Missing value for --second")?);
                }
                "--role" => {
                    role = Some(args.next().internal_error("Missing value for --role")?);
                }
                "--peer-role" => {
                    peer_role = Some(
                        args.next()
                            .internal_error("Missing value for --peer-role")?,
                    );
                }
                "--barrier-dir" => {
                    barrier_dir = Some(PathBuf::from(
                        args.next()
                            .internal_error("Missing value for --barrier-dir")?,
                    ));
                }
                "--verify-first-output-isolated" => {
                    verify_first_output_isolated = true;
                }
                _ => {}
            }
        }

        Ok(Self {
            executor_addr: executor_addr.internal_error("Missing --executor-addr")?,
            orchestrator_addr: orchestrator_addr.internal_error("Missing --orchestrator-addr")?,
            first: first.internal_error("Missing --first")?,
            second: second.internal_error("Missing --second")?,
            role: role.internal_error("Missing --role")?,
            peer_role: peer_role.internal_error("Missing --peer-role")?,
            barrier_dir: barrier_dir.internal_error("Missing --barrier-dir")?,
            verify_first_output_isolated,
        })
    }
}

struct SpecCollector {
    sender: mpsc::UnboundedSender<ExternalRunnerSpec>,
}

#[async_trait]
impl TestExecutor for SpecCollector {
    async fn external_runner_spec(&self, spec: ExternalRunnerSpec) -> buck2_error::Result<()> {
        self.sender
            .unbounded_send(spec)
            .map_err(|e| buck2_error::internal_error!("Failed to queue runner spec: {e}"))?;
        Ok(())
    }

    async fn end_of_test_requests(&self) -> buck2_error::Result<()> {
        self.sender.close_channel();
        Ok(())
    }
}

async fn execute_target(
    client: &TestOrchestratorClient,
    spec: ExternalRunnerSpec,
    role: &str,
) -> buck2_error::Result<PathBuf> {
    let suite = format!(
        "{}//{}:{}",
        spec.target.cell, spec.target.package, spec.target.target
    );
    let target_name = spec.target.target.clone();
    let target_handle = spec.target.handle;

    let cmd: Vec<ArgValue> = spec
        .command
        .into_iter()
        .map(|value| ArgValue {
            content: ArgValueContent::ExternalRunnerSpecValue(value),
            format: None,
        })
        .collect();

    let out_name = OutputName::unchecked_new(OUT_DIR_NAME.to_owned());
    let mut env_entries: Vec<(String, ArgValue)> = spec
        .env
        .into_iter()
        .map(|(k, v)| {
            (
                k,
                ArgValue {
                    content: ArgValueContent::ExternalRunnerSpecValue(v),
                    format: None,
                },
            )
        })
        .collect();
    env_entries.push((
        "ROLE".to_owned(),
        ArgValue {
            content: ArgValueContent::ExternalRunnerSpecValue(ExternalRunnerSpecValue::Verbatim(
                role.to_owned(),
            )),
            format: None,
        },
    ));
    env_entries.push((
        "OUT_DIR".to_owned(),
        ArgValue {
            content: ArgValueContent::DeclaredOutput(out_name.clone()),
            format: None,
        },
    ));
    let env: BuckFixedSortedMap<String, ArgValue> = env_entries.into_iter().collect();

    let pre_create_dirs = vec![DeclaredOutput {
        name: out_name.clone(),
        remote_storage_config: RemoteStorageConfig::new(false),
    }];

    let stage = TestStage::Testing {
        suite: suite.clone(),
        testcases: vec!["test1".to_owned()],
        variant: None,
        repeat_count: None,
    };

    let response = client
        .execute2(
            stage,
            target_handle,
            cmd,
            env,
            Duration::from_secs(60),
            HostSharingRequirements::default(),
            pre_create_dirs,
            None,
            RequiredLocalResources { resources: vec![] },
            true,
            None,
        )
        .await
        .with_buck_error_context(|| format!("execute2 failed for {suite}"))?;

    let result = match response {
        ExecuteResponse::Result(result) => result,
        ExecuteResponse::Cancelled(_) => {
            return Err(internal_error!("execute2 cancelled for {suite}"));
        }
    };

    if result.status != (ExecutionStatus::Finished { exitcode: 0 }) {
        return Err(internal_error!(
            "Test {suite} failed with status {:?}",
            result.status
        ));
    }

    let out_dir = match result.outputs.get(&out_name) {
        Some(Output::LocalPath(path)) => path.as_path().to_path_buf(),
        other => {
            return Err(internal_error!(
                "Expected local path for `{OUT_DIR_NAME}` on {suite}, got {other:?}"
            ));
        }
    };

    let expected = format!("{role}:{target_name}");
    let marker_path = out_dir.join("marker");
    let actual = tokio::fs::read_to_string(&marker_path)
        .await
        .with_buck_error_context(|| format!("Reading `{}`", marker_path.display()))?;
    if actual != expected {
        return Err(internal_error!(
            "Output mismatch at `{}`: expected `{expected}`, got `{actual}`",
            marker_path.display()
        ));
    }

    client
        .report_test_result(TestResult {
            target: target_handle,
            name: suite,
            status: TestStatus::PASS,
            msg: None,
            duration: Some(result.execution_time),
            details: String::new(),
            max_memory_used_bytes: result.max_memory_used_bytes,
        })
        .await
        .buck_error_context("report_test_result failed")?;

    Ok(out_dir)
}

async fn write_barrier_file(dir: &Path, name: &str) -> buck2_error::Result<()> {
    let tmp = dir.join(format!("{name}.tmp"));
    let final_path = dir.join(name);
    tokio::fs::write(&tmp, b"ready")
        .await
        .with_buck_error_context(|| format!("Writing `{}`", tmp.display()))?;
    tokio::fs::rename(&tmp, &final_path)
        .await
        .with_buck_error_context(|| {
            format!("Renaming `{}` to `{}`", tmp.display(), final_path.display())
        })?;
    Ok(())
}

async fn wait_for_barrier_file(dir: &Path, name: &str) -> buck2_error::Result<()> {
    let path = dir.join(name);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while !tokio::fs::try_exists(&path)
        .await
        .with_buck_error_context(|| format!("Checking `{}`", path.display()))?
    {
        if tokio::time::Instant::now() >= deadline {
            return Err(internal_error!(
                "Timed out waiting for barrier file `{}`",
                path.display()
            ));
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Ok(())
}

#[tokio::main]
async fn main() -> buck2_error::Result<()> {
    let config = Config::parse()?;

    let orchestrator_io = TcpStream::connect(config.orchestrator_addr)
        .await
        .buck_error_context("Connecting to orchestrator")?;
    let executor_io = TcpStream::connect(config.executor_addr)
        .await
        .buck_error_context("Connecting to executor")?;
    let (read, write) = tokio::io::split(executor_io);
    let executor_channel = DuplexChannel::new(read, write);

    let (spec_sender, mut spec_receiver) = mpsc::unbounded();
    let executor_server = spawn_executor_server(
        executor_channel,
        SpecCollector {
            sender: spec_sender,
        },
    );
    let client = TestOrchestratorClient::new(orchestrator_io)
        .await
        .buck_error_context("Creating TestOrchestratorClient")?;

    let mut specs = Vec::new();
    while let Some(spec) = spec_receiver.next().await {
        specs.push(spec);
    }

    let first_idx = specs
        .iter()
        .position(|s| s.target.target == config.first)
        .with_internal_error(|| format!("Missing target `{}` in runner specs", config.first))?;
    let first_spec = specs.remove(first_idx);
    let second_idx = specs
        .iter()
        .position(|s| s.target.target == config.second)
        .with_internal_error(|| format!("Missing target `{}` in runner specs", config.second))?;
    let second_spec = specs.remove(second_idx);

    let first_out_dir = execute_target(&client, first_spec, &config.role).await?;

    // Signal that `execute2(--first)` has returned and its lease is held by this TestSession,
    // then wait for the peer session to reach the same point before running `--second`.
    write_barrier_file(&config.barrier_dir, &format!("{}.ready", config.role)).await?;
    wait_for_barrier_file(&config.barrier_dir, &format!("{}.ready", config.peer_role)).await?;

    let _second_out_dir = execute_target(&client, second_spec, &config.role).await?;

    if config.verify_first_output_isolated {
        write_barrier_file(&config.barrier_dir, &format!("{}.done", config.role)).await?;
        wait_for_barrier_file(&config.barrier_dir, &format!("{}.done", config.peer_role)).await?;

        let expected = format!("{}:{}", config.role, config.first);
        let marker_path = first_out_dir.join("marker");
        let actual = tokio::fs::read_to_string(&marker_path)
            .await
            .with_buck_error_context(|| format!("Re-reading `{}`", marker_path.display()))?;
        if actual != expected {
            return Err(internal_error!(
                "First output `{}` was overwritten by peer session: expected `{expected}`, got `{actual}`",
                marker_path.display()
            ));
        }
    }

    client
        .end_of_test_results(0)
        .await
        .buck_error_context("end_of_test_results failed")?;
    executor_server
        .shutdown()
        .await
        .buck_error_context("Shutting down executor server")?;
    Ok(())
}
