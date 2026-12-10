/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! What a conversion is known by.
//!
//! The trace, the graph and the execution store of one conversion carry the
//! same stamp, and a reader refuses to pair files whose stamps differ. The
//! stamp names the conversion, not the bytes it wrote: it is worked out from
//! the event log's own bytes, the converter's version and the options that
//! change what is written. So it is known before anything is written, the
//! same log converted again gets the same one, and it does not vouch for a
//! converted file that was changed afterwards.

use std::io::Read as _;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use super::cache::CONVERSION_VERSION;
use super::cache::FileIdentity;

const PREFIX: &str = "retrace-v2-";
/// Sets these hashes apart from every other use of the hash function. Changing a word of it
/// changes every stamp.
const CONTEXT: &str = "retrace 2026-12 the stamp of a conversion of an event log";
const BLOCK_BYTES: usize = 4 << 20;

/// Whether `text` has the shape of a stamp that this converter writes.
pub(super) fn is_stamp(text: &str) -> bool {
    text.strip_prefix(PREFIX).is_some_and(|hex| {
        hex.len() == 2 * blake3::OUT_LEN
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

/// An event log as it was read before its conversion began.
pub(super) struct Log {
    path: PathBuf,
    identity: FileIdentity,
    bytes: u64,
    hash: blake3::Hash,
}

impl Log {
    /// Reads all of the log at `path`.
    pub(super) fn read(path: &Path, cancel: Option<&AtomicBool>) -> anyhow::Result<Self> {
        let identity = FileIdentity::read(path)?;
        let mut file = std::fs::File::open(path)?;
        let mut hasher = blake3::Hasher::new();
        let mut block = vec![0u8; BLOCK_BYTES];
        let mut bytes = 0u64;
        loop {
            super::check_cancel(cancel)?;
            let read = file.read(&mut block)?;
            if read == 0 {
                break;
            }
            hasher.update(&block[..read]);
            bytes += read as u64;
        }
        Ok(Self {
            path: path.to_owned(),
            identity,
            bytes,
            hash: hasher.finalize(),
        })
    }

    /// The stamp of a conversion of this log that has just ended.
    ///
    /// A log that is no longer the file that was read may have been converted from other
    /// bytes than the ones read, so its conversion gets a stamp that no other has.
    pub(super) fn stamp(&self, phases: bool) -> String {
        let unchanged = FileIdentity::read(&self.path).ok().as_ref() == Some(&self.identity);
        stamp_of(
            CONVERSION_VERSION,
            phases,
            self.bytes,
            &self.hash,
            (!unchanged).then(this_once),
        )
    }
}

/// Bytes that no other call, in this process or another, gives.
fn this_once() -> [u8; 28] {
    static CALLS: AtomicU64 = AtomicU64::new(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    let mut once = [0u8; 28];
    once[..4].copy_from_slice(&std::process::id().to_le_bytes());
    once[4..20].copy_from_slice(&now.to_le_bytes());
    once[20..].copy_from_slice(&CALLS.fetch_add(1, Ordering::Relaxed).to_le_bytes());
    once
}

fn stamp_of(
    version: u32,
    phases: bool,
    bytes: u64,
    log: &blake3::Hash,
    once: Option<[u8; 28]>,
) -> String {
    let mut hasher = blake3::Hasher::new_derive_key(CONTEXT);
    hasher.update(&version.to_le_bytes());
    hasher.update(&[u8::from(phases)]);
    hasher.update(&bytes.to_le_bytes());
    hasher.update(log.as_bytes());
    // One byte says whether more follows, so that no log's stamp can be another's with
    // the extra bytes left off.
    hasher.update(&[u8::from(once.is_some())]);
    if let Some(once) = once {
        hasher.update(&once);
    }
    format!("{PREFIX}{}", hasher.finalize().to_hex())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn log(name: &str, bytes: &[u8]) -> PathBuf {
        let path = crate::temp_path(name);
        std::fs::write(&path, bytes).expect("should write a log to stamp");
        path
    }

    fn stamp_of_file(path: &Path, phases: bool) -> String {
        Log::read(path, None)
            .expect("should read the log")
            .stamp(phases)
    }

    #[test]
    fn the_same_bytes_converted_the_same_way_have_one_stamp() {
        // longer than a block, so that the read goes round more than once
        let bytes: Vec<u8> = (0..BLOCK_BYTES + 12_345).map(|i| (i % 251) as u8).collect();
        let first = log("stamp-first.pb.zst", &bytes);
        let second = log("stamp-second.pb.zst", &bytes);
        let stamp = stamp_of_file(&first, false);
        assert!(is_stamp(&stamp), "{stamp}");
        assert_eq!(stamp.len(), 75);
        assert_eq!(stamp_of_file(&first, false), stamp, "the same file again");
        assert_eq!(stamp_of_file(&second, false), stamp, "a copy of the file");
        // The hash of the log is the standard one of its bytes, read in one piece.
        let read = Log::read(&first, None).expect("should read the log");
        assert_eq!(read.hash, blake3::hash(&bytes));
        assert_eq!(read.bytes, bytes.len() as u64);
        for path in [first, second] {
            std::fs::remove_file(path).expect("should remove the log");
        }
    }

    #[test]
    fn another_byte_another_length_another_option_or_another_version_is_another_stamp() {
        let bytes = b"an event log, as far as a stamp can tell".to_vec();
        let path = log("stamp-base.pb.zst", &bytes);
        let read = Log::read(&path, None).expect("should read the log");
        let stamp = read.stamp(false);

        let mut flipped = bytes.clone();
        flipped[7] ^= 1;
        let other = log("stamp-flipped.pb.zst", &flipped);
        assert_ne!(stamp_of_file(&other, false), stamp, "one bit of the log");
        std::fs::remove_file(other).expect("should remove the log");

        let torn = log("stamp-torn.pb.zst", &bytes[..bytes.len() - 1]);
        assert_ne!(stamp_of_file(&torn, false), stamp, "a log cut short");
        std::fs::remove_file(torn).expect("should remove the log");

        assert_ne!(read.stamp(true), stamp, "phases kept");
        assert_eq!(
            stamp,
            stamp_of(CONVERSION_VERSION, false, read.bytes, &read.hash, None)
        );
        assert_ne!(
            stamp_of(CONVERSION_VERSION + 1, false, read.bytes, &read.hash, None),
            stamp,
            "the next version of the converter"
        );
        assert_ne!(
            stamp_of(CONVERSION_VERSION, false, read.bytes + 1, &read.hash, None),
            stamp,
            "another length"
        );
        std::fs::remove_file(path).expect("should remove the log");
    }

    #[test]
    fn a_log_that_changed_while_it_was_converted_has_a_stamp_of_its_own() {
        let path = log("stamp-growing.pb.zst", b"the start of a log");
        let read = Log::read(&path, None).expect("should read the log");
        let before = read.stamp(false);
        assert_eq!(read.stamp(false), before, "an unchanged log, asked twice");

        std::fs::write(&path, b"the start of a log, and more").expect("should grow the log");
        let first = read.stamp(false);
        let second = read.stamp(false);
        assert!(is_stamp(&first) && is_stamp(&second));
        assert_ne!(first, before, "the log is not the one that was read");
        assert_ne!(
            first, second,
            "and no two conversions of it are known alike"
        );

        std::fs::remove_file(&path).expect("should remove the log");
        assert_ne!(read.stamp(false), before, "a log that is gone");
    }

    #[test]
    fn a_stamp_is_told_by_its_shape() {
        let stamp = format!("{PREFIX}{}", "0123456789abcdef".repeat(4));
        assert!(is_stamp(&stamp));
        assert!(!is_stamp(
            "retrace-v1-0000000000000000000000000000000000000000"
        ));
        assert!(!is_stamp(&stamp[..stamp.len() - 1]), "too short");
        assert!(!is_stamp(&format!("{stamp}0")), "too long");
        assert!(!is_stamp(&stamp.to_uppercase()));
        assert!(!is_stamp(&stamp.replace('f', "g")), "not hex");
        assert!(!is_stamp(""));
    }

    #[test]
    fn reading_a_log_stops_once_it_is_cancelled_and_a_missing_log_is_an_error() {
        let path = log("stamp-cancelled.pb.zst", b"a log");
        let cancel = AtomicBool::new(true);
        assert!(Log::read(&path, Some(&cancel)).is_err());
        std::fs::remove_file(&path).expect("should remove the log");
        assert!(Log::read(&path, None).is_err());
    }
}
