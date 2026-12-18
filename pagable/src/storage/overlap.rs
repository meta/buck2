/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! Loads what is left of a list of nested arcs on helper threads.
//!
//! A value read back from storage loads the arcs it holds one after another, each with the
//! arcs below it, so a value over a large graph is one long chain of reads. Where a value
//! holds a list of arcs, the loads of that list are independent. Once a list has taken
//! long, what is left of it is loaded by helpers, which run on the blocking threads of the
//! Tokio runtime that the list is read on, so that loads waiting on storage overlap.
//!
//! The thread that reads the list leaves it to its helpers and loads none of it, unless
//! no helper gets a thread. Lists nest as deep as the values they hold, and a thread that
//! kept loading would have the frames that wait for the helpers on its stack at every
//! level.
//!
//! Nothing keeps track of the thread's wait for its helpers. So a list gets none while
//! its thread holds something that a helper could come to wait for ([`WaitedFor`]), and
//! is read by that thread alone.

use std::any::Any;
use std::cell::Cell;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use crate::alloc_counters::add_helper_alloc;
use crate::alloc_counters::thread_alloc_counters;
use crate::alloc_counters::thread_alloc_since;
use crate::traits::StorageState;

/// Storage state that has lists loaded on helper threads. Without it a list is loaded by
/// its reader alone.
pub struct OverlapListLoads;

impl StorageState for OverlapListLoads {}

/// Helpers at once, over every list being loaded: those loading, those waiting for a
/// list of their own or for an arc that another thread is loading, and those not yet
/// given a thread.
const MAX_HELPERS: usize = 64;

/// A list gets helpers only with at least this many arcs still to load. Helpers for a
/// shorter rest are started for little.
const MIN_ARCS_LEFT: usize = 8;

/// A list gets one helper, and one more for every this many arcs still to load.
const ARCS_PER_HELPER: usize = 2;

/// How long a list has to have been loading before it gets helpers. Handing loads to
/// other threads costs about this much, so a list that loads faster is done sooner by its
/// reader alone.
const HELP_AFTER: Duration = Duration::from_micros(200);

/// How long the reader of a list waits for a helper to take a load before it loads the
/// list itself, beside the helpers that get a thread later. Helpers get no thread while
/// the pool is full, and it can be full of threads that wait for this reader.
const STARVED_AFTER: Duration = Duration::from_millis(10);

/// How many waits of [`STARVED_AFTER`] in a row the reader of a list gives its helpers,
/// while they finish no load and no thread reads a row, before it gives up on them: a
/// minute.
///
/// Nothing keeps track of the reader's wait for its helpers, so a helper that came to wait
/// for the reader would wait for good. Giving up fails the read, and with it the reader
/// lets go of what it holds.
const GIVE_UP_AFTER_WAITS: u32 = 6_000;

static HELPERS: AtomicUsize = AtomicUsize::new(0);

/// Rows read for arcs so far, by any thread.
static ROWS_READ: AtomicU64 = AtomicU64::new(0);

/// Counts a row read for an arc. The reader of a list does not give up on its helpers
/// while rows are read.
pub(crate) fn row_was_read() {
    ROWS_READ.fetch_add(1, Ordering::Relaxed);
}

/// What the read of a list fails with when its reader gave up on its helpers.
#[derive(Debug, thiserror::Error)]
#[error(
    "Gave up on the helper threads of a list after {waits} waits of {wait:?} in which nothing was read",
    waits = .0,
    wait = STARVED_AFTER
)]
pub(crate) struct HelpersStalled(u32);

thread_local! {
    static WAITED_FOR: Cell<u32> = const { Cell::new(0) };
}

/// Held by a thread for as long as other threads may come to wait for it, where
/// something keeps track of those waits to find a cycle of them, as Starlark's heap
/// deserialization does for the values that a thread is building.
///
/// A list read by such a thread gets no helpers, and it runs the loads of
/// [`PagableStorageHandle::load_many`](crate::storage::handle::PagableStorageHandle::load_many)
/// itself. The thread would wait for the threads that load for it, and nothing keeps track
/// of that wait, so one of them that came to wait for the thread would close a cycle that is
/// not found.
pub struct WaitedFor(std::marker::PhantomData<*const ()>);

