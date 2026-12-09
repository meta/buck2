/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! The log of a computation's dependencies, written while the computation runs.
//!
//! Each time the computation uses the value of a key, it appends a `Tracked` record. When the
//! computation finishes, [`DepLog::recorded`] turns the log into the dependencies that go into
//! the computation's certificate.
//!
//! # Branches
//!
//! A computation can run parts of itself in parallel (`compute_join`, `compute2`, and so on).
//! The log calls each such part a branch and gives it a number. Branch 0 is the computation
//! itself. A branch that starts a parallel compute appends a `Fork` record, which names the new
//! branches. Every record has the number of the branch that appended it.
//!
//! The records of one branch are in the log in the order in which they happened. The records of
//! different branches can be interleaved in any way.
//!
//! A forked branch ends in one of two ways: its future completes, or its future is dropped
//! before it completes. In the second case the future's `Drop` appends a `Dropped` record, and
//! the dependencies of that branch do not count as dependencies of the computation.
//!
//! No record marks the end of a parallel compute, because none is needed. The futures of the
//! forked branches borrow the ctx of the branch that forked them, so that branch cannot append
//! anything until they are gone. Its next record is therefore after the parallel compute.
//!
//! This is the structure of [`SeriesParallelDeps`](crate::deps::graph::SeriesParallelDeps): the
//! records of a branch are a series, and a `Fork` is a parallel group within it.

use dupe::Dupe;
use mini_vec::MiniVec;
use parking_lot::Mutex;

use crate::core::graph::revision::Revision;
use crate::deps::RecordedDeps;
use crate::deps::graph::DepEdge;
use crate::key::DiceKey;
use crate::value::DiceValidity;

/// One record of a [`DepLog`].
#[derive(Copy, Clone, Dupe, Debug, PartialEq, Eq)]
struct Record {
    /// The branch that appended the record.
    branch: u32,
    entry: Entry,
}

/// What a record says about its branch.
#[derive(Copy, Clone, Dupe, Debug, PartialEq, Eq)]
enum Entry {
    /// The branch used the value of this key, so the computation depends on the key. The
    /// revision is the one the key had. `None` means that the value was transient.
    Tracked(DiceKey, Option<Revision>),
    /// The branch started a parallel compute, whose branches are `first..first + count`.
    Fork { first: u32, count: u32 },
    /// The future of the branch was dropped before it completed.
    Dropped,
}

pub(crate) struct DepLog {
    /// The branches of a computation run on one task, but the types do not prevent their ctxs
    /// from being used on several threads at once, so the log needs a lock. In practice it is
    /// not contended.
    inner: Mutex<Inner>,
}

struct Inner {
    records: MiniVec<Record>,
    /// The number of the next new branch.
    next_branch: u32,
}

impl DepLog {
    pub(crate) fn new() -> Self {
        DepLog {
            inner: Mutex::new(Inner {
                records: MiniVec::new(),
                next_branch: 1,
            }),
        }
    }

    /// Appends a `Tracked` record: `branch` used the value of `key`, which had `revision`, or
    /// was transient if `revision` is `None`.
    pub(crate) fn tracked(&self, branch: u32, key: DiceKey, revision: Option<Revision>) {
        self.inner.lock().records.push(Record {
            branch,
            entry: Entry::Tracked(key, revision),
        });
    }

    /// Appends a `Fork` record: `branch` started a parallel compute with `count` branches.
    /// Returns the numbers of the new branches.
    pub(crate) fn fork(&self, branch: u32, count: u32) -> std::ops::Range<u32> {
        let mut inner = self.inner.lock();
        let first = inner.next_branch;
        inner.next_branch = first
            .checked_add(count)
            .expect("too many branches in one computation");
        inner.records.push(Record {
            branch,
            entry: Entry::Fork { first, count },
        });
        first..first + count
    }

    /// Appends a `Dropped` record: the future of `branch` was dropped before it completed.
    pub(crate) fn dropped(&self, branch: u32) {
        self.inner.lock().records.push(Record {
            branch,
            entry: Entry::Dropped,
        });
    }

    /// The dependencies of the computation, in the form that its certificate stores. Call this
    /// when the computation has finished.
    pub(crate) fn recorded(&self) -> RecordedDeps {
        let inner = self.inner.lock();
        let records = inner.records.as_slice();
        let mut recorded = RecordedDeps::new();
        if inner.next_branch == 1 {
            // There was no fork, so the dependencies are the records in order.
            for record in records {
                recorded.record_tracked(record);
            }
            return recorded;
        }

        // Group the records by branch, keeping the order within each branch. This is a
        // counting sort: count the records of each branch, then place them.
        let branches = inner.next_branch as usize;
        let mut starts = vec![0u32; branches + 1];
        for record in records {
            starts[record.branch as usize + 1] += 1;
        }
        for branch in 0..branches {
            starts[branch + 1] += starts[branch];
        }
        let mut by_branch: Vec<Option<&Record>> = vec![None; records.len()];
        let mut next = starts.clone();
        for record in records {
            let at = &mut next[record.branch as usize];
            by_branch[*at as usize] = Some(record);
            *at += 1;
        }
        let by_branch = ByBranch { starts, by_branch };
        by_branch
            .recorded(0)
            .expect("the computation itself is never dropped")
    }
}

/// The records of a log grouped by branch, in their original order within each branch.
struct ByBranch<'a> {
    /// The records of branch `b` are `by_branch[starts[b]..starts[b + 1]]`.
    starts: Vec<u32>,
    by_branch: Vec<Option<&'a Record>>,
}

