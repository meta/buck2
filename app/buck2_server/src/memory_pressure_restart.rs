/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! Replaces the daemon when it is under sustained memory pressure that its own memory causes.
//!
//! Under sustained pressure a command makes little progress: the daemon's tasks stall waiting
//! for memory, and rebuilding the values that were paged out gets little of the graph back for
//! the time it takes. When most of the memory is the daemon's, a new daemon recomputes what it
//! needs, and the host gets the memory back at a time of buck's choosing rather than through an
//! OOM kill.
//!
//! There are two conditions, either of which replaces the daemon: memory pressure at a high
//! limit whatever the command does, and memory pressure at a lower limit while the command
//! pages values in slowly.

use std::future;
use std::time::Duration;
use std::time::Instant;

use buck2_resource_control::memory_tracker::MemoryTrackerHandle;
use buck2_settings::Hydration;
use buck2_settings::ResourceControl;
use dice::Dice;

const POLL_INTERVAL: Duration = Duration::from_millis(500);

/// What was paged in: a sum over the values, whichever command asked for them.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct PagedIn {
    values: u64,
    /// The time spent deserializing the values. Values paged in in parallel each count in
    /// full, so this can exceed the time that passed.
    deser: Duration,
    /// The memory the values added once they were rebuilt. Signed, as DICE's count is:
    /// rebuilding a value can free more than it allocates.
    restored_bytes: i64,
}

impl PagedIn {
    /// Everything `dice` has paged in.
    fn total(dice: &Dice) -> Self {
        let mut total = Self::default();
        for stats in dice.page_in_metrics().values() {
            total.values += stats.count;
            total.deser += Duration::from_micros(stats.deser_us);
            total.restored_bytes += stats.restored_bytes;
        }
        total
    }

    fn since(self, start: Self) -> Self {
        Self {
            values: self.values.saturating_sub(start.values),
            deser: self.deser.saturating_sub(start.deser),
            restored_bytes: self.restored_bytes.saturating_sub(start.restored_bytes),
        }
    }

    fn restored_mb(self) -> f64 {
        self.restored_bytes as f64 / (1u64 << 20) as f64
    }
}

/// When paging values in is slow enough to replace the daemon at a lower memory pressure. All
/// three limits have to be reached.
#[derive(Clone, Copy, Debug, PartialEq)]
struct PageInLimits {
    /// The least time spent deserializing.
    deser: Duration,
    /// The memory rebuilt per second of deserializing, in MiB, that page-in has to stay under.
    mb_per_sec: u64,
    /// The least memory pressure, in percent.
    pressure_percent: u64,
}

impl PageInLimits {
    fn new(hydration: &Hydration) -> Option<Self> {
        hydration.restart_on_page_in().then(|| Self {
            deser: Duration::from_secs(hydration.page_in_restart_deser_secs()),
            mb_per_sec: hydration.page_in_restart_mb_per_sec(),
            pressure_percent: hydration.page_in_restart_pressure_percent(),
        })
    }

    /// Whether deserializing `paged_in` took long enough and rebuilt memory slowly enough.
    fn is_slow(&self, paged_in: PagedIn) -> bool {
        // Limits of zero still need something paged in. A count of rebuilt memory that is
        // not positive says nothing about the rate: DICE does not always measure it, and
        // rebuilding a value can free more than it allocates.
        paged_in.values > 0
            && paged_in.restored_bytes > 0
            && paged_in.deser >= self.deser
            && paged_in.restored_mb() < self.mb_per_sec as f64 * paged_in.deser.as_secs_f64()
    }
}

/// When memory pressure replaces the daemon whatever the command does.
#[derive(Clone, Copy, Debug, PartialEq)]
struct PressureLimits {
    /// The least memory pressure, in percent.
    percent: u64,
    /// How long the command has to have run. The pressure is an average over the last 60
    /// seconds: earlier in a command, it is mostly the pressure from before the command.
    min_command_age: Duration,
}

/// When the daemon is replaced while one command runs.
#[derive(Clone, Copy)]
struct Limits {
    /// `None` when memory pressure alone does not replace the daemon during this command.
    pressure: Option<PressureLimits>,
    /// `None` when slow page-in does not replace the daemon.
    page_in: Option<PageInLimits>,
    /// The share of buck's memory, in percent, that the actions have to stay under.
    max_actions_memory_percent: u64,
}

