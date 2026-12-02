/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! Two parallel slices of one length as one embeddable value.

use std::fmt;
use std::fmt::Debug;
use std::hash::Hash;
use std::hash::Hasher;
use std::iter::Zip;
use std::marker::PhantomData;
use std::mem;
use std::mem::MaybeUninit;
use std::ptr;
use std::slice;

use allocative::Allocative;
use allocative::Key;
use mini_map::MiniMutInsertionSet;

use crate::__private::next_end;
use crate::__private::round_up;
use crate::__private::total_size;
use crate::AlignOf;
use crate::Embed;
use crate::Emplace;
use crate::FromIter;
use crate::SelfDescribing;

/// `len` pairs `(A, B)` stored as a slice of `A`s followed by a slice of `B`s, so that neither
/// element type pads the other, laid out inside a larger value.
///
/// Built from a `Vec<(A, B)>`, a pair of equally long `Vec`s, or an exact-size iterator of pairs
/// in [`FromIter`]; a container that keeps its halves apart implements [`Emplace`] for it by
/// handing over the pairs the same way.
#[repr(C)]
pub struct Slice2<A, B> {
    _align: (AlignOf<u32>, AlignOf<A>, AlignOf<B>),
    _marker: PhantomData<(A, B)>,
    tail: [MaybeUninit<u8>],
}

const HEADER: usize = mem::size_of::<u32>();

impl<A, B> Slice2<A, B> {
    /// Where the `A`s start: after the count, at their alignment.
    const A: usize = round_up(HEADER, mem::align_of::<A>());

    /// Where the `B`s start, after `len` `A`s. Offsets read back out of an emplaced value cannot
    /// overflow.
    #[inline]
    fn b_offset(len: usize) -> usize {
        round_up(Self::A + len * mem::size_of::<A>(), mem::align_of::<B>())
    }

    /// The size of an embedded value of `len` pairs; what an [`Emplace`] for it returns.
    pub fn size_for(len: usize) -> usize {
        // The stored count is a `u32`; the size limit does not bound it for zero-sized pairs.
        assert!(len <= u32::MAX as usize, "embed: slice too large to embed");
        let a_end = next_end(
            HEADER,
            mem::align_of::<A>(),
            len.checked_mul(mem::size_of::<A>())
                .expect("embed: slice too large to embed"),
        );
        let b_end = next_end(
            a_end,
            mem::align_of::<B>(),
            len.checked_mul(mem::size_of::<B>())
                .expect("embed: slice too large to embed"),
        );
        total_size(b_end, <Self as Embed>::ALIGN)
    }

    #[inline]
    fn base(&self) -> *const u8 {
        self as *const Self as *const u8
    }

    /// The value's bytes for writing: derived from `&mut self`, as a pointer cast up from `&self`
    /// may not be written through.
    #[inline]
    fn base_mut(&mut self) -> *mut u8 {
        self as *mut Self as *mut u8
    }

    /// Number of pairs.
    #[inline]
    pub fn len(&self) -> usize {
        // SAFETY: an emplaced value starts with its `u32` count.
        unsafe { self.base().cast::<u32>().read() as usize }
    }

    /// Whether there are no pairs.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    fn a_ptr(&self) -> *const A {
        // SAFETY: `A` is within the value, which is at least `size_for(len)` bytes.
        unsafe { self.base().add(Self::A).cast() }
    }

    #[inline]
    fn b_ptr(&self) -> *const B {
        // SAFETY: as for `a_ptr`.
        unsafe { self.base().add(Self::b_offset(self.len())).cast() }
    }

    /// The first elements of the pairs.
    #[inline]
    pub fn a(&self) -> &[A] {
        // SAFETY: `len` `A`s were written at `A` by the emplace that built the value.
        unsafe { slice::from_raw_parts(self.a_ptr(), self.len()) }
    }

    /// The second elements of the pairs.
    #[inline]
    pub fn b(&self) -> &[B] {
        // SAFETY: `len` `B`s were written at `b_offset(len)` by the emplace that built the value.
        unsafe { slice::from_raw_parts(self.b_ptr(), self.len()) }
    }

    /// Both halves, mutably.
    #[inline]
    fn both_mut(&mut self) -> (&mut [A], &mut [B]) {
        let len = self.len();
        let base = self.base_mut();
        // SAFETY: `len` `A`s and `B`s were written at these offsets by the emplace that built
        // the value, the two ranges are disjoint, and `&mut self` is the only reference.
        unsafe {
            (
                slice::from_raw_parts_mut(base.add(Self::A).cast::<A>(), len),
                slice::from_raw_parts_mut(base.add(Self::b_offset(len)).cast::<B>(), len),
            )
        }
    }

    /// The pair at `index`.
    #[inline]
    pub fn get(&self, index: usize) -> Option<(&A, &B)> {
        Some((self.a().get(index)?, self.b().get(index)?))
    }

    /// The pairs in order.
    #[inline]
    pub fn iter(&self) -> Zip<slice::Iter<'_, A>, slice::Iter<'_, B>> {
        self.a().iter().zip(self.b())
    }
}

