/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! What buck2's memory-pressure scheduler did to the commands of a build.
//!
//! buck2 watches the memory pressure on the control group of all that it runs. Under
//! pressure it holds back a command that is about to start, and it freezes a command that
//! is running, or kills it and runs it again later. It records each such decision as an
//! instant, `ResourceControlEvent`, and a reading of memory now and then. The instants
//! name no span. A decision names the digest of the command it is about, and [`resolve`]
//! finds the row of that command: an action's, or a test's.
//!
//! Nothing is guessed. A decision that fits no row, or more than one, is counted and given
//! to none. So is one with no counterpart: a kill or a freeze with no start again, or the
//! reverse.

use buck2_data::ResourceControlEventKind;
use fxhash::FxHashMap;

use super::scan::ActionRec;
use super::scan::StageRec;
use super::testrun::TestRec;

/// What the scheduler decided about a command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    /// It let a command start that it had held back.
    DelayedStart,
    /// It killed a command that was running, to run it again later.
    Kill,
    /// It started a command again that it had killed.
    Retry,
    /// It froze a command that was running.
    Freeze,
    /// It let a frozen command run on.
    Unfreeze,
}

impl Decision {
    /// The name of the decision in a row: buck2's own name for it, in lower case.
    pub fn name(self) -> &'static str {
        match self {
            Self::DelayedStart => "wake_delayed_start",
            Self::Kill => "suspend_kill",
            Self::Retry => "wake_retry",
            Self::Freeze => "suspend_freeze",
            Self::Unfreeze => "wake_unfreeze",
        }
    }
}

/// One decision of the scheduler, with what it read of memory as it made it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Event {
    /// The time the scheduler gives the event, not the time the log took it in.
    pub ts: i64,
    /// Whether [`Self::ts`] is the event's own time. Where the event gives none, it is
    /// when the log took the event in, which is later than the decision.
    pub own_time: bool,
    pub decision: Decision,
    /// The digest of the command the decision is about. Empty where the event names none.
    pub digest: String,
    /// The memory charged to the command's own control group, and the most it reached.
    pub memory: Option<u64>,
    pub memory_peak: Option<u64>,
    /// The memory in use by buck2 and all that it ran.
    pub all_memory: u64,
    /// The memory pressure on buck2 and all that it ran: a percentage.
    pub pressure: u64,
    /// How many commands were running, and how many were held, once the decision was made.
    pub running: u64,
    pub suspended: u64,
}

/// The tag of an event of a daemon whose scheduler may not kill or freeze a command.
pub const SWITCHED_OFF: &str = "suspension:disabled";

/// What the log of a command says of the scheduler.
#[derive(Default)]
pub struct Guard {
    /// Its decisions about commands, in the log's order.
    pub decisions: Vec<Event>,
    /// How many readings of memory the log has, with no decision.
    pub readings: u64,
    /// Events that are of another command, which are not read.
    pub other_command: u64,
    /// Events of a kind that this reader does not know.
    pub unknown: u64,
    /// The most memory that was charged to buck2 and all that it ran, over the events of
    /// this command. `None` where the log has none.
    pub peak_memory: Option<u64>,
    /// How much of [`Self::peak_memory`] was file cache, which the kernel can drop.
    pub peak_cache: u64,
    /// How many events of this command there are. Each has a reading of memory, and
    /// [`Self::peak_memory`] is the highest of them.
    pub events: u64,
    /// Whether an event of this command says that the scheduler may not kill or freeze one:
    /// the daemon's scheduler is switched off, and still records what it reads.
    pub switched_off: bool,
}

impl Guard {
    /// Takes in one event of the log of the command `run`. `logged` is when the log took
    /// the event in, which stands for the event's own time where it gives none.
    pub(super) fn event(
        &mut self,
        run: &str,
        logged: i64,
        event: buck2_data::ResourceControlEvent,
    ) {
        if !event.uuid.eq_ignore_ascii_case(run) {
            self.other_command += 1;
            return;
        }
        self.events += 1;
        if self
            .peak_memory
            .is_none_or(|peak| event.allprocs_memory_current > peak)
        {
            self.peak_memory = Some(event.allprocs_memory_current);
            self.peak_cache = event.allprocs_page_cache;
        }
        self.switched_off |= event.tags.iter().any(|tag| tag == SWITCHED_OFF);
        let decision = match ResourceControlEventKind::try_from(event.kind) {
            Ok(ResourceControlEventKind::WakeDelayedStart) => Decision::DelayedStart,
            Ok(ResourceControlEventKind::SuspendKill) => Decision::Kill,
            Ok(ResourceControlEventKind::WakeRetry) => Decision::Retry,
            Ok(ResourceControlEventKind::SuspendFreeze) => Decision::Freeze,
            Ok(ResourceControlEventKind::WakeUnfreeze) => Decision::Unfreeze,
            Ok(ResourceControlEventKind::Scheduled) => {
                self.readings += 1;
                return;
            }
            Ok(ResourceControlEventKind::Unknown) | Err(_) => {
                self.unknown += 1;
                return;
            }
        };
        self.decisions.push(Event {
            ts: event
                .time_event_generated
                .as_ref()
                .map_or(logged, super::scan::ts_us),
            own_time: event.time_event_generated.is_some(),
            decision,
            digest: event.action_digest.unwrap_or_default(),
            memory: event.action_cgroup_memory_current,
            memory_peak: event.action_cgroup_memory_peak,
            all_memory: event.allprocs_memory_current,
            pressure: event.allprocs_memory_pressure,
            running: event.actions_running_count,
            suspended: event.actions_suspended_count,
        });
    }

