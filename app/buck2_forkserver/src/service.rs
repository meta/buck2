/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::borrow::Cow;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::fs::File;
#[cfg(all(fbcode_build, target_os = "linux"))]
use std::fs::OpenOptions;
#[cfg(all(fbcode_build, target_os = "linux"))]
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
#[cfg(all(fbcode_build, target_os = "linux"))]
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::path::PathBuf;
use std::pin::Pin;
use std::process::Command;
use std::sync::Arc;

use buck2_common::convert::ProstDurationExt;
use buck2_core::logging::LogConfigurationReloadHandle;
use buck2_error::BuckErrorContext;
use buck2_error::BuckErrorOptionContext;
use buck2_error::internal_error;
use buck2_execute_local::DefaultKillProcess;
use buck2_execute_local::GatherOutputStatus;
use buck2_execute_local::StdRedirectPaths;
use buck2_execute_local::maybe_absolutize_exe;
use buck2_execute_local::spawn_command_and_stream_events;
use buck2_execute_local::status_decoder::DefaultStatusDecoder;
use buck2_execute_local::status_decoder::MiniperfStatusDecoder;
use buck2_forkserver_proto::CommandRequest;
use buck2_forkserver_proto::RequestEvent;
use buck2_forkserver_proto::SetLogFilterRequest;
use buck2_forkserver_proto::SetLogFilterResponse;
use buck2_forkserver_proto::forkserver_server::Forkserver;
#[cfg(all(fbcode_build, target_os = "linux"))]
use buck2_fs::error::IoResultExt;
#[cfg(all(fbcode_build, target_os = "linux"))]
use buck2_fs::fs_util;
use buck2_fs::fs_util::PinnedExecutable;
use buck2_fs::paths::abs_norm_path::AbsNormPath;
use buck2_fs::paths::abs_norm_path::AbsNormPathBuf;
use buck2_fs::paths::abs_path::AbsPath;
#[cfg(all(fbcode_build, target_os = "linux"))]
use buck2_fs::paths::forward_rel_path::ForwardRelativePath;
use buck2_grpc::status_from_error;
use buck2_resource_control::ActionFreezeEvent;
use buck2_resource_control::ActionFreezeEventReceiver;
use buck2_resource_control::path::CgroupPathBuf;
use buck2_util::process::background_command;
use buck2_util::process::inherit_across_exec;
use futures::FutureExt;
use futures::pin_mut;
use futures::stream::Stream;
use futures::stream::StreamExt;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio_stream::wrappers::UnboundedReceiverStream;
use tonic::Request;
use tonic::Response;
use tonic::Status;
use tonic::Streaming;

use crate::convert::encode_event_stream;

// Not quite BoxStream: it has to be Sync (...)
type RunStream =
    Pin<Box<dyn Stream<Item = Result<buck2_forkserver_proto::CommandEvent, Status>> + Send>>;

struct ValidatedCommand {
    exe: PathBuf,
    argv0: Option<OsString>,
    #[cfg(all(fbcode_build, target_os = "linux"))]
    mapped_execution: bool,
    argv: Vec<Vec<u8>>,
    env: Vec<buck2_forkserver_proto::EnvDirective>,
    cwd: PathBuf,
    timeout: Option<std::time::Duration>,
    enable_miniperf: bool,
    std_redirects: Option<StdRedirectPaths>,
    graceful_shutdown_timeout_s: Option<u32>,
    timeout_grace_period_s: Option<u32>,
    command_cgroup: Option<CgroupPathBuf>,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    network_access: Option<buck2_data::NetworkAccess>,
    kill_detached_descendants: bool,
}

