/*
 * Copyright 2018 The Starlark in Rust Authors.
 * Copyright (c) Facebook, Inc. and its affiliates.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     https://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

use std::marker::PhantomData;

/// While a value of this type is alive, what its thread allocates is not reported by
/// LeakSanitizer, and neither is what those allocations point at.
///
/// For allocations that a `static` owns until the process exits. LeakSanitizer finds those by
/// following pointers from the `static`, and loses the trail at a handle that keeps data in the
/// top byte of its pointer, as the handles of `mini_vec` and `mini_map` do. Without this it
/// reports the block behind such a handle as leaked.
pub(crate) struct OwnedByAStatic {
    /// The leak checker counts per thread, so the end has to be on the thread of the start.
    _not_send: PhantomData<*const ()>,
}

impl OwnedByAStatic {
    pub(crate) fn start() -> OwnedByAStatic {
        lsan::disable();
        OwnedByAStatic {
            _not_send: PhantomData,
        }
    }
}

impl Drop for OwnedByAStatic {
    fn drop(&mut self) {
        lsan::enable();
    }
}

// The sanitizer's runtime is linked without the compiler being told of a sanitizer, so
// `cfg(sanitize = "address")` does not see it. The build passes `--cfg=lsan` instead.
#[cfg(all(lsan, not(miri)))]
mod lsan {
    // SAFETY: Both take no arguments and only change the calling thread's count of
    // `__lsan_disable` calls. An `__lsan_enable` that no `__lsan_disable` on its thread came
    // before makes the runtime report it and abort the process, which is not undefined
    // behavior.
    unsafe extern "C" {
        safe fn __lsan_disable();
        safe fn __lsan_enable();
    }

    pub(super) fn disable() {
        __lsan_disable()
    }

    pub(super) fn enable() {
        __lsan_enable()
    }
}

#[cfg(not(all(lsan, not(miri))))]
mod lsan {
    pub(super) fn disable() {}

    pub(super) fn enable() {}
}
