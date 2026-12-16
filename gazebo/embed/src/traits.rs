/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::mem;
use std::panic::RefUnwindSafe;
use std::panic::UnwindSafe;

use crate::__private::ThinArcVTable;

/// A type whose values can be laid out inline in memory that something else sizes and owns.
///
/// Implemented for every `Sized` type (a value embeds as itself), for `str` and `[T]`, for the
/// types this crate provides, and for every struct the [`embed`](crate::embed) macro generates.
/// A value of an unsized implementor is reached only by reference; it is created by an
/// [`Emplace<Self>`] implementation writing it into memory of the size that builder asked for.
///
/// # Safety
///
/// - `Align` must be zero-sized, and `align_of::<Align>()` must equal `align_of_val(v)` for every
///   value `v` of this type.
/// - `ptr_from_raw(ptr, size)` must return a pointer whose `size_of_val` is exactly `size`, for
///   every `size` that an `Emplace<Self>` implementation can return.
/// - `THIN_ARC_VTABLE` must be left at its default.
pub unsafe trait Embed {
    /// A zero-sized type with the alignment of every value of this type. Alignment is all it
    /// adds to a struct that holds one as a field: it implements every auto trait, so it never
    /// takes one away from that struct, which is `Send` only if all its fields are. Build it
    /// from [`AlignOf`] and tuples of it.
    type Align: Send + Sync + Unpin + UnwindSafe + RefUnwindSafe;

    /// The owned builder a value of this type is conventionally built from (`Vec<T>` for `[T]`,
    /// `String` for `str`, the generated `FooBuilder` for a generated `Foo`).
    ///
    /// Only a convention: anything implementing [`Emplace<Self>`] builds a value just as well.
    /// Generated builders use it as the default type of their dynamic fields.
    type Builder: Emplace<Self>;

    /// The alignment of every value of this type.
    const ALIGN: usize = mem::align_of::<Self::Align>();

    /// What a [`ThinArc`](crate::ThinArc) allocation of this type carries for the handles that
    /// have forgotten the type. Only this crate and its macros set it.
    #[doc(hidden)]
    const THIN_ARC_VTABLE: &'static ThinArcVTable = &ThinArcVTable::plain::<Self>();

    /// A pointer to the value occupying exactly `size` bytes at `ptr`.
    ///
    /// Pointer arithmetic only: an implementation derives the result from `ptr` and `size` and
    /// never reads the bytes, which need not be initialized. A type whose pointer metadata could
    /// only be recovered by reading the bytes is therefore not embeddable; that is why a slice of
    /// zero-sized elements embeds as empty rather than carrying a length.
    ///
    /// # Safety
    ///
    /// `ptr` must be aligned to `ALIGN`, and `size` must be a size an `Emplace<Self>` produced
    /// (in particular a multiple of `ALIGN`). The result is valid to dereference only once those
    /// bytes hold an initialized value.
    unsafe fn ptr_from_raw(ptr: *const u8, size: usize) -> *const Self;
}

/// A builder for a value of the embeddable type `T`: knows how many bytes the value will occupy,
/// and writes it there.
///
/// One value type has many builders: `[T]` can be emplaced from a `Vec<T>`, an array, a borrowed
/// slice of `Clone` elements or an exact-size iterator ([`FromIter`](crate::FromIter)). Choosing
/// the builder is how a caller avoids an intermediate allocation.
///
/// # Safety
///
/// - `size` must return a multiple of `T::ALIGN`, and the same value every time it is called on
///   the same builder.
/// - `emplace` must initialize exactly `size()` bytes starting at `dst` with a valid value of `T`,
///   such that `T::ptr_from_raw(dst, size())` points at it, and must return `size()`. If it
///   panics instead, it must leave no half-initialized value that anything would later read or
///   drop; leaking what was written is acceptable.
pub unsafe trait Emplace<T: ?Sized + Embed> {
    /// The number of bytes the value will occupy; a multiple of `T::ALIGN`.
    ///
    /// Panics if the value would be too large to embed (sizes are stored as `u32`).
    fn size(&self) -> usize;

    /// Writes the value into `dst` and returns the number of bytes written, which is `size()`.
    ///
    /// # Safety
    ///
    /// `dst` must be valid for writes of `size()` bytes and aligned to `T::ALIGN`.
    unsafe fn emplace(self, dst: *mut u8) -> usize;
}

/// An embeddable type whose values' total size can be read back out of their bytes.
///
/// True of every generated struct, of [`DynSlice`](crate::DynSlice) and of the maps; not of `[T]`
/// or `str`, which store nothing but their elements. Thin pointers to a value, which have no room
/// for the size, need this to rebuild the wide pointer.
///
/// # Safety
///
/// `size_at(ptr)` must return the `size` that the value at `ptr` was emplaced with.
pub unsafe trait SelfDescribing: Embed {
    /// The size of the value at `ptr`.
    ///
    /// # Safety
    ///
    /// `ptr` must point at an initialized value of this type.
    unsafe fn size_at(ptr: *const u8) -> usize;
}

/// A zero-sized type with the alignment of `T` and nothing else about it: `Send`, `Sync`,
/// `Unpin`, `UnwindSafe` and `RefUnwindSafe` whatever `T` is. The [`Embed::Align`] of a sized
/// type, and what every other one is built from, so that a value's auto traits are decided by
/// its fields alone.
#[repr(transparent)]
pub struct AlignOf<T> {
    _align: [T; 0],
}

// SAFETY: holds no data.
unsafe impl<T> Send for AlignOf<T> {}
// SAFETY: holds no data.
unsafe impl<T> Sync for AlignOf<T> {}
impl<T> Unpin for AlignOf<T> {}
impl<T> UnwindSafe for AlignOf<T> {}
impl<T> RefUnwindSafe for AlignOf<T> {}

// SAFETY: a sized value is laid out as itself.
unsafe impl<T> Embed for T {
    type Align = AlignOf<T>;
    type Builder = T;

    #[inline]
    unsafe fn ptr_from_raw(ptr: *const u8, size: usize) -> *const T {
        debug_assert_eq!(size, mem::size_of::<T>());
        ptr.cast()
    }
}

// SAFETY: writes exactly `size_of::<T>()` bytes holding `self`.
unsafe impl<T> Emplace<T> for T {
    #[inline]
    fn size(&self) -> usize {
        mem::size_of::<T>()
    }

    #[inline]
    unsafe fn emplace(self, dst: *mut u8) -> usize {
        unsafe { dst.cast::<T>().write(self) };
        mem::size_of::<T>()
    }
}

// SAFETY: a sized value's size is a constant.
unsafe impl<T> SelfDescribing for T {
    #[inline]
    unsafe fn size_at(_ptr: *const u8) -> usize {
        mem::size_of::<T>()
    }
}

/// A type that is `#[repr(transparent)]` over [`Inner`](Self::Inner): a pointer to one is a
/// pointer to the other.
///
/// Derive it: `#[derive(Transparent)]` checks the `repr`. The trait has no methods, so
/// implementing it gives nobody a way to make a value or to take one apart.
///
/// # Safety
///
/// The type is `#[repr(transparent)]` over `Inner`.
pub unsafe trait Transparent {
    /// The type this one wraps.
    type Inner: ?Sized;
}
