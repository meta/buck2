/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! Row/lane assignment.
//!
//! `tid` in the trace is never read; rows come from re-packing
//! timestamps. buck2 runs one daemon with unbounded parallelism, so the
//! layout is always a single labelled band of packed concurrency lanes —
//! the row count IS the observed peak concurrency, which is information,
//! not decoration. Cache/phase bookkeeping rows (when a capture carries
//! them) pack separately into a trailing band so they never inflate the
//! daemon band's concurrency reading. The tests of a `buck2 test` command
//! and the command's own steps are in the daemon band, in its first lanes,
//! and the actions are packed around them: a command with neither is laid
//! out as if there were no such thing. With them the band can have more
//! rows than the most actions that were there at one time, which the
//! layout counts by itself.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::collections::VecDeque;

use crate::types::Act;
use crate::types::AtOnce;
use crate::types::Band;
use crate::types::F_NOT_RECIPE;
use crate::types::F_STEP;
use crate::types::F_TEST;

/// Lanes that are packed greedily: what comes takes the lowest lane that is free as it
/// starts. What comes must come in the order of its starts.
#[derive(Default)]
struct Packed {
    // (Reverse(end_ts), Reverse(lane)) => pop lowest end, then lowest lane.
    running: BinaryHeap<(Reverse<i64>, Reverse<u32>)>,
    free: BinaryHeap<Reverse<u32>>,
    used: u32,
}

impl Packed {
    /// The lane of what is there from `ts` to `end`.
    fn take(&mut self, ts: i64, end: i64) -> u32 {
        while let Some(&(Reverse(ended), Reverse(lane))) = self.running.peek() {
            if ended <= ts {
                self.running.pop();
                self.free.push(Reverse(lane));
            } else {
                break;
            }
        }
        let lane = match self.free.pop() {
            Some(Reverse(l)) => l,
            None => {
                let l = self.used;
                self.used += 1;
                l
            }
        };
        self.running.push((Reverse(end), Reverse(lane)));
        lane
    }
}

/// Greedy free-lane packing: each act takes the lowest lane free at its
/// start. ORDER must be ts-ascending with file order breaking ties.
/// Returns the number of lanes used and writes `base + lane` into each act.
fn pack(acts: &mut [Act], order: &[usize], base: u32) -> u32 {
    let mut packed = Packed::default();
    for &i in order {
        let ts = acts[i].ts;
        // a zero-length action still holds its lane for 1us
        acts[i].lane = base + packed.take(ts, ts + acts[i].dur.max(1));
    }
    packed.used
}

/// ts-ascending, file order breaking ties (matches a stable sort over
/// the source file).
fn ts_order(acts: &[Act], keep: impl Fn(&Act) -> bool) -> Vec<usize> {
    let mut v: Vec<usize> = (0..acts.len()).filter(|&i| keep(&acts[i])).collect();
    v.sort_unstable_by_key(|&i| (acts[i].ts, acts[i].seq));
    v
}

pub struct Layout {
    pub n_lanes: u32,
    pub bands: Vec<Band>,
    /// The most actions that were there at one time.
    pub at_once: AtOnce,
}

/// The most rows that are there at one time, as rows are given to it in the order of their
/// starts. A row is there from its start to its end: one that ends as another starts is
/// not there with it.
#[derive(Default)]
struct Sweep {
    /// When each row that is there now ends.
    ends: BinaryHeap<Reverse<i64>>,
    most: u32,
}

impl Sweep {
    fn take(&mut self, start: i64, end: i64) {
        while self
            .ends
            .peek()
            .is_some_and(|&Reverse(ended)| ended <= start)
        {
            self.ends.pop();
        }
        self.ends.push(Reverse(end));
        self.most = self.most.max(self.ends.len() as u32);
    }
}

/// The most of the actions `recipes` that are there at one time, and of those of each run
/// where they are of more than one. `recipes` are ts-ascending. Packed alone, the actions
/// take that many lanes: with tests and the command's own work in the first lanes they can
/// take more, and the figure is the same.
fn most_at_once(acts: &[Act], recipes: &[usize]) -> AtOnce {
    let of_several = recipes
        .windows(2)
        .any(|pair| acts[pair[0]].run != acts[pair[1]].run);
    let mut all = Sweep::default();
    let mut of_run: Vec<Sweep> = Vec::new();
    for &i in recipes {
        let (start, end) = span(&acts[i]);
        all.take(start, end);
        if of_several && acts[i].run != crate::types::NO_STR {
            let run = acts[i].run as usize;
            if of_run.len() <= run {
                of_run.resize_with(run + 1, Sweep::default);
            }
            of_run[run].take(start, end);
        }
    }
    AtOnce {
        all: all.most,
        of_run: of_run.iter().map(|run| run.most).collect(),
    }
}