impl ValidatedCommand {
    fn try_from(cmd_request: CommandRequest) -> buck2_error::Result<Self> {
        let CommandRequest {
            exe,
            argv,
            env,
            cwd,
            timeout,
            enable_miniperf,
            std_redirects,
            graceful_shutdown_timeout_s,
            command_cgroup,
            network_access,
            timeout_grace_period_s,
            kill_detached_descendants,
            mapped_execution,
        } = cmd_request;

        let exe = OsStr::from_bytes(&exe);
        let cwd = OsStr::from_bytes(&cwd.as_ref().internal_error("Missing cwd")?.path);
        let cwd = AbsPath::new(Path::new(cwd)).buck_error_context("Invalid cwd")?;

        let timeout = timeout
            .map(|t| t.try_into_duration())
            .transpose()
            .buck_error_context("Invalid timeout")?;

        let program = if mapped_execution && !exe.as_bytes().contains(&b'/') {
            Cow::Borrowed(Path::new(exe))
        } else {
            maybe_absolutize_exe(exe, cwd)?
        };
        let argv0 = (mapped_execution && program.as_os_str() != exe).then(|| exe.to_owned());

        let command_cgroup = command_cgroup.map(|cg| {
            CgroupPathBuf::new(AbsNormPathBuf::new(cg.into()).expect("Set correctly by caller"))
        });

        let std_redirects = std_redirects.map(|std_redirects| StdRedirectPaths {
            stdout: AbsNormPathBuf::new(std_redirects.stdout.into())
                .expect("Set correctly by caller"),
            stderr: AbsNormPathBuf::new(std_redirects.stderr.into())
                .expect("Set correctly by caller"),
        });

        Ok(ValidatedCommand {
            exe: program.into_owned(),
            argv0,
            #[cfg(all(fbcode_build, target_os = "linux"))]
            mapped_execution,
            argv,
            env,
            cwd: cwd.to_path_buf(),
            timeout,
            enable_miniperf,
            std_redirects,
            graceful_shutdown_timeout_s,
            timeout_grace_period_s,
            command_cgroup,
            network_access: network_access
                .map(buck2_data::NetworkAccess::try_from)
                .transpose()
                .map_err(|v| internal_error!("Invalid network_access value: {}", v))?,
            kill_detached_descendants: kill_detached_descendants.unwrap_or(false),
        })
    }
}

pub(crate) struct UnixForkserverService {
    log_reload_handle: Arc<dyn LogConfigurationReloadHandle>,

    /// State for Miniperf.
    miniperf: Option<MiniperfContainer>,
}

impl UnixForkserverService {
    pub(crate) fn new(
        log_reload_handle: Arc<dyn LogConfigurationReloadHandle>,
        state_dir: &AbsNormPath,
    ) -> buck2_error::Result<Self> {
        let miniperf = MiniperfContainer::new(state_dir)?;
        Ok(Self {
            log_reload_handle,
            miniperf,
        })
    }

    async fn parse_command_request(
        stream: &mut Streaming<RequestEvent>,
    ) -> buck2_error::Result<CommandRequest> {
        let cmd_request = stream
            .message()
            .await?
            .and_then(|m| m.data)
            .and_then(|m| match m {
                buck2_forkserver_proto::request_event::Data::CommandRequest(r) => Some(r),
                _ => None,
            })
            .internal_error("RequestEvent was not a CommandRequest!")?;
        Ok(cmd_request)
    }

    fn configure_environment(
        cmd: &mut std::process::Command,
        env_directives: &[buck2_forkserver_proto::EnvDirective],
    ) -> buck2_error::Result<()> {
        use buck2_forkserver_proto::env_directive::Data;

        for directive in env_directives {
            match directive
                .data
                .as_ref()
                .internal_error("EnvDirective is missing data")?
            {
                Data::Clear(..) => {
                    cmd.env_clear();
                }
                Data::Set(var) => {
                    cmd.env(OsStr::from_bytes(&var.key), OsStr::from_bytes(&var.value));
                }
                Data::Remove(var) => {
                    cmd.env_remove(OsStr::from_bytes(&var.key));
                }
            }
        }
        Ok(())
    }

    fn setup_process_command(
        &self,
        validated_cmd: &ValidatedCommand,
    ) -> buck2_error::Result<(Command, Option<File>)> {
        // Miniperf takes an executable path but cannot set a different argv[0].
        let (mut cmd, miniperf_output) = match (
            validated_cmd.enable_miniperf && validated_cmd.argv0.is_none(),
            &self.miniperf,
        ) {
            // Wraps the user command with miniperf for performance monitoring
            (true, Some(miniperf)) => {
                let output = MiniperfContainer::new_output()?;
                let mut cmd = background_command(miniperf.miniperf.program());
                cmd.arg0(miniperf.miniperf.path().as_path());
                // Inheriting a descriptor makes `Command` spawn with fork + exec instead of
                // `posix_spawn`.
                let output_fd = inherit_across_exec(
                    &mut cmd,
                    output
                        .try_clone()
                        .buck_error_context("Error duplicating the miniperf output descriptor")?
                        .into(),
                );
                cmd.arg(output_fd.to_string());
                cmd.arg(&validated_cmd.exe);
                (cmd, Some(output))
            }
            // Direct execution of the command
            _ => {
                let mut cmd = background_command(&validated_cmd.exe);
                if let Some(argv0) = &validated_cmd.argv0 {
                    cmd.arg0(argv0);
                }
                (cmd, None)
            }
        };

        cmd.current_dir(&validated_cmd.cwd);
        cmd.args(validated_cmd.argv.iter().map(|a| OsStr::from_bytes(a)));

        Self::configure_environment(&mut cmd, &validated_cmd.env)?;

        #[cfg(target_os = "linux")]
        if validated_cmd
            .network_access
            .is_some_and(is_restricted_network_access)
        {
            #[cfg(fbcode_build)]
            if !validated_cmd.mapped_execution {
                cmd.env("INSIDE_NETWORK_ISOLATION", "1");
                cmd.env("DOTSLASH_OFFLINE", "1");
            }

            // Safety: unshare() is async-signal-safe.
            // It only makes a single syscall with no memory allocation.
            unsafe {
                cmd.pre_exec(|| {
                    nix::sched::unshare(
                        nix::sched::CloneFlags::CLONE_NEWUSER
                            | nix::sched::CloneFlags::CLONE_NEWNET,
                    )
                    .map_err(|e| std::io::Error::from_raw_os_error(e as i32))
                });
            }
        }

        // cmd: ready-to-spawn process command
        // miniperf_output: the file miniperf writes its output to (if monitoring)
        Ok((cmd, miniperf_output))
    }

