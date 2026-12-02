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
use std::hash::Hash;
use std::hash::Hasher;
use std::marker::PhantomData;
use std::mem;
use std::ops::Deref;
use std::ops::Range;

use allocative::Allocative;
use dupe::Dupe;
use embed::DynSlice;
use embed::Embed;
use embed::Emplace;
use embed::ThinArc;
use embed::embed;
use embed::pagable::ErasedThinArc;
use embed::pagable::PagableEmbedDeserialize;
use embed::pagable::ThinArcPagable;
use pagable::Pagable;
use pagable::PagableDeserialize;
use pagable::PagableDeserializer;
use pagable::PagableSerialize;
use pagable::PagableSerializer;
use serde::Serialize;
use strong_hash::StrongHash;

use crate::arc_str::string_like::StringInside;

/// The allocation behind a [`PackedStringSlice`]: every entry's tag, then every entry's string.
///
/// The bounds are on the struct so that its allocations carry paging hooks, which the erased
/// handles of [`PackedStr`] need.
#[embed(derive(Debug, PartialEq, Eq, Hash, Allocative, Pagable))]
struct PackedStrings<T: ?Sized + PackedString, Tag: PackedTag> {
    tags: [Tag],
    strings: DynSlice<T>,
}

impl<T: ?Sized + PackedString, Tag: PackedTag> PackedStrings<T, Tag> {
    /// The tag of entry `i`. A zero-sized tag is stored as nothing (an embedded slice has no
    /// length of its own, so a slice of them can only be empty) and is made back up here.
    #[inline]
    fn tag_at(&self, i: usize) -> Tag {
        if mem::size_of::<Tag>() == 0 {
            assert!(i < self.strings().len(), "index out of bounds");
            // SAFETY: a zero-sized `Copy` type has no bytes, so this is a copy of the value that
            // was pushed for this entry, whatever bit pattern one asks for.
            unsafe { mem::zeroed() }
        } else {
            self.tags()[i]
        }
    }
}

/// A sorted, immutable, refcount-shared list of `(string, tag)` pairs.
///
/// One allocation holding the tags and then the strings end to end, behind a one-word handle; an
/// empty slice holds nothing at all. A memory-compact replacement for `Arc<[(SomeString, Tag)]>`
/// / `SortedSet<ArcS<...>>` when entries are short and the collection is constructed once.
///
/// `T` is the typed view of each string entry (defaulting to `str`). All strings stored in the
/// slice must be valid `T`s; this is enforced at the builder API except for the `_unchecked`
/// escape hatches. A zero-sized `Tag` (the default) is stored as nothing at all.
///
/// A sorted string set that is part of a larger embedded value is a `DynSlice<T>` searched
/// with [`sorted_prefix_range`], with [`PackedStr::from_within`] for long-lived handles to its
/// entries.
#[derive(Allocative, Pagable)]
#[allocative(bound = "")]
#[pagable(bound = "")]
pub struct PackedStringSlice<T: ?Sized + PackedString = str, Tag: PackedTag = ()> {
    /// The allocation's handle: slices sharing one page out once and page back in sharing it.
    inner: Option<ThinArc<PackedStrings<T, Tag>>>,
}

impl<T: ?Sized + PackedString, Tag: PackedTag> Clone for PackedStringSlice<T, Tag> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<T: ?Sized + PackedString, Tag: PackedTag> Dupe for PackedStringSlice<T, Tag> {}

/// Trait alias for the bounds [`PackedStringSlice`] requires of its tag type.
/// Implemented automatically for any `Copy + Allocative + Pagable` type that can be shared
/// between threads.
pub trait PackedTag: Copy + Allocative + Pagable + Send + Sync + 'static {}
impl<T: Copy + Allocative + Pagable + Send + Sync + 'static> PackedTag for T {}

/// Trait alias for the bounds [`PackedStringSlice`] requires of its string type: a string
/// newtype that pages, so that the slice's one allocation pages by identity.
pub trait PackedString:
    StringInside
    + Embed
    + Allocative
    + PagableSerialize
    + for<'de> PagableEmbedDeserialize<'de>
    + Send
    + Sync
    + 'static
{
}
impl<
    T: ?Sized
        + StringInside
        + Embed
        + Allocative
        + PagableSerialize
        + for<'de> PagableEmbedDeserialize<'de>
        + Send
        + Sync
        + 'static,