impl WaitedFor {
    pub fn enter() -> WaitedFor {
        WAITED_FOR.set(WAITED_FOR.get() + 1);
        WaitedFor(std::marker::PhantomData)
    }

    /// Whether the calling thread holds one.
    pub fn is_held() -> bool {
        WAITED_FOR.get() > 0
    }
}

impl Drop for WaitedFor {
    fn drop(&mut self) {
        WAITED_FOR.set(WAITED_FOR.get() - 1);
    }
}

/// The right to run one helper.
struct HelperPermit;

impl HelperPermit {
    /// Up to `wanted` permits, as many as `MAX_HELPERS` leaves.
    fn take(wanted: usize) -> Vec<HelperPermit> {
        let mut taken = 0;
        HELPERS.update(Ordering::Relaxed, Ordering::Relaxed, |helpers| {
            taken = wanted.min(MAX_HELPERS.saturating_sub(helpers));
            helpers + taken
        });
        (0..taken).map(|_| HelperPermit).collect()
    }
}

impl Drop for HelperPermit {
    fn drop(&mut self) {
        HELPERS.fetch_sub(1, Ordering::Relaxed);
    }
}

/// A list of loads shared between its reader and its helpers.
struct SharedList<T> {
    /// How many loads the list has.
    count: usize,
    load: Box<dyn Fn(usize) -> crate::Result<T> + Send + Sync>,
    state: Mutex<ListState<T>>,
    /// Signalled when no load is in flight and none is left to take.
    done: Condvar,
}

struct ListState<T> {
    /// What each index loaded, once it has.
    loaded: Vec<Option<crate::Result<T>>>,
    /// The next index no thread has taken.
    next: usize,
    /// Loads in flight.
    loading: usize,
    /// Whether a load failed. No further load is started then.
    failed: bool,
    /// The panic of a load, for the reader to resume.
    panic: Option<Box<dyn Any + Send>>,
    /// What the helpers allocated and freed for their loads.
    helpers_allocated: (u64, u64),
}

impl<T> SharedList<T> {
    fn new(count: usize, load: Box<dyn Fn(usize) -> crate::Result<T> + Send + Sync>) -> Self {
        SharedList {
            count,
            load,
            state: Mutex::new(ListState {
                loaded: (0..count).map(|_| None).collect(),
                next: 0,
                loading: 0,
                failed: false,
                panic: None,
                helpers_allocated: (0, 0),
            }),
            done: Condvar::new(),
        }
    }

    fn state(&self) -> MutexGuard<'_, ListState<T>> {
        // A load that panics is caught before the lock is taken again.
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// Takes the next index, unless none is left or a load has failed.
    fn take(&self, state: &mut ListState<T>) -> Option<usize> {
        if state.failed || state.next == self.count {
            return None;
        }
        let index = state.next;
        state.next += 1;
        state.loading += 1;
        Some(index)
    }

    /// Loads `index`, which the calling thread took as a helper of the list or as its
    /// reader, and takes the next index for it.
    ///
    /// The two happen at once, so a thread that loads the list has a load in flight until
    /// none is left for it: a list with loads left and none in flight has no thread.
    fn load(&self, index: usize, helper: bool) -> Option<usize> {
        let started_at = thread_alloc_counters();
        let loaded = std::panic::catch_unwind(AssertUnwindSafe(|| (self.load)(index)));
        let allocated = thread_alloc_since(started_at);
        let mut state = self.state();
        state.loading -= 1;
        if helper {
            // The reader's counters cover what its helpers allocated for it.
            state.helpers_allocated.0 += allocated.0;
            state.helpers_allocated.1 += allocated.1;
        }
        match loaded {
            Ok(loaded) => {
                state.failed |= loaded.is_err();
                state.loaded[index] = Some(loaded);
            }
            Err(panic) => {
                state.failed = true;
                state.panic.get_or_insert(panic);
            }
        }
        let next = self.take(&mut state);
        // The reader waits for the last load in flight once nothing is left to take.
        let finished = state.loading == 0 && (state.failed || state.next == self.count);
        drop(state);
        if finished {
            self.done.notify_all();
        }
        next
    }

    /// Loads what is left of the list on the calling thread, a helper of the list or its
    /// reader.
    fn load_rest(&self, mut state: MutexGuard<'_, ListState<T>>, helper: bool) {
        let mut taken = self.take(&mut state);
        drop(state);
        while let Some(index) = taken {
            taken = self.load(index, helper);
        }
    }

