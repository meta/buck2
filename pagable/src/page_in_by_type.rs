/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! What page-in builds, by type: how many values of each type, and how long they took.

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::LazyLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use parking_lot::Mutex;

static ENABLED: AtomicBool = AtomicBool::new(false);

type Table = HashMap<&'static str, Built>;

/// Threads share these tables, a few threads to each, so that a thread seldom waits to add
/// to its own.
static TABLES: LazyLock<[Mutex<Table>; 64]> =
    LazyLock::new(|| std::array::from_fn(|_| Mutex::default()));

thread_local! {
    /// The table this thread adds to.
    static TABLE: usize = {
        static THREADS: AtomicUsize = AtomicUsize::new(0);
        THREADS.fetch_add(1, Ordering::Relaxed) % TABLES.len()
    };

    /// The time taken by the builds inside the one this thread is in.
    static INSIDE: Cell<Duration> = const { Cell::new(Duration::ZERO) };
}

/// What was built of one type.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Built {
    pub count: u64,
    /// The time the builds took.
    pub total: Duration,
    /// `total` without the builds inside them that ran on the same thread.
    pub own: Duration,
}

/// Has [`timed`] time what it runs, from now on.
pub fn enable() {
    ENABLED.store(true, Ordering::Relaxed);
}

/// Runs `build`, which builds a value of the type named `type_name` from storage.
pub fn timed<R>(type_name: &'static str, build: impl FnOnce() -> R) -> R {
    if !ENABLED.load(Ordering::Relaxed) {
        return build();
    }
    let outside = INSIDE.replace(Duration::ZERO);
    let started = Instant::now();
    let value = build();
    let total = started.elapsed();
    let inside = INSIDE.replace(outside + total);

    let mut table = TABLES[TABLE.with(|table| *table)].lock();
    let built = table.entry(type_name).or_default();
    built.count += 1;
    built.total += total;
    built.own += total.saturating_sub(inside);
    value
}

/// What has been built since [`enable`], by type name: the type with the most time of its
/// own first.
pub fn totals() -> Vec<(&'static str, Built)> {
    let mut totals = Table::new();
    for table in TABLES.iter() {
        for (type_name, built) in table.lock().iter() {
            let sum = totals.entry(type_name).or_default();
            sum.count += built.count;
            sum.total += built.total;
            sum.own += built.own;
        }
    }
    let mut totals: Vec<_> = totals.into_iter().collect();
    totals.sort_by(|(a_name, a), (b_name, b)| b.own.cmp(&a.own).then(a_name.cmp(b_name)));
    totals
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_build_is_timed_without_the_builds_inside_it() {
        enable();
        let slept = Duration::from_millis(20);
        timed("tests::Outer", || {
            timed("tests::Inner", || std::thread::sleep(slept));
            timed("tests::Inner", || std::thread::sleep(slept));
        });

        let totals = totals();
        let of = |type_name| {
            let found = totals.iter().find(|(name, _)| *name == type_name);
            found.expect("the type was built").1
        };
        let (outer, inner) = (of("tests::Outer"), of("tests::Inner"));
        assert_eq!((outer.count, inner.count), (1, 2));
        assert!(inner.total >= slept * 2);
        assert_eq!(inner.own, inner.total);
        assert!(outer.total >= inner.total);
        assert_eq!(outer.own, outer.total - inner.total);
    }
}
