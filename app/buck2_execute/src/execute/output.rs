/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::fmt;
use std::fmt::Debug;

use buck2_common::file_ops::metadata::FileDigest;
use buck2_core::soft_error_or_panic;
use buck2_error::BuckErrorContext;
use futures::future;
use remote_execution::InlinedBlobWithDigest;
use remote_execution::TDigest;

use crate::digest::CasDigestConversionResultExt;
use crate::digest::CasDigestFromReExt;
use crate::digest::CasDigestToReExt;
use crate::digest_config::DigestConfig;
use crate::re::manager::ManagedRemoteExecutionClient;
use crate::re::streams::RemoteCommandStdStreams;

/// The largest stdout or stderr of a command that is downloaded to be shown. 4MBs seems like a
/// reasonably large volume of output. There is no research or science behind this number.
const MAX_STREAM_DOWNLOAD_SIZE: i64 = 4 * 1024 * 1024;

/// The largest stderr that is prefetched for a command that succeeded, unless its action
/// always prints it. It is shown only to a user who asks for the stderr of commands that
/// succeed, and every byte of it is in the events of the command's action.
const MAX_QUIET_STDERR_PREFETCH_SIZE: i64 = 64 * 1024;

/// A pair of streams.
#[allow(clippy::manual_non_exhaustive)]
#[derive(Debug)]
pub struct StdStreamPair<T> {
    pub stdout: T,
    pub stderr: T,
}

#[derive(Clone)]
pub enum ReStdStream {
    /// Raw bytes received inline from RE.
    Raw(Vec<u8>),

    /// Output not available inline, we have a digest.
    Digest(TDigest),

    /// This output was not available inline, but was prefetched. The prefetch might be lossy. We
    /// have a digest to access the full data if needed.
    PrefetchedLossy { data: String, digest: TDigest },

    /// There was no output made available by RE.
    None,
}

impl ReStdStream {
    pub fn new(raw: Option<Vec<u8>>, digest: Option<TDigest>) -> Self {
        match (raw, digest) {
            (Some(raw), _) if !raw.is_empty() => Self::Raw(raw),
            (_, Some(digest)) => Self::Digest(digest),
            (_, None) => Self::None,
        }
    }

    pub fn into_raw_or_digest(self) -> (Option<Vec<u8>>, Option<TDigest>) {
        match self {
            Self::Raw(raw) => (Some(raw), None),
            Self::Digest(digest) | Self::PrefetchedLossy { digest, .. } => (None, Some(digest)),
            Self::None => (None, None),
        }
    }

    fn download_blob_help(digest: &TDigest, digest_config: DigestConfig) -> String {
        if buck2_core::is_open_source() {
            String::new()
        } else {
            format!(
                " - to view type `frecli cas download-blob {}`",
                FileDigest::from_re(digest, digest_config).as_display()
            )
        }
    }

    pub(crate) async fn to_lossy(
        &self,
        client: &ManagedRemoteExecutionClient,
        digest_config: DigestConfig,
    ) -> String {
        self.to_lossy_up_to(MAX_STREAM_DOWNLOAD_SIZE, client, digest_config)
            .await
    }

    /// As `to_lossy`, but an output of more than `max_download_size` bytes that is not here
    /// yet is not downloaded: what is returned says where it is.
    async fn to_lossy_up_to(
        &self,
        max_download_size: i64,
        client: &ManagedRemoteExecutionClient,
        digest_config: DigestConfig,
    ) -> String {
        match self {
            Self::Raw(raw) => String::from_utf8_lossy(raw).into_owned(),
            Self::Digest(digest) if digest.size_in_bytes <= max_download_size => {
                match client.download_blob(digest).await {
                    Ok(bytes) => String::from_utf8_lossy(&bytes).to_string(),
                    Err(e) => {
                        soft_error_or_panic!(
                            "action_output_download_failed",
                            e.context("Failed to download action stderr")
                        );
                        format!(
                            "Result could not be downloaded{}",
                            Self::download_blob_help(digest, digest_config),
                        )
                    }
                }
            }
            Self::PrefetchedLossy { data, .. } => data.clone(),
            Self::Digest(digest) => {
                format!(
                    "Result too large to display{}",
                    Self::download_blob_help(digest, digest_config),
                )
            }
            Self::None => String::new(),
        }
    }

