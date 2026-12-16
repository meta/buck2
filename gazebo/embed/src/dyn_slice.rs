/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::cmp::Ordering;
use std::fmt;
use std::fmt::Debug;
use std::hash::Hash;
use std::hash::Hasher;
use std::marker::PhantomData;
use std::mem;
use std::mem::MaybeUninit;
use std::ops::Index;
use std::ops::Range;
use std::ptr;

use allocative::Allocative;

use crate::__private::next_end;
use crate::__private::round_up;
use crate::__private::total_size;
use crate::AlignOf;
use crate::Embed;
use crate::Emplace;
use crate::SelfDescribing;

/// A slice whose elements are unsized: `DynSlice<str>` is a list of strings with no per-string
/// allocation, `DynSlice<Foo>` a list of embedded structs.
///
/// Rust's `[T]` needs `T: Sized`; this is the `[T]` for everything else. Elements are stored end
/// to end behind a count and one `u32` end offset per element, so an element costs four bytes on
/// top of its own size and is reached in O(1).
///
/// Built from a `Vec` (or borrowed slice) of builders for the elements, one [`Emplace<T>`] each.
/// Iterators cannot build one: the element sizes are needed before any element is written.
#[repr(C)]
pub struct DynSlice<T: ?Sized + Embed> {
    _align: (AlignOf<u32>, T::Align),
    _marker: PhantomData<T>,
    tail: [MaybeUninit<u8>],
}

const HEADER: usize = mem::size_of::<u32>();

impl<T: ?Sized + Embed> DynSlice<T> {
    #[inline]
    fn base(&self) -> *const u8 {
        self as *const Self as *const u8
    }

    #[inline]
    fn base_mut(&mut self) -> *mut u8 {
        self as *mut Self as *mut u8
    }

    /// The offset of the end table.
    const ENDS: usize = HEADER;

    /// Number of elements.
    #[inline]
    pub fn len(&self) -> usize {
        // SAFETY: an emplaced value starts with its `u32` count.
        unsafe { self.base().cast::<u32>().read() as usize }
    }

    /// Whether there are no elements.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The end offsets of the elements.
    #[inline]
    fn ends(&self) -> &[u32] {
        // SAFETY: `len` `u32`s follow the count, 4-aligned because `_align` includes `[u32; 0]`.
        unsafe {
            &*ptr::slice_from_raw_parts(self.base().add(Self::ENDS).cast::<u32>(), self.len())
        }
    }

    /// Where the data of element `i` starts, given the slice length and end table.
    #[inline]
    fn start(len: usize, ends: &[u32], i: usize) -> usize {
        let prev = if i == 0 {
            Self::ENDS + len * mem::size_of::<u32>()
        } else {
            ends[i - 1] as usize
        };
        round_up(prev, T::ALIGN)
    }

    /// The `i`th element, if there is one.
    #[inline]
    pub fn get(&self, i: usize) -> Option<&T> {
        let ends = self.ends();
        let end = *ends.get(i)? as usize;
        let start = Self::start(ends.len(), ends, i);
        // SAFETY: element `i` was emplaced at `[start, end)`.
        unsafe { Some(&*T::ptr_from_raw(self.base().add(start), end - start)) }
    }

    /// The `i`th element, mutably, if there is one.
    #[inline]
    pub fn get_mut(&mut self, i: usize) -> Option<&mut T> {
        let ends = self.ends();
        let end = *ends.get(i)? as usize;
        let start = Self::start(ends.len(), ends, i);
        // SAFETY: as in `get`; `&mut self` makes the access exclusive.
        unsafe { Some(&mut *(T::ptr_from_raw(self.base_mut().add(start), end - start) as *mut T)) }
    }

