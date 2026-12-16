/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! `mini_map`'s fixed maps as embeddable types.

use std::fmt;
use std::fmt::Debug;
use std::hash::Hash;
use std::hash::Hasher;
use std::marker::PhantomData;
use std::mem;
use std::mem::MaybeUninit;
use std::ops::Deref;
use std::ptr;
use std::ptr::NonNull;

use allocative::Allocative;
use mini_map::Equivalent;
use mini_map::Hashed;
use mini_map::MiniFixedInsertionMap;
use mini_map::MiniFixedSortedMap;
use mini_map::MiniMutInsertionMap;
use mini_map::fixed_insertion_map;
use mini_map::fixed_insertion_map::MiniFixedInsertionMapView;

use crate::__private::next_end;
use crate::__private::round_up;
use crate::__private::total_size;
use crate::AlignOf;
use crate::Embed;
use crate::Emplace;
use crate::SelfDescribing;

/// An embedded [`MiniFixedInsertionMap`]: the same entries, hashes, index and order, laid out
/// inside a larger value instead of in an allocation of their own.
///
/// Read through [`view`](Self::view), which is the fixed map's whole read API; the common lookups
/// are forwarded here. Built from a [`MiniMutInsertionMap`] or [`MiniFixedInsertionMap`] (the
/// entries move, nothing is rehashed), or from an iterator of pre-hashed, unique entries wrapped in
/// [`UniqueHashed`].
#[repr(C)]
pub struct InsertionMap<K, V> {
    _align: (AlignOf<u32>, AlignOf<K>, AlignOf<V>, AlignOf<usize>),
    _marker: PhantomData<(K, V)>,
    tail: [MaybeUninit<u8>],
}

const HEADER: usize = mem::size_of::<u32>();

impl<K, V> InsertionMap<K, V> {
    /// Where the map's own bytes start: after the count, at the map's alignment.
    const MAP: usize = round_up(HEADER, <Self as Embed>::ALIGN);

    #[inline]
    fn base(&self) -> *const u8 {
        self as *const Self as *const u8
    }

    #[inline]
    fn map_ptr(&self) -> NonNull<u8> {
        // SAFETY: `self` is a reference, so its address is non-null.
        unsafe { NonNull::new_unchecked(self.base().add(Self::MAP) as *mut u8) }
    }

    #[inline]
    fn map_ptr_mut(&mut self) -> NonNull<u8> {
        let base = self as *mut Self as *mut u8;
        // SAFETY: `base` comes from the exclusive borrow and `MAP` is inside the allocation
        // (or one-past for an empty map), so the pointer is non-null and permits writes.
        unsafe { NonNull::new_unchecked(base.add(Self::MAP)) }
    }

    /// The size of an embedded map of `len` entries.
    fn size_for(len: usize) -> usize {
        let layout = fixed_insertion_map::layout_of::<K, V>(len);
        debug_assert!(layout.align() <= <Self as Embed>::ALIGN);
        let end = next_end(Self::MAP, 1, layout.size());
        total_size(end, <Self as Embed>::ALIGN)
    }

    /// Number of entries.
    #[inline]
    pub fn len(&self) -> usize {
        // SAFETY: an emplaced value starts with its `u32` count.
        unsafe { self.base().cast::<u32>().read() as usize }
    }

    /// Whether there are no entries.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The map, through `mini_map`'s borrowed view.
    #[inline]
    pub fn view(&self) -> MiniFixedInsertionMapView<'_, K, V> {
        // SAFETY: the bytes at `MAP` were written by `init` for `len` entries and live as long
        // as `self`.
        unsafe { MiniFixedInsertionMapView::from_raw(self.map_ptr(), self.len()) }
    }

    /// Look up a key whose hash has already been computed.
    #[inline]
    pub fn get_hashed<Q>(&self, key: Hashed<&Q>) -> Option<&V>
    where
        Q: ?Sized + Equivalent<K>,
    {
        self.view().get_hashed(key)
    }

    /// Look up a key.
    #[inline]
    pub fn get<Q>(&self, key: &Q) -> Option<&V>
    where
        Q: ?Sized + Hash + Equivalent<K>,
    {
        self.view().get(key)
    }

    /// Whether the key is present.
    #[inline]
    pub fn contains_key<Q>(&self, key: &Q) -> bool
    where
        Q: ?Sized + Hash + Equivalent<K>,
    {
        self.view().contains_key(key)
    }

    /// The entry at a position.
    #[inline]
    pub fn get_index(&self, index: usize) -> Option<(&K, &V)> {
        self.view().get_index(index)
    }

    /// The position of a key.
    #[inline]
    pub fn get_index_of<Q>(&self, key: &Q) -> Option<usize>
    where
        Q: ?Sized + Hash + Equivalent<K>,
    {
        self.view().get_index_of(key)
    }

    /// The entries, in order.
    #[inline]
    pub fn iter(&self) -> fixed_insertion_map::iter::Iter<'_, K, V> {
        self.view().iter()
    }

    /// The keys, in order.
    #[inline]
    pub fn keys(&self) -> fixed_insertion_map::iter::Keys<'_, K, V> {
        self.view().keys()
    }

    /// The values, in order.
    #[inline]
    pub fn values(&self) -> fixed_insertion_map::iter::Values<'_, K, V> {
        self.view().values()
    }
}