    /// Whether the log has any event of the scheduler. A log with none says nothing of
    /// whether a command was held: an older buck2, or a machine that the scheduler does not
    /// run on, writes none.
    pub fn recorded(&self) -> bool {
        self.peak_memory.is_some() || self.other_command != 0
    }
}

/// Why a command did not run for a stretch of its row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Held {
    /// The scheduler did not let it start.
    DelayedStart,
    /// The scheduler killed it, and started it again later.
    Killed,
    /// The scheduler froze it, and let it run on later.
    Frozen,
}

impl Held {
    /// The name of the hold in a row.
    pub fn name(self) -> &'static str {
        match self {
            Self::DelayedStart => "delayed_start",
            Self::Killed => "killed",
            Self::Frozen => "frozen",
        }
    }
}

/// A stretch for which the scheduler held a command back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hold {
    pub held: Held,
    pub start: i64,
    pub end: i64,
}

/// One decision about a row, and what was made of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Decided {
    /// Which of [`Guard::decisions`] it is.
    pub event: u32,
    /// Whether the decision is one end of a hold. One that is not has no counterpart.
    pub in_a_hold: bool,
    /// For a kill: the run that it ended, from its start to its end, where the row has
    /// that run. The run may end after the kill: a command takes time to die. It starts
    /// after the kill where the command was killed before it ran.
    pub run: Option<(i64, i64)>,
}

/// What the scheduler did to the command of one row.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct RowGuard {
    /// The decisions about the row's command, in time order.
    pub decisions: Vec<Decided>,
    /// The holds, in time order.
    pub holds: Vec<Hold>,
    /// The runs of the command that were killed and discarded: the start and the end of
    /// each.
    pub discarded: Vec<(i64, i64)>,
    /// How long the command was held: the holds, less any time two of them share.
    pub held_us: i64,
    /// What the discarded runs lasted, together.
    pub discarded_us: i64,
    /// The part of [`Self::held_us`] that another stage of the row counts. A command is
    /// killed a moment before its run ends: that stretch is the discarded run's. And an
    /// action's attempt on another machine goes on while its attempt on this one is held:
    /// that stretch is the remote stage's.
    pub held_elsewhere_us: i64,
    /// The part of the time for which the command was frozen that is in a run that
    /// counted: a frozen command is held inside its run. The stages of a row count that
    /// stretch as the hold's.
    pub held_in_run_us: i64,
}

impl RowGuard {
    /// How many of the decisions have no counterpart: a kill or a freeze with no start
    /// again before the row ends, a start again with neither before it, or a start while
    /// the command was killed or frozen.
    pub fn unpaired(&self) -> u64 {
        self.decisions.iter().filter(|d| !d.in_a_hold).count() as u64
    }

    /// How long the command was frozen.
    pub fn frozen_us(&self) -> i64 {
        let frozen = self.holds.iter().filter(|hold| hold.held == Held::Frozen);
        length(&union(frozen.map(|hold| (hold.start, hold.end)).collect()))
    }

    /// Whether the command was ever held in the way `held` says.
    pub fn was(&self, held: Held) -> bool {
        self.holds.iter().any(|hold| hold.held == held)
    }
}

/// The decisions of a scan, each given to the row it is about.
#[derive(Default)]
pub struct Resolved {
    /// By the place of the action among the scan's actions.
    pub actions: FxHashMap<usize, RowGuard>,
    /// By the place of the test among the scan's tests.
    pub tests: FxHashMap<usize, RowGuard>,
    /// Decisions that are about no row, or that more than one row fits.
    pub unmatched: u64,
    /// Those of [`Self::unmatched`] that more than one row fits: rows that ran one command
    /// at one time, as an action built in several configurations does.
    pub ambiguous: u64,
}

impl Resolved {
    /// The rows that have a decision: those of actions, then those of tests.
    pub fn rows(&self) -> impl Iterator<Item = &RowGuard> {
        self.actions.values().chain(self.tests.values())
    }
}

/// Whether a stage is a run of the command on this machine: the scheduler acts on those.
fn is_run(stage: &StageRec) -> bool {
    matches!(stage.name, "Local.Execute" | "Local.WorkerExecute")
}

/// The stretches of `intervals` in order, with those that touch or overlap joined.
fn union(mut intervals: Vec<(i64, i64)>) -> Vec<(i64, i64)> {
    intervals.retain(|(start, end)| end > start);
    intervals.sort_unstable();
    let mut joined: Vec<(i64, i64)> = Vec::with_capacity(intervals.len());
    for (start, end) in intervals {
        match joined.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => joined.push((start, end)),
        }
    }
    joined
}

fn length(joined: &[(i64, i64)]) -> i64 {
    joined
        .iter()
        .fold(0i64, |sum, (start, end)| sum.saturating_add(end - start))
}

/// Whether a stage is of the command's attempt on another machine, which the scheduler
/// does not act on.
fn is_remote(stage: &StageRec) -> bool {
    crate::activity::is_remote_state(stage.name)
}

/// How much of `of` lies in `within`. Both are as [`union`] gives them, so one pass over
/// the two finds it.
fn shared(of: &[(i64, i64)], within: &[(i64, i64)]) -> i64 {
    let (mut i, mut j, mut sum) = (0, 0, 0i64);
    while i < of.len() && j < within.len() {
        let (a, b) = (of[i], within[j]);
        sum = sum.saturating_add((a.1.min(b.1) - a.0.max(b.0)).max(0));
        if a.1 <= b.1 {
            i += 1;
        } else {
            j += 1;
        }
    }
    sum
}

