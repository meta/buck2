/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::task::Context;
use std::task::Poll;
use std::task::Waker;

/// Lets one request through at a time: the smallest priority first and, among equal priorities,
/// the one that arrived first.
#[derive(Default)]
pub(crate) struct PriorityGate {
    state: Arc<Mutex<GateState>>,
}

#[derive(Default)]
struct GateState {
    held: bool,
    next_seq: u64,
    /// Keyed by `(priority, arrival)`, so the first entry is the next to go through.
    waiters: BTreeMap<(u64, u64), Waiter>,
}

struct Waiter {
    waker: Waker,
    /// Set when the gate was handed to this waiter, which now holds it.
    granted: bool,
}

impl GateState {
    /// Hands the gate to the next waiter, returning its waker, or opens the gate if none waits.
    fn release(&mut self) -> Option<Waker> {
        match self.waiters.first_entry() {
            Some(mut next) => {
                let next = next.get_mut();
                next.granted = true;
                Some(next.waker.clone())
            }
            None => {
                self.held = false;
                None
            }
        }
    }
}

impl PriorityGate {
    /// Waits until this request may go through. The gate stays shut to everyone else until the
    /// returned guard is dropped.
    pub(crate) fn pass(&self, priority: u64) -> PriorityGatePass {
        PriorityGatePass {
            state: self.state.clone(),
            priority,
            key: None,
        }
    }
}

pub(crate) struct PriorityGatePass {
    state: Arc<Mutex<GateState>>,
    priority: u64,
    /// This request's place among the waiters, once it waits.
    key: Option<(u64, u64)>,
}

impl Future for PriorityGatePass {
    type Output = PriorityGateGuard;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = &mut *self;
        let mut state = this.state.lock().unwrap();
        match this.key {
            None => {
                if !state.held && state.waiters.is_empty() {
                    state.held = true;
                } else {
                    let key = (this.priority, state.next_seq);
                    state.next_seq += 1;
                    state.waiters.insert(
                        key,
                        Waiter {
                            waker: cx.waker().clone(),
                            granted: false,
                        },
                    );
                    this.key = Some(key);
                    return Poll::Pending;
                }
            }
            Some(key) => {
                let waiter = state
                    .waiters
                    .get_mut(&key)
                    .expect("a waiting pass keeps its entry until it completes");
                if !waiter.granted {
                    waiter.waker.clone_from(cx.waker());
                    return Poll::Pending;
                }
                state.waiters.remove(&key);
                this.key = None;
            }
        }
        drop(state);
        Poll::Ready(PriorityGateGuard {
            state: this.state.clone(),
        })
    }
}

impl Drop for PriorityGatePass {
    fn drop(&mut self) {
        let Some(key) = self.key else {
            return;
        };
        let mut state = self.state.lock().unwrap();
        let waker = match state.waiters.remove(&key) {
            // The gate was handed to this request, which no longer wants it.
            Some(Waiter { granted: true, .. }) => state.release(),
            _ => None,
        };
        drop(state);
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

/// Holds the gate; dropping it lets the next request through.
pub(crate) struct PriorityGateGuard {
    state: Arc<Mutex<GateState>>,
}

impl Drop for PriorityGateGuard {
    fn drop(&mut self) {
        let waker = self.state.lock().unwrap().release();
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::task::Waker;

    use super::*;

    fn poll<F: Future + Unpin>(f: &mut F) -> Poll<F::Output> {
        Pin::new(f).poll(&mut Context::from_waker(Waker::noop()))
    }

    #[test]
    fn test_smallest_priority_goes_first() {
        let gate = PriorityGate::default();
        let held = match poll(&mut gate.pass(7)) {
            Poll::Ready(guard) => guard,
            Poll::Pending => panic!("an open gate lets the first request through"),
        };

        let mut slow = gate.pass(5);
        let mut fast = gate.pass(1);
        let mut medium = gate.pass(3);
        for pass in [&mut slow, &mut fast, &mut medium] {
            assert!(poll(pass).is_pending());
        }

        drop(held);
        assert!(poll(&mut slow).is_pending());
        assert!(poll(&mut medium).is_pending());
        let Poll::Ready(fast_guard) = poll(&mut fast) else {
            panic!("the smallest priority goes next");
        };

        drop(fast_guard);
        assert!(poll(&mut slow).is_pending());
        let Poll::Ready(medium_guard) = poll(&mut medium) else {
            panic!("then the next smallest");
        };

        drop(medium_guard);
        assert!(poll(&mut slow).is_ready());
    }

    #[test]
    fn test_equal_priorities_go_in_arrival_order() {
        let gate = PriorityGate::default();
        let Poll::Ready(held) = poll(&mut gate.pass(0)) else {
            panic!("an open gate lets the first request through");
        };
        let mut first = gate.pass(2);
        let mut second = gate.pass(2);
        assert!(poll(&mut first).is_pending());
        assert!(poll(&mut second).is_pending());

        drop(held);
        assert!(poll(&mut second).is_pending());
        assert!(poll(&mut first).is_ready());
    }

    #[test]
    fn test_dropped_waiters_do_not_hold_the_gate() {
        let gate = PriorityGate::default();
        let Poll::Ready(held) = poll(&mut gate.pass(0)) else {
            panic!("an open gate lets the first request through");
        };
        let mut granted_then_dropped = gate.pass(1);
        let mut dropped_while_waiting = gate.pass(2);
        let mut last = gate.pass(3);
        for pass in [
            &mut granted_then_dropped,
            &mut dropped_while_waiting,
            &mut last,
        ] {
            assert!(poll(pass).is_pending());
        }

        drop(dropped_while_waiting);
        // The gate goes to `granted_then_dropped`, which leaves without taking it.
        drop(held);
        drop(granted_then_dropped);
        let Poll::Ready(last_guard) = poll(&mut last) else {
            panic!("the gate passes over requests that left");
        };

        drop(last_guard);
        assert!(
            poll(&mut gate.pass(9)).is_ready(),
            "the gate opens once no one waits"
        );
    }
}
