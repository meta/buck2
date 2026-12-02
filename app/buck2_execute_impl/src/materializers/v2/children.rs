/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! The children of a disk tree node, by name.
//!
//! The disk tree has a node for every path prefix of every tracked root, so most nodes have no
//! child or one: on a measured buck-out, 46% had none and 46% had one (the directory chains under
//! `buck-out/v2/gen/...`), with a fan-out of up to ~1,300. A hash map per node allocates at least
//! four buckets, each holding a whole child inline, which left 62% of the tree's memory as unused
//! capacity. Up to [`LARGE`] children are instead kept in a slice sorted by name and allocated to
//! exactly its length; wider directories use a map, where empty buckets are a small share.

use std::cmp::Ordering;
use std::mem;

use allocative::Allocative;
use buck2_fs::paths::file_name::FileName;
use buck2_fs::paths::file_name::FileNameBuf;
use buck2_hash::BuckMutMap;
use mini_vec::MiniBoxSlice;

/// Above this many children a node switches to a map. Binary search over names that share long
/// prefixes is cheap only for few entries: measured against the map, a lookup is 2.4x faster at one
/// child, even at two and up to 2x slower at four to eight (`bench_against_hash_map`). On a
/// measured buck-out, nodes above 8 children held 32% of all children.
const LARGE: usize = 8;

#[derive(Allocative)]
pub(crate) struct Children<V> {
    repr: Repr<V>,
}

#[derive(Allocative)]
enum Repr<V> {
    /// Sorted by name, `len == capacity`.
    Small(MiniBoxSlice<(FileNameBuf, V)>),
    /// More than `LARGE` children, or not yet back below `LARGE / 2` after removals, so that a
    /// directory hovering around the threshold does not convert on every change. Boxed to keep
    /// `Children` at two words.
    Large(Box<BuckMutMap<FileNameBuf, V>>),
}

impl<V> Default for Children<V> {
    fn default() -> Self {
        Self {
            repr: Repr::Small(MiniBoxSlice::new()),
        }
    }
}

fn by_name<V>(name: &FileName) -> impl Fn(&(FileNameBuf, V)) -> Ordering + '_ {
    move |(entry, _)| entry.as_str().cmp(name.as_str())
}

impl<V> Children<V> {
    pub(crate) fn is_empty(&self) -> bool {
        match &self.repr {
            Repr::Small(entries) => entries.is_empty(),
            Repr::Large(map) => map.is_empty(),
        }
    }

    pub(crate) fn get(&self, name: &FileName) -> Option<&V> {
        match &self.repr {
            Repr::Small(entries) => entries
                .binary_search_by(by_name(name))
                .ok()
                .map(|i| &entries[i].1),
            Repr::Large(map) => map.get(name),
        }
    }

    pub(crate) fn get_mut(&mut self, name: &FileName) -> Option<&mut V> {
        match &mut self.repr {
            Repr::Small(entries) => match entries.binary_search_by(by_name(name)) {
                Ok(i) => Some(&mut entries.as_mut_slice()[i].1),
                Err(_) => None,
            },
            Repr::Large(map) => map.get_mut(name),
        }
    }

    /// The child named `name`, inserted as `V::default()` if absent.
    pub(crate) fn get_or_insert_default(&mut self, name: &FileName) -> &mut V
    where
        V: Default,
    {
        if let Repr::Small(entries) = &self.repr
            && entries.len() >= LARGE
            && entries.binary_search_by(by_name(name)).is_err()
        {
            self.convert_to_large();
        }
        match &mut self.repr {
            Repr::Small(entries) => {
                let i = match entries.binary_search_by(by_name(name)) {
                    Ok(i) => i,
                    Err(i) => {
                        let mut grown = mem::take(entries).into_vec();
                        // Exactly one more slot, so that converting back is not another copy.
                        grown.reserve_exact(1);
                        grown.insert(i, (name.to_owned(), V::default()));
                        *entries = MiniBoxSlice::from(grown);
                        i
                    }
                };
                &mut entries.as_mut_slice()[i].1
            }
            Repr::Large(map) => map.entry(name.to_owned()).or_default(),
        }
    }

