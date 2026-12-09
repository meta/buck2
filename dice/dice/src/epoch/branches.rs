/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::future::Future;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;
use std::task::ready;

use mini_vec::MiniBoxSlice;
use mini_vec::MiniVec;
use parking_lot::Mutex;
use pin_project::pin_project;
use pin_project::pinned_drop;

use crate::api::computations::DiceComputations;
use crate::deps::log::DepLog;

/// An arena holding the ctxs of the branches of one `compute_many` call.
///
/// This entire thing is quite memory sensitive, which is why we require things like exactly sized
/// iterators.
pub(crate) struct ParallelArena<'d> {
    ctxs: MiniBoxSlice<DiceComputations<'d>>,
}

impl<'d> ParallelArena<'d> {
    pub(crate) fn new(ctxs: impl ExactSizeIterator<Item = DiceComputations<'d>>) -> Self {
        ParallelArena {
            ctxs: ctxs.collect(),
        }
    }

    /// Hands out the branches' ctxs, in order; each is launched with
    /// [`ParallelBranchFuture::launch`]. The parallel compute APIs' borrow structure (the
    /// branch futures hold these borrows, and the group is only reachable again through the
    /// parent ctx once they're gone) is what keeps the handed-out ctxs alive for long enough.
    pub(crate) fn handout(&mut self) -> std::slice::IterMut<'_, DiceComputations<'d>> {
        self.ctxs.iter_mut()
    }
}

/// Similar to `ParallelArena`, but for linear recomputes.
///
/// We can't know exact sizes here, but this also isn't used in perf sensitive places, so we just do
/// a naive inefficient thing.
pub(crate) struct LinearRecomputeArena {
    cells: Mutex<MiniVec<Box<DiceComputations<'static>>>>,
}

impl LinearRecomputeArena {
    pub(crate) fn new() -> Self {
        LinearRecomputeArena {
            cells: Mutex::new(MiniVec::new()),
        }
    }

    pub(crate) fn alloc<'a, 'd: 'a>(
        &'a self,
        ctx: DiceComputations<'d>,
    ) -> &'a mut DiceComputations<'d> {
        // SAFETY: Below we transmute things to static, allocate, and return at the type named
        // above. Safety is generally ensured via the return type bounding all the lifetimes in all
        // the appropriate ways, but there's one exception: The drop impls. The
        // `DiceComputations` are not dropped until the `LinearRecomputeArena` is,
        // which may be arbitrarily far later.
        //
        // The reason we know that this is sound is because these types don't do anything with the
        // `'d` except use it to store a `&'d ...`, and dropping that after it has expired doesn't
        // hurt. Fortunately, Rust even supports this dropping of expired references; `dropck` is an
        // analysis the compiler performs to ensure that that's only done when it doesn't lead to
        // unsoundness, the terminology in that case is that "`DiceComputations<'d>` is
        // may_dangle in `'d`".
        //
        // There's no direct way to assert that `'d` is indeed `may_dangle`, but we can do it
        // indirectly via a function like this; as long as this compiles, this API is sound.
        fn _check_may_dangle(f: for<'a> fn(&'a String) -> DiceComputations<'a>) {
            let dummy = String::new();
            let _v = f(&dummy);
            drop(dummy);
            // `DiceComputations<'a>` is dropped here, with a lifetime `'a` that expired in the
            // line above.
        }

        let mut entry = unsafe {
            Box::new(std::mem::transmute::<
                DiceComputations<'d>,
                DiceComputations<'static>,
            >(ctx))
        };
        let ptr = &raw mut *entry;
        self.cells.lock().push(entry);
        // SAFETY: Other than the `Drop` point above this is a standard arena.
        unsafe { &mut *ptr.cast() }
    }
}

/// The future for one branch of a parallel compute.
///
/// If the future is dropped before it completes, it appends a `Dropped` record to the
/// computation's log. The computation never saw the result of the branch, so the dependencies
/// of the branch are not dependencies of the computation.
///
/// The future borrows the ctx that started the parallel compute. That ctx therefore cannot be
/// used again while the future exists, which is how the log knows when a parallel compute has
/// ended (see [`DepLog`]).
///
/// A future that is leaked (`mem::forget`) appends nothing, so its branch counts as completed
/// and its dependencies count. This is safe: the computation then has dependencies that it
/// might not need.
#[pin_project(PinnedDrop)]
pub(crate) struct ParallelBranchFuture<'a, Fut> {
    #[pin]
    fut: Fut,
    /// The log of the computation and the number of this branch in it, until the future
    /// completes. `None` after that, or if the branch is not a branch of a log.
    unfinished: Option<(&'a DepLog, u32)>,
}

impl<'a, Fut: Future> ParallelBranchFuture<'a, Fut> {
    /// Eagerly invokes `func` on the branch's ctx and returns the branch's future. `branch` is
    /// the log of the computation and the number of the branch in it. It is `None` if the
    /// computation has no log, or if the ctx does not have a branch of its own.
    pub(crate) fn launch<'d: 'a, F>(
        ctx: &'a mut DiceComputations<'d>,
        branch: Option<(&'a DepLog, u32)>,
        func: F,
    ) -> Self
    where
        F: FnOnce(&'a mut DiceComputations<'d>) -> Fut,
    {
        // Note that `func` must be called here, not in the branch future's first `poll`, so
        // that the future doesn't need to store `func`.
        ParallelBranchFuture {
            fut: func(ctx),
            unfinished: branch,
        }
    }
}

impl<'a, Fut: Future> Future for ParallelBranchFuture<'a, Fut> {
    type Output = Fut::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Fut::Output> {
        let this = self.project();
        let v = ready!(this.fut.poll(cx));
        *this.unfinished = None;
        Poll::Ready(v)
    }
}

#[pinned_drop]
impl<Fut> PinnedDrop for ParallelBranchFuture<'_, Fut> {
    fn drop(self: Pin<&mut Self>) {
        if let Some((log, branch)) = self.project().unfinished.take() {
            log.dropped(branch);
        }
    }
}
