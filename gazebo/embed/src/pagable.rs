/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! Paging of embedded values.
//!
//! Serialization is the ordinary [`PagableSerialize`], field by field. Deserialization cannot be
//! the ordinary [`PagableDeserialize`], which returns the value by value and so needs it `Sized`:
//! an embedded value is deserialized as its *builder* ([`PagableEmbedDeserialize`]), so that a
//! nested value is built in place with its parent, and the outermost one is allocated once by
//! whatever handle is being deserialized. `Box<T>`, `Arc<T>`, [`ThinBox<T>`] and [`ThinArc<T>`]
//! all do that. A [`ThinArc`] takes part in pagable's arc protocol ([`ArcErase`]), as an `Arc`
//! does: every handle to one allocation pages out once and pages back in as one allocation.
//! [`ThinArc::erase_pagable`] extends that to handles that have forgotten their value's type.

use dupe::Dupe;
use mini_map::MiniFixedInsertionMap;
use mini_map::MiniFixedSortedMap;
use pagable::Pagable;
use pagable::PagableBoxDeserialize;
use pagable::PagableDeserialize;
use pagable::PagableDeserializer;
use pagable::PagableSerialize;
use pagable::PagableSerializer;
use pagable::arc_erase::ArcErase;
use pagable::arc_erase::ArcEraseType;
use pagable::arc_erase::ArcSerializeOutcome;
use pagable::arc_erase::StdArcEraseType;
use pagable::arc_erase::deserialize_arc;
use serde::Deserialize;
use serde::Serialize;

use crate::DynSlice;
use crate::Embed;
use crate::Emplace;
use crate::InsertionMap;
use crate::SelfDescribing;
use crate::Slice2;
use crate::SortedMap;
use crate::ThinArc;
use crate::ThinBox;

mod thin_arc;

pub use thin_arc::ErasedThinArc;
pub(crate) use thin_arc::ThinArcPaging;

/// Deserialization of an embeddable type into a builder for it.
///
/// Every `Sized` type that is [`PagableDeserialize`] has it (the builder is the value itself),
/// as do `[T]`, `str`, [`DynSlice`], the maps, and every `#[embed(derive(Pagable))]` struct. The
/// encoding of each is the one its [`PagableSerialize`] writes.
pub trait PagableEmbedDeserialize<'de>: Embed {
    /// What is deserialized. Not necessarily [`Embed::Builder`]: a `[T]` deserializes to a
    /// `Box<[T]>`, because that is what pagable already knows how to read.
    type Deserialized: Emplace<Self>;

    /// Reads a builder for a value of this type.
    fn pagable_deserialize_builder<D: PagableDeserializer<'de> + ?Sized>(
        deserializer: &mut D,
    ) -> pagable::Result<Self::Deserialized>;
}

impl<'de, T: PagableDeserialize<'de>> PagableEmbedDeserialize<'de> for T {
    type Deserialized = T;

    #[inline]
    fn pagable_deserialize_builder<D: PagableDeserializer<'de> + ?Sized>(
        deserializer: &mut D,
    ) -> pagable::Result<T> {
        T::pagable_deserialize(deserializer)
    }
}

impl<'de, T: PagableDeserialize<'de>> PagableEmbedDeserialize<'de> for [T] {
    type Deserialized = Box<[T]>;

    #[inline]
    fn pagable_deserialize_builder<D: PagableDeserializer<'de> + ?Sized>(
        deserializer: &mut D,
    ) -> pagable::Result<Box<[T]>> {
        <[T]>::deserialize_box(deserializer)
    }
}

impl<'de> PagableEmbedDeserialize<'de> for str {
    type Deserialized = Box<str>;

    #[inline]
    fn pagable_deserialize_builder<D: PagableDeserializer<'de> + ?Sized>(
        deserializer: &mut D,
    ) -> pagable::Result<Box<str>> {
        str::deserialize_box(deserializer)
    }
}

/// The length, then each element.
impl<T: ?Sized + Embed + PagableSerialize> PagableSerialize for DynSlice<T> {
    fn pagable_serialize(&self, serializer: &mut dyn PagableSerializer) -> pagable::Result<()> {
        usize::serialize(&self.len(), serializer.serde())?;
        for x in self.iter() {
            x.pagable_serialize(serializer)?;
        }
        Ok(())
    }
}