    pub(crate) async fn into_bytes(
        self,
        client: &ManagedRemoteExecutionClient,
        digest_config: DigestConfig,
    ) -> buck2_error::Result<Vec<u8>> {
        match self {
            Self::Raw(raw) => Ok(raw),
            Self::Digest(digest) | Self::PrefetchedLossy { digest, .. } => {
                let bytes = client
                    .download_blob(&digest)
                    .await
                    .with_buck_error_context(|| {
                        format!(
                            "Error downloading from {}",
                            FileDigest::from_re(&digest, digest_config).as_display()
                        )
                    })?;
                Ok(bytes)
            }
            Self::None => Ok(Vec::new()),
        }
    }

    /// Prefetch the output, if relevant. One that is not `always_shown` is downloaded only
    /// if it is small.
    pub(crate) async fn prefetch_lossy(
        &mut self,
        always_shown: bool,
        client: &ManagedRemoteExecutionClient,
        digest_config: DigestConfig,
    ) {
        if let Self::Digest(digest) = &self {
            let max_download_size = if always_shown {
                MAX_STREAM_DOWNLOAD_SIZE
            } else {
                MAX_QUIET_STDERR_PREFETCH_SIZE
            };
            let data = self
                .to_lossy_up_to(max_download_size, client, digest_config)
                .await;
            *self = Self::PrefetchedLossy {
                data,
                digest: digest.clone(),
            };
        }
    }
}

impl fmt::Display for ReStdStream {
    fn fmt(&self, fmt: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Raw(raw) => {
                write!(fmt, "raw = `{}`", String::from_utf8_lossy(raw))?;
            }
            Self::Digest(digest) | Self::PrefetchedLossy { digest, .. } => {
                write!(fmt, "digest = `{digest}`",)?;
            }
            Self::None => {
                write!(fmt, "none")?;
            }
        }

        Ok(())
    }
}

impl fmt::Debug for ReStdStream {
    fn fmt(&self, fmt: &mut fmt::Formatter) -> fmt::Result {
        write!(fmt, "ReStdStream({self})")
    }
}

#[derive(Debug, derive_more::From, Clone)]
#[derive(Default)]
pub enum CommandStdStreams {
    Local {
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    },

    Remote(RemoteCommandStdStreams),

    #[default]
    Empty,
}

impl CommandStdStreams {
    /// Access this data as lossy stdout / stderr. This is designed for human consumption.
    pub async fn to_lossy(&self) -> StdStreamPair<String> {
        match self {
            Self::Local { stdout, stderr } => StdStreamPair {
                stdout: String::from_utf8_lossy(stdout).into_owned(),
                stderr: String::from_utf8_lossy(stderr).into_owned(),
            },
            Self::Remote(remote) => {
                let (stdout, stderr) =
                    future::join(remote.to_lossy_stdout(), remote.to_lossy_stderr()).await;
                StdStreamPair { stdout, stderr }
            }
            Self::Empty => StdStreamPair {
                stdout: String::new(),
                stderr: String::new(),
            },
        }
    }

    /// Access this data lossily, but only retain stderr.
    pub async fn to_lossy_stderr(&self) -> String {
        match self {
            Self::Local { stderr, .. } => String::from_utf8_lossy(stderr).into_owned(),
            Self::Remote(remote) => remote.to_lossy_stderr().await,
            Self::Empty => String::new(),
        }
    }

    /// Access the raw data. This is suitable for machine consumption. This will fail if we can't
    /// fetch it.
    pub async fn into_bytes(self) -> buck2_error::Result<StdStreamPair<Vec<u8>>> {
        match self {
            Self::Local { stdout, stderr } => Ok(StdStreamPair { stdout, stderr }),
            Self::Remote(remote) => {
                let (stdout, stderr) = remote.into_stdout_stderr_bytes().await?;
                Ok(StdStreamPair { stdout, stderr })
            }
            Self::Empty => Ok(StdStreamPair {
                stdout: Vec::new(),
                stderr: Vec::new(),
            }),
        }
    }

