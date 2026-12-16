/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

pub(crate) mod build_graph_stats;
pub(crate) mod build_id_writer;
pub(crate) mod classify_server_stderr;
pub(crate) mod console_output_limit;
pub(crate) mod daemon_event_log_upload;
#[cfg(target_os = "windows")]
pub(crate) mod daemon_exit_windows;
pub(crate) mod emit_event;
pub(crate) mod errorconsole;
pub mod event_log;
pub(crate) mod health_check_subscriber;
#[cfg(target_os = "linux")]
pub(crate) mod oom;
#[cfg(target_os = "macos")]
pub(crate) mod oom_macos;
// Only the internal RE client writes REClientFolly.log for this subscriber to upload.
#[cfg(fbcode_build)]
pub mod re_log;
pub mod recorder;
pub(crate) mod simpleconsole;
pub mod stdout_stderr_forwarder;
pub mod subscriber;
pub mod superconsole;
pub(crate) mod system_warning;
pub(crate) mod test_id_writer;
