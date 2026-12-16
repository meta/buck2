/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::sync::Arc;

use dupe::Dupe;
use parking_lot::Mutex;
use tokio::sync::Notify;

/// Keeps background cleaning and the commands it would get in the way of apart: cleaning starts
/// only while nobody holds a prevention, and a prevention taken while cleaning runs waits for it
/// to stop.
#[derive(Default)]
pub(crate) struct BackgroundCleanupGate {
    state: Mutex<BackgroundCleanupGateState>,
    cleanup_finished: Notify,
}

#[derive(Default)]
struct BackgroundCleanupGateState {
    prevention_guards: usize,
    cleanup_running: bool,
}

pub(crate) struct BackgroundCleanupPreventionGuard {
    gate: Arc<BackgroundCleanupGate>,
}

impl BackgroundCleanupPreventionGuard {
    pub(crate) async fn wait_for_cleanup(&self) {
        loop {
            let notified = self.gate.cleanup_finished.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !self.gate.state.lock().cleanup_running {
                return;
            }
            notified.await;
        }
    }
}

impl Drop for BackgroundCleanupPreventionGuard {
    fn drop(&mut self) {
        self.gate.state.lock().prevention_guards -= 1;
    }
}

pub(crate) struct BackgroundCleanupRunGuard {
    gate: Arc<BackgroundCleanupGate>,
}

impl Drop for BackgroundCleanupRunGuard {
    fn drop(&mut self) {
        self.gate.state.lock().cleanup_running = false;
        self.gate.cleanup_finished.notify_waiters();
    }
}

impl BackgroundCleanupGate {
    pub(crate) fn register_prevention(self: &Arc<Self>) -> BackgroundCleanupPreventionGuard {
        self.state.lock().prevention_guards += 1;
        BackgroundCleanupPreventionGuard { gate: self.dupe() }
    }

    pub(crate) fn try_start_cleanup(self: &Arc<Self>) -> Option<BackgroundCleanupRunGuard> {
        let mut state = self.state.lock();
        if state.prevention_guards != 0 || state.cleanup_running {
            return None;
        }
        state.cleanup_running = true;
        Some(BackgroundCleanupRunGuard { gate: self.dupe() })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use dupe::Dupe;

    use crate::materializers::v2::cleanup_gate::BackgroundCleanupGate;

    #[tokio::test]
    async fn test_background_cleanup_gate() {
        let gate = Arc::new(BackgroundCleanupGate::default());
        let command_guard = gate.register_prevention();
        assert!(gate.try_start_cleanup().is_none());
        drop(command_guard);

        let clean_guard = gate.try_start_cleanup().unwrap();
        let waiter = tokio::spawn({
            let gate = gate.dupe();
            async move {
                let command_guard = gate.register_prevention();
                command_guard.wait_for_cleanup().await;
                command_guard
            }
        });
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished());

        drop(clean_guard);
        let command_guard = tokio::time::timeout(std::time::Duration::from_secs(1), waiter)
            .await
            .unwrap()
            .unwrap();
        assert!(gate.try_start_cleanup().is_none());
        drop(command_guard);
        assert!(gate.try_start_cleanup().is_some());
    }

    #[tokio::test]
    async fn test_background_cleanup_wait_is_cancel_safe() {
        let gate = Arc::new(BackgroundCleanupGate::default());
        let clean_guard = gate.try_start_cleanup().unwrap();
        let waiter = tokio::spawn({
            let gate = gate.dupe();
            async move {
                let command_guard = gate.register_prevention();
                command_guard.wait_for_cleanup().await;
            }
        });
        tokio::task::yield_now().await;
        waiter.abort();
        assert!(waiter.await.unwrap_err().is_cancelled());

        drop(clean_guard);
        assert!(gate.try_start_cleanup().is_some());
    }
}