impl<K, V> Drop for InsertionMap<K, V> {
    fn drop(&mut self) {
        let len = self.len();
        // SAFETY: the entries are initialized and owned by this map, dropped once through
        // a pointer derived from the exclusive borrow.
        unsafe { fixed_insertion_map::drop_in_place::<K, V>(self.map_ptr_mut(), len) }
    }
}

// SAFETY: `_align` covers the count, the keys, the values and the map's header word, which is
// everything `layout_of` aligns to; the tail is at offset 0 so the metadata is the size.
unsafe impl<K, V> Embed for InsertionMap<K, V> {
    type Align = (AlignOf<u32>, AlignOf<K>, AlignOf<V>, AlignOf<usize>);
    type Builder = MiniMutInsertionMap<K, V>;

    #[inline]
    unsafe fn ptr_from_raw(ptr: *const u8, size: usize) -> *const Self {
        ptr::slice_from_raw_parts(ptr, size) as *const Self
    }
}

// SAFETY: the size is a function of the stored count.
unsafe impl<K, V> SelfDescribing for InsertionMap<K, V> {
    unsafe fn size_at(ptr: *const u8) -> usize {
        Self::size_for(unsafe { ptr.cast::<u32>().read() } as usize)
    }
}

/// Writes an embedded map of `len` pre-hashed, unique entries.
///
/// # Safety
///
/// `dst` must be valid for `InsertionMap::<K, V>::size_for(len)` bytes; `entries` must yield
/// `len` items with distinct keys.
unsafe fn write_map<K, V>(
    dst: *mut u8,
    len: usize,
    entries: impl ExactSizeIterator<Item = (Hashed<K>, V)>,
) -> usize {
    unsafe {
        dst.cast::<u32>().write(len as u32);
        let map = NonNull::new_unchecked(dst.add(InsertionMap::<K, V>::MAP));
        fixed_insertion_map::init(map, entries);
    }
    InsertionMap::<K, V>::size_for(len)
}

// SAFETY: the entries move into the embedded map; keys are unique because they came from a map.
unsafe impl<K, V> Emplace<InsertionMap<K, V>> for MiniMutInsertionMap<K, V> {
    fn size(&self) -> usize {
        InsertionMap::<K, V>::size_for(self.len())
    }

    unsafe fn emplace(self, dst: *mut u8) -> usize {
        let len = self.len();
        unsafe { write_map(dst, len, self.into_iter_hashed()) }
    }
}

// SAFETY: as for the mutable map.
unsafe impl<K, V> Emplace<InsertionMap<K, V>> for MiniFixedInsertionMap<K, V> {
    fn size(&self) -> usize {
        InsertionMap::<K, V>::size_for(self.len())
    }

    unsafe fn emplace(self, dst: *mut u8) -> usize {
        let len = self.len();
        unsafe { write_map(dst, len, self.into_iter_hashed()) }
    }
}

// SAFETY: a copy of a map with the same layout.
unsafe impl<K: Clone, V: Clone> Emplace<InsertionMap<K, V>> for &InsertionMap<K, V> {
    fn size(&self) -> usize {
        mem::size_of_val(*self)
    }

    unsafe fn emplace(self, dst: *mut u8) -> usize {
        let view = self.view();
        unsafe {
            write_map(
                dst,
                view.len(),
                view.iter_hashed().map(|(k, v)| (k.cloned(), v.clone())),
            )
        }
    }
}

/// An exact-size iterator of pre-hashed entries whose keys the caller vouches are distinct, as a
/// builder for the maps.
///
/// Building through a mutable map instead costs an allocation but checks uniqueness; this is for
/// callers that already know (entries copied out of another map, keys from a set).
pub struct UniqueHashed<I>(I);

impl<I> UniqueHashed<I> {
    /// Wraps the iterator.
    ///
    /// # Safety
    ///
    /// No two items may have equal keys; `len()` must be accurate. A duplicate key is stored,
    /// iterated, and found by lookup or not depending on which copy the index sees first.
    pub unsafe fn new(iter: I) -> Self {
        UniqueHashed(iter)
    }
}

