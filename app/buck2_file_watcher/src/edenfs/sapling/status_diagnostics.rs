/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::io;

use buck2_error::BuckErrorOptionContext;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;
use tokio::process::Child;

use crate::edenfs::sapling::SaplingError;
use crate::edenfs::sapling::SaplingGetStatusResult;
use crate::edenfs::sapling::exit_code_display;
use crate::edenfs::sapling::sapling_error_tag;

#[derive(Debug, buck2_error::Error)]
#[error("Failed to run `hg {subcommand}` (exit code {}):\n{stderr}", exit_code_display(*exit_code))]
#[buck2(tag = Sapling, tag = sapling_error_tag(&stderr))]
struct StatusFailure {
    subcommand: &'static str,
    exit_code: Option<i32>,
    stderr: String,
}

pub(super) async fn collect(
    child: &mut Child,
    subcommand: &'static str,
    statuses: impl Future<Output = buck2_error::Result<SaplingGetStatusResult>>,
) -> buck2_error::Result<SaplingGetStatusResult> {
    let stderr = child
        .stderr
        .take()
        .internal_error("Sapling stderr was not piped")?;
    let diagnostics = read_diagnostics(stderr);
    tokio::pin!(statuses, diagnostics);
    let (result, stderr) = tokio::select! {
        result = &mut statuses => {
            let result = result?;
            if matches!(result, SaplingGetStatusResult::TooManyChanges) {
                return Ok(result);
            }
            (result, diagnostics.await?)
        }
        stderr = &mut diagnostics => (statuses.await?, stderr?),
    };
    if matches!(result, SaplingGetStatusResult::TooManyChanges) {
        return Ok(result);
    }
    let exit = child
        .wait()
        .await
        .map_err(|error| SaplingError::CommandFailed { subcommand, error })?;
    if !exit.success() {
        return Err(StatusFailure {
            subcommand,
            exit_code: exit.code(),
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
        }
        .into());
    }
    Ok(result)
}

const STDERR_EDGE_BYTES: usize = 2048;
const STDERR_OMISSION: &[u8] = b"\n[... Sapling stderr truncated ...]\n";

async fn read_diagnostics(mut stderr: impl AsyncRead + Unpin) -> io::Result<Vec<u8>> {
    let mut prefix = Vec::new();
    (&mut stderr)
        .take(STDERR_EDGE_BYTES as u64)
        .read_to_end(&mut prefix)
        .await?;

    let mut suffix = Vec::new();
    let mut chunk = [0; STDERR_EDGE_BYTES];
    let mut truncated = false;
    loop {
        let len = stderr.read(&mut chunk).await?;
        if len == 0 {
            break;
        }
        let discard = (suffix.len() + len).saturating_sub(STDERR_EDGE_BYTES);
        if discard > 0 {
            suffix.drain(..discard);
            truncated = true;
        }
        suffix.extend_from_slice(&chunk[..len]);
    }

    // A traceback prints its exception after the stack frames.
    if truncated {
        prefix.extend_from_slice(STDERR_OMISSION);
    }
    prefix.extend_from_slice(&suffix);
    Ok(prefix)
}

#[cfg(test)]
mod tests {
    use buck2_error::ErrorTag;

    use super::*;

    #[tokio::test]
    async fn keeps_all_diagnostics_through_the_limit() -> io::Result<()> {
        for len in [0, 37, STDERR_EDGE_BYTES * 2] {
            let stderr = vec![b'x'; len];
            assert_eq!(read_diagnostics(stderr.as_slice()).await?, stderr);
        }
        Ok(())
    }

    #[tokio::test]
    async fn preserves_classified_cause_after_long_traceback() -> io::Result<()> {
        let cause = b"error.HttpError: [7] Couldn't connect to server\n";
        let mut stderr = b"Traceback (most recent call last):\n".to_vec();
        stderr.resize(STDERR_EDGE_BYTES * 5 + 47, b'x');
        stderr.extend_from_slice(cause);
        let diagnostic = read_diagnostics(stderr.as_slice()).await?;
        assert_eq!(
            diagnostic.len(),
            STDERR_EDGE_BYTES * 2 + STDERR_OMISSION.len()
        );
        assert_eq!(
            &diagnostic[..STDERR_EDGE_BYTES],
            &stderr[..STDERR_EDGE_BYTES]
        );
        assert!(diagnostic.ends_with(cause));
        assert_eq!(
            sapling_error_tag(&String::from_utf8_lossy(&diagnostic)),
            ErrorTag::SaplingNetwork
        );
        Ok(())
    }
}
