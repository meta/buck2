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
//! for memory. When most of the memory is the daemon's, a new daemon recomputes what it needs,
//! and the host gets the memory back at a time of buck's choosing rather than through an OOM
//! kill.

use std::future;
use std::time::Duration;
use std::time::Instant;

use buck2_resource_control::memory_tracker::MemoryTrackerHandle;
use buck2_settings::ResourceControl;

const POLL_INTERVAL: Duration = Duration::from_millis(500);

/// When the daemon is replaced while one command runs. All three limits have to be reached.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Limits {
    /// The least memory pressure, in percent.
    pressure_percent: u64,
    /// How long the command has to have run. The pressure is an average over the last 60
    /// seconds: earlier in a command, it is mostly the pressure from before the command.
    min_command_age: Duration,
    /// The share of buck's memory, in percent, that the actions have to stay under.
    max_actions_memory_percent: u64,
}

impl Limits {
    /// `daemon_age` is how long the daemon had run when the command started. Returns `None`
    /// when nothing replaces the daemon during this command.
    fn new(resource_control: &ResourceControl, daemon_age: Duration) -> Option<Self> {
        let min_daemon_age =
            Duration::from_secs(resource_control.memory_pressure_restart_min_daemon_age_secs());
        (resource_control.restart_on_memory_pressure() && daemon_age >= min_daemon_age).then(|| {
            Self {
                pressure_percent: resource_control.memory_pressure_restart_percent(),
                min_command_age: Duration::from_secs(
                    resource_control.memory_pressure_restart_min_command_secs(),
                ),
                max_actions_memory_percent: resource_control.restart_max_actions_memory_percent(),
            }
        })
    }

    /// Whether `pressure`, the memory pressure in percent, is high enough. Checked on its own
    /// before the actions' memory is read.
    fn pressure_reached(&self, pressure: f64) -> bool {
        pressure >= self.pressure_percent as f64
    }

    /// Why the daemon is replaced, if these readings allow it. `pressure` is the memory
    /// pressure and `actions_memory` the share of buck's memory that the actions hold, both
    /// in percent.
    fn restart_reason(&self, pressure: f64, actions_memory: f64) -> Option<String> {
        let max_actions_memory = self.max_actions_memory_percent;
        if !self.pressure_reached(pressure) || actions_memory >= max_actions_memory as f64 {
            return None;
        }
        // Rounded down, so that a share under its limit never reads as the limit.
        let actions_memory = actions_memory.floor();
        Some(format!(
            "memory pressure was {pressure:.0}% over the last 60 seconds while the actions held {actions_memory:.0}% of buck2's memory (limits: {}%, under {max_actions_memory}%)",
            self.pressure_percent,
        ))
    }
}

/// Watches the daemon's memory pressure from when this is first polled, which is when the
/// command starts. Resolves with the reason once the daemon should be replaced, and never if
/// nothing replaces it during this command. `daemon_age` is how long the daemon had run when
/// the command started.
///
/// The memory pressure of the last 60 seconds and the actions' share of memory are read from
/// `memory_tracker`. What cannot be read counts against a restart: the pressure as zero, and
/// the actions' share as all of the memory.
pub(crate) async fn wait_for_restart_reason(
    resource_control: &ResourceControl,
    daemon_age: Duration,
    memory_tracker: Option<&MemoryTrackerHandle>,
) -> String {
    let Some(limits) = Limits::new(resource_control, daemon_age) else {
        return future::pending().await;
    };
    let started = Instant::now();
    let mut interval = tokio::time::interval(POLL_INTERVAL);
    loop {
        interval.tick().await;
        if Instant::now() - started < limits.min_command_age {
            continue;
        }
        let pressure = match memory_tracker {
            Some(memory_tracker) => memory_tracker.memory_pressure_60s_avg().await,
            None => None,
        }
        .unwrap_or(0.0);
        if !limits.pressure_reached(pressure) {
            continue;
        }
        let actions_memory = match memory_tracker {
            Some(memory_tracker) => memory_tracker.actions_memory_percent().await,
            None => None,
        }
        .unwrap_or(100.0);
        if let Some(reason) = limits.restart_reason(pressure, actions_memory) {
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

    const LIMITS: Limits = Limits {
        pressure_percent: 50,
        min_command_age: Duration::from_secs(60),
        max_actions_memory_percent: 20,
    };

    #[test]
    fn test_restarts_once_pressure_reaches_its_limit() {
        assert_eq!(LIMITS.restart_reason(49.9, 5.0), None);
        assert_eq!(
            LIMITS.restart_reason(50.0, 5.0).as_deref(),
            Some(
                "memory pressure was 50% over the last 60 seconds while the actions held 5% of buck2's memory (limits: 50%, under 20%)"
            )
        );
    }

    #[test]
    fn test_does_not_restart_while_actions_hold_the_memory() {
        assert!(
            LIMITS
                .restart_reason(90.0, 19.9)
                .is_some_and(|reason| reason.contains("the actions held 19% of"))
        );
        assert_eq!(LIMITS.restart_reason(90.0, 20.0), None);
    }

    #[test]
    fn test_limits_from_settings() -> buck2_error::Result<()> {
        let defaults = BuckSettings::empty().daemon;
        let limits = |daemon_age_secs| {
            Limits::new(
                &defaults.resource_control,
                Duration::from_secs(daemon_age_secs),
            )
        };
        assert_eq!(
            limits(599),
            None,
            "The command started on a daemon that was too young"
        );
        assert_eq!(limits(600), Some(LIMITS));

        let off = resolve_setting_flags(vec![table(
            "[resource_control]\nrestart_on_memory_pressure = false",
        )])?
        .daemon;
        assert_eq!(
            Limits::new(&off.resource_control, Duration::from_secs(600)),
            None
        );
        Ok(())
    }
}