// SAFETY: the caller promised unique keys and an accurate length; `init` panics if the count is
// off rather than writing out of bounds.
unsafe impl<K, V, I: ExactSizeIterator<Item = (Hashed<K>, V)>> Emplace<InsertionMap<K, V>>
    for UniqueHashed<I>
{
    fn size(&self) -> usize {
        InsertionMap::<K, V>::size_for(self.0.len())
    }

    unsafe fn emplace(self, dst: *mut u8) -> usize {
        let len = self.0.len();
        unsafe { write_map(dst, len, self.0) }
    }
}

impl<K: Debug, V: Debug> Debug for InsertionMap<K, V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

impl<K: PartialEq, V: PartialEq> PartialEq for InsertionMap<K, V> {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.iter().eq(other.iter())
    }
}

impl<K: Eq, V: Eq> Eq for InsertionMap<K, V> {}

impl<K: Hash, V: Hash> Hash for InsertionMap<K, V> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_usize(self.len());
        for (k, v) in self.iter() {
            k.hash(state);
            v.hash(state);
        }
    }
}

impl<K, V> Allocative for InsertionMap<K, V> {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut allocative::Visitor<'b>) {
        visitor.enter_self(self).exit();
    }
}

/// An embedded [`MiniFixedSortedMap`]: an [`InsertionMap`] whose entries are in ascending key
/// order, so positions are ranks and its iteration order, `==` and `Hash` are functions of the
/// contents.
///
/// Derefs to [`InsertionMap`] for the read API. Built from a [`MiniMutInsertionMap`] (sorted on
/// the way in) or a [`MiniFixedSortedMap`].
#[repr(transparent)]
pub struct SortedMap<K, V>(InsertionMap<K, V>);

impl<K, V> Deref for SortedMap<K, V> {
    type Target = InsertionMap<K, V>;

    #[inline]
    fn deref(&self) -> &InsertionMap<K, V> {
        &self.0
    }
}

// SAFETY: a transparent wrapper over `InsertionMap`.
unsafe impl<K: Ord, V> Embed for SortedMap<K, V> {
    type Align = <InsertionMap<K, V> as Embed>::Align;
    type Builder = MiniMutInsertionMap<K, V>;

    #[inline]
    unsafe fn ptr_from_raw(ptr: *const u8, size: usize) -> *const Self {
        unsafe { InsertionMap::<K, V>::ptr_from_raw(ptr, size) as *const Self }
    }
}

// SAFETY: as for `InsertionMap`.
unsafe impl<K: Ord, V> SelfDescribing for SortedMap<K, V> {
    unsafe fn size_at(ptr: *const u8) -> usize {
        unsafe { InsertionMap::<K, V>::size_at(ptr) }
    }
}

// SAFETY: the entries are sorted before they move into the embedded map.
unsafe impl<K: Ord, V> Emplace<SortedMap<K, V>> for MiniMutInsertionMap<K, V> {
    fn size(&self) -> usize {
        InsertionMap::<K, V>::size_for(self.len())
    }

    unsafe fn emplace(mut self, dst: *mut u8) -> usize {
        self.sort_keys();
        let len = self.len();
        unsafe { write_map(dst, len, self.into_iter_hashed()) }
    }
}

// SAFETY: already sorted.
unsafe impl<K: Ord, V> Emplace<SortedMap<K, V>> for MiniFixedSortedMap<K, V> {
    fn size(&self) -> usize {
        InsertionMap::<K, V>::size_for(self.len())
    }

    unsafe fn emplace(self, dst: *mut u8) -> usize {
        let len = self.len();
        unsafe { write_map(dst, len, self.into_iter_hashed()) }
    }
}

// SAFETY: a copy of a map with the same layout and order.
unsafe impl<K: Ord + Clone, V: Clone> Emplace<SortedMap<K, V>> for &SortedMap<K, V> {
    fn size(&self) -> usize {
        mem::size_of_val(*self)
    }

    unsafe fn emplace(self, dst: *mut u8) -> usize {
        unsafe { Emplace::<InsertionMap<K, V>>::emplace(&self.0, dst) }
    }
}

impl<K: Debug, V: Debug> Debug for SortedMap<K, V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl<K: PartialEq, V: PartialEq> PartialEq for SortedMap<K, V> {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl<K: Eq, V: Eq> Eq for SortedMap<K, V> {}

impl<K: Hash, V: Hash> Hash for SortedMap<K, V> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.hash(state)
    }
}

impl<K, V> Allocative for SortedMap<K, V> {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut allocative::Visitor<'b>) {
        visitor.enter_self(self).exit();
    }
}