    async fn create_command_stream(
        cmd: Command,
        validated_cmd: ValidatedCommand,
        cancellation: impl futures::Future<Output = buck2_error::Result<GatherOutputStatus>>
        + Send
        + Unpin
        + 'static,
        miniperf_output: Option<File>,
        freeze_rx: impl ActionFreezeEventReceiver,
    ) -> buck2_error::Result<RunStream> {
        let timeout = validated_cmd.timeout;
        let kill_process = DefaultKillProcess {
            graceful_shutdown_timeout_s: validated_cmd.graceful_shutdown_timeout_s,
            timeout_grace_period_s: validated_cmd.timeout_grace_period_s,
            kill_detached_descendants: validated_cmd.kill_detached_descendants,
        };
        let std_redirects = validated_cmd.std_redirects;
        let cgroup = validated_cmd.command_cgroup.clone();
        let stream = match miniperf_output {
            Some(out) => spawn_command_and_stream_events(
                cmd,
                timeout,
                cancellation,
                MiniperfStatusDecoder::new(out),
                kill_process,
                std_redirects,
                false,
                cgroup,
                freeze_rx,
            )
            .await?
            .left_stream(),
            None => spawn_command_and_stream_events(
                cmd,
                timeout,
                cancellation,
                DefaultStatusDecoder,
                kill_process,
                std_redirects,
                false,
                cgroup,
                freeze_rx,
            )
            .await?
            .right_stream(),
        };

        let stream = encode_event_stream(stream);
        Ok(Box::pin(stream) as _)
    }
}

#[cfg(target_os = "linux")]
fn is_restricted_network_access(network_access: buck2_data::NetworkAccess) -> bool {
    match network_access {
        buck2_data::NetworkAccess::All => false,
        buck2_data::NetworkAccess::None
        | buck2_data::NetworkAccess::Loopback
        | buck2_data::NetworkAccess::Strict
        | buck2_data::NetworkAccess::Private => true,
    }
}

#[async_trait::async_trait]
impl Forkserver for UnixForkserverService {
    type RunStream = RunStream;

    async fn run(
        &self,
        req: Request<Streaming<RequestEvent>>,
    ) -> Result<Response<Self::RunStream>, Status> {
        let stream: buck2_error::Result<Self::RunStream> = async move {
            let mut stream = req.into_inner();

            let cmd_request = Self::parse_command_request(&mut stream).await?;
            let validated_cmd = ValidatedCommand::try_from(cmd_request)?;

            let (cancel_tx, cancel_rx) = oneshot::channel();
            let (freeze_tx, freeze_rx) = mpsc::unbounded_channel();

            // A task that splits the incoming events up into the freeze requests and cancel request
            tokio::spawn(async move {
                pin_mut!(stream);
                while let Some(m) = stream.next().await {
                    let err = match m {
                        Ok(m) => match m.data {
                            Some(d) => match d {
                                buck2_forkserver_proto::request_event::Data::CommandRequest(_) => {
                                    buck2_error::internal_error!("Non-leading command request")
                                }
                                buck2_forkserver_proto::request_event::Data::CancelRequest(_) => {
                                    drop(cancel_tx.send(Ok(GatherOutputStatus::Cancelled)));
                                    break;
                                }
                                buck2_forkserver_proto::request_event::Data::FreezeRequest(_) => {
                                    drop(freeze_tx.send(ActionFreezeEvent::Freeze));
                                    continue;
                                }
                                buck2_forkserver_proto::request_event::Data::UnfreezeRequest(_) => {
                                    drop(freeze_tx.send(ActionFreezeEvent::Unfreeze));
                                    continue;
                                }
                            },
                            None => continue,
                        },
                        Err(e) => e.into(),
                    };
                    drop(cancel_tx.send(Err(err)));
                    break;
                }
            });

            let cancel = cancel_rx.map(|r| match r {
                Ok(res) => res,
                Err(_) => Ok(GatherOutputStatus::Cancelled),
            });

            let (cmd, miniperf_output) = self.setup_process_command(&validated_cmd)?;

            let stream = Self::create_command_stream(
                cmd,
                validated_cmd,
                cancel,
                miniperf_output,
                UnboundedReceiverStream::new(freeze_rx),
            )
            .await?;

            Ok(stream)
        }
        .await;

        stream.map(Response::new).map_err(|e| status_from_error(&e))
    }