impl<'de, T: ?Sized + PagableEmbedDeserialize<'de>> PagableEmbedDeserialize<'de> for DynSlice<T> {
    type Deserialized = Vec<T::Deserialized>;

    fn pagable_deserialize_builder<D: PagableDeserializer<'de> + ?Sized>(
        deserializer: &mut D,
    ) -> pagable::Result<Vec<T::Deserialized>> {
        let len = usize::deserialize(deserializer.serde())?;
        let mut builders = Vec::with_capacity(len);
        for _ in 0..len {
            builders.push(T::pagable_deserialize_builder(deserializer)?);
        }
        Ok(builders)
    }
}

/// The length, then each pair: the encoding of `buck2_util`'s `Vec2`.
impl<A: PagableSerialize, B: PagableSerialize> PagableSerialize for Slice2<A, B> {
    fn pagable_serialize(&self, serializer: &mut dyn PagableSerializer) -> pagable::Result<()> {
        usize::serialize(&self.len(), serializer.serde())?;
        for (a, b) in self.iter() {
            a.pagable_serialize(serializer)?;
            b.pagable_serialize(serializer)?;
        }
        Ok(())
    }
}

impl<'de, A: PagableDeserialize<'de>, B: PagableDeserialize<'de>> PagableEmbedDeserialize<'de>
    for Slice2<A, B>
{
    type Deserialized = Vec<(A, B)>;

    fn pagable_deserialize_builder<D: PagableDeserializer<'de> + ?Sized>(
        deserializer: &mut D,
    ) -> pagable::Result<Vec<(A, B)>> {
        let len = usize::deserialize(deserializer.serde())?;
        let mut pairs = Vec::with_capacity(len);
        for _ in 0..len {
            pairs.push((
                A::pagable_deserialize(deserializer)?,
                B::pagable_deserialize(deserializer)?,
            ));
        }
        Ok(pairs)
    }
}

/// The same encoding as `mini_map`'s fixed maps: the length, then each entry's key, value and
/// stored hash in iteration order.
impl<K: Pagable, V: Pagable> PagableSerialize for InsertionMap<K, V> {
    fn pagable_serialize(&self, serializer: &mut dyn PagableSerializer) -> pagable::Result<()> {
        usize::serialize(&self.len(), serializer.serde())?;
        for (key, value) in self.view().iter_hashed() {
            key.key().pagable_serialize(serializer)?;
            value.pagable_serialize(serializer)?;
            key.hash().pagable_serialize(serializer)?;
        }
        Ok(())
    }
}

impl<'de, K: Pagable, V: Pagable> PagableEmbedDeserialize<'de> for InsertionMap<K, V> {
    type Deserialized = MiniFixedInsertionMap<K, V>;

    #[inline]
    fn pagable_deserialize_builder<D: PagableDeserializer<'de> + ?Sized>(
        deserializer: &mut D,
    ) -> pagable::Result<MiniFixedInsertionMap<K, V>> {
        MiniFixedInsertionMap::pagable_deserialize(deserializer)
    }
}

impl<K: Pagable, V: Pagable> PagableSerialize for SortedMap<K, V> {
    #[inline]
    fn pagable_serialize(&self, serializer: &mut dyn PagableSerializer) -> pagable::Result<()> {
        (**self).pagable_serialize(serializer)
    }
}

impl<'de, K: Pagable + Ord, V: Pagable> PagableEmbedDeserialize<'de> for SortedMap<K, V> {
    type Deserialized = MiniFixedSortedMap<K, V>;

    #[inline]
    fn pagable_deserialize_builder<D: PagableDeserializer<'de> + ?Sized>(
        deserializer: &mut D,
    ) -> pagable::Result<MiniFixedSortedMap<K, V>> {
        MiniFixedSortedMap::pagable_deserialize(deserializer)
    }
}

/// What a value needs for a [`ThinArc`] to it to take part in pagable's arc protocol.
pub trait ThinArcPagable:
    Embed + PagableSerialize + for<'de> PagableEmbedDeserialize<'de> + Send + Sync + 'static
{
}

impl<T> ThinArcPagable for T where
    T: ?Sized
        + Embed
        + PagableSerialize
        + for<'de> PagableEmbedDeserialize<'de>
        + Send
        + Sync
        + 'static
{
}

