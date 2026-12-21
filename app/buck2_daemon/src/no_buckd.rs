/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::time::Duration;

use buck2_client_ctx::daemon::client::BuckdLifecycleLock;
use buck2_client_ctx::daemon::client::connect::buckd_connect_timeout;
use buck2_client_ctx::daemon::client::connect::buckd_startup_init_timeout;
use buck2_client_ctx::daemon::client::kill::kill_command_impl;
use buck2_client_ctx::startup_deadline::StartupDeadline;
use buck2_common::daemon_dir::DaemonDir;
use buck2_common::init::DaemonStartupConfig;
use buck2_common::invocation_paths::InvocationPaths;
use buck2_core::logging::LogConfigurationReloadHandle;
use buck2_error::buck2_error;
use buck2_util::threads::thread_spawn;

use crate::daemon::DaemonCommand;

/// Keeps `BuckdLifecycleLock` held across killing any prior daemon, spawning the in-process
/// daemon thread, and waiting until the worker thread publishes `buckd.pid`/`buckd.info` and
/// begins serving (or exits). Transferring lock ownership into the worker ensures that even if the
/// caller times out waiting for startup, the lock stays held until the background thread actually
/// publishes or stops — preventing a concurrent `--start-daemon-only-if-vacant-unshared` client
/// from probing an empty slot and racing with late publication.
async fn run_in_process_startup_under_lifecycle_lock<F>(
    daemon_dir: DaemonDir,
    connect_timeout: Duration,
    startup_timeout: Duration,
    spawn_in_process: F,
) -> buck2_error::Result<()>
where
    F: FnOnce(
        tokio::sync::mpsc::UnboundedSender<buck2_error::Result<()>>,
        BuckdLifecycleLock,
    ) -> buck2_error::Result<()>,
{
    let lifecycle_lock = BuckdLifecycleLock::lock_with_timeout(
        daemon_dir,
        StartupDeadline::duration_from_now(connect_timeout)?,
    )
    .await?;

    kill_command_impl(
        &lifecycle_lock,
        "A command with `--no-buckd` is invoked",
        true,
    )
    .await?;

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    spawn_in_process(tx, lifecycle_lock)?;

    // Wait for the daemon to publish its metadata and start serving (or fail). Ownership of
    // `lifecycle_lock` remains with the worker thread so a caller timeout cannot release it early.
    StartupDeadline::duration_from_now(startup_timeout)?
        .run("starting in-process daemon", async {
            match rx.recv().await {
                Some(r) => r,
                None => Err(buck2_error!(
                    buck2_error::ErrorTag::Tier0,
                    "In-process daemon failed to start and we don't know why"
                )),
            }
        })
        .await
}

