/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! `[T]` and `str` as embeddable types, and their builders.

use std::mem;
use std::ptr;

use mini_map::MiniMutInsertionSet;
use mini_vec::MiniBoxSlice;
use mini_vec::MiniVec;

use crate::__private::write_exact;
use crate::AlignOf;
use crate::Embed;
use crate::Emplace;

// SAFETY: a slice's size is its element count times the element size; `ptr_from_raw` inverts
// that. The count of zero-sized elements could not be recovered, so only the empty slice of them
// can be built (`slice_size`), and the empty slice is what reads back.
unsafe impl<T> Embed for [T] {
    type Align = AlignOf<T>;
    type Builder = Vec<T>;

    #[inline]
    unsafe fn ptr_from_raw(ptr: *const u8, size: usize) -> *const [T] {
        let len = if mem::size_of::<T>() == 0 {
            debug_assert_eq!(size, 0);
            0
        } else {
            debug_assert_eq!(size % mem::size_of::<T>(), 0);
            size / mem::size_of::<T>()
        };
        ptr::slice_from_raw_parts(ptr.cast::<T>(), len)
    }
}

// SAFETY: a `str`'s size is its byte length.
unsafe impl Embed for str {
    type Align = AlignOf<u8>;
    type Builder = String;

    #[cfg(feature = "pagable_dep")]
    const THIN_ARC_VTABLE: &'static crate::__private::ThinArcVTable =
        crate::__private::ThinArcVTableOf::<str>::VTABLE;

    #[inline]
    unsafe fn ptr_from_raw(ptr: *const u8, size: usize) -> *const str {
        ptr::slice_from_raw_parts(ptr, size) as *const str
    }
}

/// The bytes a `[T]` of `len` elements embeds as. Panics if that is too large to embed, or if
/// `T` is zero-sized and `len` is not zero.
#[inline]
pub fn slice_size<T>(len: usize) -> usize {
    assert!(
        len == 0 || mem::size_of::<T>() != 0,
        "embed: a slice of zero-sized elements can only be embedded empty: its length is not stored"
    );
    len.checked_mul(mem::size_of::<T>())
        .filter(|size| *size <= u32::MAX as usize)
        .expect("embed: slice too large to embed")
}

// SAFETY: moves the elements out and leaves the vector empty, so nothing is dropped twice.
unsafe impl<T> Emplace<[T]> for Vec<T> {
    #[inline]
    fn size(&self) -> usize {
        slice_size::<T>(self.len())
    }

    #[inline]
    unsafe fn emplace(mut self, dst: *mut u8) -> usize {
        let len = self.len();
        unsafe {
            // Emptying first means a panic cannot double-drop; copying cannot panic anyway.
            self.set_len(0);
            ptr::copy_nonoverlapping(self.as_ptr(), dst.cast::<T>(), len);
        }
        len * mem::size_of::<T>()
    }
}

// SAFETY: as for `Vec`.
unsafe impl<T> Emplace<[T]> for Box<[T]> {
    #[inline]
    fn size(&self) -> usize {
        slice_size::<T>(self.len())
    }

    #[inline]
    unsafe fn emplace(self, dst: *mut u8) -> usize {
        unsafe { Emplace::<[T]>::emplace(self.into_vec(), dst) }
    }
}

// SAFETY: as for `Vec`; `into_vec` is a move of the elements.
unsafe impl<T> Emplace<[T]> for MiniVec<T> {
    #[inline]
    fn size(&self) -> usize {
        slice_size::<T>(self.len())
    }

    #[inline]
    unsafe fn emplace(self, dst: *mut u8) -> usize {
        unsafe { Emplace::<[T]>::emplace(self.into_vec(), dst) }
    }
}

// SAFETY: as for `Vec`.
unsafe impl<T> Emplace<[T]> for MiniBoxSlice<T> {
    #[inline]
    fn size(&self) -> usize {
        slice_size::<T>(self.len())
    }

