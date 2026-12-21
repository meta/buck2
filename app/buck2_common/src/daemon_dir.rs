/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use buck2_fs::paths::abs_norm_path::AbsNormPathBuf;
use buck2_fs::paths::file_name::FileName;

/// `~/.buck/buckd/repo-path` directory.
#[derive(Debug, Clone, derive_more::Display)]
#[display("{}", path.display())]
pub struct DaemonDir {
    pub path: AbsNormPathBuf,
}

impl DaemonDir {
    /// Path to `buckd.info` file.
    pub fn buckd_info(&self) -> AbsNormPathBuf {
        self.path.join(FileName::new("buckd.info").unwrap())
    }

    /// Path to `buckd.stdout` file.
    pub fn buckd_stdout(&self) -> AbsNormPathBuf {
        self.path.join(FileName::new("buckd.stdout").unwrap())
    }

    /// Path to `buckd.stderr` file.
    pub fn buckd_stderr(&self) -> AbsNormPathBuf {
        self.path.join(FileName::new("buckd.stderr").unwrap())
    }

    /// Path to `buckd.pid` file.
    pub fn buckd_pid(&self) -> AbsNormPathBuf {
        self.path.join(FileName::new("buckd.pid").unwrap())
    }

    pub fn buckd_error_log(&self) -> AbsNormPathBuf {
        self.path.join(FileName::new("buckd.error.log").unwrap())
    }

    /// Path to `buckd.launch` fencing record written under `BuckdStartupLock` immediately after
    /// spawning a Unix daemon launcher.
    pub fn buckd_launch(&self) -> AbsNormPathBuf {
        self.path.join(FileName::new("buckd.launch").unwrap())
    }

    /// Filename prefix for shared-tenant registration intent files written under the tenant's
    /// `BuckdLifecycleLock` before releasing the lock to run `unstable_register_tenant`.
    pub const BUCKD_REGISTERING_PREFIX: &'static str = "buckd.registering.";

    /// Path to a per-attempt shared-tenant registration intent file inside `daemon_dir`.
    pub fn buckd_registering(&self, token: &str) -> buck2_error::Result<AbsNormPathBuf> {
        let name = format!("{}{token}", Self::BUCKD_REGISTERING_PREFIX);
        Ok(self.path.join(FileName::new(&name)?))
    }
}
