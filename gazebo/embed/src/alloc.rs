/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::alloc::Layout;
use std::alloc::alloc;
use std::alloc::dealloc;
use std::alloc::handle_alloc_error;
use std::mem;
use std::mem::MaybeUninit;
use std::ptr;
use std::rc::Rc;
use std::sync::Arc;

use crate::Embed;
use crate::Emplace;

/// Builds the value into a fresh `Box`.
///
/// Zero-sized values do not allocate. Panics propagate from the builder; the allocation is freed
/// but whatever the builder had written into it is leaked.
pub fn alloc_box<T: ?Sized + Embed>(builder: impl Emplace<T>) -> Box<T> {
    struct DeallocOnUnwind {
        ptr: *mut u8,
        layout: Layout,
    }
    impl Drop for DeallocOnUnwind {
        fn drop(&mut self) {
            if self.layout.size() != 0 {
                // SAFETY: allocated below with this layout and not yet handed to the `Box`.
                unsafe { dealloc(self.ptr, self.layout) }
            }
        }
    }

    let size = checked_size(&builder);
    let layout = Layout::from_size_align(size, T::ALIGN).expect("embed: value too large");
    let ptr = if size == 0 {
        ptr::without_provenance_mut(T::ALIGN)
    } else {
        // SAFETY: `size != 0`.
        let ptr = unsafe { alloc(layout) };
        if ptr.is_null() {
            handle_alloc_error(layout);
        }
        ptr
    };
    let guard = DeallocOnUnwind { ptr, layout };
    // SAFETY: `ptr` is valid for `size` bytes with the right alignment.
    let written = unsafe { builder.emplace(ptr) };
    assert_eq!(
        written, size,
        "embed: builder wrote a different size than it declared"
    );
    mem::forget(guard);
    // SAFETY: the allocation now holds a value of `size` bytes, and its layout is the one `Box`
    // will compute from the value (a zero-sized value gets a dangling, aligned pointer, which
    // `Box` does not free).
    unsafe { Box::from_raw(T::ptr_from_raw(ptr, size) as *mut T) }
}

/// Builds the value into a fresh `Arc`, in place.
///
/// Panics propagate from the builder; whatever it had written is leaked.
pub fn alloc_arc<T: ?Sized + Embed>(builder: impl Emplace<T>) -> Arc<T> {
    const {
        assert!(
            T::ALIGN <= mem::align_of::<usize>(),
            "embed: `Arc` values must not be aligned above the reference-count header"
        )
    }
    let size = checked_size(&builder);
    let mut arc: Arc<[MaybeUninit<u8>]> = Arc::new_uninit_slice(size);
    let ptr = Arc::get_mut(&mut arc)
        .expect("should be the only handle to an allocation just made")
        .as_mut_ptr()
        .cast::<u8>();
    // SAFETY: `ptr` is valid for `size` bytes; the reference-count header aligns the data to
    // `align_of::<usize>()`, and `T::ALIGN` does not exceed that alignment.
    let written = unsafe { builder.emplace(ptr) };
    assert_eq!(
        written, size,
        "embed: builder wrote a different size than it declared"
    );
    let raw = Arc::into_raw(arc).cast::<u8>();
    // SAFETY: `Arc::from_raw` accepts a pointer of another type whose value has the same size and
    // alignment as the one allocated. `size_of_val` of our value is `size`, the slice's size, and
    // with `T::ALIGN <= align_of::<usize>()` the two `ArcInner`s have identical layouts, so the
    // deallocation matches.
    unsafe { Arc::from_raw(T::ptr_from_raw(raw, size)) }
}

/// Builds the value into a fresh `Rc`, in place.
///
/// Panics propagate from the builder; whatever it had written is leaked.
pub fn alloc_rc<T: ?Sized + Embed>(builder: impl Emplace<T>) -> Rc<T> {
    const {
        assert!(
            T::ALIGN <= mem::align_of::<usize>(),
            "embed: `Rc` values must not be aligned above the reference-count header"
        )
    }
    let size = checked_size(&builder);
    let mut rc: Rc<[MaybeUninit<u8>]> = Rc::new_uninit_slice(size);
    let ptr = Rc::get_mut(&mut rc)
        .expect("should be the only handle to an allocation just made")
        .as_mut_ptr()
        .cast::<u8>();
    // SAFETY: as in `alloc_arc`.
    let written = unsafe { builder.emplace(ptr) };
    assert_eq!(
        written, size,
        "embed: builder wrote a different size than it declared"
    );
    let raw = Rc::into_raw(rc).cast::<u8>();
    // SAFETY: as in `alloc_arc`.
    unsafe { Rc::from_raw(T::ptr_from_raw(raw, size)) }
}

pub(crate) fn checked_size<T: ?Sized + Embed>(builder: &impl Emplace<T>) -> usize {
    let size = builder.size();
    assert!(
        size % T::ALIGN == 0,
        "embed: builder declared a size that is not a multiple of the alignment"
    );
    size
}