    /// The elements in order.
    #[inline]
    pub fn iter(&self) -> DynSliceIter<'_, T> {
        let ends = self.ends();
        DynSliceIter {
            slice: self,
            ends,
            range: 0..ends.len(),
        }
    }

    /// The first element, if any.
    #[inline]
    pub fn first(&self) -> Option<&T> {
        self.get(0)
    }

    /// The last element, if any.
    #[inline]
    pub fn last(&self) -> Option<&T> {
        self.get(self.len().checked_sub(1)?)
    }

    /// Binary search by a comparator, as [`slice::binary_search_by`]: the elements must be
    /// sorted consistently with `f`.
    pub fn binary_search_by<'a, F>(&'a self, mut f: F) -> Result<usize, usize>
    where
        F: FnMut(&'a T) -> Ordering,
    {
        let ends = self.ends();
        let (mut lo, mut hi) = (0, ends.len());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            match f(self.element(ends, mid)) {
                Ordering::Less => lo = mid + 1,
                Ordering::Greater => hi = mid,
                Ordering::Equal => return Ok(mid),
            }
        }
        Err(lo)
    }

    /// Binary search for an element, as [`slice::binary_search`]: the elements must be sorted.
    pub fn binary_search(&self, x: &T) -> Result<usize, usize>
    where
        T: Ord,
    {
        self.binary_search_by(|e| e.cmp(x))
    }

    /// The index of the first element for which `pred` is false, as
    /// [`slice::partition_point`]: `pred` must be true for a prefix and false for the rest.
    pub fn partition_point<'a, P>(&'a self, mut pred: P) -> usize
    where
        P: FnMut(&'a T) -> bool,
    {
        let ends = self.ends();
        let (mut lo, mut hi) = (0, ends.len());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if pred(self.element(ends, mid)) {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    /// Element `i`, given the end table already read.
    #[inline]
    fn element<'a>(&'a self, ends: &[u32], i: usize) -> &'a T {
        let end = ends[i] as usize;
        let start = Self::start(ends.len(), ends, i);
        // SAFETY: element `i` was emplaced at `[start, end)`.
        unsafe { &*T::ptr_from_raw(self.base().add(start), end - start) }
    }
}

impl<T: ?Sized + Embed> Index<usize> for DynSlice<T> {
    type Output = T;

    #[inline]
    fn index(&self, i: usize) -> &T {
        self.get(i).expect("index out of bounds")
    }
}

impl<'a, T: ?Sized + Embed> IntoIterator for &'a DynSlice<T> {
    type Item = &'a T;
    type IntoIter = DynSliceIter<'a, T>;

    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// The elements of a [`DynSlice`] in order, from [`DynSlice::iter`].
pub struct DynSliceIter<'a, T: ?Sized + Embed> {
    slice: &'a DynSlice<T>,
    ends: &'a [u32],
    /// The indices not yet yielded.
    range: Range<usize>,
}

impl<'a, T: ?Sized + Embed> Iterator for DynSliceIter<'a, T> {
    type Item = &'a T;

    #[inline]
    fn next(&mut self) -> Option<&'a T> {
        let i = self.range.next()?;
        Some(self.slice.element(self.ends, i))
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.range.size_hint()
    }
}

impl<T: ?Sized + Embed> DoubleEndedIterator for DynSliceIter<'_, T> {
    #[inline]
    fn next_back(&mut self) -> Option<Self::Item> {
        let i = self.range.next_back()?;
        Some(self.slice.element(self.ends, i))
    }
}

impl<T: ?Sized + Embed> ExactSizeIterator for DynSliceIter<'_, T> {}

impl<T: ?Sized + Embed> Drop for DynSlice<T> {
    fn drop(&mut self) {
        let len = self.len();
        let base = self.base_mut();
        // SAFETY: the initialized end table precedes every element and is not modified by drop.
        let ends = unsafe { &*ptr::slice_from_raw_parts(base.add(Self::ENDS).cast::<u32>(), len) };
        for i in 0..len {
            let end = ends[i] as usize;
            let start = Self::start(len, ends, i);
            // SAFETY: each element is initialized, owned, and disjoint from `ends`; `base`
            // comes from the exclusive borrow, so dropping an element may mutate its bytes.
            unsafe { ptr::drop_in_place(T::ptr_from_raw(base.add(start), end - start) as *mut T) }
        }
    }
}

// SAFETY: the alignment is the max of the table's and the elements'; the tail starts at offset 0,
// so the metadata is the size itself.
unsafe impl<T: ?Sized + Embed> Embed for DynSlice<T> {
    type Align = (AlignOf<u32>, T::Align);
    type Builder = Vec<T::Builder>;

    #[inline]
    unsafe fn ptr_from_raw(ptr: *const u8, size: usize) -> *const Self {
        ptr::slice_from_raw_parts(ptr, size) as *const Self
    }
}

// SAFETY: the count and the last end offset are stored.
unsafe impl<T: ?Sized + Embed> SelfDescribing for DynSlice<T> {
    unsafe fn size_at(ptr: *const u8) -> usize {
        unsafe {
            let len = ptr.cast::<u32>().read() as usize;
            let end = if len == 0 {
                HEADER
            } else {
                ptr.add(Self::ENDS).cast::<u32>().add(len - 1).read() as usize
            };
            round_up(end, Self::ALIGN)
        }
    }
}