impl<A, B> Drop for Slice2<A, B> {
    fn drop(&mut self) {
        let (a, b) = self.both_mut();
        // SAFETY: the elements are initialized and owned by this value, dropped once.
        unsafe {
            ptr::drop_in_place(a);
            ptr::drop_in_place(b);
        }
    }
}

// SAFETY: `_align` covers the count and both element types; the tail is at offset 0 so the
// metadata is the size.
unsafe impl<A, B> Embed for Slice2<A, B> {
    type Align = (AlignOf<u32>, AlignOf<A>, AlignOf<B>);
    type Builder = Vec<(A, B)>;

    #[inline]
    unsafe fn ptr_from_raw(ptr: *const u8, size: usize) -> *const Self {
        ptr::slice_from_raw_parts(ptr, size) as *const Self
    }
}

// SAFETY: the size is a function of the stored count.
unsafe impl<A, B> SelfDescribing for Slice2<A, B> {
    unsafe fn size_at(ptr: *const u8) -> usize {
        Self::size_for(unsafe { ptr.cast::<u32>().read() } as usize)
    }
}

/// Writes `len` pairs from `iter`, panicking if it yields any other number. If `iter` panics,
/// or yields too few, the pairs written so far are dropped.
///
/// # Safety
///
/// `dst` must be valid for writes of `Slice2::<A, B>::size_for(len)` bytes and aligned to the
/// value's alignment.
unsafe fn write_pairs<A, B>(
    dst: *mut u8,
    len: usize,
    mut iter: impl Iterator<Item = (A, B)>,
) -> usize {
    struct Guard<A, B> {
        a: *mut A,
        b: *mut B,
        written: usize,
    }
    impl<A, B> Drop for Guard<A, B> {
        fn drop(&mut self) {
            // SAFETY: the first `written` pairs are initialized and nothing else owns them.
            unsafe {
                ptr::drop_in_place(ptr::slice_from_raw_parts_mut(self.a, self.written));
                ptr::drop_in_place(ptr::slice_from_raw_parts_mut(self.b, self.written));
            }
        }
    }

    let size = Slice2::<A, B>::size_for(len);
    // SAFETY: the caller sized `dst` for `len` pairs, which puts the count, the `A`s and the
    // `B`s inside it at the offsets `size_for` computed.
    let (a, b) = unsafe {
        dst.cast::<u32>().write(len as u32);
        (
            dst.add(Slice2::<A, B>::A).cast::<A>(),
            dst.add(Slice2::<A, B>::b_offset(len)).cast::<B>(),
        )
    };
    let mut guard = Guard { a, b, written: 0 };
    // `len` sizes the destination; the iterator is never trusted to stop on its own.
    for i in 0..len {
        let Some((x, y)) = iter.next() else {
            panic!("embed: iterator yielded fewer than its {len} items");
        };
        // SAFETY: `i < len`.
        unsafe {
            a.add(i).write(x);
            b.add(i).write(y);
        }
        guard.written = i + 1;
    }
    assert!(
        iter.next().is_none(),
        "embed: iterator yielded more than its {len} items"
    );
    mem::forget(guard);
    size
}