    async fn set_log_filter(
        &self,
        req: Request<SetLogFilterRequest>,
    ) -> Result<Response<SetLogFilterResponse>, Status> {
        self.log_reload_handle
            .update_log_filter(&req.get_ref().log_filter)
            .buck_error_context("Error updating forkserver filter")
            .map_err(|e| Status::invalid_argument(format!("{e:#}")))?;

        Ok(Response::new(SetLogFilterResponse {}))
    }
}

struct MiniperfContainer {
    /// The Miniperf binary
    miniperf: PinnedExecutable,
}

impl MiniperfContainer {
    fn new(forkserver_state_dir: &AbsNormPath) -> buck2_error::Result<Option<Self>> {
        #[cfg(not(all(fbcode_build, target_os = "linux")))]
        {
            let _ = forkserver_state_dir;
            return Ok(None);
        };

        #[cfg(all(fbcode_build, target_os = "linux"))]
        {
            let miniperf =
                forkserver_state_dir.join(ForwardRelativePath::unchecked_new("miniperf"));

            fs_util::remove_all(&miniperf).categorize_internal()?;
            fs_util::create_dir_all(forkserver_state_dir)?;

            let mut opts = OpenOptions::new();
            opts.create_new(true);
            opts.write(true);

            opts.mode(0o755);

            let mut miniperf_writer = opts
                .open(miniperf.as_path())
                .with_buck_error_context(|| format!("Error opening: `{}`", miniperf.display()))?;

            // Raw zstd rather than Managed Compression: this must decode with
            // no configuration or network access.
            zstd::stream::copy_decode(buck2_miniperf_data::get(), &mut miniperf_writer)
                .and_then(|()| miniperf_writer.flush())
                .with_buck_error_context(|| {
                    format!("Error writing miniperf to `{}`", miniperf.display())
                })?;
            // A file that is open for writing cannot be exec'd.
            drop(miniperf_writer);

            let miniperf = fs_util::pin_executable(&miniperf).categorize_internal()?;

            Ok(Some(Self { miniperf }))
        }
    }

    /// A file for one Miniperf process to write its output to. It has no path: Miniperf inherits
    /// its descriptor.
    fn new_output() -> buck2_error::Result<File> {
        #[cfg(not(target_os = "linux"))]
        {
            Err(internal_error!("Miniperf is only available on Linux"))
        }

        #[cfg(target_os = "linux")]
        {
            let fd = nix::sys::memfd::memfd_create(
                c"buck2-miniperf-output",
                nix::sys::memfd::MFdFlags::MFD_CLOEXEC,
            )
            .map_err(std::io::Error::from)
            .buck_error_context("Error creating a file for miniperf output")?;
            Ok(File::from(fd))
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::io::Seek;
    use std::os::fd::AsRawFd;
    use std::process::Stdio;

    use super::*;

    #[test]
    fn test_output_is_inherited_only_through_inherit_across_exec() -> buck2_error::Result<()> {
        let write_to = |output: &File, inherit: bool| -> buck2_error::Result<bool> {
            let mut cmd = background_command("sh");
            let fd = if inherit {
                inherit_across_exec(&mut cmd, output.try_clone()?.into())
            } else {
                output.as_raw_fd()
            };
            cmd.arg("-c")
                .arg(format!("echo written >&{fd}"))
                .stderr(Stdio::null());
            Ok(cmd.status()?.success())
        };

        let mut output = MiniperfContainer::new_output()?;
        assert!(
            !write_to(&output, false)?,
            "The output should be closed on exec by default"
        );
        assert!(write_to(&output, true)?);

        output.rewind()?;
        assert_eq!(std::io::read_to_string(&mut output)?, "written\n");
        Ok(())
    }
}