/// The size of a `DynSlice<T>` whose elements have the given sizes.
fn dyn_slice_size<T: ?Sized + Embed>(len: usize, sizes: impl Iterator<Item = usize>) -> usize {
    let mut end = next_end(
        HEADER,
        1,
        len.checked_mul(HEADER).expect("embed: slice too large"),
    );
    for size in sizes {
        end = next_end(end, T::ALIGN, size);
    }
    total_size(end, <DynSlice<T>>::ALIGN)
}

/// Writes a `DynSlice<T>` of `len` elements built by `builders`.
///
/// # Safety
///
/// `dst` must be valid for `dyn_slice_size` bytes of the same builders; `builders` must yield
/// exactly `len` items.
unsafe fn write_dyn_slice<T: ?Sized + Embed, B: Emplace<T>>(
    dst: *mut u8,
    len: usize,
    builders: impl Iterator<Item = B>,
) -> usize {
    /// Drops the elements written so far if a later one panics.
    struct Guard<T: ?Sized + Embed> {
        dst: *mut u8,
        len: usize,
        count: usize,
        _marker: PhantomData<T>,
    }
    impl<T: ?Sized + Embed> Drop for Guard<T> {
        fn drop(&mut self) {
            // SAFETY: the first `count` elements are initialized and their ends are written.
            unsafe {
                let ends =
                    &*ptr::slice_from_raw_parts(self.dst.add(HEADER).cast::<u32>(), self.count);
                for i in 0..self.count {
                    let end = ends[i] as usize;
                    let start = DynSlice::<T>::start(self.len, ends, i);
                    ptr::drop_in_place(T::ptr_from_raw(self.dst.add(start), end - start) as *mut T);
                }
            }
        }
    }

    unsafe {
        dst.cast::<u32>().write(len as u32);
        let ends = dst.add(HEADER).cast::<u32>();
        let mut end = HEADER + len * HEADER;
        let mut guard = Guard::<T> {
            dst,
            len,
            count: 0,
            _marker: PhantomData,
        };
        for b in builders {
            let count = guard.count;
            assert!(
                count < len,
                "embed: builder iterator yielded more than its {len} items"
            );
            let start = round_up(end, T::ALIGN);
            end = start + b.emplace(dst.add(start));
            ends.add(count).write(end as u32);
            guard.count = count + 1;
        }
        assert_eq!(
            guard.count, len,
            "embed: builder iterator yielded fewer than its {len} items"
        );
        mem::forget(guard);
        round_up(end, <DynSlice<T>>::ALIGN)
    }
}

// SAFETY: `size` and `emplace` walk the same builders in the same order.
unsafe impl<T: ?Sized + Embed, B: Emplace<T>> Emplace<DynSlice<T>> for Vec<B> {
    fn size(&self) -> usize {
        dyn_slice_size::<T>(self.len(), self.iter().map(|b| b.size()))
    }

    unsafe fn emplace(self, dst: *mut u8) -> usize {
        let len = self.len();
        unsafe { write_dyn_slice::<T, B>(dst, len, self.into_iter()) }
    }
}

// SAFETY: as for `Vec<B>`.
unsafe impl<'a, T: ?Sized + Embed, B> Emplace<DynSlice<T>> for &'a [B]
where
    &'a B: Emplace<T>,
{
    fn size(&self) -> usize {
        dyn_slice_size::<T>(self.len(), self.iter().map(|b| b.size()))
    }

    unsafe fn emplace(self, dst: *mut u8) -> usize {
        unsafe { write_dyn_slice::<T, &'a B>(dst, self.len(), self.iter()) }
    }
}

// SAFETY: a copy, element by element, of a slice with the same layout.
unsafe impl<'a, T: ?Sized + Embed> Emplace<DynSlice<T>> for &'a DynSlice<T>
where
    &'a T: Emplace<T>,
{
    fn size(&self) -> usize {
        mem::size_of_val(*self)
    }

    unsafe fn emplace(self, dst: *mut u8) -> usize {
        unsafe { write_dyn_slice::<T, &'a T>(dst, self.len(), self.iter()) }
    }
}

impl<T: ?Sized + Embed + Debug> Debug for DynSlice<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

impl<T: ?Sized + Embed + PartialEq> PartialEq for DynSlice<T> {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.iter().eq(other.iter())
    }
}

impl<T: ?Sized + Embed + Eq> Eq for DynSlice<T> {}

impl<T: ?Sized + Embed + Hash> Hash for DynSlice<T> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_usize(self.len());
        for x in self.iter() {
            x.hash(state);
        }
    }
}

impl<T: ?Sized + Embed> Allocative for DynSlice<T> {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut allocative::Visitor<'b>) {
        visitor.enter_self(self).exit();
    }
}