> PackedString for T
{
}

impl<T: ?Sized + PackedString + Eq, Tag: PackedTag + Eq> PartialEq for PackedStringSlice<T, Tag> {
    fn eq(&self, other: &Self) -> bool {
        self.inner == other.inner
    }
}

impl<T: ?Sized + PackedString + Eq, Tag: PackedTag + Eq> Eq for PackedStringSlice<T, Tag> {}

impl<T: ?Sized + PackedString + Hash, Tag: PackedTag + Hash> Hash for PackedStringSlice<T, Tag> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.inner.hash(state);
    }
}

impl<T: ?Sized + PackedString + fmt::Debug, Tag: PackedTag + fmt::Debug> fmt::Debug
    for PackedStringSlice<T, Tag>
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.iter_with_tag()).finish()
    }
}

impl<T: ?Sized + PackedString, Tag: PackedTag> Default for PackedStringSlice<T, Tag> {
    fn default() -> Self {
        Self::empty()
    }
}

impl<T: ?Sized + PackedString, Tag: PackedTag> PackedStringSlice<T, Tag> {
    pub fn empty() -> Self {
        Self { inner: None }
    }

    #[inline]
    fn inner(&self) -> &PackedStrings<T, Tag> {
        self.inner.as_ref().expect("index out of bounds")
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.inner.as_ref().map_or(0, |p| p.strings().len())
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn get(&self, i: usize) -> &T {
        &self.inner().strings()[i]
    }

    #[inline]
    pub fn get_tag(&self, i: usize) -> Tag {
        self.inner().tag_at(i)
    }

    /// Iterate `(value, tag)` pairs, in sorted order.
    pub fn iter_with_tag(
        &self,
    ) -> impl DoubleEndedIterator<Item = (&T, Tag)> + ExactSizeIterator + '_ {
        let p = self.inner.as_deref();
        (0..self.len()).map(move |i| {
            let p = p.expect("non-empty");
            (&p.strings()[i], p.tag_at(i))
        })
    }

    /// Iterate just the typed values, in sorted order.
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &T> + ExactSizeIterator + '_ {
        (0..self.len()).map(|i| self.get(i))
    }

    /// Binary search for `key`. Entries must be sorted (which is guaranteed by
    /// construction via [`PackedStringSliceBuilder::sort_and_build`]).
    pub fn binary_search(&self, key: &T) -> Result<usize, usize> {
        match &self.inner {
            None => Err(0),
            Some(p) => p
                .strings()
                .binary_search_by(|x| T::as_str(x).cmp(T::as_str(key))),
        }
    }

    pub fn contains(&self, key: &T) -> bool {
        self.binary_search(key).is_ok()
    }

    /// The tag of the entry equal to `key`, if there is one. Entries must be sorted.
    pub fn lookup(&self, key: &T) -> Option<Tag> {
        self.binary_search(key).ok().map(|i| self.get_tag(i))
    }

    /// Range of indices whose string starts with `prefix`. Empty range if no
    /// entries match. Entries must be sorted.
    pub fn prefix_range(&self, prefix: &str) -> Range<usize> {
        match &self.inner {
            None => 0..0,
            Some(p) => sorted_prefix_range(p.strings(), prefix),
        }
    }

    /// Construct a long-lived [`PackedStr<T>`] view of entry `i`. The handle
    /// shares the allocation with this slice; cloning the handle bumps the
    /// shared refcount only.
    pub fn get_handle(&self, i: usize) -> PackedStr<T> {
        let p = self.inner.as_ref().expect("index out of bounds");
        PackedStr::from_within(p, &p.strings()[i])
    }
}

/// The indices of the entries of `sorted`, which must be sorted by string content, that start
/// with `prefix`; an empty range if none do.
///
/// Takes a raw `&str` because a prefix is not necessarily itself a valid `T` (e.g. `"src/"` is
/// a prefix into a `PackageRelativePath` but is not itself one).
pub fn sorted_prefix_range<T: ?Sized + StringInside + Embed>(
    sorted: &DynSlice<T>,
    prefix: &str,
) -> Range<usize> {
    let lower = sorted.partition_point(|x| T::as_str(x) < prefix);
    let upper = sorted.partition_point(|x| {
        let x = T::as_str(x);
        x < prefix || x.starts_with(prefix)
    });
    lower..upper
}