pub fn start_in_process_daemon(
    daemon_startup_config: &DaemonStartupConfig,
    paths: InvocationPaths,
    runtime: &tokio::runtime::Runtime,
) -> buck2_error::Result<Option<Box<dyn FnOnce() -> buck2_error::Result<()> + Send + Sync>>> {
    let handle = runtime.handle().clone();
    let daemon_startup_config = daemon_startup_config.clone();
    // Create a function which kills an existing daemon, and then spawns an in-process one.
    Ok(Some(Box::new(move || {
        // The in-process daemon replaces any resident one, so the first command that actually
        // connects kills it, right before starting its own. For a command that never connects
        // to a daemon `--no-buckd` is a no-op.
        //
        // With no daemon recorded there is nothing to replace, and `kill` would only report
        // that on every invocation.
        let daemon_dir = paths.daemon_dir()?;
        let connect_timeout = buckd_connect_timeout()?;
        let startup_timeout = buckd_startup_init_timeout()?;
        tokio::task::block_in_place(|| {
            handle.block_on(run_in_process_startup_under_lifecycle_lock(
                daemon_dir,
                connect_timeout,
                startup_timeout,
                move |tx, lifecycle_lock| {
                    // Spawn a thread which runs the daemon and owns `lifecycle_lock` until
                    // metadata publication (`ready`) or thread exit.
                    thread_spawn("buck2-no-buckd", move || {
                        let tx_clone = tx.clone();
                        let lock_slot =
                            std::sync::Arc::new(std::sync::Mutex::new(Some(lifecycle_lock)));
                        let lock_for_ready = lock_slot.clone();
                        let result = DaemonCommand::new_in_process(daemon_startup_config).exec(
                            <dyn LogConfigurationReloadHandle>::noop(),
                            paths,
                            true,
                            Box::new(move || {
                                drop(
                                    lock_for_ready
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .take(),
                                );
                                drop(tx_clone.send(Ok(())));
                            }),
                        );
                        drop(lock_slot.lock().unwrap_or_else(|e| e.into_inner()).take());
                        // Since `tx` is unbounded, there's race here: it is possible
                        // that error message will be lost in the channel and not reported anywhere.
                        // Not an issue practically, because daemon does not usually error
                        // after it started listening.
                        if let Err(e) = tx.send(result) {
                            match e.0 {
                                Ok(()) => drop(buck2_client_ctx::eprintln!(
                                    "In-process daemon gracefully stopped"
                                )),
                                Err(e) => drop(buck2_client_ctx::eprintln!(
                                    "In-process daemon run failed: {:#}",
                                    e
                                )),
                            }
                        }
                    })?;
                    Ok(())
                },
            ))
        })
    })))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use buck2_fs::paths::abs_norm_path::AbsNormPathBuf;

    use super::*;

    struct TempTestDir(PathBuf);

    impl TempTestDir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "buck2-no-buckd-test-{name}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempTestDir {
        fn drop(&mut self) {
            let _unused = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn test_in_process_startup_holds_lifecycle_lock_until_ready() {
        let tmp = TempTestDir::new("lifecycle-lock");
        let daemon_dir = DaemonDir {
            path: AbsNormPathBuf::new(tmp.0.join("daemon")).unwrap(),
        };
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();

        let dir_for_task = daemon_dir.clone();
        let dir_for_publish = daemon_dir.clone();
        let startup_fut = run_in_process_startup_under_lifecycle_lock(
            dir_for_task,
            Duration::from_secs(5),
            Duration::from_secs(5),
            move |ready_tx, lifecycle_lock| {
                tokio::spawn(async move {
                    let _ = started_tx.send(());
                    let _ = release_rx.await;
                    std::fs::write(dir_for_publish.buckd_pid(), "12345\n").unwrap();
                    drop(lifecycle_lock);
                    let _unused = ready_tx.send(Ok(()));
                });
                Ok(())
            },
        );

        let dir_for_probe = daemon_dir.clone();
        let probe_fut = async move {
            // Pause right after kill_command_impl and before the in-process daemon publishes metadata.
            started_rx.await.unwrap();

            // A concurrent vacant-unshared client using non-blocking try_lock must decline
            // immediately while in-process startup is still in flight.
            assert!(
                BuckdLifecycleLock::try_lock(dir_for_probe)
                    .await
                    .unwrap()
                    .is_none(),
                "lifecycle lock must remain held until in-process daemon signals readiness"
            );

            // Allow the in-process daemon to publish its metadata and finish startup.
            release_tx.send(()).unwrap();
        };

        let (startup_res, ()) = tokio::join!(startup_fut, probe_fut);
        startup_res.unwrap();
        assert_eq!(
            std::fs::read_to_string(daemon_dir.buckd_pid()).unwrap(),
            "12345\n",
            "in-process daemon metadata must remain intact"
        );

        // Once startup completes, the lifecycle lock is released.
        assert!(
            BuckdLifecycleLock::try_lock(daemon_dir)
                .await
                .unwrap()
                .is_some(),
            "lifecycle lock should be released after readiness"
        );
    }

    #[tokio::test]
    async fn test_in_process_startup_keeps_lifecycle_lock_after_caller_timeout() {
        let tmp = TempTestDir::new("lifecycle-lock-timeout");
        let daemon_dir = DaemonDir {
            path: AbsNormPathBuf::new(tmp.0.join("daemon")).unwrap(),
        };
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();

        let dir_for_publish = daemon_dir.clone();
        let err = run_in_process_startup_under_lifecycle_lock(
            daemon_dir.clone(),
            Duration::from_secs(5),
            Duration::from_millis(50),
            move |ready_tx, lifecycle_lock| {
                tokio::spawn(async move {
                    let _ = started_tx.send(());
                    let _ = release_rx.await;
                    std::fs::write(dir_for_publish.buckd_pid(), "67890\n").unwrap();
                    drop(lifecycle_lock);
                    let _unused = ready_tx.send(Ok(()));
                    let _ = done_tx.send(());
                });
                Ok(())
            },
        )
        .await
        .expect_err("caller must time out when worker stalls before publication");
        assert!(
            format!("{err:#}").contains("starting in-process daemon"),
            "unexpected timeout error: {err:#}"
        );
        started_rx.await.unwrap();

        // Even after the caller timed out and returned, the stalled worker still owns
        // `BuckdLifecycleLock`, so a concurrent vacant-unshared client must still decline.
        assert!(
            BuckdLifecycleLock::try_lock(daemon_dir.clone())
                .await
                .unwrap()
                .is_none(),
            "lifecycle lock must stay held after caller timeout until worker publishes or exits"
        );

        // Once the worker publishes and drops the lock, try_lock succeeds and sees the metadata.
        release_tx.send(()).unwrap();
        done_rx.await.unwrap();
        assert_eq!(
            std::fs::read_to_string(daemon_dir.buckd_pid()).unwrap(),
            "67890\n",
        );
        assert!(
            BuckdLifecycleLock::try_lock(daemon_dir)
                .await
                .unwrap()
                .is_some(),
            "lifecycle lock should be released once worker finishes"
        );
    }
}
