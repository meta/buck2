/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

/// Makes an unsized newtype over `[T]` embeddable: it embeds exactly as the `[T]` does and is
/// built from its owned counterpart, and so can be a field, a [`DynSlice`](crate::DynSlice)
/// element or a [`ThinArc`](crate::ThinArc) value.
///
/// `slice_newtype!(Bytes, u8, BytesBuf)` makes `Bytes` embed as `[u8]`. It requires both to be
/// [`Transparent`](crate::Transparent), `Bytes` over `[u8]` and `BytesBuf` over `Vec<u8>`,
/// directly or through other such newtypes: derive it on each. A builder reads and moves the
/// elements through those wrappers, so nothing of the invoker's runs between sizing a value and
/// filling it. The invariants `Bytes` keeps about its contents are preserved because every
/// builder starts from a `BytesBuf`, which keeps them too. A newtype that keeps nothing about
/// its contents can name `Vec<u8>` as its owned counterpart.
#[macro_export]
macro_rules! slice_newtype {
    ($t:ty, $elem:ty, $owned:ty) => {
        const _: () = $crate::__private::assert_slice_newtype::<$elem, $t>();

        // SAFETY: `$t` is `repr(transparent)` over `[$elem]`, asserted above.
        unsafe impl $crate::Embed for $t {
            type Align = $crate::AlignOf<$elem>;
            type Builder = $owned;

            #[inline]
            unsafe fn ptr_from_raw(ptr: *const u8, size: usize) -> *const Self {
                unsafe { <[$elem] as $crate::Embed>::ptr_from_raw(ptr, size) as *const Self }
            }
        }

        // SAFETY: moves the elements of a valid value, counted and taken the same way.
        unsafe impl $crate::Emplace<$t> for $owned {
            #[inline]
            fn size(&self) -> usize {
                $crate::__private::slice_size::<$elem>(
                    $crate::__private::SliceBuf::<$elem>::as_slice(self).len(),
                )
            }

            #[inline]
            unsafe fn emplace(self, dst: *mut u8) -> usize {
                let elems = $crate::__private::SliceBuf::<$elem>::into_vec(self);
                unsafe { $crate::Emplace::<[$elem]>::emplace(elems, dst) }
            }
        }
    };
}