/// Long-lived view of a single string inside an embedded value: an entry of a
/// [`PackedStringSlice`], or any `T` reachable from a [`ThinArc`]. Stack size is one thin
/// pointer + two `u32`s = 16 bytes on 64-bit (matches `ArcS<T>`).
///
/// Cloning is a single refcount bump on the shared allocation; no per-string
/// allocation. As a tradeoff, any live `PackedStr` keeps the entire originating
/// allocation alive.
#[derive(Allocative)]
#[allocative(bound = "")]
pub struct PackedStr<T: ?Sized + StringInside = str> {
    owner: ErasedThinArc,
    start: u32,
    end: u32,
    _phantom: PhantomData<*const T>,
}

// SAFETY: Same reasoning as `ArcS<T>`. The contained `ErasedThinArc` is
// `Send`/`Sync` and the `T`-cast on `Deref` is layout-only (no shared mutable
// state introduced).
unsafe impl<T: ?Sized + StringInside + Send + Sync> Send for PackedStr<T> {}
unsafe impl<T: ?Sized + StringInside + Send + Sync> Sync for PackedStr<T> {}

impl<T: ?Sized + StringInside> Clone for PackedStr<T> {
    fn clone(&self) -> Self {
        Self {
            owner: self.owner.dupe(),
            start: self.start,
            end: self.end,
            _phantom: PhantomData,
        }
    }
}

impl<T: ?Sized + StringInside> Dupe for PackedStr<T> {}

impl<T: ?Sized + StringInside> PackedStr<T> {
    #[inline]
    pub fn as_str(&self) -> &str {
        // SAFETY: `start..end` is a `str` of the owner's value, which is immutable.
        unsafe {
            let bytes = self
                .owner
                .bytes(self.start as usize, (self.end - self.start) as usize);
            std::str::from_utf8_unchecked(bytes)
        }
    }

    /// Construct a standalone handle whose allocation holds only this
    /// string. Useful when there is no enclosing value to share an allocation with.
    pub fn new(s: &T) -> Self {
        let s = T::as_str(s);
        let owned: ThinArc<str> = ThinArc::new(s);
        Self {
            owner: ThinArc::erase_pagable(owned),
            start: 0,
            end: u32::try_from(s.len()).expect("a `ThinArc` value is under 4 GiB"),
            _phantom: PhantomData,
        }
    }

    /// A handle to `s`, which must be part of the value `owner` holds.
    pub fn from_within<O: ?Sized + ThinArcPagable>(owner: &ThinArc<O>, s: &T) -> Self {
        let s = T::as_str(s);
        let start = ThinArc::offset_of(owner, s.as_ptr()).expect("string is not inside the value");
        let end = start + s.len();
        assert!(
            end <= mem::size_of_val::<O>(owner),
            "string is not inside the value"
        );
        Self {
            owner: ThinArc::erase_pagable(owner.dupe()),
            start: u32::try_from(start).expect("a `ThinArc` value is under 4 GiB"),
            end: u32::try_from(end).expect("a `ThinArc` value is under 4 GiB"),
            _phantom: PhantomData,
        }
    }
}

/// The owner's handle and the range within it: a handle pages back in as a handle into the
/// same allocation as every other handle to it.
impl<T: ?Sized + StringInside> PagableSerialize for PackedStr<T> {
    fn pagable_serialize(&self, serializer: &mut dyn PagableSerializer) -> pagable::Result<()> {
        self.owner.pagable_serialize(serializer)?;
        self.start.pagable_serialize(serializer)?;
        self.end.pagable_serialize(serializer)
    }
}