/// What the scheduler did to the command of a row that starts at `ts`, lasts `dur` and has
/// `stages`, from the decisions about it: `events` are their places in `decisions`.
///
/// A delayed start at `t` is a hold from the end of the last stage of the row that ended by
/// `t`, or from the row's start, to `t`: the scheduler records when it let the command go,
/// not when it took hold of it. A kill and the retry after it are the two ends of a hold,
/// and so are a freeze and the unfreeze after it. The run that a kill ended is the run
/// that the kill falls in, or that ended within a second before it. A command that is
/// killed before it runs may still start a run: the runs that start between such a kill
/// and its retry are the ones that the kill ended.
///
/// The work is that of sorting the decisions and the stages, however many a row has.
pub fn holds(
    decisions: &[Event],
    events: &[u32],
    ts: i64,
    dur: i64,
    stages: &[StageRec],
) -> RowGuard {
    let end_of_row = ts.saturating_add(dur.max(0));
    let mut events = events.to_vec();
    events.sort_by_key(|&event| decisions[event as usize].ts);
    let stage_end = |stage: &StageRec| {
        if stage.dur < 0 {
            return None;
        }
        stage.ts.checked_add(stage.dur)
    };
    // when each stage ends, and the runs, both in order
    let mut ends: Vec<i64> = stages.iter().filter_map(stage_end).collect();
    ends.sort_unstable();
    let mut runs: Vec<(i64, i64)> = stages
        .iter()
        .filter(|stage| is_run(stage))
        .filter_map(|stage| Some((stage.ts, stage_end(stage)?)))
        .collect();
    runs.sort_unstable();
    // The runs that have started by the decision in hand, the latest last. One that ended
    // more than a second before a kill is the run of no later kill, and is dropped.
    let mut started: Vec<(i64, i64)> = Vec::new();
    let mut next_run = 0;

    let mut row = RowGuard::default();
    // The kill or the freeze that no start again has followed yet: its place among the
    // row's decisions, and the run that a kill ended.
    let mut waiting: Option<(usize, Option<(i64, i64)>)> = None;
    for &event in &events {
        let at = decisions[event as usize].ts;
        let decision = decisions[event as usize].decision;
        let mut decided = Decided {
            event,
            in_a_hold: false,
            run: None,
        };
        let waits_for =
            waiting.map(|(place, _)| decisions[row.decisions[place].event as usize].decision);
        match (decision, waits_for) {
            (Decision::DelayedStart, None) => {
                let before = ends.partition_point(|end| *end <= at);
                let start = before.checked_sub(1).map_or(ts, |last| ends[last].max(ts));
                decided.in_a_hold = true;
                row.holds.push(Hold {
                    held: Held::DelayedStart,
                    start,
                    end: at,
                });
            }
            // an earlier kill or freeze that this one follows has no start again
            (Decision::Kill, _) => {
                while runs.get(next_run).is_some_and(|run| run.0 <= at) {
                    started.push(runs[next_run]);
                    next_run += 1;
                }
                while started
                    .last()
                    .is_some_and(|run| at > run.1.saturating_add(1_000_000))
                {
                    started.pop();
                }
                decided.run = started.last().copied();
                waiting = Some((row.decisions.len(), decided.run));
            }
            (Decision::Freeze, _) => waiting = Some((row.decisions.len(), None)),
            (Decision::Retry, Some(Decision::Kill))
            | (Decision::Unfreeze, Some(Decision::Freeze)) => {
                let (place, run) = waiting.take().expect("should have what it follows");
                let since = decisions[row.decisions[place].event as usize].ts;
                row.decisions[place].in_a_hold = true;
                decided.in_a_hold = true;
                row.holds.push(Hold {
                    held: if decision == Decision::Retry {
                        Held::Killed
                    } else {
                        Held::Frozen
                    },
                    start: since,
                    end: at,
                });
                // the run is discarded now that the command is run again
                match run {
                    Some(run) => row.discarded.push(run),
                    // Killed before it ran: what it still started to run did not count. A
                    // start again with no time of its own has the log's, which is later:
                    // the run that counted may have started by then, so none is discarded.
                    None if decision == Decision::Retry && decisions[event as usize].own_time => {
                        let from = runs.partition_point(|run| run.0 <= since);
                        let to = runs.partition_point(|run| run.0 < at);
                        row.decisions[place].run = runs[from..to].first().copied();
                        row.discarded.extend(&runs[from..to]);
                    }
                    None => {}
                }
            }
            // a start with nothing before it to follow, or one that follows the other kind
            (Decision::DelayedStart | Decision::Retry | Decision::Unfreeze, _) => {}
        }
        row.decisions.push(decided);
    }

    let clip = |(start, end): (i64, i64)| (start.clamp(ts, end_of_row), end.clamp(ts, end_of_row));
    let clipped = |of: Held| {
        let holds = row.holds.iter().filter(move |hold| hold.held == of);
        holds.map(|hold| clip((hold.start, hold.end)))
    };
    let held = union(
        row.holds
            .iter()
            .map(|hold| clip((hold.start, hold.end)))
            .collect(),
    );
    let frozen = union(clipped(Held::Frozen).collect());
    let discarded = union(row.discarded.iter().copied().map(clip).collect());
    let runs = union(runs.into_iter().map(clip).collect());
    let remote = stages
        .iter()
        .filter(|stage| is_remote(stage))
        .filter_map(|stage| Some(clip((stage.ts, stage_end(stage)?))));
    let elsewhere = union(discarded.iter().copied().chain(remote).collect());
    row.held_us = length(&held);
    row.discarded_us = length(&discarded);
    row.held_elsewhere_us = shared(&held, &elsewhere);
    row.held_in_run_us = shared(&frozen, &runs) - shared(&frozen, &discarded);
    row
}

