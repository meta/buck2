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
//! and the command's own steps are in the daemon band, in the lanes that the
//! actions leave free: an action is in the lane it has without them.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::collections::VecDeque;

use crate::types::Act;
use crate::types::Band;
use crate::types::F_NOT_RECIPE;
use crate::types::F_STEP;
use crate::types::F_TEST;

/// Greedy free-lane packing: each act takes the lowest lane free at its
/// start. ORDER must be ts-ascending with file order breaking ties.
/// Returns the number of lanes used and writes `base + lane` into each act.
fn pack(acts: &mut [Act], order: &[usize], base: u32) -> u32 {
    // (Reverse(end_ts), Reverse(lane)) => pop lowest end, then lowest lane.
    let mut running: BinaryHeap<(Reverse<i64>, Reverse<u32>)> = BinaryHeap::new();
    let mut free: BinaryHeap<Reverse<u32>> = BinaryHeap::new();
    let mut used = 0u32;
    for &i in order {
        let ts = acts[i].ts;
        while let Some(&(Reverse(end), Reverse(lane))) = running.peek() {
            if end <= ts {
                running.pop();
                free.push(Reverse(lane));
            } else {
                break;
            }
        }
        let lane = match free.pop() {
            Some(Reverse(l)) => l,
            None => {
                let l = used;
                used += 1;
                l
            }
        };
        acts[i].lane = base + lane;
        // a zero-length action still holds its lane for 1us
        running.push((Reverse(ts + acts[i].dur.max(1)), Reverse(lane)));
    }
    used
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
}

/// Puts each of `rows` into the lowest lane that is free for all of its time: a lane that
/// none of `held` is in then, and no earlier one of `rows`. `held` have their lanes, among
/// the first `lanes`, and both are ts-ascending. Returns how many lanes are in use then: a
/// row that fits no lane takes a new one.
///
/// The rows are taken in the order of their starts, and what has ended by then is dropped
/// from its lane. So a lane is free for a row where the first thing left in it starts no
/// earlier than the row ends, and a tree of those starts finds the lowest such lane.
fn place(acts: &mut [Act], held: &[usize], rows: &[usize], lanes: u32) -> u32 {
    let Some(first) = rows.first().map(|&i| acts[i].ts) else {
        return lanes;
    };
    // as `pack` has it: what has no length still holds its lane for 1us
    let span = |a: &Act| (a.ts, a.ts.saturating_add(a.dur.max(1)));
    // each row may need a lane of its own
    let n = lanes as usize + rows.len();
    // What is in each lane and has not ended, in the order of its starts. What ended before
    // the first row starts is in the way of no row: tests mostly start after the build.
    let mut ahead: Vec<VecDeque<(i64, i64)>> = vec![VecDeque::new(); n];
    for &i in held {
        let (start, end) = span(&acts[i]);
        if end > first {
            ahead[acts[i].lane as usize].push_back((start, end));
        }
    }
    // For each lane, when the first of them starts: the lane is free until then. Over
    // those, a tree of the latest such start under each node.
    let size = n.next_power_of_two();
    let mut free_until = vec![i64::MIN; 2 * size];
    for (lane, ahead) in ahead.iter().enumerate() {
        free_until[size + lane] = ahead.front().map_or(i64::MAX, |first| first.0);
    }
    for node in (1..size).rev() {
        free_until[node] = free_until[2 * node].max(free_until[2 * node + 1]);
    }
    let set = |free_until: &mut [i64], lane: usize, until: i64| {
        let mut node = size + lane;
        free_until[node] = until;
        while node > 1 {
            node /= 2;
            free_until[node] = free_until[2 * node].max(free_until[2 * node + 1]);
        }
    };
    // the lanes by when the first thing in each ends
    let mut ends: BinaryHeap<Reverse<(i64, usize)>> = ahead
        .iter()
        .enumerate()
        .filter_map(|(lane, ahead)| Some(Reverse((ahead.front()?.1, lane))))
        .collect();

    let mut used = lanes;
    for &i in rows {
        let (start, end) = span(&acts[i]);
        // what has ended by the row's start is no longer in its way
        while let Some(&Reverse((ended, lane))) = ends.peek() {
            if ended > start {
                break;
            }
            ends.pop();
            // an entry may be of what a row was since put in front of
            if ahead[lane].front().is_some_and(|first| first.1 == ended) {
                ahead[lane].pop_front();
                let next = ahead[lane].front().copied();
                set(&mut free_until, lane, next.map_or(i64::MAX, |next| next.0));
                if let Some((_, next_end)) = next {
                    ends.push(Reverse((next_end, lane)));
                }
            }
        }
        // The lowest lane that is free until the row ends. There is one: a lane that
        // nothing was ever in is free for ever, and there is one such for each row.
        let mut node = 1;
        while node < size {
            node = if free_until[2 * node] >= end {
                2 * node
            } else {
                2 * node + 1
            };
        }
        let lane = node - size;
        ahead[lane].push_front((start, end));
        set(&mut free_until, lane, start);
        ends.push(Reverse((end, lane)));
        acts[i].lane = lane as u32;
        used = used.max(lane as u32 + 1);
    }
    used
}