/// Pagable's arc protocol: handles to one allocation page out once and page back in sharing
/// one allocation, for as long as pagable's cache remembers it. There is no weak form, so the
/// cache holds a strong handle and lets go only when its sweep finds it the last one. That
/// sweep runs after a page-out, on the one thread that runs page-outs, so everything paged in
/// through a `ThinArc` is freed in bulk there; if that shows up, pagable's sweep should drop
/// what it holds across threads.
impl<T: ?Sized + ThinArcPagable> ArcErase for ThinArc<T> {
    type Weak = ();

    fn dupe_strong(&self) -> Self {
        self.dupe()
    }

    fn erase_type() -> impl ArcEraseType {
        StdArcEraseType::<Self>::new()
    }

    fn identity(&self) -> usize {
        ThinArc::as_ptr(self).addr()
    }

    fn downgrade(&self) -> Option<()> {
        None
    }

    fn strong_count(&self) -> Option<usize> {
        Some(ThinArc::strong_count(self))
    }

    fn serialize_inner(
        &self,
        ser: &mut dyn PagableSerializer,
    ) -> pagable::Result<ArcSerializeOutcome> {
        (**self).pagable_serialize(ser)?;
        Ok(ArcSerializeOutcome::Serialized)
    }

    fn deserialize_inner<'de, D: PagableDeserializer<'de> + ?Sized>(
        deser: &mut D,
    ) -> pagable::Result<Self> {
        Ok(ThinArc::new(T::pagable_deserialize_builder(deser)?))
    }
}

impl<T: ?Sized + ThinArcPagable> PagableSerialize for ThinArc<T> {
    #[inline]
    fn pagable_serialize(&self, serializer: &mut dyn PagableSerializer) -> pagable::Result<()> {
        serializer.serialize_arc(self)
    }
}

impl<'de, T: ?Sized + ThinArcPagable> PagableDeserialize<'de> for ThinArc<T> {
    #[inline]
    fn pagable_deserialize<D: PagableDeserializer<'de> + ?Sized>(
        deserializer: &mut D,
    ) -> pagable::Result<Self> {
        deserialize_arc::<Self, _>(deserializer)
    }
}

impl<T: ?Sized + SelfDescribing + PagableSerialize> PagableSerialize for ThinBox<T> {
    #[inline]
    fn pagable_serialize(&self, serializer: &mut dyn PagableSerializer) -> pagable::Result<()> {
        (**self).pagable_serialize(serializer)
    }
}

impl<'de, T: ?Sized + SelfDescribing + PagableEmbedDeserialize<'de>> PagableDeserialize<'de>
    for ThinBox<T>
{
    #[inline]
    fn pagable_deserialize<D: PagableDeserializer<'de> + ?Sized>(
        deserializer: &mut D,
    ) -> pagable::Result<Self> {
        Ok(ThinBox::new(T::pagable_deserialize_builder(deserializer)?))
    }
}

/// `Box` and `Arc` deserialization for the unsized types this crate provides, through their
/// builders. (A blanket impl would overlap pagable's own for `Sized` types.)
macro_rules! box_deserialize_via_builder {
    ($($ty:ty [$($params:tt)*] where [$($bounds:tt)*];)*) => {$(
        impl<'de, $($params)*> PagableBoxDeserialize<'de> for $ty where $($bounds)* {
            fn deserialize_box<D: PagableDeserializer<'de> + ?Sized>(
                deserializer: &mut D,
            ) -> pagable::Result<Box<Self>> {
                Ok(crate::alloc_box(Self::pagable_deserialize_builder(deserializer)?))
            }

            fn deserialize_arc_payload<D: PagableDeserializer<'de> + ?Sized>(
                deserializer: &mut D,
            ) -> pagable::Result<std::sync::Arc<Self>> {
                Ok(crate::alloc_arc(Self::pagable_deserialize_builder(deserializer)?))
            }
        }
    )*};
}

box_deserialize_via_builder! {
    DynSlice<T> [T: ?Sized + PagableEmbedDeserialize<'de>] where [];
    InsertionMap<K, V> [K: Pagable, V: Pagable] where [];
    SortedMap<K, V> [K: Pagable + Ord, V: Pagable] where [];
}