/// Gives each decision of `guard` to the row it is about: the row whose command has the
/// digest that the decision names, and whose span the decision's time is in.
pub fn resolve(
    guard: &Guard,
    actions: &[Box<ActionRec>],
    stages: &FxHashMap<u64, Vec<StageRec>>,
    tests: &[TestRec],
) -> Resolved {
    let mut resolved = Resolved::default();
    if guard.decisions.is_empty() {
        return resolved;
    }
    #[derive(Clone, Copy, PartialEq, Eq, Hash)]
    enum Row {
        Action(usize),
        Test(usize),
    }
    // the rows of each digest that a decision names: a build has many more rows than those
    let mut rows: FxHashMap<&str, Vec<(Row, i64, i64)>> = guard
        .decisions
        .iter()
        .map(|event| (event.digest.as_str(), Vec::new()))
        .collect();
    let spans = actions
        .iter()
        .enumerate()
        .map(|(place, action)| (Row::Action(place), &**action))
        .chain(
            tests
                .iter()
                .enumerate()
                .map(|(place, test)| (Row::Test(place), &test.rec)),
        );
    for (row, record) in spans {
        if let Some(digest) = &record.digest
            && let Some(of_digest) = rows.get_mut(digest.as_str())
        {
            of_digest.push((row, record.ts, record.ts.saturating_add(record.dur)));
        }
    }
    let mut by_row: FxHashMap<Row, Vec<u32>> = FxHashMap::default();
    for (place, event) in guard.decisions.iter().enumerate() {
        let mut fit = rows
            .get(event.digest.as_str())
            .into_iter()
            .flatten()
            .filter(|(_, start, end)| (*start..=*end).contains(&event.ts));
        match (fit.next(), fit.next()) {
            (Some((row, _, _)), None) => by_row.entry(*row).or_default().push(place as u32),
            (first, _) => {
                resolved.unmatched += 1;
                resolved.ambiguous += u64::from(first.is_some());
            }
        }
    }
    for (row, events) in by_row {
        match row {
            Row::Action(place) => {
                let action = &actions[place];
                let stages = stages.get(&action.sid).map_or(&[][..], Vec::as_slice);
                let made = holds(&guard.decisions, &events, action.ts, action.dur, stages);
                resolved.actions.insert(place, made);
            }
            Row::Test(place) => {
                let test = &tests[place];
                let made = holds(
                    &guard.decisions,
                    &events,
                    test.rec.ts,
                    test.rec.dur,
                    &test.stages,
                );
                resolved.tests.insert(place, made);
            }
        }
    }
    resolved
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: i64 = 1_000_000;
    const RUN: &str = "this-command";

    fn stage(name: &'static str, from: i64, to: i64) -> StageRec {
        StageRec {
            name,
            ts: from,
            dur: to - from,
            cancelled: false,
            details: None,
            cache_timings_invalid: false,
        }
    }

    /// The decisions `decided`, each with its time, which is its own.
    fn events(decided: &[(Decision, i64)]) -> Vec<Event> {
        decided
            .iter()
            .map(|&(decision, ts)| Event {
                ts,
                own_time: true,
                decision,
                digest: String::new(),
                memory: None,
                memory_peak: None,
                all_memory: 0,
                pressure: 0,
                running: 0,
                suspended: 0,
            })
            .collect()
    }

    /// What the scheduler did to a command whose row lasts from 0 to 100 s and has `stages`,
    /// each with its start and its end, where its decisions about it are `decisions`.
    fn held(stages: &[(&'static str, i64, i64)], decisions: &[Event]) -> RowGuard {
        let stages: Vec<StageRec> = stages
            .iter()
            .map(|&(name, from, to)| stage(name, from, to))
            .collect();
        let events: Vec<u32> = (0..decisions.len() as u32).collect();
        holds(decisions, &events, 0, 100 * S, &stages)
    }

    /// As [`held`], where it decided `decided` about the command.
    fn row(stages: &[(&'static str, i64, i64)], decided: &[(Decision, i64)]) -> RowGuard {
        held(stages, &events(decided))
    }

    fn hold(held: Held, start: i64, end: i64) -> Hold {
        Hold { held, start, end }
    }

    /// Whether each decision of `row` is one end of a hold, in order.
    fn in_holds(row: &RowGuard) -> Vec<bool> {
        row.decisions.iter().map(|d| d.in_a_hold).collect()
    }

    /// An event of the scheduler, as a log has it.
    fn said(run: &str, kind: i32, at_s: i64, all_memory: u64) -> buck2_data::ResourceControlEvent {
        buck2_data::ResourceControlEvent {
            uuid: run.to_owned(),
            kind,
            time_event_generated: Some(prost_types::Timestamp {
                seconds: at_s,
                nanos: 0,
            }),
            allprocs_memory_current: all_memory,
            allprocs_page_cache: all_memory / 4,
            allprocs_memory_pressure: 72,
            actions_running_count: 5,
            actions_suspended_count: 2,
            action_digest: Some("abc:1".to_owned()),
            action_cgroup_memory_current: Some(30),
            action_cgroup_memory_peak: Some(40),
            ..Default::default()
        }
    }

    #[test]
    fn a_log_with_no_event_of_the_scheduler_does_not_say_that_nothing_was_held() {
        let mut guard = Guard::default();
        assert!(!guard.recorded());
        assert_eq!(guard.peak_memory, None);
        // one reading is enough to know that the scheduler was recording
        guard.event(
            RUN,
            0,
            said(RUN, ResourceControlEventKind::Scheduled as i32, 5, 0),
        );
        assert!(guard.recorded());
        assert_eq!(guard.peak_memory, Some(0));
        // and so is an event of another command
        let mut guard = Guard::default();
        guard.event(
            RUN,
            0,
            said("another", ResourceControlEventKind::Scheduled as i32, 5, 9),
        );
        assert!(guard.recorded());
        assert_eq!(guard.peak_memory, None);
    }

    #[test]
    fn a_decision_is_kept_with_its_own_time_and_what_the_scheduler_read() {
        let mut guard = Guard::default();
        for (kind, decision) in [
            (
                ResourceControlEventKind::WakeDelayedStart,
                Decision::DelayedStart,
            ),
            (ResourceControlEventKind::SuspendKill, Decision::Kill),
            (ResourceControlEventKind::WakeRetry, Decision::Retry),
            (ResourceControlEventKind::SuspendFreeze, Decision::Freeze),
            (ResourceControlEventKind::WakeUnfreeze, Decision::Unfreeze),
        ] {
            guard.event(RUN, 999, said(RUN, kind as i32, 7, 100));
            let kept = guard.decisions.last().expect("should keep a decision");
            let expected = Event {
                // the event's own time, not the time that the log took it in
                ts: 7 * S,
                own_time: true,
                decision,
                digest: "abc:1".to_owned(),
                memory: Some(30),
                memory_peak: Some(40),
                all_memory: 100,
                pressure: 72,
                running: 5,
                suspended: 2,
            };
            assert_eq!(kept, &expected);
        }
        assert_eq!(guard.decisions.len(), 5);
        assert_eq!(
            Decision::Kill.name().to_uppercase(),
            ResourceControlEventKind::SuspendKill.as_str_name()
        );

        // an event with no time of its own has the time that the log took it in
        let mut timeless = said(RUN, ResourceControlEventKind::SuspendKill as i32, 7, 100);
        timeless.time_event_generated = None;
        timeless.action_digest = None;
        guard.event(RUN, 999, timeless);
        let kept = guard.decisions.last().expect("should keep a decision");
        assert_eq!((kept.ts, kept.digest.as_str()), (999, ""));
        assert!(!kept.own_time);
    }

    #[test]
    fn readings_and_events_that_are_not_read_are_counted_and_the_peak_is_of_this_command() {
        let mut guard = Guard::default();
        let scheduled = ResourceControlEventKind::Scheduled as i32;
        let kill = ResourceControlEventKind::SuspendKill as i32;
        guard.event(RUN, 0, said(RUN, scheduled, 1, 10));
        guard.event(RUN, 0, said(RUN, kill, 2, 48));
        guard.event(RUN, 0, said(RUN, scheduled, 3, 40));
        // of another command: not read, and its memory is not this command's
        guard.event(RUN, 0, said("another", kill, 4, 99));
        // of kinds that are not known: counted, and read for the memory in use
        guard.event(RUN, 0, said(RUN, 77, 5, 20));
        guard.event(RUN, 0, said(RUN, 0, 6, 20));
        assert_eq!(
            (guard.readings, guard.other_command, guard.unknown),
            (2, 1, 2)
        );
        assert_eq!(guard.decisions.len(), 1);
        assert_eq!(guard.peak_memory, Some(48));
        // The peak is the highest of the five readings of this command, and the file cache
        // is what the event with that reading says: 12 of the 48.
        assert_eq!((guard.events, guard.peak_cache), (5, 12));
        assert!(!guard.switched_off);

        // a later reading that is no higher does not change what the cache of the peak was
        let mut equal = said(RUN, scheduled, 7, 48);
        equal.allprocs_page_cache = 40;
        guard.event(RUN, 0, equal);
        assert_eq!((guard.events, guard.peak_cache), (6, 12));
        // a higher one does
        let mut higher = said(RUN, scheduled, 8, 50);
        higher.allprocs_page_cache = 44;
        guard.event(RUN, 0, higher);
        assert_eq!((guard.peak_memory, guard.peak_cache), (Some(50), 44));
    }

    /// A daemon whose scheduler may not kill or freeze a command still records what it
    /// reads, and
    /// tags each event. The events of another command do not say it of this one.
    #[test]
    fn the_events_of_a_scheduler_that_is_switched_off_say_so() {
        let scheduled = ResourceControlEventKind::Scheduled as i32;
        let tagged = |run: &str, tag: &str| {
            let mut event = said(run, scheduled, 1, 10);
            event.tags = vec!["variant:a".to_owned(), tag.to_owned()];
            event
        };
        let mut guard = Guard::default();
        guard.event(RUN, 0, tagged(RUN, "suspension:enabled"));
        guard.event(RUN, 0, tagged("another", "suspension:disabled"));
        assert!(!guard.switched_off);
        guard.event(RUN, 0, tagged(RUN, "suspension:disabled"));
        assert!(guard.switched_off);
        assert!(guard.recorded());
    }

    #[test]
    fn a_delayed_start_is_a_hold_from_the_end_of_the_stage_before_it() {
        let stages = [
            ("Local.MaterializeInputs", S, 3 * S),
            ("Local.Execute", 11 * S, 20 * S),
        ];
        let held = row(&stages, &[(Decision::DelayedStart, 11 * S)]);
        assert_eq!(held.holds, [hold(Held::DelayedStart, 3 * S, 11 * S)]);
        assert_eq!((held.held_us, held.discarded_us), (8 * S, 0));
        assert_eq!((held.held_in_run_us, held.held_elsewhere_us), (0, 0));
        let decided = Decided {
            event: 0,
            in_a_hold: true,
            run: None,
        };
        assert_eq!(held.decisions, [decided]);
        assert_eq!(held.unpaired(), 0);
        assert!(held.was(Held::DelayedStart));
        assert!(!held.was(Held::Killed) && !held.was(Held::Frozen));

        // A stage that ends as the command is let go is the stage before it. One that is
        // still open then is not, and neither is one whose end is not known.
        let mut stages = vec![
            stage("Local.Queued", 0, 11 * S),
            stage("Local.MaterializeInputs", S, 12 * S),
            stage("Local.PrepareOutputDirs", 5 * S, 4 * S),
        ];
        stages.push(StageRec {
            dur: i64::MAX,
            ..stage("Local.Execute", 6 * S, 7 * S)
        });
        let decision = Event {
            ts: 11 * S,
            own_time: true,
            decision: Decision::DelayedStart,
            digest: String::new(),
            memory: None,
            memory_peak: None,
            all_memory: 0,
            pressure: 0,
            running: 0,
            suspended: 0,
        };
        let held = holds(&[decision], &[0], 0, 100 * S, &stages);
        assert_eq!(held.holds, [hold(Held::DelayedStart, 11 * S, 11 * S)]);
        assert_eq!(held.held_us, 0);

        // with no stage before it, the hold is from the row's start, and never from before
        let held = row(
            &[("Local.Execute", 11 * S, 20 * S)],
            &[(Decision::DelayedStart, 11 * S)],
        );
        assert_eq!(held.holds, [hold(Held::DelayedStart, 0, 11 * S)]);
        let held = row(
            &[("Local.Queued", -5 * S, -S)],
            &[(Decision::DelayedStart, 11 * S)],
        );
        assert_eq!(held.holds, [hold(Held::DelayedStart, 0, 11 * S)]);
    }

    #[test]
    fn a_kill_and_the_retry_after_it_are_a_hold_and_the_run_that_was_killed_is_discarded() {
        let stages = [
            ("Local.Execute", 42 * S, 50 * S),
            ("Local.Execute", 70 * S, 88 * S),
        ];
        // the decisions are taken in the order of their times, whatever their order in the log
        let decided = [(Decision::Retry, 70 * S), (Decision::Kill, 50 * S - S / 5)];
        let held = row(&stages, &decided);
        assert_eq!(held.holds, [hold(Held::Killed, 50 * S - S / 5, 70 * S)]);
        assert_eq!(held.discarded, [(42 * S, 50 * S)]);
        assert_eq!((held.held_us, held.discarded_us), (20 * S + S / 5, 8 * S));
        // The last fifth of a second of the run is in the hold too. No time is taken out of
        // the run that counted: the command was not frozen.
        assert_eq!((held.held_elsewhere_us, held.held_in_run_us), (S / 5, 0));
        let kill = Decided {
            event: 1,
            in_a_hold: true,
            run: Some((42 * S, 50 * S)),
        };
        let retry = Decided {
            event: 0,
            in_a_hold: true,
            run: None,
        };
        assert_eq!(held.decisions, [kill, retry]);
        assert!(held.was(Held::Killed));
        assert_eq!(held.frozen_us(), 0);

        // The run that a kill ended is the one that it falls in, or that ended within a
        // second before it, or else one that starts after it and before the retry. A run on
        // a worker of this machine counts; a remote one does not.
        for (name, kill_at, discarded) in [
            ("Local.Execute", 42 * S, Some((42 * S, 50 * S))),
            ("Local.Execute", 51 * S, Some((42 * S, 50 * S))),
            ("Local.Execute", 51 * S + 1, None),
            ("Local.Execute", 42 * S - 1, Some((42 * S, 50 * S))),
            ("Local.WorkerExecute", 49 * S, Some((42 * S, 50 * S))),
            ("Re.Execute", 49 * S, None),
            ("Local.MaterializeInputs", 49 * S, None),
        ] {
            let stages = [(name, 42 * S, 50 * S)];
            let decided = [(Decision::Kill, kill_at), (Decision::Retry, 70 * S)];
            let held = row(&stages, &decided);
            assert_eq!(held.holds, [hold(Held::Killed, kill_at, 70 * S)]);
            assert_eq!(
                held.discarded,
                Vec::from_iter(discarded),
                "{name}, {kill_at}"
            );
            assert_eq!(held.decisions[0].run, discarded);
            assert_eq!(held.discarded_us, discarded.map_or(0, |_| 8 * S));
        }
        // A start again that the log gives a moment late falls inside the run that it
        // starts. That moment is not taken out of the run: the command was not frozen.
        let stages = [
            ("Local.Execute", 42 * S, 50 * S),
            ("Local.Execute", 70 * S, 88 * S),
        ];
        let decided = [(Decision::Kill, 49 * S), (Decision::Retry, 70 * S + 70_000)];
        let held = row(&stages, &decided);
        assert_eq!(held.discarded, [(42 * S, 50 * S)]);
        assert_eq!((held.held_elsewhere_us, held.held_in_run_us), (S, 0));
        // of two runs that a kill could be of, it is of the later one
        let stages = [
            ("Local.Execute", 42 * S, 50 * S),
            ("Local.Execute", 50 * S, 50 * S + S / 2),
        ];
        let decided = [(Decision::Kill, 50 * S + S / 2), (Decision::Retry, 70 * S)];
        assert_eq!(row(&stages, &decided).discarded, [(50 * S, 50 * S + S / 2)]);
    }

    /// A command that is killed while its outputs are prepared has not run yet. It may
    /// still start to run, for a moment: that run did not count either. The run that
    /// starts with the retry is the one that counted, and none of its time is taken out.
    #[test]
    fn a_command_that_is_killed_before_it_runs_has_the_run_it_still_started_discarded() {
        let (kill, retry) = (10 * S + 25_000, 73 * S + 200_000);
        let stages = [
            ("Local.PrepareOutputDirs", 9 * S, 10 * S + 500_000),
            ("Local.Execute", 10 * S + 725_000, 10 * S + 766_356),
            ("Local.Execute", retry, 97 * S),
        ];
        let decided = [(Decision::Kill, kill), (Decision::Retry, retry)];
        let held = row(&stages, &decided);
        assert_eq!(held.holds, [hold(Held::Killed, kill, retry)]);
        assert_eq!(held.held_us, retry - kill);
        let moment = (10 * S + 725_000, 10 * S + 766_356);
        assert_eq!(held.discarded, [moment]);
        assert_eq!(held.decisions[0].run, Some(moment));
        assert_eq!(held.discarded_us, 41_356);
        assert_eq!((held.held_elsewhere_us, held.held_in_run_us), (41_356, 0));

        // each run that starts between the two is discarded, and no run outside them is
        let stages = [
            ("Local.Execute", 5 * S, 6 * S),
            ("Local.Execute", 20 * S, 21 * S),
            ("Local.Execute", 30 * S, 32 * S),
            ("Local.Execute", 40 * S, 50 * S),
        ];
        let decided = [(Decision::Kill, 10 * S), (Decision::Retry, 40 * S)];
        let held = row(&stages, &decided);
        assert_eq!(held.discarded, [(20 * S, 21 * S), (30 * S, 32 * S)]);
        assert_eq!(held.decisions[0].run, Some((20 * S, 21 * S)));
        // a freeze has no run to discard
        let decided = [(Decision::Freeze, 10 * S), (Decision::Unfreeze, 40 * S)];
        assert_eq!(row(&stages, &decided).discarded, []);
        // a kill and a start again at one instant, a moment before a run: none lies between
        let decided = [(Decision::Kill, 18 * S - 1), (Decision::Retry, 18 * S - 1)];
        let held = row(&[("Local.Execute", 18 * S, 30 * S)], &decided);
        assert_eq!((held.holds.len(), held.discarded.len()), (1, 0));
    }

    /// The log takes an event in a moment after the scheduler decided. A start again that
    /// has no time of its own has that later time, by which the run that counted may have
    /// started: it ends the hold, and no run is taken for one that did not count.
    #[test]
    fn a_start_again_with_no_time_of_its_own_discards_no_run() {
        let stages = [("Local.Execute", 40 * S, 50 * S)];
        let late = 40 * S + 200_000;
        let decided = [(Decision::Kill, 10 * S), (Decision::Retry, late)];
        // were the time the event's own, the run would have started while the command
        // was killed
        assert_eq!(row(&stages, &decided).discarded, [(40 * S, 50 * S)]);

        let mut logged = events(&decided);
        logged[1].own_time = false;
        let row = held(&stages, &logged);
        assert_eq!(row.holds, [hold(Held::Killed, 10 * S, late)]);
        assert_eq!(in_holds(&row), [true, true]);
        assert_eq!(row.discarded, []);
        assert_eq!(row.decisions[0].run, None);
        assert_eq!((row.held_us, row.discarded_us), (late - 10 * S, 0));
    }

    /// buck2 can race an action's attempt on another machine against its attempt on this
    /// one, and the scheduler acts on the local attempt alone. What the remote attempt
    /// covers of a hold is the remote stage's time, not the hold's.
    #[test]
    fn what_a_remote_stage_covers_of_a_hold_is_not_counted_as_held() {
        let local = [
            ("Local.MaterializeInputs", 0, 2 * S),
            ("Local.Execute", 11 * S, 20 * S),
        ];
        let decided = [(Decision::DelayedStart, 11 * S)];
        let held = row(&local, &decided);
        assert_eq!((held.held_us, held.held_elsewhere_us), (9 * S, 0));
        for remote in [
            "Re.Queue",
            "Re.Execute",
            "Re.WorkerDownload",
            "Re.WorkerUpload",
        ] {
            let mut stages = local.to_vec();
            stages.push((remote, 3 * S, 19 * S));
            let held = row(&stages, &decided);
            assert_eq!(held.holds, [hold(Held::DelayedStart, 2 * S, 11 * S)]);
            assert_eq!(
                (held.held_us, held.held_elsewhere_us),
                (9 * S, 8 * S),
                "{remote}"
            );
        }
        // a stage of the client's own work for a remote attempt is no remote stage
        let mut stages = local.to_vec();
        stages.push(("Re.Download", 3 * S, 19 * S));
        assert_eq!(row(&stages, &decided).held_elsewhere_us, 0);
        // a stretch that a discarded run and a remote stage both cover is taken out once
        let stages = [
            ("Local.Execute", 42 * S, 50 * S),
            ("Re.Execute", 45 * S, 60 * S),
            ("Local.Execute", 70 * S, 88 * S),
        ];
        let decided = [(Decision::Kill, 44 * S), (Decision::Retry, 70 * S)];
        let held = row(&stages, &decided);
        assert_eq!((held.held_us, held.held_elsewhere_us), (26 * S, 16 * S));
    }

    /// A row with very many decisions is worked out in one pass over them. Only a broken
    /// log has such a row, and it must not hold the conversion up.
    #[test]
    fn a_row_with_very_many_decisions_is_worked_out_in_one_pass() {
        const PAIRS: i64 = 100_000;
        let mut decided = Vec::new();
        let mut stages = Vec::new();
        for pair in 0..PAIRS {
            // a run of 8 ms, a kill at its end and a start again 1 ms later
            let from = pair * 10_000;
            stages.push(("Local.Execute", from, from + 8_000));
            decided.push((Decision::Kill, from + 8_000));
            decided.push((Decision::Retry, from + 9_000));
        }
        let decisions = events(&decided);
        let stages: Vec<StageRec> = stages
            .iter()
            .map(|&(name, from, to)| stage(name, from, to))
            .collect();
        let events: Vec<u32> = (0..decisions.len() as u32).collect();
        let since = std::time::Instant::now();
        let held = holds(&decisions, &events, 0, PAIRS * 10_000, &stages);
        let took = since.elapsed();
        assert_eq!(held.holds.len() as i64, PAIRS);
        assert_eq!(held.discarded.len() as i64, PAIRS);
        assert_eq!(
            (held.held_us, held.discarded_us, held.held_elsewhere_us),
            (PAIRS * 1_000, PAIRS * 8_000, 0)
        );
        // One pass takes a fraction of a second. Going over every stage for every decision
        // would take minutes.
        assert!(took.as_secs() < 20, "{took:?}");
    }

    #[test]
    fn a_freeze_and_the_unfreeze_after_it_are_a_hold_inside_the_run() {
        let stages = [("Local.Execute", 4 * S, 30 * S)];
        let decided = [(Decision::Freeze, 10 * S), (Decision::Unfreeze, 22 * S)];
        let held = row(&stages, &decided);
        assert_eq!(held.holds, [hold(Held::Frozen, 10 * S, 22 * S)]);
        assert_eq!(held.discarded, []);
        assert_eq!((held.held_us, held.frozen_us()), (12 * S, 12 * S));
        assert_eq!((held.held_in_run_us, held.held_elsewhere_us), (12 * S, 0));
        assert_eq!(in_holds(&held), [true, true]);
        assert!(held.was(Held::Frozen));

        // a command that is frozen and then killed is held twice, and its run is discarded
        let stages = [
            ("Local.Execute", 4 * S, 30 * S),
            ("Local.Execute", 40 * S, 50 * S),
        ];
        let decided = [
            (Decision::Freeze, 10 * S),
            (Decision::Unfreeze, 22 * S),
            (Decision::Kill, 30 * S),
            (Decision::Retry, 40 * S),
        ];
        let held = row(&stages, &decided);
        let expected = [
            hold(Held::Frozen, 10 * S, 22 * S),
            hold(Held::Killed, 30 * S, 40 * S),
        ];
        assert_eq!(held.holds, expected);
        assert_eq!((held.held_us, held.frozen_us()), (22 * S, 12 * S));
        // the time that it was frozen is in the run that was discarded
        assert_eq!((held.held_elsewhere_us, held.held_in_run_us), (12 * S, 0));
    }

    #[test]
    fn a_decision_with_no_counterpart_makes_no_hold() {
        let stages = [("Local.Execute", 42 * S, 50 * S)];
        // A kill or a freeze with no start again: the hold is not taken to last to the end
        // of the row.
        for first in [Decision::Kill, Decision::Freeze] {
            let held = row(&stages, &[(first, 50 * S)]);
            assert_eq!((held.holds.len(), held.held_us), (0, 0), "{first:?}");
            assert_eq!((held.discarded.len(), held.discarded_us), (0, 0));
            assert_eq!(in_holds(&held), [false]);
            assert_eq!(held.unpaired(), 1);
            // the run that a kill ended is still said
            let run = (first == Decision::Kill).then_some((42 * S, 50 * S));
            assert_eq!(held.decisions[0].run, run);
        }
        // a start again with no kill and no freeze before it
        for start in [Decision::Retry, Decision::Unfreeze] {
            let held = row(&stages, &[(start, 60 * S)]);
            assert_eq!((held.holds.len(), held.unpaired()), (0, 1), "{start:?}");
        }
        // a start again of the other kind is no counterpart
        for (first, start) in [
            (Decision::Kill, Decision::Unfreeze),
            (Decision::Freeze, Decision::Retry),
        ] {
            let held = row(&stages, &[(first, 50 * S), (start, 60 * S)]);
            assert_eq!((held.holds.len(), held.unpaired()), (0, 2), "{first:?}");
            assert_eq!(held.discarded, []);
        }
        // a start while the command is killed is out of order, and the kill still has its
        // counterpart after it
        let decided = [
            (Decision::Kill, 50 * S),
            (Decision::DelayedStart, 55 * S),
            (Decision::Unfreeze, 56 * S),
            (Decision::Retry, 60 * S),
        ];
        let held = row(&stages, &decided);
        assert_eq!(held.holds, [hold(Held::Killed, 50 * S, 60 * S)]);
        assert_eq!(in_holds(&held), [true, false, false, true]);
        // of two kills, the later one has the start again
        let decided = [
            (Decision::Kill, 45 * S),
            (Decision::Freeze, 46 * S),
            (Decision::Kill, 50 * S),
            (Decision::Retry, 60 * S),
        ];
        let held = row(&stages, &decided);
        assert_eq!(held.holds, [hold(Held::Killed, 50 * S, 60 * S)]);
        assert_eq!(in_holds(&held), [false, false, true, true]);
        assert_eq!(held.unpaired(), 2);
        assert_eq!(held.discarded, [(42 * S, 50 * S)]);
    }

    #[test]
    fn the_time_held_is_inside_the_row_and_counts_no_stretch_twice() {
        // two holds that share six seconds
        let stages = [("Local.MaterializeInputs", 0, 2 * S)];
        let decided = [
            (Decision::DelayedStart, 8 * S),
            (Decision::DelayedStart, 12 * S),
        ];
        let held = row(&stages, &decided);
        let expected = [
            hold(Held::DelayedStart, 2 * S, 8 * S),
            hold(Held::DelayedStart, 2 * S, 12 * S),
        ];
        assert_eq!(held.holds, expected);
        assert_eq!(held.held_us, 10 * S);
        // a hold that goes on past the end of the row, which is at 100 s
        let stages = [("Local.Execute", 80 * S, 130 * S)];
        let decided = [(Decision::Kill, 90 * S), (Decision::Retry, 120 * S)];
        let held = row(&stages, &decided);
        assert_eq!(held.holds, [hold(Held::Killed, 90 * S, 120 * S)]);
        assert_eq!((held.held_us, held.discarded_us), (10 * S, 20 * S));
        assert_eq!(held.held_elsewhere_us, 10 * S);
    }
}