/// When an act starts and when it ends. As [`pack`] has it: what has no length still holds
/// its lane for 1us.
fn span(a: &Act) -> (i64, i64) {
    (a.ts, a.ts.saturating_add(a.dur.max(1)))
}

/// Lanes with what is in each of them from now on, as rows are put into them in the order
/// of their starts. A lane is free for a row where the first thing left in it starts no
/// earlier than the row ends, and a tree of those starts finds the lowest such lane.
struct Free {
    /// What is in each lane and has not ended, in the order of its starts.
    ahead: Vec<VecDeque<(i64, i64)>>,
    /// For each lane, when the first of them starts: the lane is free until then. Over
    /// those, a tree of the latest such start under each node.
    free_until: Vec<i64>,
    /// How many leaves the tree has: the lanes, and then leaves that are never free.
    size: usize,
    /// The lanes by when the first thing in each ends.
    ends: BinaryHeap<Reverse<(i64, usize)>>,
}

impl Free {
    /// `lanes` lanes, with each of `held` in the lane that it has. `held` are ts-ascending.
    /// What ended by `first`, the start of the first row, is in the way of no row: tests
    /// mostly start after the build.
    fn new(acts: &[Act], held: &[usize], lanes: usize, first: i64) -> Self {
        let mut ahead: Vec<VecDeque<(i64, i64)>> = vec![VecDeque::new(); lanes];
        for &i in held {
            let (start, end) = span(&acts[i]);
            if end > first {
                ahead[acts[i].lane as usize].push_back((start, end));
            }
        }
        let size = lanes.next_power_of_two();
        let mut free_until = vec![i64::MIN; 2 * size];
        for (lane, ahead) in ahead.iter().enumerate() {
            free_until[size + lane] = ahead.front().map_or(i64::MAX, |first| first.0);
        }
        for node in (1..size).rev() {
            free_until[node] = free_until[2 * node].max(free_until[2 * node + 1]);
        }
        let ends = ahead
            .iter()
            .enumerate()
            .filter_map(|(lane, ahead)| Some(Reverse((ahead.front()?.1, lane))))
            .collect();
        Self {
            ahead,
            free_until,
            size,
            ends,
        }
    }

    fn set(&mut self, lane: usize, until: i64) {
        let mut node = self.size + lane;
        self.free_until[node] = until;
        while node > 1 {
            node /= 2;
            self.free_until[node] = self.free_until[2 * node].max(self.free_until[2 * node + 1]);
        }
    }

    /// Takes out of its lane what has ended by `start`: it is no longer in the way of a row
    /// that starts then, or later.
    fn ended_by(&mut self, start: i64) {
        while let Some(&Reverse((ended, lane))) = self.ends.peek() {
            if ended > start {
                break;
            }
            self.ends.pop();
            // an entry may be of what a row was since put in front of
            if self.ahead[lane]
                .front()
                .is_some_and(|first| first.1 == ended)
            {
                self.ahead[lane].pop_front();
                let next = self.ahead[lane].front().copied();
                self.set(lane, next.map_or(i64::MAX, |next| next.0));
                if let Some((_, next_end)) = next {
                    self.ends.push(Reverse((next_end, lane)));
                }
            }
        }
    }

    /// The lowest lane that is free until `end`, where one is.
    fn lowest(&self, end: i64) -> Option<usize> {
        if self.free_until[1] < end {
            return None;
        }
        let mut node = 1;
        while node < self.size {
            node = if self.free_until[2 * node] >= end {
                2 * node
            } else {
                2 * node + 1
            };
        }
        Some(node - self.size)
    }

    /// Puts a row that is there from `start` to `end` into `lane`, which is free until
    /// `end`.
    fn take(&mut self, lane: usize, start: i64, end: i64) {
        self.ahead[lane].push_front((start, end));
        self.set(lane, start);
        self.ends.push(Reverse((end, lane)));
    }
}

/// Puts each of `rows` into the lowest lane that is free for all of its time: a lane that
/// none of `held` is in then, and no earlier one of `rows`. `held` have their lanes, among
/// the first `lanes`, and both are ts-ascending. Returns how many lanes are in use then: a
/// row that fits no lane takes a new one.
fn place(acts: &mut [Act], held: &[usize], rows: &[usize], lanes: u32) -> u32 {
    let Some(first) = rows.first().map(|&i| acts[i].ts) else {
        return lanes;
    };
    // each row may need a lane of its own
    let mut free = Free::new(acts, held, lanes as usize + rows.len(), first);
    let mut used = lanes;
    for &i in rows {
        let (start, end) = span(&acts[i]);
        free.ended_by(start);
        // a lane that nothing was ever in is free for ever, and there is one for each row
        let lane = free.lowest(end).expect("should have a lane for each row");
        free.take(lane, start, end);
        acts[i].lane = lane as u32;
        used = used.max(lane as u32 + 1);
    }
    used
}

