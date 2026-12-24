/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::path::Path;

use anyhow::Context;
use sha2::Digest as _;
use tempfile::TempPath;
use tokio::fs::File;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWrite;
use tokio::io::AsyncWriteExt;

use crate::client::retry_with_state;
use crate::digest::DigestFunction;
use crate::digest::TDigest;
use crate::names::BlobNames;

pub(crate) async fn new_download_file(
    path: &Path,
    executable: bool,
) -> anyhow::Result<(File, TempPath)> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .to_owned();
    let (file, temp) = tokio::task::spawn_blocking(move || {
        let mut builder = tempfile::Builder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(if executable {
                0o755
            } else {
                0o644
            }));
        }
        #[cfg(not(unix))]
        let _ = (executable, &mut builder);
        builder.tempfile_in(parent).map(|file| file.into_parts())
    })
    .await??;
    Ok((File::from_std(file), temp))
}

#[derive(Debug, thiserror::Error)]
#[error("ByteStream digest mismatch: expected {expected}, read {size} bytes with hash {hash}")]
pub(crate) struct DownloadDigestMismatch {
    expected: TDigest,
    size: u64,
    hash: String,
}

// Keep one incremental hash with the writer, so retries do not reread the prefix.
#[allow(clippy::large_enum_variant)]
enum DownloadHasher {
    Sha1(sha1::Sha1),
    Sha256(sha2::Sha256),
    Blake3(blake3::Hasher),
}

impl DownloadHasher {
    fn new(function: DigestFunction) -> Self {
        match function {
            DigestFunction::Sha1 => Self::Sha1(sha1::Sha1::new()),
            DigestFunction::Sha256 => Self::Sha256(sha2::Sha256::new()),
            DigestFunction::Blake3 => Self::Blake3(blake3::Hasher::new()),
        }
    }

    fn update(&mut self, bytes: &[u8]) {
        match self {
            Self::Sha1(hasher) => hasher.update(bytes),
            Self::Sha256(hasher) => hasher.update(bytes),
            Self::Blake3(hasher) => {
                hasher.update(bytes);
            }
        }
    }

    fn hex<'a>(&mut self, buffer: &'a mut [u8; 64]) -> &'a str {
        fn encode<'a>(raw: &[u8], buffer: &'a mut [u8; 64]) -> &'a str {
            let encoded = &mut buffer[..raw.len() * 2];
            hex::encode_to_slice(raw, &mut *encoded).expect("buffer has the exact hex length");
            std::str::from_utf8(encoded).expect("hex encoding is ASCII")
        }
        match self {
            Self::Sha1(hasher) => encode(&hasher.finalize_reset(), buffer),
            Self::Sha256(hasher) => encode(&hasher.finalize_reset(), buffer),
            Self::Blake3(hasher) => encode(blake3::Hasher::finalize(hasher).as_bytes(), buffer),
        }
    }
}

struct VerifyingWriter<W> {
    sink: W,
    hasher: DownloadHasher,
    size: u64,
    buffer: Box<[u8]>,
}

pub(crate) async fn read_verified<W, A, R, Open, OpenFut, Read, ReadFut>(
    expected: &TDigest,
    names: &BlobNames,
    open: Open,
    read: Read,
) -> anyhow::Result<(W, A)>
where
    W: AsyncWrite + Unpin,
    R: AsyncRead + Unpin,
    Open: Fn() -> OpenFut,
    OpenFut: Future<Output = anyhow::Result<(W, A)>>,
    Read: Fn(i64) -> ReadFut,
    ReadFut: Future<Output = anyhow::Result<R>>,
{
    let function = names
        .read_digest_function(expected)
        .with_context(|| format!("Unknown hash function for ByteStream digest {expected}"))?;
    let expected_size = u64::try_from(expected.size_in_bytes)?;
    let (state, ()) = retry_with_state(None, |mut state: Option<(VerifyingWriter<W>, A)>| {
        let (open, read) = (&open, &read);
        async move {
            let result = async {
                let writer = match &mut state {
                    Some((writer, _)) => writer,
                    slot @ None => {
                        let (sink, extra) = open().await?;
                        &mut slot
                            .insert((
                                VerifyingWriter {
                                    sink,
                                    hasher: DownloadHasher::new(function),
                                    size: 0,
                                    buffer: vec![0; 8192].into_boxed_slice(),
                                },
                                extra,
                            ))
                            .0
                    }
                };
                // ByteStream offsets count decoded bytes, even when the server compresses them.
                let reader = read(writer.size.try_into()?).await?;
                let mut reader = reader.take(expected_size - writer.size + 1);
                loop {
                    let read = reader.read(&mut writer.buffer).await?;
                    if read == 0 {
                        break;
                    }
                    let bytes = &writer.buffer[..read];
                    if let Err(error) = writer.sink.write_all(bytes).await {
                        state = None;
                        return Err(error.into());
                    }
                    writer.hasher.update(bytes);
                    writer.size += read as u64;
                }
                let mut encoded = [0; 64];
                let hash = writer.hasher.hex(&mut encoded);
                if writer.size == expected_size && hash == expected.hash {
                    if let Err(error) = writer.sink.flush().await {
                        state = None;
                        return Err(error.into());
                    }
                    return Ok(());
                }
                let size = writer.size;
                // No prefix of a mismatched blob can be trusted on the next attempt.
                state = None;
                Err(DownloadDigestMismatch {
                    expected: expected.clone(),
                    size,
                    hash: hash.to_owned(),
                }
                .into())
            }
            .await;
            (state, result)
        }
    })
    .await?;
    let (writer, extra) = state.expect("a verified read has a destination");
    Ok((writer.sink, extra))
}