    /// Loads what is left of the list, as a helper.
    fn help(&self) {
        self.load_rest(self.state(), true)
    }
}

/// The helpers for what is left of one list.
pub(crate) struct Helpers {
    permits: Vec<HelperPermit>,
    #[cfg(feature = "tokio")]
    runtime: tokio::runtime::Handle,
    /// [`GIVE_UP_AFTER_WAITS`], or fewer in a test.
    give_up_after: u32,
}

impl Helpers {
    /// The helpers for a list that started loading at `started` and has `left` arcs still
    /// to load, as many as the limit above allows. `None` while the list is better left
    /// to its reader, and where `enabled` says that lists are.
    pub(crate) fn for_list(
        started: Instant,
        left: usize,
        enabled: impl FnOnce() -> bool,
    ) -> Option<Helpers> {
        if left < MIN_ARCS_LEFT
            || started.elapsed() < HELP_AFTER
            || WaitedFor::is_held()
            || !enabled()
        {
            return None;
        }
        Self::take(1 + left / ARCS_PER_HELPER)
    }

    /// Up to `wanted` helpers on the runtime of the calling thread. None without a
    /// runtime, and none when there is only one to have: it would load what is left in
    /// turn, as the reader does.
    #[cfg(feature = "tokio")]
    fn take(wanted: usize) -> Option<Helpers> {
        let runtime = tokio::runtime::Handle::try_current().ok()?;
        let permits = HelperPermit::take(wanted);
        (permits.len() > 1).then_some(Helpers {
            permits,
            runtime,
            give_up_after: GIVE_UP_AFTER_WAITS,
        })
    }

    #[cfg(not(feature = "tokio"))]
    fn take(_wanted: usize) -> Option<Helpers> {
        None
    }

