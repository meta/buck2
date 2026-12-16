/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! Helpers for macro-generated code. Not part of the public API.

use std::marker::PhantomData;
use std::mem;
use std::mem::ManuallyDrop;
use std::ptr;

pub use allocative;

use crate::Embed;
use crate::Transparent;
pub use crate::slice::slice_size;
pub use crate::thin_arc::VTable as ThinArcVTable;

/// Round `x` up to a multiple of `align`, a power of two. Must not overflow, which holds for
/// anything read back out of an emplaced value (offsets are `u32`).
//
// TODO(jtbraun): this is `x + Layout::padding_needed_for`; use that once it is stable.
#[inline(always)]
pub const fn round_up(x: usize, align: usize) -> usize {
    debug_assert!(align.is_power_of_two());
    (x + align - 1) & !(align - 1)
}

/// The end offset of a field of `size` bytes placed at the first `align`ed offset at or after
/// `end`. Panics instead of overflowing; this is the construction-time arithmetic.
#[inline]
pub fn next_end(end: usize, align: usize, size: usize) -> usize {
    debug_assert!(align.is_power_of_two());
    let start = end
        .checked_add(align - 1)
        .expect("embed: value size overflows")
        & !(align - 1);
    start
        .checked_add(size)
        .expect("embed: value size overflows")
}

/// The total size of a value whose last byte of data is at `end`, checked against the offset
/// width.
#[inline]
pub fn total_size(end: usize, align: usize) -> usize {
    let total = next_end(end, align, 0);
    assert!(
        total <= u32::MAX as usize,
        "embed: value of {total} bytes exceeds the 4 GiB an embedded value can hold"
    );
    total
}

/// Writes `len` elements from `iter` to `dst`, panicking if `iter` yields any other number. If
/// `iter` panics, or yields too few, the elements written so far are dropped.
///
/// # Safety
///
/// `dst` must be valid for writes of `len` elements.
pub unsafe fn write_exact<T>(dst: *mut T, len: usize, mut iter: impl Iterator<Item = T>) {
    struct Guard<T> {
        dst: *mut T,
        written: usize,
    }
    impl<T> Drop for Guard<T> {
        fn drop(&mut self) {
            // SAFETY: the first `written` elements are initialized and nothing else owns them.
            unsafe { ptr::drop_in_place(ptr::slice_from_raw_parts_mut(self.dst, self.written)) }
        }
    }
    let mut guard = Guard { dst, written: 0 };
    // `len` sizes the destination; the iterator is never trusted to stop on its own.
    for i in 0..len {
        let Some(item) = iter.next() else {
            panic!("embed: iterator yielded fewer than its {len} items");
        };
        // SAFETY: `i < len`.
        unsafe { dst.add(i).write(item) };
        guard.written = i + 1;
    }
    assert!(
        iter.next().is_none(),
        "embed: iterator yielded more than its {len} items"
    );
    mem::forget(guard);
}

/// Runs `f` when dropped, unless [`defuse`](Self::defuse)d first. Emplace code arms one after each
/// field it writes, so a panic while writing a later field drops the earlier ones instead of
/// leaking them. Defusing is the normal path and costs nothing.
pub struct Guard<F: FnOnce()>(Option<F>);

impl<F: FnOnce()> Guard<F> {
    #[inline(always)]
    pub fn new(f: F) -> Self {
        Guard(Some(f))
    }

    #[inline(always)]
    pub fn defuse(mut self) {
        self.0 = None;
    }
}

impl<F: FnOnce()> Drop for Guard<F> {
    #[inline(always)]
    fn drop(&mut self) {
        if let Some(f) = self.0.take() {
            f()
        }
    }
}

/// Every `Sized` type. Exists for its diagnostic: generated code checks each field without
/// `#[embed]` against it, so that the likely mistake, an embeddable type in a field that is
/// missing the attribute, is reported as such rather than as a pile of `Sized` errors.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not `Sized`, but its field has no `#[embed]`",
    label = "if `{Self}` is an embeddable type, mark the field `#[embed]` to lay it out in the tail"
)]
pub trait StaticField {}

#[diagnostic::do_not_recommend]
impl<T> StaticField for T {}

/// A type that is `str` underneath: `str`, or [`Transparent`] over one that is.
///
/// `str_newtype!` checks at compile time that its newtype is one, which is what lets it cast
/// between a pointer to the newtype and a pointer to a `str`. Not for use outside that macro.
///
/// # Safety
///
/// A pointer to a value of the type is a pointer to a `str`.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not known to be a newtype over `str`",
    label = "derive `embed::Transparent` on it, as a `#[repr(transparent)]` newtype over `str`"
)]
pub unsafe trait StrNewtype {}

// SAFETY: it is one.
unsafe impl StrNewtype for str {}

// SAFETY: `repr(transparent)` over a type a pointer to which is a pointer to a `str`.
unsafe impl<T: ?Sized + Transparent> StrNewtype for T where T::Inner: StrNewtype {}

/// Compiles only for a [`StrNewtype`]. `str_newtype!` calls it on its newtype.
pub const fn assert_str_newtype<T: ?Sized + StrNewtype>() {}