/// The daemon band, then a trailing band for cache/phase rows when the
/// capture has any. Every row holds content, so `n_lanes` is the number
/// of rows the build actually used and a row index is its lane number.
///
/// The tests of a `buck2 test` command and the command's own steps are in the daemon band
/// too. The actions are packed first, so each is in the lane it has without them. Each
/// test then takes the lowest lane that is free for all of its time, and each step after
/// the tests does: a row reads from what the command waited for, to its build, to the
/// tests and the steps that follow it.
pub fn assign(acts: &mut [Act]) -> Layout {
    let recipes: Vec<usize> = ts_order(acts, |a| a.flags & F_NOT_RECIPE == 0);
    let tests: Vec<usize> = ts_order(acts, |a| a.flags & F_TEST != 0);
    let steps: Vec<usize> = ts_order(acts, |a| a.flags & F_STEP != 0);
    let others: Vec<usize> = ts_order(acts, Act::is_bookkeeping);

    let n = pack(acts, &recipes, 0);
    let mut n = place(acts, &recipes, &tests, n);
    if !steps.is_empty() {
        // the actions and the tests, which now have their lanes, in the order of their starts
        let mut placed = [recipes, tests].concat();
        placed.sort_unstable_by_key(|&i| (acts[i].ts, acts[i].seq));
        n = place(acts, &placed, &steps, n);
    }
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

    Layout { n_lanes, bands }
}

#[cfg(test)]
mod tests {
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

    #[test]
    fn a_test_takes_the_lowest_lane_that_the_actions_leave_free_for_all_of_its_time() {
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
        // one that is still running as the third action starts takes the second
        assert_eq!(with(&[(20, 21)]).0, [0, 1, 0, 2, 1]);
        // one that starts as the first action ends, in the lane that it leaves
        assert_eq!(with(&[(10, 5)]).0, [0, 1, 0, 2, 0]);
        // one that starts a moment earlier is in the way of both actions: a lane of its own,
        // which the daemon's band then has, and the cache's band comes after it
        assert_eq!(
            with(&[(9, 5)]),
            (
                vec![0, 1, 0, 3, 2],
                vec![band("buck2", 0, 3), band("cache", 3, 1)]
            )
        );
        // Tests at once take lanes of their own, the lowest first. A later one takes the
        // lowest lane that an earlier one has left: the first lane, between the test that
        // was there until 25 and the action that starts at 40.
        assert_eq!(
            with(&[(15, 10), (16, 10), (17, 40), (26, 5), (60, 5)]).0,
            [0, 1, 0, 3, 0, 1, 2, 0, 0]
        );
        // and the second lane where it would still be running as that action starts
        assert_eq!(
            with(&[(15, 10), (16, 10), (17, 40), (26, 15)]).0,
            [0, 1, 0, 3, 0, 1, 2, 1]
        );
        // a test of no length holds its lane for a moment, as an action does
        assert_eq!(with(&[(20, 0), (20, 0)]).0, [0, 1, 0, 2, 0, 1]);

        // a command with tests and no action: the daemon's band is the tests'
        let mut acts = vec![act(0, 10, 0, TEST), act(5, 10, 1, TEST)];
        assert_eq!(laid_out(&mut acts), (vec![0, 1], vec![band("buck2", 0, 2)]));
    }