// SAFETY: `size` is `len()` pairs; `write_pairs` writes exactly that many.
unsafe impl<A, B> Emplace<Slice2<A, B>> for Vec<(A, B)> {
    #[inline]
    fn size(&self) -> usize {
        Slice2::<A, B>::size_for(self.len())
    }

    #[inline]
    unsafe fn emplace(self, dst: *mut u8) -> usize {
        let len = self.len();
        unsafe { write_pairs(dst, len, self.into_iter()) }
    }
}

// SAFETY: the halves must be equally long, checked when sized; each is moved out whole and the
// vector left empty, so nothing is dropped twice.
unsafe impl<A, B> Emplace<Slice2<A, B>> for (Vec<A>, Vec<B>) {
    #[inline]
    fn size(&self) -> usize {
        assert_eq!(
            self.0.len(),
            self.1.len(),
            "embed: the halves of a `Slice2` must be equally long"
        );
        Slice2::<A, B>::size_for(self.0.len())
    }

    #[inline]
    unsafe fn emplace(self, dst: *mut u8) -> usize {
        let (mut a, mut b) = self;
        let len = a.len();
        assert_eq!(len, b.len());
        let size = Slice2::<A, B>::size_for(len);
        // SAFETY: `dst` holds `size` bytes, laid out as `size_for` computed. Emptying the
        // vectors first means a panic cannot double-drop; copying cannot panic anyway.
        unsafe {
            a.set_len(0);
            b.set_len(0);
            dst.cast::<u32>().write(len as u32);
            ptr::copy_nonoverlapping(a.as_ptr(), dst.add(Slice2::<A, B>::A).cast::<A>(), len);
            ptr::copy_nonoverlapping(
                b.as_ptr(),
                dst.add(Slice2::<A, B>::b_offset(len)).cast::<B>(),
                len,
            );
        }
        size
    }
}

// SAFETY: `size` is `len` pairs; `write_pairs` enforces that exactly that many are written.
unsafe impl<A, B, I: ExactSizeIterator<Item = (A, B)>> Emplace<Slice2<A, B>> for FromIter<I> {
    #[inline]
    fn size(&self) -> usize {
        Slice2::<A, B>::size_for(self.len)
    }

    #[inline]
    unsafe fn emplace(self, dst: *mut u8) -> usize {
        unsafe { write_pairs(dst, self.len, self.iter) }
    }
}

// SAFETY: as for `FromIter`, over the set's exact-size `IntoIter`.
unsafe impl<A, B> Emplace<Slice2<A, B>> for MiniMutInsertionSet<(A, B)> {
    #[inline]
    fn size(&self) -> usize {
        Slice2::<A, B>::size_for(self.len())
    }

    #[inline]
    unsafe fn emplace(self, dst: *mut u8) -> usize {
        let len = self.len();
        unsafe { write_pairs(dst, len, self.into_iter()) }
    }
}

// SAFETY: writes a clone of every pair; `write_pairs` drops the clones made so far if one
// panics.
unsafe impl<A: Clone, B: Clone> Emplace<Slice2<A, B>> for &Slice2<A, B> {
    #[inline]
    fn size(&self) -> usize {
        mem::size_of_val(*self)
    }

    #[inline]
    unsafe fn emplace(self, dst: *mut u8) -> usize {
        let len = self.len();
        unsafe { write_pairs(dst, len, self.iter().map(|(a, b)| (a.clone(), b.clone()))) }
    }
}

impl<A: Debug, B: Debug> Debug for Slice2<A, B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

impl<A: PartialEq, B: PartialEq> PartialEq for Slice2<A, B> {
    fn eq(&self, other: &Self) -> bool {
        self.a() == other.a() && self.b() == other.b()
    }
}

impl<A: Eq, B: Eq> Eq for Slice2<A, B> {}

impl<A: Hash, B: Hash> Hash for Slice2<A, B> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_usize(self.len());
        for (a, b) in self.iter() {
            a.hash(state);
            b.hash(state);
        }
    }
}

impl<A: Allocative, B: Allocative> Allocative for Slice2<A, B> {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut allocative::Visitor<'b>) {
        let mut visitor = visitor.enter_self(self);
        visitor.visit_field(Key::new("a"), self.a());
        visitor.visit_field(Key::new("b"), self.b());
        visitor.exit();
    }
}