/// An owned string this crate reads without running its owner's code: a `String`, a
/// `CompactString` with the `compact_str` feature, or [`Transparent`] over one that is.
///
/// `str_newtype!` reads its newtype's owned counterpart through this, so that the string it
/// sizes an allocation for is the string it then copies in. Not for use outside that macro.
///
/// # Safety
///
/// `as_str` returns the same string every time it is called on one value.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not known to be a newtype over `String`",
    label = "derive `embed::Transparent` on it, as a `#[repr(transparent)]` newtype over `String`"
)]
pub unsafe trait StrBuf {
    fn as_str(&self) -> &str;
}

// SAFETY: the string it holds.
unsafe impl StrBuf for String {
    #[inline]
    fn as_str(&self) -> &str {
        self
    }
}

// SAFETY: the string it holds.
#[cfg(feature = "compact_str")]
unsafe impl StrBuf for compact_str::CompactString {
    #[inline]
    fn as_str(&self) -> &str {
        self.as_str()
    }
}

// SAFETY: the string of the one value it wraps.
unsafe impl<T: Transparent> StrBuf for T
where
    T::Inner: StrBuf + Sized,
{
    #[inline]
    fn as_str(&self) -> &str {
        // SAFETY: `T` is `repr(transparent)` over `T::Inner`.
        let inner = unsafe { &*ptr::from_ref(self).cast::<T::Inner>() };
        inner.as_str()
    }
}

/// `ThinArcVTableOf::<T>::VTABLE` is the vtable a `ThinArc` allocation of `T` carries: the one
/// with paging hooks if `T` is known, where the constant is named, to be `ThinArcPagable`, and
/// the plain one otherwise. An inherent constant is found before a trait's, so the paging one
/// wins whenever its bounds hold. `#[embed]` names it in a struct's `Embed` impl, with
/// [`PlainThinArcVTable`] in scope.
/// Not for use outside that macro.
pub struct ThinArcVTableOf<T: ?Sized>(PhantomData<T>);

/// See [`ThinArcVTableOf`].
pub trait PlainThinArcVTable {
    /// The vtable without paging hooks.
    const VTABLE: &'static ThinArcVTable;
}

impl<T: ?Sized + Embed> PlainThinArcVTable for ThinArcVTableOf<T> {
    const VTABLE: &'static ThinArcVTable = &ThinArcVTable::plain::<T>();
}

/// A type that is `[E]` underneath: `[E]`, or [`Transparent`] over one that is.
///
/// `slice_newtype!` checks at compile time that its newtype is one, which is what lets it cast
/// between a pointer to the newtype and a pointer to an `[E]`. Not for use outside that macro.
///
/// # Safety
///
/// A pointer to a value of the type is a pointer to an `[E]`.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not known to be a newtype over `[{E}]`",
    label = "derive `embed::Transparent` on it, as a `#[repr(transparent)]` newtype over `[{E}]`"
)]
pub unsafe trait SliceNewtype<E> {}

// SAFETY: it is one.
unsafe impl<E> SliceNewtype<E> for [E] {}

// SAFETY: `repr(transparent)` over a type a pointer to which is a pointer to an `[E]`.
unsafe impl<E, T: ?Sized + Transparent> SliceNewtype<E> for T where T::Inner: SliceNewtype<E> {}

/// Compiles only for a [`SliceNewtype`]. `slice_newtype!` calls it on its newtype.
pub const fn assert_slice_newtype<E, T: ?Sized + SliceNewtype<E>>() {}

/// An owned slice this crate reads and takes apart without running its owner's code: a
/// `Vec<E>`, or [`Transparent`] over one that is.
///
/// `slice_newtype!` reads its newtype's owned counterpart through this, so that the elements
/// it sizes an allocation for are the elements it then moves in. Not for use outside that
/// macro.
///
/// # Safety
///
/// `as_slice` returns the same elements every time it is called on one value, and `into_vec`
/// returns those elements.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not known to be a newtype over `Vec<{E}>`",
    label = "derive `embed::Transparent` on it, as a `#[repr(transparent)]` newtype over `Vec<{E}>`"
)]
pub unsafe trait SliceBuf<E>: Sized {
    fn as_slice(&self) -> &[E];
    fn into_vec(self) -> Vec<E>;
}

// SAFETY: the elements it holds.
unsafe impl<E> SliceBuf<E> for Vec<E> {
    #[inline]
    fn as_slice(&self) -> &[E] {
        self
    }

    #[inline]
    fn into_vec(self) -> Vec<E> {
        self
    }
}

// SAFETY: the elements of the one value it wraps.
unsafe impl<E, T: Transparent> SliceBuf<E> for T
where
    T::Inner: SliceBuf<E>,
{
    #[inline]
    fn as_slice(&self) -> &[E] {
        // SAFETY: `T` is `repr(transparent)` over `T::Inner`.
        let inner = unsafe { &*ptr::from_ref(self).cast::<T::Inner>() };
        inner.as_slice()
    }

    #[inline]
    fn into_vec(self) -> Vec<E> {
        let this = ManuallyDrop::new(self);
        // SAFETY: `T` is `repr(transparent)` over `T::Inner`, and the value is not used again.
        let inner = unsafe { ptr::from_ref::<T>(&this).cast::<T::Inner>().read() };
        inner.into_vec()
    }
}