    pub(crate) fn remove(&mut self, name: &FileName) -> Option<V> {
        let removed = match &mut self.repr {
            Repr::Small(entries) => {
                let i = entries.binary_search_by(by_name(name)).ok()?;
                let mut shrunk = mem::take(entries).into_vec();
                let (_, value) = shrunk.remove(i);
                *entries = MiniBoxSlice::from(shrunk);
                value
            }
            Repr::Large(map) => map.remove(name)?,
        };
        self.maybe_convert_to_small();
        Some(removed)
    }

    /// Keeps the children for which `keep` returns true.
    pub(crate) fn retain(&mut self, mut keep: impl FnMut(&FileName, &mut V) -> bool) {
        match &mut self.repr {
            Repr::Small(entries) => {
                let mut kept = mem::take(entries).into_vec();
                kept.retain_mut(|(name, value)| keep(name, value));
                // Back to exact size; a no-op when nothing went.
                *entries = MiniBoxSlice::from(kept);
            }
            Repr::Large(map) => map.retain(|name, value| keep(name, value)),
        }
        self.maybe_convert_to_small();
    }

    pub(crate) fn iter(&self) -> Iter<'_, V> {
        match &self.repr {
            Repr::Small(entries) => Iter::Small(entries.iter()),
            Repr::Large(map) => Iter::Large(map.iter()),
        }
    }

    pub(crate) fn values(&self) -> impl Iterator<Item = &V> {
        self.iter().map(|(_, value)| value)
    }

    fn convert_to_large(&mut self) {
        let Repr::Small(entries) = mem::replace(&mut self.repr, Repr::Small(MiniBoxSlice::new()))
        else {
            unreachable!("only called on a small node");
        };
        self.repr = Repr::Large(Box::new(entries.into_vec().into_iter().collect()));
    }

    fn maybe_convert_to_small(&mut self) {
        let Repr::Large(map) = &self.repr else {
            return;
        };
        if map.len() >= LARGE / 2 {
            return;
        }
        let Repr::Large(map) = mem::replace(&mut self.repr, Repr::Small(MiniBoxSlice::new()))
        else {
            unreachable!("checked above");
        };
        let mut entries: Vec<(FileNameBuf, V)> = map.into_iter().collect();
        entries.sort_unstable_by(|(a, _), (b, _)| a.as_str().cmp(b.as_str()));
        self.repr = Repr::Small(MiniBoxSlice::from(entries));
    }
}

/// Children in name order while small, in map order once large.
pub(crate) enum Iter<'a, V> {
    Small(std::slice::Iter<'a, (FileNameBuf, V)>),
    Large(<&'a BuckMutMap<FileNameBuf, V> as IntoIterator>::IntoIter),
}

impl<'a, V> Iterator for Iter<'a, V> {
    type Item = (&'a FileNameBuf, &'a V);

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Iter::Small(it) => it.next().map(|(name, value)| (name, value)),
            Iter::Large(it) => it.next(),
        }
    }
}

