/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use pagable::storage::data::ContentHash;

/// A key sets this many bits of one block.
const BITS_PER_KEY: usize = 4;
/// A part takes new keys until it has this many for each of its blocks, which is 16 bits of
/// the part for a key.
const KEYS_PER_BLOCK: usize = 32;
/// Blocks in a filter's first part: 1 MiB.
const FIRST_PART_BLOCKS: usize = 1 << 14;

/// Which keys have been added to it: "never added" for certain, or "may have been added".
///
/// A Bloom filter over the keys, which are hashes already. A key sets a few bits of one
/// 64-byte block, so asking about a key reads one cache line of each part.
///
/// It takes any number of keys, 2 to 4 bytes a key: once a part has the keys it is sized for,
/// new keys go to a new part twice as large, and a question is put to every part. Of keys
/// never added, about one in 300 gets "may have been added" from each part that is full.
///
/// Empty, it has allocated nothing.
pub(crate) struct KeyFilter {
    /// Oldest first, each twice the size of the one before it. New keys go to the last.
    parts: Vec<Part>,
}

struct Part {
    /// A power of two of them.
    blocks: Box<[[u64; 8]]>,
    /// How many keys were added to this part, counting one added twice as two.
    keys: usize,
}

/// The bits of its block that a key sets, each as a word of the block and a mask.
fn bits_of(key: ContentHash) -> [(usize, u64); BITS_PER_KEY] {
    let high = (key.get() >> 64) as u64;
    std::array::from_fn(|i| {
        let bit = (high >> (9 * i)) & 511;
        ((bit >> 6) as usize, 1 << (bit & 63))
    })
}

impl Part {
    fn new(blocks: usize) -> Self {
        Self {
            blocks: vec![[0; 8]; blocks].into_boxed_slice(),
            keys: 0,
        }
    }

    fn is_full(&self) -> bool {
        self.keys >= self.blocks.len() * KEYS_PER_BLOCK
    }

    /// The block of a key. Not from the lowest bits of the key: callers that split keys
    /// among several filters do it by those.
    fn block_of(&self, key: ContentHash) -> usize {
        ((key.get() as u64) >> 8) as usize & (self.blocks.len() - 1)
    }

    fn may_hold(&self, key: ContentHash) -> bool {
        let block = &self.blocks[self.block_of(key)];
        bits_of(key)
            .iter()
            .all(|(word, mask)| block[*word] & mask == *mask)
    }

    fn add(&mut self, key: ContentHash) {
        let block = &mut self.blocks[self.block_of(key)];
        for (word, mask) in bits_of(key) {
            block[word] |= mask;
        }
        self.keys += 1;
    }
}

impl KeyFilter {
    pub(crate) const fn new() -> Self {
        Self { parts: Vec::new() }
    }

    /// False only if `key` was never added.
    pub(crate) fn may_hold(&self, key: ContentHash) -> bool {
        self.parts.iter().any(|part| part.may_hold(key))
    }

    pub(crate) fn add(&mut self, key: ContentHash) {
        if self.parts.last().is_none_or(Part::is_full) {
            let blocks = self
                .parts
                .last()
                .map_or(FIRST_PART_BLOCKS, |last| 2 * last.blocks.len());
            self.parts.push(Part::new(blocks));
        }
        if let Some(last) = self.parts.last_mut() {
            last.add(key);
        }
    }

    /// How many keys were added, counting one added twice as two. This is what decides when
    /// the filter takes its next part.
    #[cfg(test)]
    pub(crate) fn keys_added(&self) -> usize {
        self.parts.iter().map(|part| part.keys).sum()
    }

    /// The memory the filter has allocated for its bits.
    #[cfg(test)]
    fn allocated_bytes(&self) -> usize {
        self.parts
            .iter()
            .map(|part| size_of_val(&*part.blocks))
            .sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The `n`th key of a set of keys that differ between sets.
    fn key(set: u8, n: usize) -> ContentHash {
        ContentHash::compute(n, &[set], &[])
    }

    #[test]
    fn empty_filter_holds_nothing_and_allocates_nothing() {
        let filter = KeyFilter::new();
        assert!(!filter.may_hold(key(0, 0)));
        assert_eq!(filter.allocated_bytes(), 0);
    }

    #[test]
    fn every_added_key_may_be_held() {
        let mut filter = KeyFilter::new();
        for n in 0..10_000 {
            filter.add(key(0, n));
        }
        for n in 0..10_000 {
            assert!(filter.may_hold(key(0, n)), "key {n}");
        }
    }

    #[test]
    fn few_keys_never_added_may_be_held() {
        // Fills the first part and half of the second.
        let added = FIRST_PART_BLOCKS * KEYS_PER_BLOCK * 2;
        let mut filter = KeyFilter::new();
        for n in 0..added {
            filter.add(key(0, n));
        }
        let asked = 100_000;
        let wrongly_held = (0..asked).filter(|n| filter.may_hold(key(1, *n))).count();
        assert!(
            wrongly_held < asked / 100,
            "{wrongly_held} of {asked} keys never added may be held"
        );
    }

    #[test]
    fn filter_grows_and_keeps_the_keys_it_had() {
        let first_part_keys = FIRST_PART_BLOCKS * KEYS_PER_BLOCK;
        let mut filter = KeyFilter::new();
        for n in 0..first_part_keys {
            filter.add(key(0, n));
        }
        let one_part = filter.allocated_bytes();
        assert_eq!(one_part, FIRST_PART_BLOCKS * 64);

        filter.add(key(0, first_part_keys));
        assert_eq!(filter.allocated_bytes(), 3 * one_part);
        for n in (0..=first_part_keys).step_by(97) {
            assert!(filter.may_hold(key(0, n)), "key {n}");
        }
        assert!(filter.may_hold(key(0, first_part_keys)));
    }
}