impl Limits {
    /// `daemon_age` is how long the daemon had run when the command started. Returns `None`
    /// when nothing replaces the daemon during this command.
    fn new(
        resource_control: &ResourceControl,
        hydration: &Hydration,
        daemon_age: Duration,
    ) -> Option<Self> {
        let min_daemon_age =
            Duration::from_secs(resource_control.memory_pressure_restart_min_daemon_age_secs());
        let limits = Self {
            pressure: (resource_control.restart_on_memory_pressure()
                && daemon_age >= min_daemon_age)
                .then(|| PressureLimits {
                    percent: resource_control.memory_pressure_restart_percent(),
                    min_command_age: Duration::from_secs(
                        resource_control.memory_pressure_restart_min_command_secs(),
                    ),
                }),
            page_in: PageInLimits::new(hydration),
            max_actions_memory_percent: resource_control.restart_max_actions_memory_percent(),
        };
        (limits.pressure.is_some() || limits.page_in.is_some()).then_some(limits)
    }

    /// The condition that replaces the daemon at the least memory pressure, given what was
    /// paged in and how long the command has run. `None` when no memory pressure replaces it.
    fn condition(&self, paged_in: PagedIn, command_age: Duration) -> Option<Condition> {
        let pressure = self
            .pressure
            .filter(|pressure| command_age >= pressure.min_command_age)
            .map(|pressure| Condition {
                pressure_percent: pressure.percent,
                slow_page_in: None,
            });
        let page_in = self
            .page_in
            .filter(|page_in| page_in.is_slow(paged_in))
            .map(|page_in| Condition {
                pressure_percent: page_in.pressure_percent,
                slow_page_in: Some((page_in, paged_in)),
            });
        pressure
            .into_iter()
            .chain(page_in)
            .min_by_key(|condition| condition.pressure_percent)
    }

    /// Why the daemon is replaced under `condition`, if these readings allow it. `pressure`
    /// is the memory pressure and `actions_memory` the share of buck's memory that the
    /// actions hold, both in percent.
    fn restart_reason(
        &self,
        condition: Condition,
        pressure: f64,
        actions_memory: f64,
    ) -> Option<String> {
        let max_actions_memory = self.max_actions_memory_percent;
        if !condition.reached(pressure) || actions_memory >= max_actions_memory as f64 {
            return None;
        }
        // Rounded down, so that a share under its limit never reads as the limit.
        let actions_memory = actions_memory.floor();
        Some(match condition.slow_page_in {
            None => format!(
                "memory pressure was {pressure:.0}% over the last 60 seconds while the actions held {actions_memory:.0}% of buck2's memory (limits: {}%, under {max_actions_memory}%)",
                condition.pressure_percent,
            ),
            Some((limits, paged_in)) => format!(
                "deserializing the values paged in took {:.1}s for {:.1} MiB while memory pressure was {pressure:.0}% and the actions held {actions_memory:.0}% of buck2's memory (limits: {}s, under {} MiB/s, {}%, under {max_actions_memory}%)",
                paged_in.deser.as_secs_f64(),
                paged_in.restored_mb(),
                limits.deser.as_secs(),
                limits.mb_per_sec,
                limits.pressure_percent,
            ),
        })
    }
}

/// What replaces the daemon once memory pressure reaches `pressure_percent`.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Condition {
    pressure_percent: u64,
    /// What the command paged in slowly, where that is what lowered the pressure needed.
    slow_page_in: Option<(PageInLimits, PagedIn)>,
}

impl Condition {
    /// Whether `pressure`, the memory pressure in percent, is high enough. Checked on its own
    /// before the actions' memory is read.
    fn reached(self, pressure: f64) -> bool {
        pressure >= self.pressure_percent as f64
    }
}