    /// Calls `load` for every index below `count` on the helpers, waits for them, and
    /// returns the results in index order, or the failure with the lowest index. After a
    /// failure no further load is started.
    ///
    /// Fails with [`HelpersStalled`] when the helpers finish no load, and no thread reads
    /// a row, for [`GIVE_UP_AFTER_WAITS`].
    pub(crate) fn load_all<T: Send + 'static>(
        self,
        count: usize,
        load: Box<dyn Fn(usize) -> crate::Result<T> + Send + Sync>,
    ) -> crate::Result<Vec<T>> {
        let list = Arc::new(SharedList::new(count, load));
        for permit in self.permits {
            let list = list.clone();
            // A helper that gets its thread after the list is loaded finds nothing to take.
            #[cfg(feature = "tokio")]
            self.runtime.spawn_blocking(move || {
                let _permit = permit;
                list.help();
            });
            #[cfg(not(feature = "tokio"))]
            drop((permit, list));
        }

        let mut state = list.state();
        // The loads this list has finished and the rows any thread has read, at the last
        // wait that timed out, and how many such waits in a row have found them unchanged.
        let mut progress = (0, 0);
        let mut stalled_waits = 0;
        while state.loading > 0 || (!state.failed && state.next < count) {
            let (woken, waited) = list
                .done
                .wait_timeout(state, STARVED_AFTER)
                .unwrap_or_else(|poison| poison.into_inner());
            state = woken;
            if waited.timed_out() && state.loading == 0 {
                list.load_rest(state, false);
                state = list.state();
            } else if waited.timed_out() {
                let now = (
                    state.next - state.loading,
                    ROWS_READ.load(Ordering::Relaxed),
                );
                stalled_waits = if now == progress {
                    stalled_waits + 1
                } else {
                    0
                };
                progress = now;
                if stalled_waits == self.give_up_after {
                    // No further load is started. One in flight ends when what it waits
                    // for does.
                    state.failed = true;
                    return Err(HelpersStalled(stalled_waits).into());
                }
            }
        }
        if let Some(panic) = state.panic.take() {
            drop(state);
            std::panic::resume_unwind(panic);
        }
        add_helper_alloc(state.helpers_allocated);
        // Indexes are taken in order, so the first failure is the one with the lowest
        // index, and every index before it loaded.
        std::mem::take(&mut state.loaded)
            .into_iter()
            .map_while(|loaded| loaded)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::atomic::AtomicBool;
    use std::thread;

    use super::*;
    use crate::alloc_counters::set_thread_alloc_counters;

    /// A runtime for helpers to run on.
    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .build()
            .unwrap()
    }

    /// A list that has taken long enough to get helpers.
    fn slow_list() -> Instant {
        let started = Instant::now();
        thread::sleep(HELP_AFTER);
        started
    }

    /// The helpers for a slow list with `left` arcs to load, once the tests that run
    /// beside this one in the same process have left it some.
    fn helpers(left: usize) -> Helpers {
        let started = slow_list();
        loop {
            if let Some(helpers) = Helpers::for_list(started, left, || true) {
                return helpers;
            }
            thread::sleep(HELP_AFTER);
        }
    }

    #[test]
    fn results_are_in_index_order() {
        let runtime = runtime();
        let _entered = runtime.enter();
        let loaded = helpers(100)
            .load_all(100, Box::new(|index| Ok(index * 2)))
            .unwrap();
        assert_eq!(loaded, (0..100).map(|index| index * 2).collect::<Vec<_>>());
    }

    // Under Miri a helper can take long enough to get its thread for the reader to load.
    #[cfg(not(miri))]
    #[test]
    fn a_list_is_loaded_by_its_helpers_alone() {
        let runtime = runtime();
        let _entered = runtime.enter();
        let threads = Arc::new(Mutex::new(HashSet::new()));
        let loaded = helpers(32)
            .load_all(
                32,
                Box::new({
                    let threads = threads.clone();
                    move |index| {
                        threads.lock().unwrap().insert(thread::current().id());
                        thread::sleep(Duration::from_millis(5));
                        Ok(index)
                    }
                }),
            )
            .unwrap();
        assert_eq!(loaded, (0..32).collect::<Vec<_>>());
        let threads = threads.lock().unwrap();
        assert!(threads.len() > 1, "one thread loaded the list");
        assert!(!threads.contains(&thread::current().id()));
    }

    // Miri's clock advances with every basic block, and so past `HELP_AFTER` within a few calls.
    #[cfg(not(miri))]
    #[test]
    fn a_list_gets_no_helpers_before_it_has_taken_long() {
        let runtime = runtime();
        let _entered = runtime.enter();
        assert!(Helpers::for_list(Instant::now(), 100, || true).is_none());
    }

    #[test]
    fn a_list_with_few_arcs_left_gets_no_helpers() {
        let runtime = runtime();
        let _entered = runtime.enter();
        assert!(Helpers::for_list(slow_list(), MIN_ARCS_LEFT - 1, || true).is_none());
    }

    #[test]
    fn a_list_gets_no_helpers_where_they_are_not_enabled() {
        let runtime = runtime();
        let _entered = runtime.enter();
        assert!(Helpers::for_list(slow_list(), 100, || false).is_none());
    }

    #[test]
    fn a_list_gets_no_helpers_while_its_thread_is_waited_for() {
        let runtime = runtime();
        let _entered = runtime.enter();
        let started = slow_list();
        {
            let _waited_for = WaitedFor::enter();
            let _nested = WaitedFor::enter();
            assert!(Helpers::for_list(started, 100, || true).is_none());
        }
        assert!(!WaitedFor::is_held());
        drop(helpers(100));
    }

    #[test]
    fn a_list_gets_no_helpers_without_a_runtime() {
        assert!(Helpers::for_list(slow_list(), 100, || true).is_none());
    }

    /// With the only blocking thread of the runtime taken, helpers get no thread.
    #[test]
    fn the_reader_loads_a_list_whose_helpers_get_no_thread() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(1)
            .build()
            .unwrap();
        let _entered = runtime.enter();
        let (release, held) = std::sync::mpsc::channel::<()>();
        let (taken, wait_taken) = std::sync::mpsc::channel::<()>();
        runtime.spawn_blocking(move || {
            taken.send(()).unwrap();
            let _released = held.recv();
        });
        wait_taken.recv().unwrap();

        let reader = thread::current().id();
        let helpers = helpers(200);
        let started = Instant::now();
        let loaded = helpers
            .load_all(200, Box::new(move |_| Ok(thread::current().id() == reader)))
            .unwrap();
        assert_eq!(loaded, [true; 200]);
        // It waits for a helper once, not before every load. Miri's clock is not wall time.
        if !cfg!(miri) {
            assert!(started.elapsed() < STARVED_AFTER * 100);
        }
        release.send(()).unwrap();
    }

    #[test]
    fn a_thread_has_a_load_in_flight_until_none_is_left_for_it() {
        let list = SharedList::new(2, Box::new(Ok));
        assert_eq!(list.take(&mut list.state()), Some(0));
        assert_eq!(list.load(0, false), Some(1));
        assert_eq!(list.state().loading, 1);
        assert_eq!(list.load(1, false), None);
        assert_eq!(list.state().loading, 0);
    }

    thread_local! {
        static FAKE_ALLOC_COUNTERS: Cell<(u64, u64)> = const { Cell::new((0, 0)) };
    }

    /// A load that allocates 100 bytes and frees 10, by counters that only this module's
    /// tests move.
    fn fake_load(took: Duration) {
        let (allocated, deallocated) = FAKE_ALLOC_COUNTERS.get();
        FAKE_ALLOC_COUNTERS.set((allocated + 100, deallocated + 10));
        thread::sleep(took);
    }

    #[test]
    fn what_helpers_allocate_counts_for_the_caller() {
        set_thread_alloc_counters(|| Some(FAKE_ALLOC_COUNTERS.get()));
        let runtime = runtime();
        let _entered = runtime.enter();
        let started_at = thread_alloc_counters();
        helpers(32)
            .load_all(
                32,
                Box::new(|index| {
                    fake_load(Duration::from_millis(5));
                    Ok(index)
                }),
            )
            .unwrap();
        assert_eq!(thread_alloc_since(started_at), (3200, 320));
    }

    #[test]
    fn what_helpers_of_a_helper_allocate_counts_for_the_caller() {
        set_thread_alloc_counters(|| Some(FAKE_ALLOC_COUNTERS.get()));
        let runtime = runtime();
        let _entered = runtime.enter();
        let started_at = thread_alloc_counters();
        helpers(8)
            .load_all(
                8,
                Box::new(|_| {
                    let load = |index| {
                        fake_load(Duration::from_millis(2));
                        Ok(index)
                    };
                    // A list within a list, with helpers of its own while there are some to have.
                    match Helpers::for_list(slow_list(), 8, || true) {
                        Some(helpers) => helpers.load_all(8, Box::new(load)),
                        None => (0..8).map(load).collect(),
                    }
                }),
            )
            .unwrap();
        assert_eq!(thread_alloc_since(started_at), (6400, 640));
    }

    // Helpers park, and `parking_lot_core`'s wait queue casts integers to pointers.
    #[cfg(not(miri))]
    #[test]
    fn a_reader_gives_up_on_helpers_that_finish_no_load() {
        let runtime = runtime();
        let _entered = runtime.enter();
        let reader = thread::current().id();
        // A load on a helper waits for the reader to give up, as one that waited for
        // something the reader holds would. The reader loads what no helper has taken
        // yet: its loads wait for a helper to have one in flight.
        let helping = Arc::new(AtomicBool::new(false));
        let gave_up = Arc::new(AtomicBool::new(false));
        let mut helpers = helpers(32);
        helpers.give_up_after = 5;
        let error = helpers
            .load_all(
                32,
                Box::new({
                    let (helping, gave_up) = (helping.clone(), gave_up.clone());
                    move |index| {
                        let waits_for = if thread::current().id() == reader {
                            &helping
                        } else {
                            helping.store(true, Ordering::Relaxed);
                            &gave_up
                        };
                        while !waits_for.load(Ordering::Relaxed) {
                            thread::sleep(Duration::from_millis(1));
                        }
                        Ok(index)
                    }
                }),
            )
            .unwrap_err();
        gave_up.store(true, Ordering::Relaxed);
        assert!(crate::is_transient_read_error(&error), "{error:?}");
    }

    #[test]
    fn the_failure_with_the_lowest_index_is_returned() {
        let runtime = runtime();
        let _entered = runtime.enter();
        let error = helpers(32)
            .load_all(
                32,
                Box::new(|index| {
                    if index % 8 == 5 {
                        Err(anyhow::anyhow!("load {index} failed"))
                    } else {
                        Ok(index)
                    }
                }),
            )
            .unwrap_err();
        assert_eq!(error.to_string(), "load 5 failed");
    }
}