    pub async fn into_re(
        self,
        client: &ManagedRemoteExecutionClient,
        digest_config: DigestConfig,
    ) -> buck2_error::Result<StdStreamPair<ReStdStream>> {
        match self {
            Self::Local { stdout, stderr } => {
                let (stdout, stderr) = future::try_join(
                    maybe_upload_to_re(client, stdout, digest_config),
                    maybe_upload_to_re(client, stderr, digest_config),
                )
                .await?;

                Ok(StdStreamPair { stdout, stderr })
            }
            Self::Remote(remote) => {
                // TODO (torozco): This assumes that the existing remote outputs we have the
                // same re use case as what we passed in. Lots of things make this assumption, but
                // for the sake of being safe, check it.
                if remote.use_case() != client.use_case {
                    return Err(buck2_error::buck2_error!(
                        buck2_error::ErrorTag::Input,
                        "Copying log outputs across RE use cases (from `{}` to `{}`) is not supported",
                        remote.use_case(),
                        client.use_case
                    ));
                }

                let (stdout, stderr) = remote.into_stdout_stderr();
                Ok(StdStreamPair { stdout, stderr })
            }
            Self::Empty => Ok(StdStreamPair {
                stdout: ReStdStream::None,
                stderr: ReStdStream::None,
            }),
        }
    }
}

async fn maybe_upload_to_re(
    client: &ManagedRemoteExecutionClient,
    bytes: Vec<u8>,
    digest_config: DigestConfig,
) -> buck2_error::Result<ReStdStream> {
    const MIN_STREAM_UPLOAD_SIZE: usize = 50 * 1024; // Same as RE
    if bytes.len() < MIN_STREAM_UPLOAD_SIZE {
        return Ok(ReStdStream::Raw(bytes));
    }
    let inline_blob = InlinedBlobWithDigest {
        digest: FileDigest::from_content(&bytes, digest_config.cas_digest_config()).to_re(),
        blob: bytes,
        ..Default::default()
    };
    let digest = client.upload_blob(inline_blob).await?;
    Ok(ReStdStream::Digest(digest))
}

#[cfg(test)]
mod tests {
    use buck2_core::execution_types::executor_config::RemoteExecutorUseCase;

    use super::*;
    use crate::re::manager::UnconfiguredRemoteExecutionClient;

    /// A stream of `size_in_bytes` that is not here. The client cannot download it.
    async fn prefetched(size_in_bytes: i64, always_shown: bool) -> String {
        let client = UnconfiguredRemoteExecutionClient::testing_new_dummy()
            .with_use_case(RemoteExecutorUseCase::buck2_default());
        let digest_config = DigestConfig::testing_default();
        let mut stream = ReStdStream::Digest(TDigest {
            hash: "0".repeat(40),
            size_in_bytes,
            ..Default::default()
        });
        stream
            .prefetch_lossy(always_shown, &client, digest_config)
            .await;
        stream.to_lossy(&client, digest_config).await
    }

    #[tokio::test]
    async fn test_prefetch_does_not_download_large_stream_that_is_not_always_shown() {
        let shown = prefetched(MAX_QUIET_STDERR_PREFETCH_SIZE + 1, false).await;
        assert!(shown.starts_with("Result too large to display"), "{shown}");
    }

    #[tokio::test]
    async fn test_prefetch_does_not_download_stream_over_download_limit() {
        let shown = prefetched(MAX_STREAM_DOWNLOAD_SIZE + 1, true).await;
        assert!(shown.starts_with("Result too large to display"), "{shown}");
    }

    #[tokio::test]
    async fn test_inline_stream_is_whole() {
        let client = UnconfiguredRemoteExecutionClient::testing_new_dummy()
            .with_use_case(RemoteExecutorUseCase::buck2_default());
        let digest_config = DigestConfig::testing_default();
        let len = MAX_QUIET_STDERR_PREFETCH_SIZE as usize + 1;
        let mut stream = ReStdStream::Raw(vec![b'a'; len]);
        stream.prefetch_lossy(false, &client, digest_config).await;
        assert_eq!(stream.to_lossy(&client, digest_config).await.len(), len);
    }
}