impl<'a, V> IntoIterator for &'a Children<V> {
    type Item = (&'a FileNameBuf, &'a V);
    type IntoIter = Iter<'a, V>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(s: &str) -> &FileName {
        FileName::unchecked_new(s)
    }

    fn names<V>(children: &Children<V>) -> Vec<String> {
        let mut out: Vec<String> = children
            .iter()
            .map(|(n, _)| n.as_str().to_owned())
            .collect();
        out.sort();
        out
    }

    #[test]
    fn two_words() {
        assert_eq!(
            size_of::<Children<u64>>(),
            2 * size_of::<usize>(),
            "a node's children cost two words inline, against four for a hash map"
        );
    }

    #[test]
    fn small_insert_get_remove_and_order() {
        let mut c = Children::<u32>::default();
        for (i, n) in ["b", "a", "c"].into_iter().enumerate() {
            *c.get_or_insert_default(name(n)) = i as u32;
        }
        let order: Vec<&str> = c.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(
            order,
            ["a", "b", "c"],
            "small children iterate in name order"
        );
        assert_eq!(c.get(name("b")), Some(&0));
        assert_eq!(c.get(name("z")), None, "an absent name is not found");
        *c.get_or_insert_default(name("b")) += 10;
        assert_eq!(
            c.get(name("b")),
            Some(&10),
            "an existing child is not replaced"
        );
        assert_eq!(c.remove(name("a")), Some(1));
        assert_eq!(c.remove(name("a")), None, "removing twice finds nothing");
        assert_eq!(names(&c), ["b", "c"]);
    }

    #[test]
    fn crosses_to_large_and_back() {
        let mut c = Children::<usize>::default();
        let all: Vec<String> = (0..LARGE * 2).map(|i| format!("f{i:04}")).collect();
        for (i, n) in all.iter().enumerate() {
            *c.get_or_insert_default(name(n)) = i;
        }
        assert!(
            matches!(c.repr, Repr::Large(_)),
            "more than LARGE children use a map"
        );
        for (i, n) in all.iter().enumerate() {
            assert_eq!(
                c.get(name(n)),
                Some(&i),
                "every child survives the conversion"
            );
        }
        let keep = LARGE / 2 - 1;
        c.retain(|n, _| n.as_str() < all[keep].as_str());
        assert!(
            matches!(c.repr, Repr::Small(_)),
            "a map that drops below LARGE / 2 becomes a slice again"
        );
        let order: Vec<&str> = c.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(
            order,
            all[..keep].iter().map(|s| s.as_str()).collect::<Vec<_>>(),
            "the slice is back in name order with exactly the kept children"
        );
    }

    /// Lookup and insert cost against the hash map this replaces, across fan-outs. Not a pass/fail
    /// test: run the test binary with `bench_against_hash_map --ignored --nocapture`.
    #[test]
    #[ignore]
    fn bench_against_hash_map() {
        use std::hint::black_box;
        use std::time::Instant;

        const ROUNDS: usize = 200_000;
        for fanout in [1, 2, 4, 8, 16, 64, 256, 1300] {
            // Names shaped like buck-out components (~19 bytes on average).
            let all: Vec<String> = (0..fanout)
                .map(|i| format!("__some_target_{i:05}__"))
                .collect();
            let insert_start = Instant::now();
            let mut children = Children::<u64>::default();
            for n in &all {
                *children.get_or_insert_default(name(n)) += 1;
            }
            let children_insert = Instant::now() - insert_start;
            let insert_start = Instant::now();
            let mut map = BuckMutMap::<FileNameBuf, u64>::default();
            for n in &all {
                *map.entry(name(n).to_owned()).or_default() += 1;
            }
            let map_insert = Instant::now() - insert_start;

            let start = Instant::now();
            let mut hits = 0u64;
            for r in 0..ROUNDS {
                hits += *black_box(&children).get(name(&all[r % fanout])).unwrap();
            }
            let children_get = Instant::now() - start;
            let start = Instant::now();
            for r in 0..ROUNDS {
                hits += *black_box(&map).get(name(&all[r % fanout])).unwrap();
            }
            let map_get = Instant::now() - start;
            assert_eq!(hits, 2 * ROUNDS as u64);
            eprintln!(
                "BENCH fanout={fanout:5} get: children {:6.1} ns, map {:6.1} ns | insert all: children {:8.1} us, map {:8.1} us",
                children_get.as_nanos() as f64 / ROUNDS as f64,
                map_get.as_nanos() as f64 / ROUNDS as f64,
                children_insert.as_nanos() as f64 / 1000.0,
                map_insert.as_nanos() as f64 / 1000.0,
            );
        }
    }
}