/// Watches the daemon's memory pressure and what `dice` pages in, from when this is first
/// polled, which is when the command starts. Resolves with the reason once the daemon should
/// be replaced, and never if nothing replaces it during this command. `daemon_age` is how
/// long the daemon had run when the command started.
///
/// The memory pressure of the last 60 seconds and the actions' share of memory are read from
/// `memory_tracker`. What cannot be read counts against a restart: the pressure as zero, and
/// the actions' share as all of the memory.
pub(crate) async fn wait_for_restart_reason(
    resource_control: &ResourceControl,
    hydration: &Hydration,
    daemon_age: Duration,
    dice: &Dice,
    memory_tracker: Option<&MemoryTrackerHandle>,
) -> String {
    let Some(limits) = Limits::new(resource_control, hydration, daemon_age) else {
        return future::pending().await;
    };
    let start = PagedIn::total(dice);
    let started = Instant::now();
    let mut interval = tokio::time::interval(POLL_INTERVAL);
    loop {
        interval.tick().await;
        let paged_in = PagedIn::total(dice).since(start);
        let command_age = Instant::now() - started;
        let Some(condition) = limits.condition(paged_in, command_age) else {
            continue;
        };
        let pressure = match memory_tracker {
            Some(memory_tracker) => memory_tracker.memory_pressure_60s_avg().await,
            None => None,
        }
        .unwrap_or(0.0);
        if !condition.reached(pressure) {
            continue;
        }
        let actions_memory = match memory_tracker {
            Some(memory_tracker) => memory_tracker.actions_memory_percent().await,
            None => None,
        }
        .unwrap_or(100.0);
        if let Some(reason) = limits.restart_reason(condition, pressure, actions_memory) {
            return reason;
        }
    }
}

#[cfg(test)]
mod tests {
    use buck2_settings::BuckSettings;
    use buck2_settings::parser::resolve_setting_flags;
    use buck2_settings::parser::table;

    use super::*;

    const MIB: i64 = 1 << 20;
    const PAGE_IN: PageInLimits = PageInLimits {
        deser: Duration::from_secs(30),
        mb_per_sec: 2,
        pressure_percent: 20,
    };
    const LIMITS: Limits = Limits {
        pressure: Some(PressureLimits {
            percent: 50,
            min_command_age: Duration::from_secs(60),
        }),
        page_in: Some(PAGE_IN),
        max_actions_memory_percent: 20,
    };
    const NOTHING: PagedIn = PagedIn {
        values: 0,
        deser: Duration::ZERO,
        restored_bytes: 0,
    };
    /// A command that has run long enough for memory pressure alone to replace the daemon.
    const LONG: Duration = Duration::from_secs(60);
    const SHORT: Duration = Duration::from_secs(59);

    fn paged_in(values: u64, deser_secs: u64, restored_bytes: i64) -> PagedIn {
        PagedIn {
            values,
            deser: Duration::from_secs(deser_secs),
            restored_bytes,
        }
    }

    #[test]
    fn test_slow_once_deserializing_is_long_and_rebuilds_little() {
        assert!(!PAGE_IN.is_slow(paged_in(9, 29, MIB)), "Too short");
        assert!(PAGE_IN.is_slow(paged_in(9, 30, 60 * MIB - 1)));
        assert!(
            !PAGE_IN.is_slow(paged_in(9, 30, 60 * MIB)),
            "2 MiB/s is not under the limit"
        );
        assert!(PAGE_IN.is_slow(paged_in(9, 100, 199 * MIB)));
    }

    #[test]
    fn test_not_slow_without_a_positive_count_of_rebuilt_memory() {
        assert!(!PAGE_IN.is_slow(paged_in(9, 100, 0)));
        assert!(!PAGE_IN.is_slow(paged_in(9, 100, -MIB)));
    }

    #[test]
    fn test_no_condition_until_one_applies() {
        assert_eq!(LIMITS.condition(NOTHING, SHORT), None);
        assert_eq!(
            LIMITS.condition(paged_in(9, 40, 80 * MIB), SHORT),
            None,
            "Page-in that is not slow"
        );
    }

    #[test]
    fn test_pressure_alone_needs_the_command_to_have_run() {
        let condition = LIMITS
            .condition(NOTHING, LONG)
            .expect("The command has run long enough");
        assert_eq!(condition.slow_page_in, None);
        assert_eq!(LIMITS.restart_reason(condition, 49.9, 5.0), None);
        assert_eq!(
            LIMITS.restart_reason(condition, 50.0, 5.0).as_deref(),
            Some(
                "memory pressure was 50% over the last 60 seconds while the actions held 5% of buck2's memory (limits: 50%, under 20%)"
            )
        );
    }