impl<'de, T: ?Sized + StringInside> PagableDeserialize<'de> for PackedStr<T> {
    fn pagable_deserialize<D: PagableDeserializer<'de> + ?Sized>(
        deserializer: &mut D,
    ) -> pagable::Result<Self> {
        let owner = ErasedThinArc::pagable_deserialize(deserializer)?;
        let start = u32::pagable_deserialize(deserializer)?;
        let end = u32::pagable_deserialize(deserializer)?;
        // `as_str` trusts the range, so check it against the owner once here.
        let in_bounds = start <= end && end as usize <= owner.payload_size();
        if !in_bounds {
            return Err(pagable::anyhow!(
                "`PackedStr` range {start}..{end} is outside its owner's {} bytes",
                owner.payload_size()
            ));
        }
        // SAFETY: in bounds; a `str`'s bytes are initialized and immutable, and the check
        // below rejects a range that does not hold one.
        let bytes = unsafe { owner.bytes(start as usize, (end - start) as usize) };
        std::str::from_utf8(bytes)?;
        Ok(Self {
            owner,
            start,
            end,
            _phantom: PhantomData,
        })
    }
}

// Intentionally no `Deserialize` impl: nothing deserializes these, and the only one
// possible would give each string a buffer of its own (`PackedStr::new`), hiding behind
// a derive the allocation this type is here to avoid.
impl<T: ?Sized + StringInside> Serialize for PackedStr<T> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<T: ?Sized + StringInside> Deref for PackedStr<T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &T {
        T::from_str(self.as_str())
    }
}

impl<T: ?Sized + StringInside> AsRef<T> for PackedStr<T> {
    #[inline]
    fn as_ref(&self) -> &T {
        self
    }
}

impl<T: ?Sized + StringInside> std::borrow::Borrow<T> for PackedStr<T> {
    #[inline]
    fn borrow(&self) -> &T {
        self
    }
}

impl<T: ?Sized + StringInside> PartialEq for PackedStr<T> {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl<T: ?Sized + StringInside> Eq for PackedStr<T> {}

impl<T: ?Sized + StringInside> Hash for PackedStr<T> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_str().hash(state);
    }
}

impl<T: ?Sized + StringInside> StrongHash for PackedStr<T> {
    fn strong_hash<H: Hasher>(&self, state: &mut H) {
        self.as_str().strong_hash(state);
    }
}

impl<T: ?Sized + StringInside> PartialOrd for PackedStr<T> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<T: ?Sized + StringInside> Ord for PackedStr<T> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.as_str().cmp(other.as_str())
    }
}

impl<T: ?Sized + StringInside + fmt::Display> fmt::Display for PackedStr<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&**self, f)
    }
}

impl<T: ?Sized + StringInside + fmt::Debug> fmt::Debug for PackedStr<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, f)
    }
}

/// Builder for [`PackedStringSlice`]. Accepts any number of `(value, tag)`
/// entries and produces a single `PackedStringSlice` at the end. `build_*`
/// performs one allocation total.
pub struct PackedStringSliceBuilder<T: ?Sized + PackedString = str, Tag: PackedTag = ()> {
    entries: Vec<(String, Tag)>,
    _phantom: PhantomData<*const T>,
}