impl ByBranch<'_> {
    /// The dependencies of `branch`, or `None` if the branch was dropped.
    fn recorded(&self, branch: u32) -> Option<RecordedDeps> {
        let records = &self.by_branch
            [self.starts[branch as usize] as usize..self.starts[branch as usize + 1] as usize];
        let mut recorded = RecordedDeps::new();
        for record in records {
            let record = record.expect("every record was placed");
            match record.entry {
                Entry::Tracked(..) => recorded.record_tracked(record),
                Entry::Fork { first, count } => recorded.insert_parallel(
                    (first..first + count)
                        .filter_map(|forked| self.recorded(forked))
                        .collect(),
                ),
                Entry::Dropped => return None,
            }
        }
        Some(recorded)
    }
}

impl RecordedDeps {
    /// Adds the dependency of a `Tracked` record. Does nothing for other records.
    fn record_tracked(&mut self, record: &Record) {
        if let Entry::Tracked(key, revision) = record.entry {
            let validity = match revision {
                Some(_) => DiceValidity::Valid,
                None => DiceValidity::Transient,
            };
            self.record(DepEdge::new(key, revision), validity);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deps::graph::SeriesParallelDeps;
    use crate::deps::iterator::SeriesParallelDepsIteratorItem;

    fn key(index: u32) -> DiceKey {
        DiceKey { index }
    }

    fn revision(revision: u32) -> Option<Revision> {
        Some(Revision::testing_new(revision))
    }

    /// Prints recorded dependencies as nested lists: a number for a key, and `{a | b}` for a
    /// parallel compute with the branches `a` and `b`.
    fn shape(deps: &SeriesParallelDeps<Option<Revision>>) -> String {
        fn series<'a>(
            items: impl Iterator<Item = SeriesParallelDepsIteratorItem<'a, Option<Revision>>>,
        ) -> String {
            let items: Vec<String> = items
                .map(|item| match item {
                    SeriesParallelDepsIteratorItem::Key(edge) => edge.key.index.to_string(),
                    SeriesParallelDepsIteratorItem::Parallel(branches) => {
                        let branches: Vec<String> = branches.map(series).collect();
                        format!("{{{}}}", branches.join(" | "))
                    }
                })
                .collect();
            items.join(" ")
        }
        series(deps.iter())
    }

    #[test]
    fn tracked_keys_are_recorded_in_order() {
        let log = DepLog::new();
        for i in 0..40 {
            log.tracked(0, key(i), revision(i + 1));
        }
        let recorded = log.recorded();
        let tracked: Vec<(u32, Option<Revision>)> = recorded
            .deps
            .iter_edges()
            .map(|edge| (edge.key.index, edge.revision))
            .collect();
        assert_eq!(
            tracked,
            (0..40).map(|i| (i, revision(i + 1))).collect::<Vec<_>>()
        );
        assert_eq!(recorded.deps_validity, DiceValidity::Valid);
    }

    #[test]
    fn a_transient_value_makes_the_recorded_deps_transient() {
        let log = DepLog::new();
        log.tracked(0, key(1), revision(1));
        log.tracked(0, key(2), None);
        let recorded = log.recorded();
        assert_eq!(shape(&recorded.deps), "1 2");
        assert_eq!(recorded.deps_validity, DiceValidity::Transient);
    }

    #[test]
    fn branches_are_recorded_in_parallel_however_their_records_interleave() {
        let log = DepLog::new();
        log.tracked(0, key(1), revision(1));
        let branches = log.fork(0, 2);
        assert_eq!(branches, 1..3);
        log.tracked(2, key(20), revision(1));
        log.tracked(1, key(10), revision(1));
        let nested = log.fork(1, 2);
        log.tracked(2, key(21), revision(1));
        log.tracked(nested.start + 1, key(12), revision(1));
        log.tracked(nested.start, key(11), revision(1));
        log.tracked(1, key(13), revision(1));
        log.tracked(0, key(2), revision(1));
        assert_eq!(shape(&log.recorded().deps), "1 {10 {11 | 12} 13 | 20 21} 2");
    }

    #[test]
    fn a_dropped_branch_is_not_recorded() {
        let log = DepLog::new();
        let branches = log.fork(0, 3);
        log.tracked(branches.start, key(1), revision(1));
        log.tracked(branches.start + 1, key(2), revision(1));
        log.tracked(branches.start + 2, key(3), revision(1));
        log.dropped(branches.start + 1);
        assert_eq!(shape(&log.recorded().deps), "{1 | 3}");
    }

    #[test]
    fn the_branches_of_a_dropped_branch_are_not_recorded() {
        let log = DepLog::new();
        let branches = log.fork(0, 2);
        log.tracked(branches.start, key(1), revision(1));
        let nested = log.fork(branches.start + 1, 2);
        log.tracked(nested.start, key(2), revision(1));
        // Dropping the outer future appends its record first, and then drops the futures of
        // the branches it started.
        log.dropped(branches.start + 1);
        log.dropped(nested.start);
        log.dropped(nested.start + 1);
        assert_eq!(shape(&log.recorded().deps), "{1}");
    }

    #[test]
    fn a_fork_whose_branches_track_nothing_is_not_recorded() {
        let log = DepLog::new();
        log.tracked(0, key(1), revision(1));
        log.fork(0, 2);
        log.tracked(0, key(2), revision(1));
        assert_eq!(shape(&log.recorded().deps), "1 2");
    }
}