    #[test]
    fn test_slow_page_in_needs_less_pressure_from_the_start() {
        let slow = paged_in(9, 40, 20 * MIB);
        // Slow page-in is the command's own doing, however short the command.
        let condition = LIMITS
            .condition(slow, SHORT)
            .expect("Page-in was slow enough");
        assert_eq!(condition.slow_page_in, Some((PAGE_IN, slow)));
        assert_eq!(LIMITS.restart_reason(condition, 19.9, 5.0), None);
        assert_eq!(
            LIMITS.restart_reason(condition, 20.0, 5.0).as_deref(),
            Some(
                "deserializing the values paged in took 40.0s for 20.0 MiB while memory pressure was 20% and the actions held 5% of buck2's memory (limits: 30s, under 2 MiB/s, 20%, under 20%)"
            )
        );
        assert_eq!(
            LIMITS.condition(slow, LONG),
            Some(condition),
            "Of the two, the one that needs less pressure"
        );
    }

    #[test]
    fn test_slow_page_in_is_the_only_condition_when_pressure_alone_is_off() {
        let page_in_only = Limits {
            pressure: None,
            ..LIMITS
        };
        assert_eq!(page_in_only.condition(NOTHING, LONG), None);
        assert!(
            page_in_only
                .condition(paged_in(9, 40, 20 * MIB), LONG)
                .is_some()
        );
    }

    #[test]
    fn test_does_not_restart_while_actions_hold_the_memory() {
        let condition = LIMITS
            .condition(NOTHING, LONG)
            .expect("The command has run long enough");
        assert!(
            LIMITS
                .restart_reason(condition, 90.0, 19.9)
                .is_some_and(|reason| reason.contains("the actions held 19% of"))
        );
        assert_eq!(LIMITS.restart_reason(condition, 90.0, 20.0), None);
    }

    #[test]
    fn test_page_in_limits_of_zero_need_something_paged_in() {
        let limits = Limits {
            pressure: None,
            page_in: Some(PageInLimits {
                deser: Duration::ZERO,
                mb_per_sec: u64::MAX,
                pressure_percent: 0,
            }),
            max_actions_memory_percent: 100,
        };
        assert_eq!(limits.condition(NOTHING, LONG), None);
        let one_value = PagedIn {
            values: 1,
            deser: Duration::from_micros(1),
            restored_bytes: 1,
        };
        let condition = limits
            .condition(one_value, SHORT)
            .expect("Any page-in is slow under these limits");
        assert!(limits.restart_reason(condition, 0.0, 0.0).is_some());
    }

    #[test]
    fn test_paged_in_since_the_command_started() {
        assert_eq!(
            paged_in(5, 40, 3 * MIB).since(paged_in(2, 10, MIB)),
            paged_in(3, 30, 2 * MIB)
        );
        // What was paged in before the command can have freed more than it allocated.
        assert_eq!(
            paged_in(5, 40, MIB - 500).since(paged_in(2, 10, -500)),
            paged_in(3, 30, MIB)
        );
    }

    #[test]
    fn test_limits_from_settings() -> buck2_error::Result<()> {
        let defaults = BuckSettings::empty().daemon;
        let limits = |daemon_age_secs| {
            Limits::new(
                &defaults.resource_control,
                &defaults.hydration,
                Duration::from_secs(daemon_age_secs),
            )
            .expect("Slow page-in replaces a daemon of any age")
        };
        assert_eq!(
            limits(599).pressure,
            None,
            "The command started on a daemon that was too young"
        );
        let limits = limits(600);
        assert_eq!(
            limits.pressure,
            Some(PressureLimits {
                percent: 50,
                min_command_age: Duration::from_secs(60),
            })
        );
        assert_eq!(limits.page_in, Some(PAGE_IN));
        assert_eq!(limits.max_actions_memory_percent, 20);

        let off = resolve_setting_flags(vec![table(
            "[resource_control]\nrestart_on_memory_pressure = false\n[hydration]\nrestart_on_page_in = false",
        )])?
        .daemon;
        assert!(
            Limits::new(
                &off.resource_control,
                &off.hydration,
                Duration::from_secs(600)
            )
            .is_none()
        );
        Ok(())
    }
}