impl<T: ?Sized + PackedString, Tag: PackedTag> Default for PackedStringSliceBuilder<T, Tag> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: ?Sized + PackedString, Tag: PackedTag> PackedStringSliceBuilder<T, Tag> {
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
            _phantom: PhantomData,
        }
    }

    pub fn with_capacity(cap: usize) -> Self {
        Self {
            entries: Vec::with_capacity(cap),
            _phantom: PhantomData,
        }
    }

    /// Push a typed value.
    pub fn push(&mut self, s: &T, tag: Tag) {
        self.entries.push((T::as_str(s).to_owned(), tag));
    }

    /// Push an owned `String`, avoiding a copy. Caller asserts validity as `T`.
    pub fn push_owned_unchecked(&mut self, s: String, tag: Tag) {
        self.entries.push((s, tag));
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn sort_and_build(mut self) -> PackedStringSlice<T, Tag>
    where
        for<'a> &'a T: Emplace<T>,
    {
        self.entries.sort_by(|(a, _), (b, _)| a.cmp(b));
        self.build_assumed_sorted()
    }

    /// Caller asserts the entries are already sorted by string content.
    pub fn build_sorted(self) -> PackedStringSlice<T, Tag>
    where
        for<'a> &'a T: Emplace<T>,
    {
        debug_assert!(self.entries.windows(2).all(|w| w[0].0 <= w[1].0));
        self.build_assumed_sorted()
    }

    fn build_assumed_sorted(self) -> PackedStringSlice<T, Tag>
    where
        for<'a> &'a T: Emplace<T>,
    {
        if self.entries.is_empty() {
            return PackedStringSlice::empty();
        }
        // A non-empty slice of zero-sized elements cannot be embedded; `tag_at` makes them back up.
        let tags = if mem::size_of::<Tag>() == 0 {
            Vec::new()
        } else {
            self.entries.iter().map(|(_, tag)| *tag).collect()
        };
        let inner: ThinArc<PackedStrings<T, Tag>> = PackedStringsBuilder {
            tags,
            strings: self
                .entries
                .iter()
                .map(|(s, _)| T::from_str(s))
                .collect::<Vec<&T>>(),
        }
        .into_thin_arc();
        PackedStringSlice { inner: Some(inner) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build(entries: &[(&str, u8)]) -> PackedStringSlice<str, u8> {
        let mut b: PackedStringSliceBuilder<str, u8> =
            PackedStringSliceBuilder::with_capacity(entries.len());
        for (s, t) in entries {
            b.push(s, *t);
        }
        b.sort_and_build()
    }

    #[test]
    fn test_empty() {
        let s: PackedStringSlice<str, u8> = PackedStringSlice::empty();
        assert_eq!(0, s.len());
        assert!(s.is_empty());
        assert_eq!(Err(0), s.binary_search("anything"));
        assert_eq!(0..0, s.prefix_range(""));
        assert_eq!(0..0, s.prefix_range("x"));
    }

    #[test]
    fn test_single() {
        let s = build(&[("hello", 7)]);
        assert_eq!(1, s.len());
        assert_eq!("hello", s.get(0));
        assert_eq!(7, s.get_tag(0));
        assert_eq!(Ok(0), s.binary_search("hello"));
        assert_eq!(Err(0), s.binary_search("a"));
        assert_eq!(Err(1), s.binary_search("z"));
    }

    #[test]
    fn test_iter_sorted() {
        let s = build(&[("banana", 2), ("apple", 1), ("cherry", 3)]);
        let v: Vec<_> = s.iter_with_tag().collect();
        assert_eq!(
            vec![("apple", 1), ("banana", 2), ("cherry", 3)],
            v,
            "iteration order should be sorted by string"
        );
    }

    #[test]
    fn test_binary_search() {
        let s = build(&[("a", 0), ("b", 0), ("d", 0), ("e", 0)]);
        assert_eq!(Ok(0), s.binary_search("a"));
        assert_eq!(Ok(1), s.binary_search("b"));
        assert_eq!(Err(2), s.binary_search("c"));
        assert_eq!(Ok(2), s.binary_search("d"));
        assert_eq!(Ok(3), s.binary_search("e"));
        assert_eq!(Err(4), s.binary_search("f"));
    }

    #[test]
    fn test_prefix_range() {
        let s = build(&[
            ("a/1", 0),
            ("a/2", 0),
            ("b/1", 0),
            ("b/2", 0),
            ("c/1", 0),
            ("c/2", 0),
        ]);
        let names = |r: Range<usize>| r.map(|i| s.get(i)).collect::<Vec<_>>();
        assert_eq!(vec!["a/1", "a/2"], names(s.prefix_range("a")));
        assert_eq!(vec!["b/1", "b/2"], names(s.prefix_range("b")));
        assert_eq!(vec!["c/1", "c/2"], names(s.prefix_range("c")));
        assert_eq!(Vec::<&str>::new(), names(s.prefix_range("d")));
        assert_eq!(vec!["a/1"], names(s.prefix_range("a/1")));
        let all = names(s.prefix_range(""));
        assert_eq!(6, all.len(), "empty prefix matches all entries");
    }

    #[test]
    fn test_handle_shares_bytes() {
        let s = build(&[("aaa", 1), ("bbbbbb", 2), ("cc", 3)]);
        let h0: PackedStr = s.get_handle(0);
        let h1: PackedStr = s.get_handle(1);
        let h2: PackedStr = s.get_handle(2);
        assert_eq!("aaa", h0.as_str());
        assert_eq!("bbbbbb", h1.as_str());
        assert_eq!("cc", h2.as_str());
        // Drop the slice; handles should still be valid because they share
        // refcount on the bytes buffer.
        drop(s);
        assert_eq!("aaa", h0.as_str());
        assert_eq!("bbbbbb", h1.as_str());
        assert_eq!("cc", h2.as_str());
    }

    /// A slice and handles into it page out as one allocation and page back in sharing one.
    ///
    /// A handle finds its owner's deserializer through program constructors, which Miri does not
    /// run.
    #[cfg(not(miri))]
    #[test]
    fn test_handles_page_into_their_slice() {
        use pagable::testing::TestingDeserializer;
        use pagable::testing::TestingSerializer;

        let s = build(&[("aaa", 1), ("bbbbbb", 2)]);
        let h0: PackedStr = s.get_handle(0);
        let h1: PackedStr = s.get_handle(1);
        let mut serializer = TestingSerializer::new();
        h1.pagable_serialize(&mut serializer).unwrap();
        s.pagable_serialize(&mut serializer).unwrap();
        h0.pagable_serialize(&mut serializer).unwrap();
        let bytes = serializer.finish();
        let mut deserializer = TestingDeserializer::new(&bytes);
        let r1 = PackedStr::<str>::pagable_deserialize(&mut deserializer).unwrap();
        let rs = PackedStringSlice::<str, u8>::pagable_deserialize(&mut deserializer).unwrap();
        let r0 = PackedStr::<str>::pagable_deserialize(&mut deserializer).unwrap();
        drop(deserializer);

        assert_eq!("aaa", r0.as_str());
        assert_eq!("bbbbbb", r1.as_str());
        assert_eq!(
            vec![("aaa", 1), ("bbbbbb", 2)],
            rs.iter_with_tag().collect::<Vec<_>>()
        );
        let owner = rs.inner.as_ref().unwrap();
        assert_eq!(r0.owner.payload(), ThinArc::as_ptr(owner).cast::<u8>());
        assert_eq!(r1.owner.payload(), ThinArc::as_ptr(owner).cast::<u8>());
        assert_eq!(ThinArc::strong_count(owner), 3);
    }

    #[test]
    fn test_handle_clone_is_cheap() {
        let s = build(&[("hello", 0)]);
        let h: PackedStr = s.get_handle(0);
        let h2 = h.dupe();
        assert_eq!(h.as_str(), h2.as_str());
    }

    #[test]
    fn test_eq_and_hash() {
        use std::collections::hash_map::DefaultHasher;

        let a = build(&[("x", 1), ("y", 2)]);
        let b = build(&[("y", 2), ("x", 1)]);
        let c = build(&[("x", 1), ("y", 3)]);
        assert_eq!(a, b);
        assert_ne!(a, c);

        fn hash<H: Hash>(h: &H) -> u64 {
            let mut s = DefaultHasher::new();
            h.hash(&mut s);
            s.finish()
        }
        assert_eq!(hash(&a), hash(&b));
    }

    #[test]
    fn test_unit_tag_is_compact() {
        // The slice itself is one thin pointer.
        assert_eq!(8, std::mem::size_of::<PackedStringSlice<str, ()>>());
    }

    #[test]
    fn test_packed_str_size() {
        assert_eq!(16, std::mem::size_of::<PackedStr<str>>());
    }

    #[test]
    fn test_files_within_style_query() {
        // Mimics `PackageFileListing::files_within` behavior on top of
        // `prefix_range` + manual filter.
        let s = build(&[("a/1", 0), ("a/1/2", 0), ("aa/2", 0), ("b/1", 0)]);
        let within = |dir: &str| {
            let len = dir.len();
            s.prefix_range(dir)
                .map(|i| s.get(i))
                .filter(|x| len == 0 || len == x.len() || x.as_bytes()[len] == b'/')
                .collect::<Vec<_>>()
        };
        assert_eq!(vec!["aa/2"], within("aa"));
        assert_eq!(vec!["a/1", "a/1/2"], within("a"));
        assert_eq!(vec!["a/1", "a/1/2"], within("a/1"));
        assert_eq!(vec!["b/1"], within("b/1"));
        assert_eq!(vec!["a/1", "a/1/2", "aa/2", "b/1"], within(""));
    }
}