/// Packs the actions `order` as [`pack`] does, around the tests and the steps: each takes
/// the lowest lane that is free of actions as it starts, and that none of `held` is in at
/// any time from its start to its end. `held` are the tests and the steps, which have their
/// lanes, the first `low`, and both are ts-ascending. Returns how many lanes are in use
/// then.
///
/// Only the first `low` lanes can have a test or a step in the way of an action. They are
/// searched as [`place`] searches. The lanes after them are packed as [`pack`] packs, so
/// what a command's tests and steps cost is by how many lanes they are in, and not by how
/// many actions the command ran.
fn pack_around(acts: &mut [Act], held: &[usize], order: &[usize], low: u32) -> u32 {
    let Some(first) = order.first().map(|&i| acts[i].ts) else {
        return low;
    };
    let mut free = Free::new(acts, held, low as usize, first);
    let mut above = Packed::default();
    for &i in order {
        let (start, end) = span(&acts[i]);
        free.ended_by(start);
        acts[i].lane = match free.lowest(end) {
            Some(lane) => {
                free.take(lane, start, end);
                lane as u32
            }
            None => low + above.take(start, end),
        };
    }
    low + above.used
}

/// The daemon band, then a trailing band for cache/phase rows when the
/// capture has any. Every row holds content, so `n_lanes` is the number
/// of rows the build actually used and a row index is its lane number.
///
/// The tests of a `buck2 test` command and the command's own steps are in the daemon band
/// too, and are placed first, so that they are in its first lanes, where they are seen:
/// the steps, packed as actions are, and then each test in the lowest lane that no step and
/// no earlier test is in for any of its time. The actions are then packed around them.
///
/// Where no test and no step is there at any time from the start of the first action to
/// the end of the last, every action has the lane it has without them, so a row reads from
/// what the command waited for, to its build, to the tests and the steps that follow it.
/// Otherwise any action can be in another lane than it has without them, further down or
/// further up: an action that is kept out of a lane leaves that lane to the others, so
/// one that meets no test and no step can move too. A command with no test and no step is
/// packed as if there were no such thing.
pub fn assign(acts: &mut [Act]) -> Layout {
    let recipes: Vec<usize> = ts_order(acts, |a| a.flags & F_NOT_RECIPE == 0);
    let tests: Vec<usize> = ts_order(acts, |a| a.flags & F_TEST != 0);
    let steps: Vec<usize> = ts_order(acts, |a| a.flags & F_STEP != 0);
    let others: Vec<usize> = ts_order(acts, Act::is_bookkeeping);

    let at_once = most_at_once(acts, &recipes);
    let low = pack(acts, &steps, 0);
    let low = place(acts, &steps, &tests, low);
    let n = if low == 0 {
        pack(acts, &recipes, 0)
    } else {
        // the steps and the tests, which now have their lanes, in the order of their starts
        let mut held = [steps, tests].concat();
        held.sort_unstable_by_key(|&i| (acts[i].ts, acts[i].seq));
        pack_around(acts, &held, &recipes, low)
    };
    let mut bands = vec![Band {
        base: 0,
        nrows: n,
        gutter: "buck2".into(),
    }];
    let mut n_lanes = n;

    if !others.is_empty() {
        let base = n_lanes;
        let n = pack(acts, &others, base);
        bands.push(Band {
            base,
            nrows: n,
            gutter: "cache".into(),
        });
        n_lanes += n;
    }

    Layout {
        n_lanes,
        bands,
        at_once,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn act(ts: i64, dur: i64, seq: u32, flags: u8) -> Act {
        Act {
            ts,
            dur,
            lane: 0,
            color: 0,
            flags,
            name: 0,
            off: 0,
            len: 0,
            seq,
            dir: crate::types::NO_STR,
            why: crate::types::NO_STR,
            run: crate::types::NO_STR,
            cache_bytes: None,
        }
    }

    #[test]
    fn packs_lowest_free_lane() {
        // acts 0/1 overlap, act 2 starts after act 0 ends -> reuses its lane
        let mut acts = vec![act(0, 10, 0, 0), act(5, 10, 1, 0), act(10, 5, 2, 0)];
        let l = assign(&mut acts);
        assert_eq!(acts[0].lane, 0);
        assert_eq!(acts[1].lane, 1);
        assert_eq!(acts[2].lane, 0); // freed by act 0 (end 10 <= ts 10)
        assert_eq!(l.n_lanes, 2);
        assert_eq!(l.bands.len(), 1);
        assert_eq!(l.bands[0].nrows, 2);
    }

    #[test]
    fn zero_duration_act_holds_its_lane() {
        let mut acts = vec![act(0, 0, 0, 0), act(0, 5, 1, 0)];
        assign(&mut acts);
        assert_ne!(acts[0].lane, acts[1].lane);
    }

    #[test]
    fn ties_break_on_file_order() {
        let mut acts = vec![act(0, 5, 0, 0), act(0, 5, 1, 0), act(0, 5, 2, 0)];
        assign(&mut acts);
        assert_eq!((acts[0].lane, acts[1].lane, acts[2].lane), (0, 1, 2));
    }

    #[test]
    fn non_recipe_rows_get_a_trailing_band() {
        let mut acts = vec![act(0, 10, 0, 0), act(0, 10, 1, F_NOT_RECIPE)];
        let l = assign(&mut acts);
        assert_eq!(acts[0].lane, 0);
        assert_eq!(acts[1].lane, 1); // base = 1 recipe lane
        assert_eq!(l.bands.len(), 2);
        assert_eq!(l.bands[0].gutter, "buck2");
        assert_eq!(l.bands[1].base, 1);
        assert_eq!(l.bands[1].gutter, "cache");
        assert_eq!(l.n_lanes, 2);
    }

    /// The lanes of `acts`, in their own order, and the bands, each as its name, its first
    /// lane and how many lanes it has.
    fn laid_out(acts: &mut [Act]) -> (Vec<u32>, Vec<(String, u32, u32)>) {
        let layout = assign(acts);
        let bands = layout.bands.iter();
        (
            acts.iter().map(|act| act.lane).collect(),
            bands
                .map(|band| (band.gutter.clone(), band.base, band.nrows))
                .collect(),
        )
    }

    const TEST: u8 = F_NOT_RECIPE | F_TEST;

    /// How many times what its actions cost alone the layout of a build under very many
    /// tests may cost. It costs less than twice that; with a lane looked for row by row it
    /// costs hundreds of times that.
    const LAYOUT_COST_AT_MOST: u32 = 5;

    #[test]
    fn the_tests_are_in_the_first_lanes_and_the_actions_are_packed_around_them() {
        let band = |name: &str, base, rows| (name.to_owned(), base, rows);
        // Two actions at once, then one more in the first lane from 40 to 50, and a cache
        // row. In the file the tests come last.
        let build = [
            act(0, 10, 0, 0),
            act(5, 10, 1, 0),
            act(40, 10, 2, 0),
            act(0, 10, 3, F_NOT_RECIPE),
        ];
        let with = |tests: &[(i64, i64)]| {
            let mut acts = build.to_vec();
            let tests = tests.iter().enumerate();
            acts.extend(tests.map(|(n, (ts, dur))| act(*ts, *dur, 4 + n as u32, TEST)));
            laid_out(&mut acts)
        };
        // with no test: the daemon's band, then the cache's
        assert_eq!(
            with(&[]),
            (
                vec![0, 1, 0, 2],
                vec![band("buck2", 0, 2), band("cache", 2, 1)]
            )
        );
        // A test after the first two actions and over before the third takes the first lane,
        // and the actions and the cache row are where they were. There is no band of tests.
        assert_eq!(
            with(&[(20, 20)]),
            (
                vec![0, 1, 0, 2, 0],
                vec![band("buck2", 0, 2), band("cache", 2, 1)]
            )
        );
        // One that is still running as the third action starts stays in the first lane, and
        // that action goes around it, into the second.
        assert_eq!(with(&[(20, 21)]).0, [0, 1, 1, 2, 0]);
        // one that starts as the first action ends is in its lane, after it
        assert_eq!(with(&[(10, 5)]).0, [0, 1, 0, 2, 0]);
        // One that starts a moment earlier is there with both actions: it has the first lane,
        // and the two actions the lanes after it, which the daemon's band then has. The
        // third action comes after the test, in the first lane. The cache's band follows.
        assert_eq!(
            with(&[(9, 5)]),
            (
                vec![1, 2, 0, 3, 0],
                vec![band("buck2", 0, 3), band("cache", 3, 1)]
            )
        );
        // Tests at once take lanes of their own, the lowest first. A later one takes the
        // lowest lane that an earlier one has left: the first, from 26 to 31. An action that
        // is there at no time that a test is in its lane has the lane it has without them.
        assert_eq!(
            with(&[(15, 10), (16, 10), (17, 40), (26, 5), (60, 5)]).0,
            [0, 1, 0, 3, 0, 1, 2, 0, 0]
        );
        // a later test that is still running at 40 keeps the first lane all the same, and
        // the action that starts then takes the second, which a test left at 26
        assert_eq!(
            with(&[(15, 10), (16, 10), (17, 40), (26, 15)]).0,
            [0, 1, 1, 3, 0, 1, 2, 0]
        );
        // a test of no length holds its lane for a moment, as an action does
        assert_eq!(with(&[(20, 0), (20, 0)]).0, [0, 1, 0, 2, 0, 1]);

        // a command with tests and no action: the daemon's band is the tests'
        let mut acts = vec![act(0, 10, 0, TEST), act(5, 10, 1, TEST)];
        assert_eq!(laid_out(&mut acts), (vec![0, 1], vec![band("buck2", 0, 2)]));
    }

    const STEP: u8 = F_NOT_RECIPE | F_STEP;

    /// The lanes of `acts` by the rule as it is said, with no cleverness: the steps, then
    /// the tests, then the actions, each kind in the order of its starts, and each row in
    /// the lowest lane that the rule lets it have.
    fn by_the_rule(acts: &[Act]) -> Vec<u32> {
        let meet = |a: &Act, b: &Act| span(a).0 < span(b).1 && span(b).0 < span(a).1;
        let of_kind = |flags: u8| {
            let mut order: Vec<usize> = (0..acts.len())
                .filter(|&i| acts[i].flags & (F_NOT_RECIPE | F_TEST | F_STEP) == flags)
                .collect();
            order.sort_by_key(|&i| (acts[i].ts, acts[i].seq));
            order
        };
        let (steps, tests, actions) = (of_kind(STEP), of_kind(TEST), of_kind(0));
        let mut lanes: Vec<Option<u32>> = vec![None; acts.len()];
        // there is a lane for each row
        let every = 0..acts.len() as u32;
        let lowest =
            |in_the_way: &dyn Fn(u32) -> bool| every.clone().find(|&lane| !in_the_way(lane));
        // a step: no earlier step is in its lane at any of its time
        for (at, &step) in steps.iter().enumerate() {
            let lane = lowest(&|lane| {
                let mut earlier = steps[..at].iter();
                earlier.any(|&e| lanes[e] == Some(lane) && meet(&acts[e], &acts[step]))
            });
            lanes[step] = lane;
        }
        // a test: no step, and no earlier test, is in its lane at any of its time
        for (at, &test) in tests.iter().enumerate() {
            let lane = lowest(&|lane| {
                let mut placed = steps.iter().chain(&tests[..at]);
                placed.any(|&e| lanes[e] == Some(lane) && meet(&acts[e], &acts[test]))
            });
            lanes[test] = lane;
        }
        // An action: no earlier action is in its lane as it starts, and no step and no
        // test is there at any of its time.
        for (at, &action) in actions.iter().enumerate() {
            let lane = lowest(&|lane| {
                let held = steps.iter().chain(&tests);
                let earlier = actions[..at].iter();
                held.chain(earlier)
                    .any(|&e| lanes[e] == Some(lane) && meet(&acts[e], &acts[action]))
            });
            lanes[action] = lane;
        }
        lanes.into_iter().map(|lane| lane.unwrap_or(0)).collect()
    }

    /// An action that is kept out of a lane leaves that lane to the others. So where a test
    /// is there while the build is, an action that meets no test can be in another lane
    /// than it has without the test, and that can be a lane further up. Where every test
    /// and step is before the build or after it, every action has the lane it has alone.
    #[test]
    fn an_action_that_meets_no_test_has_another_lane_where_a_test_is_there_with_the_build() {
        let lanes = |acts: &[Act]| acts.iter().map(|act| act.lane).collect::<Vec<_>>();
        let laid_out = |mut acts: Vec<Act>| {
            assign(&mut acts);
            lanes(&acts)
        };
        // two actions from 0, one to 15 and one to 5: the longer is first in the file
        let build = [act(0, 15, 0, 0), act(0, 5, 1, 0)];
        assert_eq!(laid_out(build.to_vec()), [0, 1]);
        // A test from 10 to 20 meets the first and not the second. It keeps the first out
        // of the first lane, and the second, which meets nothing, moves up into it.
        let tested = [build[0], build[1], act(10, 10, 2, TEST)];
        assert_eq!(laid_out(tested.to_vec()), [1, 0, 0]);
        // a test that starts as the last action ends is there at no time of the build
        let followed = [build[0], build[1], act(15, 10, 2, TEST)];
        assert_eq!(laid_out(followed.to_vec()), [0, 1, 0]);
        // and neither is a step that ends as the first action starts
        let before = [act(10, 15, 0, 0), act(10, 5, 1, 0), act(0, 10, 2, STEP)];
        assert_eq!(laid_out(before.to_vec()), [0, 1, 0]);

        // The contract says so, and which count is which: the most actions at one time on
        // the summary line, and the lanes of the timeline on the line above them.
        for contract in crate::with_each_line_end(include_str!("../docs/contract.md")) {
            let contract = contract.split_whitespace().collect::<Vec<_>>().join(" ");
            for said in [
                "Where no test and no row of the command's own work is there at any time from \
                 the start of the first action to the end of the last, every action has the \
                 lane that it has without them",
                "Otherwise any action can be in another lane than it has without them, further \
                 down or further up.",
                "so one that meets no test and no row of the command's own work can move too",
                "is the most actions that were there at one time: the lanes that the actions \
                 take with nothing else in their way",
                "The count at the end of the first line of `--summary`",
                "The window says that figure on the line above the lanes",
                "How many lanes the timeline has, with the tests and the command's own work in \
                 them, is on the same line, after `of`, and in the corner of the overview",
                "so it is a limit, the most that can have been in flight there, and no more \
                 than were ever there at one time",
            ] {
                assert!(contract.contains(said), "docs/contract.md: {said}");
            }
        }
    }

    /// Whatever the actions, the tests and the steps are, each is in the lane that the rule
    /// gives it. Where every test and every step follows the build, the actions are in the
    /// lanes that they have without them.
    #[test]
    fn many_actions_tests_and_steps_are_each_in_the_lane_that_the_rule_gives() {
        // numbers that are the same at every run
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut below = |n: i64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as i64
        };
        let lanes = |acts: &[Act]| acts.iter().map(|act| act.lane).collect::<Vec<_>>();
        for round in 0..30 {
            let (n_actions, n_tests, n_steps) = (300, 60 + round * 5, round % 7);
            let mut acts: Vec<Act> = (0..n_actions)
                .map(|n| act(below(1_000), below(60), n, 0))
                .collect();
            // In the last rounds the tests and the steps come once the build is over. A
            // test or a step of no length is among them, and so are starts at one time.
            let after = if round >= 25 { 1_100 } else { 0 };
            let mut seq = n_actions;
            for (count, flags, most) in [(n_tests, TEST, 200), (n_steps, STEP, 400)] {
                for _ in 0..count {
                    acts.push(act(after + below(1_200), below(most), seq, flags));
                    seq += 1;
                }
            }
            let mut alone = acts[..n_actions as usize].to_vec();
            let action_lanes = assign(&mut alone).n_lanes;
            let layout = assign(&mut acts);
            assert_eq!(lanes(&acts), by_the_rule(&acts), "round {round}");
            // The most actions at one time is a figure of the build: the lanes that the
            // actions take alone, whatever lanes they are in around the tests and steps.
            assert_eq!(layout.at_once.all, action_lanes, "round {round}");
            assert!(layout.at_once.of_run.is_empty(), "round {round}");

            let most = acts.iter().map(|act| act.lane + 1).max().unwrap();
            assert_eq!(layout.n_lanes, most, "round {round}");
            assert_eq!(layout.bands.len(), 1);
            // no lane is empty
            let mut occupied = lanes(&acts);
            occupied.sort_unstable();
            occupied.dedup();
            assert_eq!(occupied, (0..most).collect::<Vec<_>>(), "round {round}");
            if after != 0 {
                let actions = &acts[..n_actions as usize];
                assert_eq!(lanes(actions), lanes(&alone), "round {round}");
                assert!(most >= action_lanes);
            }
        }
        // a command with actions alone is packed as it always was
        let mut acts: Vec<Act> = (0..500)
            .map(|n| act(below(1_000), below(60), n, 0))
            .collect();
        let mut order: Vec<usize> = (0..acts.len()).collect();
        order.sort_by_key(|&i| (acts[i].ts, acts[i].seq));
        let mut packed = acts.clone();
        let used = pack(&mut packed, &order, 0);
        let layout = assign(&mut acts);
        assert_eq!((layout.n_lanes, layout.at_once.all), (used, used));
        assert_eq!(lanes(&acts), lanes(&packed));
        assert_eq!(lanes(&acts), by_the_rule(&acts));
    }

    /// The most actions that were there at one time is counted by a sweep over the actions,
    /// not by the lanes that hold one: an action that a test keeps out of a lane does not
    /// add to it. Of several runs, each has its own.
    #[test]
    fn the_most_actions_at_one_time_is_not_the_lanes_that_hold_an_action() {
        let lanes = |acts: &[Act]| acts.iter().map(|act| act.lane).collect::<Vec<_>>();
        // Two actions, one after the other: one at a time. A test keeps the first out of
        // the first lane, and the second is in it: two lanes hold an action.
        let mut acts = vec![act(0, 10, 0, 0), act(20, 10, 1, 0), act(5, 3, 2, TEST)];
        let layout = assign(&mut acts);
        assert_eq!(lanes(&acts), [1, 0, 0]);
        assert_eq!((layout.n_lanes, layout.at_once.all), (2, 1));

        // one that ends as another starts is not there with it, and one of no length is
        // there for a microsecond
        let mut acts = vec![act(0, 10, 0, 0), act(10, 10, 1, 0)];
        assert_eq!(assign(&mut acts).at_once.all, 1);
        let mut acts = vec![act(0, 10, 0, 0), act(5, 0, 1, 0), act(5, 0, 2, 0)];
        assert_eq!(assign(&mut acts).at_once.all, 3);
        let mut acts = vec![act(0, 10, 0, 0), act(5, 0, 1, 0), act(6, 0, 2, 0)];
        assert_eq!(assign(&mut acts).at_once.all, 2);
        // tests and steps are not counted, and neither are rows that are not of actions
        let mut acts = vec![
            act(0, 10, 0, TEST),
            act(0, 10, 1, STEP),
            act(0, 10, 2, F_NOT_RECIPE),
        ];
        let layout = assign(&mut acts);
        assert_eq!((layout.n_lanes, layout.at_once.all), (3, 0));
        assert_eq!(assign(&mut []).at_once, AtOnce::default());

        // Two runs: three actions at one time in all, two of the first run and one of the
        // second. An action that names no run is of neither.
        let of_run = |ts: i64, dur: i64, seq: u32, run: u32| Act {
            run,
            ..act(ts, dur, seq, 0)
        };
        let mut acts = vec![
            of_run(0, 10, 0, 0),
            of_run(5, 10, 1, 0),
            of_run(0, 10, 2, 1),
            of_run(20, 5, 3, 1),
            act(30, 5, 4, 0),
        ];
        let layout = assign(&mut acts);
        assert_eq!(layout.at_once.all, 3);
        assert_eq!(layout.at_once.of_run, [2, 1]);
        // the actions of one run have one figure
        let mut acts = vec![of_run(0, 10, 0, 1), of_run(5, 10, 1, 1)];
        let layout = assign(&mut acts);
        let alone = AtOnce {
            all: 2,
            of_run: Vec::new(),
        };
        assert_eq!(layout.at_once, alone);
    }

    /// Whether the layout with the tests cost under [`LAYOUT_COST_AT_MOST`] times the
    /// layout of the actions alone in one of `turns` at least: each is how long the two
    /// took, the one right after the other. A load on the machine that comes or goes
    /// part-way falls on one go of one turn, and on both goes of the turns after it: so
    /// the turn in which the tests cost least is the one that is held to the bound. The
    /// fastest go of each, of any turn, would set a go before the load against goes
    /// under it.
    fn the_cost_is_within_the_bound(turns: &[(Duration, Duration)]) -> bool {
        let within =
            |(alone, with_tests): &(Duration, Duration)| *with_tests < *alone * LAYOUT_COST_AT_MOST;
        turns.iter().any(within)
    }

    /// A load that arrives after the first go of the actions alone does not fail the
    /// cost of the layout, and a layout that costs too much fails it in every turn.
    #[test]
    fn the_cost_of_the_layout_is_judged_within_a_turn() {
        let turns = |ms: [(u64, u64); 3]| {
            ms.map(|(a, b)| (Duration::from_millis(a), Duration::from_millis(b)))
        };
        // as it is on a machine at rest: the tests cost about as much again
        assert!(the_cost_is_within_the_bound(&turns([
            (770, 1_900),
            (760, 1_950),
            (780, 1_900)
        ])));
        // Twenty busy processes arrive during the first go with the tests: that go and
        // every go after it take several times as long, and the first go alone does not.
        assert!(the_cost_is_within_the_bound(&turns([
            (770, 8_220),
            (3_100, 8_100),
            (3_300, 8_400)
        ])));
        // and one that leaves after the first turn
        assert!(the_cost_is_within_the_bound(&turns([
            (3_100, 8_100),
            (770, 1_900),
            (760, 1_950)
        ])));
        // a layout that makes a pass over the lanes for each row is over the bound in each
        assert!(!the_cost_is_within_the_bound(&turns([
            (740, 12_600),
            (750, 12_400),
            (745, 12_700)
        ])));
        assert!(!the_cost_is_within_the_bound(&turns([
            (740, 3_700),
            (750, 3_800),
            (745, 3_725)
        ])));
        assert!(!the_cost_is_within_the_bound(&[]));
    }

    /// What the tests of a command cost the layout is by the rows, not by the rows times the
    /// lanes: a tree finds the lowest free lane. Here 130,000 tests hold as many lanes
    /// while 300,000 actions are packed around them. To go over every lane for every row
    /// would take minutes, and the layout is held to a few times what the actions cost
    /// with no test.
    #[test]
    fn a_build_under_very_many_tests_is_laid_out_without_a_pass_over_the_lanes_for_each_row() {
        const TESTS: u32 = 130_000;
        const ACTIONS: u32 = 300_000;
        const S: i64 = 1_000_000;
        // numbers that are the same at every run
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut below = |n: i64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as i64
        };
        // The tests start in the first second. Half of them last as long as the build, of
        // ten minutes, and half end in the middle of it, so that actions take their lanes.
        let mut acts: Vec<Act> = (0..TESTS)
            .map(|n| act(below(S), (300 + 300 * i64::from(n % 2)) * S, n, TEST))
            .collect();
        acts.extend((0..20).map(|n| act(below(600 * S), below(30 * S), TESTS + n, STEP)));
        let first = acts.len() as u32;
        acts.extend((0..ACTIONS).map(|n| act(S + below(599 * S), below(S), first + n, 0)));

        // What it costs is held to what the same actions cost alone, in this run of the
        // test, on this machine. The two are timed one after the other, three times, and
        // each time is judged by itself: see `the_cost_is_within_the_bound`.
        let go = |acts: &[Act]| {
            let mut acts = acts.to_vec();
            let since = std::time::Instant::now();
            assign(&mut acts);
            since.elapsed()
        };
        let turns: Vec<_> = (0..3)
            .map(|_| (go(&acts[first as usize..]), go(&acts)))
            .collect();
        assert!(
            the_cost_is_within_the_bound(&turns),
            "the actions alone, and then with the tests, three times: {turns:?}"
        );
        let layout = assign(&mut acts);
        // every test has a lane of its own, among the first, and actions are in lanes that
        // tests left
        let tests = &acts[..TESTS as usize];
        let mut lanes: Vec<u32> = tests.iter().map(|test| test.lane).collect();
        lanes.sort_unstable();
        lanes.dedup();
        assert_eq!(lanes.len(), TESTS as usize);
        let low = lanes.last().unwrap() + 1;
        let actions = &acts[first as usize..];
        assert!(actions.iter().any(|action| action.lane < low));
        assert!(actions.iter().any(|action| action.lane >= low));
        assert!(layout.n_lanes > low);
    }

    #[test]
    fn the_steps_of_the_command_are_in_the_first_lanes_before_its_tests() {
        let band = |name: &str, base, rows| (name.to_owned(), base, rows);
        // An action from 30 to 40 and a test after it, from 50 to 80, in one lane, and a
        // cache row. In the file the steps come last.
        let build = [
            act(30, 10, 0, 0),
            act(30, 10, 1, F_NOT_RECIPE),
            act(50, 30, 2, TEST),
        ];
        let with = |steps: &[(i64, i64)]| {
            let mut acts = build.to_vec();
            let steps = steps.iter().enumerate();
            acts.extend(steps.map(|(n, (ts, dur))| act(*ts, *dur, 3 + n as u32, STEP)));
            laid_out(&mut acts)
        };
        assert_eq!(
            with(&[]),
            (
                vec![0, 1, 0],
                vec![band("buck2", 0, 1), band("cache", 1, 1)]
            )
        );
        // A wait before the build, and a step after the test: both in the first lane, with
        // the action and the test between them. There is no band of steps.
        assert_eq!(
            with(&[(0, 30), (80, 5)]),
            (
                vec![0, 1, 0, 0, 0],
                vec![band("buck2", 0, 1), band("cache", 1, 1)]
            )
        );
        // A step that is still going as the action starts keeps the first lane, and the
        // action has the next, which the daemon's band then has. The test follows the step.
        assert_eq!(
            with(&[(0, 31)]),
            (
                vec![1, 2, 0, 0],
                vec![band("buck2", 0, 2), band("cache", 2, 1)]
            )
        );
        // a step that is still going as the test starts, or that starts before the test
        // ends, keeps the first lane, and the test has the next
        for at_once in [(41, 10), (79, 5)] {
            assert_eq!(
                with(&[at_once]),
                (
                    vec![0, 2, 1, 0],
                    vec![band("buck2", 0, 2), band("cache", 2, 1)]
                ),
                "{at_once:?}"
            );
        }
        // steps at once take lanes of their own, the lowest first, and a later one takes
        // the lowest lane that is free again
        assert_eq!(
            with(&[(85, 10), (86, 10), (87, 30), (96, 5), (100, 5)]).0,
            [0, 3, 0, 0, 1, 2, 0, 1]
        );
        // between the action and the test there is room for a step in their lane
        assert_eq!(with(&[(40, 10)]).0, [0, 1, 0, 0]);

        // a step and a test at one time: the step has the first lane, and the test the next
        let mut acts = vec![act(30, 10, 0, 0), act(0, 10, 1, TEST), act(0, 5, 2, STEP)];
        assert_eq!(laid_out(&mut acts).0, [0, 1, 0]);

        // a command that only waited: its wait is in the first lane of the daemon's band
        let mut acts = vec![act(0, 10, 0, STEP), act(10, 2, 1, STEP)];
        assert_eq!(laid_out(&mut acts), (vec![0, 0], vec![band("buck2", 0, 1)]));
    }

    /// The row count is read as a concurrency reading and exported as
    /// `"lanes"`, so a row that carries no act makes both wrong. Bands
    /// are laid out end to end with nothing between them.
    #[test]
    fn every_row_belongs_to_an_act() {
        let mut acts = vec![
            act(0, 10, 0, 0),
            act(5, 10, 1, 0),
            act(0, 10, 2, F_NOT_RECIPE),
        ];
        let l = assign(&mut acts);
        let mut occupied: Vec<u32> = acts.iter().map(|a| a.lane).collect();
        occupied.sort_unstable();
        occupied.dedup();
        assert_eq!(occupied, (0..l.n_lanes).collect::<Vec<_>>());
        assert_eq!(
            l.bands.iter().map(|b| b.nrows).sum::<u32>(),
            l.n_lanes,
            "bands cover every row and no row twice"
        );
    }
}
