/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! Compressing an event log again, for its upload.

use async_compression::Level;
use async_compression::tokio::write::ZstdDecoder;
use async_compression::tokio::write::ZstdEncoder;
use buck2_error::BuckErrorContext;
use tokio::io::AsyncWriteExt;

use crate::writer::ZSTD_LEVEL;

/// Takes a zstd stream piece by piece, as it is written, and gives the same data as one zstd
/// stream at the level that event logs are compressed at.
pub struct Recompressor {
    stream: ZstdDecoder<ZstdEncoder<Vec<u8>>>,
}

impl Default for Recompressor {
    fn default() -> Self {
        Self::new()
    }
}

impl Recompressor {
    pub fn new() -> Self {
        let level = Level::Precise(ZSTD_LEVEL);
        Self {
            stream: ZstdDecoder::new(ZstdEncoder::with_quality(Vec::new(), level)),
        }
    }

    /// Takes the next piece of the stream.
    pub async fn write(&mut self, piece: &[u8]) -> buck2_error::Result<()> {
        self.stream
            .write_all(piece)
            .await
            .buck_error_context("Failed to read an event log as zstd")
    }

    /// Has what was taken so far come out. Not all of it otherwise does until more follows.
    pub async fn flush(&mut self) -> buck2_error::Result<()> {
        self.stream
            .flush()
            .await
            .buck_error_context("Failed to compress an event log")
    }

    /// Ends the stream that comes out, after the last piece. A stream that was cut short is
    /// ended where it was cut.
    pub async fn finish(&mut self) -> buck2_error::Result<()> {
        self.flush().await?;
        self.stream
            .get_mut()
            .shutdown()
            .await
            .buck_error_context("Failed to compress an event log")
    }

    /// What has come out and was not taken yet, for the caller to take from.
    pub fn output(&mut self) -> &mut Vec<u8> {
        self.stream.get_mut().get_mut()
    }
}

#[cfg(test)]
mod tests {
    use async_compression::tokio::bufread;
    use tokio::io::AsyncReadExt;

    use super::*;

    /// Text that compresses, and that differs along its length.
    fn data() -> Vec<u8> {
        (0..40_000u32)
            .flat_map(|i| format!("event {} of span {}\n", i, i % 97).into_bytes())
            .collect()
    }

    /// `parts` as one zstd stream at `level`, flushed after each part, and ended if `end`.
    async fn compress(parts: &[&[u8]], level: i32, end: bool) -> Vec<u8> {
        let mut encoder = ZstdEncoder::with_quality(Vec::new(), Level::Precise(level));
        for part in parts {
            encoder.write_all(part).await.unwrap();
            encoder.flush().await.unwrap();
        }
        if end {
            encoder.shutdown().await.unwrap();
        }
        encoder.into_inner()
    }

    /// The data of the whole zstd stream `compressed`.
    async fn decompress(compressed: &[u8]) -> Vec<u8> {
        let mut data = Vec::new();
        bufread::ZstdDecoder::new(compressed)
            .read_to_end(&mut data)
            .await
            .unwrap();
        data
    }

    /// The data of `compressed`, which is the start of a zstd stream.
    async fn decompress_start(compressed: &[u8]) -> Vec<u8> {
        let mut decoder = ZstdDecoder::new(Vec::new());
        decoder.write_all(compressed).await.unwrap();
        decoder.flush().await.unwrap();
        decoder.into_inner()
    }

    #[tokio::test]
    async fn test_gives_the_same_data_smaller() -> buck2_error::Result<()> {
        let data = data();
        let split = data.len() / 3;
        let written = compress(&[&data[..split], &data[split..]], 1, true).await;

        let mut recompressor = Recompressor::new();
        // In pieces that end anywhere in the stream.
        for piece in written.chunks(1000) {
            recompressor.write(piece).await?;
        }
        recompressor.finish().await?;

        let output = recompressor.output();
        assert_eq!(decompress(output).await, data);
        assert!(output.len() < written.len());
        Ok(())
    }

    #[tokio::test]
    async fn test_flush_gives_what_was_taken() -> buck2_error::Result<()> {
        let data = data();
        let written = compress(&[&data], 1, false).await;

        let mut recompressor = Recompressor::new();
        recompressor.write(&written).await?;
        let unflushed = recompressor.output().len();
        recompressor.flush().await?;

        assert!(recompressor.output().len() > unflushed);
        assert_eq!(decompress_start(recompressor.output()).await, data);
        Ok(())
    }

    /// The writer of a log can die before it ends the log. What it wrote is uploaded.
    #[tokio::test]
    async fn test_stream_that_was_cut_short_is_ended() -> buck2_error::Result<()> {
        let data = data();
        let written = compress(&[&data], 1, false).await;

        let mut recompressor = Recompressor::new();
        recompressor.write(&written).await?;
        recompressor.finish().await?;

        // Read as a whole stream: it has an end.
        assert_eq!(decompress(recompressor.output()).await, data);
        Ok(())
    }
}