    /// Whatever the actions and the tests are: no two in a lane are there at one time, each
    /// action is in the lane it has without the tests, and each test is in the lowest lane
    /// that was free for it as it was placed.
    #[test]
    fn tests_among_many_actions_are_each_in_the_lowest_free_lane() {
        // numbers that are the same at every run
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut below = |n: i64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as i64
        };
        for round in 0..20 {
            let (n_actions, n_tests) = (300, 60 + round * 5);
            let mut acts: Vec<Act> = (0..n_actions)
                .map(|n| act(below(1_000), below(60), n, 0))
                .collect();
            acts.extend(
                (0..n_tests).map(|n| act(below(1_200), below(200), n_actions + n as u32, TEST)),
            );
            let mut alone = acts[..n_actions as usize].to_vec();
            let action_lanes = assign(&mut alone).n_lanes;
            let layout = assign(&mut acts);

            let (actions, tests) = acts.split_at(n_actions as usize);
            let lanes = |acts: &[Act]| acts.iter().map(|act| act.lane).collect::<Vec<_>>();
            assert_eq!(lanes(actions), lanes(&alone), "round {round}");
            let span = |act: &Act| (act.ts, act.ts + act.dur.max(1));
            let meet = |a: &Act, b: &Act| span(a).0 < span(b).1 && span(b).0 < span(a).1;
            // the tests in the order in which they were placed
            let mut order: Vec<&Act> = tests.iter().collect();
            order.sort_by_key(|test| (test.ts, test.seq));
            for (at, test) in order.iter().enumerate() {
                let in_the_way = |lane: u32| {
                    let placed = actions.iter().chain(order[..at].iter().copied());
                    placed
                        .filter(|other| other.lane == lane)
                        .any(|other| meet(other, test))
                };
                assert!(!in_the_way(test.lane), "round {round}, test {at}");
                for lower in 0..test.lane {
                    assert!(in_the_way(lower), "round {round}, test {at}, lane {lower}");
                }
            }
            let most = acts.iter().map(|act| act.lane + 1).max().unwrap();
            assert_eq!(layout.n_lanes, most);
            assert!(most >= action_lanes);
            assert_eq!(layout.bands.len(), 1);
        }
    }

    #[test]
    fn a_step_of_the_command_takes_the_lowest_lane_that_actions_and_tests_leave_free() {
        let band = |name: &str, base, rows| (name.to_owned(), base, rows);
        let step = F_NOT_RECIPE | F_STEP;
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
            acts.extend(steps.map(|(n, (ts, dur))| act(*ts, *dur, 3 + n as u32, step)));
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
        // a step that is still going as the action starts, or as the test does, or that
        // starts before the test ends: a lane of its own, which the daemon's band then has
        for at_once in [(0, 31), (41, 10), (79, 5)] {
            assert_eq!(
                with(&[at_once]),
                (
                    vec![0, 2, 0, 1],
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

        // A test that comes before an action of its lane is in the way of a step, though the
        // actions are placed first: a step at its time takes the next lane.
        let mut acts = vec![act(30, 10, 0, 0), act(0, 10, 1, TEST), act(0, 5, 2, step)];
        assert_eq!(laid_out(&mut acts).0, [0, 0, 1]);

        // a command that only waited: its wait is in the first lane of the daemon's band
        let mut acts = vec![act(0, 10, 0, step), act(10, 2, 1, step)];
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