    #[inline]
    unsafe fn emplace(self, dst: *mut u8) -> usize {
        unsafe { Emplace::<[T]>::emplace(self.into_vec(), dst) }
    }
}

// SAFETY: the set's exact-size `IntoIter` moves the elements out in insertion order;
// `write_exact` enforces the count.
unsafe impl<T> Emplace<[T]> for MiniMutInsertionSet<T> {
    #[inline]
    fn size(&self) -> usize {
        slice_size::<T>(self.len())
    }

    #[inline]
    unsafe fn emplace(self, dst: *mut u8) -> usize {
        unsafe { Emplace::<[T]>::emplace(FromIter::new(self.into_iter()), dst) }
    }
}

// SAFETY: moves the elements out of the forgotten array.
unsafe impl<T, const N: usize> Emplace<[T]> for [T; N] {
    #[inline]
    fn size(&self) -> usize {
        slice_size::<T>(N)
    }

    #[inline]
    unsafe fn emplace(self, dst: *mut u8) -> usize {
        let this = mem::ManuallyDrop::new(self);
        unsafe { ptr::copy_nonoverlapping(this.as_ptr(), dst.cast::<T>(), N) };
        N * mem::size_of::<T>()
    }
}

// SAFETY: writes a clone of every element; `write_exact` drops the clones made so far if one
// panics.
unsafe impl<T: Clone> Emplace<[T]> for &[T] {
    #[inline]
    fn size(&self) -> usize {
        slice_size::<T>(self.len())
    }

    #[inline]
    unsafe fn emplace(self, dst: *mut u8) -> usize {
        unsafe { write_exact(dst.cast::<T>(), self.len(), self.iter().cloned()) };
        mem::size_of_val(self)
    }
}

/// Emplaces a `[T]` from an [`ExactSizeIterator`] of `T`, with no intermediate collection.
///
/// The iterator's `len` is read once, when this is made, and trusted for the allocation size
/// only: yielding a different number of items is a panic, not an out-of-bounds write.
pub struct FromIter<I> {
    pub(crate) iter: I,
    pub(crate) len: usize,
}

impl<I: ExactSizeIterator> FromIter<I> {
    /// A builder of `iter.len()` elements.
    #[inline]
    pub fn new(iter: I) -> Self {
        let len = iter.len();
        FromIter { iter, len }
    }
}

// SAFETY: `size` is `len` elements; `write_exact` enforces that exactly that many are written.
unsafe impl<I: ExactSizeIterator> Emplace<[I::Item]> for FromIter<I> {
    #[inline]
    fn size(&self) -> usize {
        slice_size::<I::Item>(self.len)
    }

    #[inline]
    unsafe fn emplace(self, dst: *mut u8) -> usize {
        unsafe { write_exact(dst.cast::<I::Item>(), self.len, self.iter) };
        self.len * mem::size_of::<I::Item>()
    }
}

// SAFETY: the bytes of a `String` are valid UTF-8.
unsafe impl Emplace<str> for String {
    #[inline]
    fn size(&self) -> usize {
        slice_size::<u8>(self.len())
    }

    #[inline]
    unsafe fn emplace(self, dst: *mut u8) -> usize {
        unsafe { Emplace::<[u8]>::emplace(self.into_bytes(), dst) }
    }
}

// SAFETY: as for `String`.
unsafe impl Emplace<str> for Box<str> {
    #[inline]
    fn size(&self) -> usize {
        slice_size::<u8>(self.len())
    }

    #[inline]
    unsafe fn emplace(self, dst: *mut u8) -> usize {
        unsafe { Emplace::<str>::emplace(self.into_string(), dst) }
    }
}

// SAFETY: a byte copy of valid UTF-8.
unsafe impl Emplace<str> for &str {
    #[inline]
    fn size(&self) -> usize {
        slice_size::<u8>(self.len())
    }

    #[inline]
    unsafe fn emplace(self, dst: *mut u8) -> usize {
        unsafe { ptr::copy_nonoverlapping(self.as_ptr(), dst, self.len()) };
        self.len()
    }
}
