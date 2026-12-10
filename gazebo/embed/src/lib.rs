/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! Single-allocation layouts for immutable data.
//!
//! A struct that owns a few `Vec`s, a `String` and a map costs an allocation per field, a pointer
//! and a length per field to find them, and allocator fragmentation and size-class rounding on
//! every one of those small allocations. For data that is written once and then only read, which
//! is most of what a buck2 daemon retains, all of that is avoidable: the fields can be laid out end
//! to end in one allocation, and the "pointers" become small offsets stored next to the data.
//!
//! This crate is that layout, made general and ergonomic:
//!
//! - A **value type** is a `!Sized` Rust type describing the heap-side layout, implementing
//!   [`Embed`]. `&Foo`, `Box<Foo>`, `Arc<Foo>`, `size_of_val` and `drop_in_place` all mean what
//!   they normally mean. [`str`], `[T]`, [`DynSlice<T>`] (a slice of unsized things),
//!   [`Slice2<A, B>`] (pairs stored as two slices), [`InsertionMap<K, V>`] and
//!   [`SortedMap<K, V>`] are value types, as is every `Sized` type
//!   (it embeds as itself), and so is every struct the [`embed`] macro generates.
//! - A **builder** implements [`Emplace<T>`] for a value type `T`: it knows the size a value will
//!   take and writes the value into memory somebody else allocated. `Vec<T>`, `&[T]` and
//!   exact-size iterators emplace `[T]`; `String` and `&str` emplace `str`; a mutable
//!   `mini_map` map emplaces a fixed one; the macro generates a `FooBuilder` for every `Foo`.
//! - **Handles** own the allocation: [`alloc_box`], [`alloc_arc`] and [`alloc_rc`] produce the
//!   std types directly, with no custom pointer type and no copy; [`ThinBox`] and [`ThinArc`]
//!   are one-word handles for when the two words of a `Box` or `Arc` to an unsized value matter.
//!
//! ```
//! # #![feature(offset_of_slice)]
//! use std::sync::Arc;
//!
//! use embed::DynSlice;
//! use embed::embed;
//!
//! #[embed(derive(Debug, PartialEq))]
//! pub struct Entry {
//!     pub mode: u32,
//!     pub name: str,
//! }
//!
//! #[embed(derive(Debug, PartialEq))]
//! pub struct Dir {
//!     pub generation: u64,
//!     pub owner: Arc<str>,
//!     pub sizes: [u64],
//!     pub entries: DynSlice<Entry>,
//! }
//!
//! let dir: Box<Dir> = DirBuilder {
//!     generation: 7,
//!     owner: Arc::from("me"),
//!     sizes: &[1, 2, 3][..],
//!     entries: vec![
//!         EntryBuilder {
//!             mode: 0o644,
//!             name: "a.txt",
//!         },
//!         EntryBuilder {
//!             mode: 0o755,
//!             name: "bin",
//!         },
//!     ],
//! }
//! .into();
//!
//! assert_eq!(dir.generation, 7);
//! assert_eq!(dir.sizes(), &[1, 2, 3]);
//! assert_eq!(dir.entries()[1].name(), "bin");
//! assert_eq!(dir.entries().len(), 2);
//! ```
//!
//! # Layout
//!
//! A generated struct is laid out as its sized fields (ordinary struct fields, directly
//! accessible), then one `u32` per dynamic field holding the byte offset at which that field's
//! data ends, then the dynamic fields' data in declaration order, each aligned. Any field is
//! reachable in O(1); the whole value is self-describing. Dynamic fields are reached through
//! generated accessor methods (`dir.sizes()`), because Rust has no syntax for a field that is not
//! at a fixed offset.
//!
//! The cost per dynamic field is four bytes, against the pointer, length and allocation header a
//! separate `Vec` or `Box<[T]>` would have, and a value is limited to 4 GiB.
//!
//! The tail's offset is what everything else is computed from. It comes from `offset_of!` on the
//! tail itself (`offset_of_slice`, a nightly feature; buck2 builds on nightly everywhere), so
//! the struct has the default representation and the compiler orders the sized fields. A crate
//! that uses `#[embed]` enables the feature itself (`#![feature(offset_of_slice)]`), since the
//! generated `offset_of!` is checked in the crate it expands in; without it the struct fails to
//! compile with a `Sized` error on the tail.
//!
//! A struct declared `#[repr(C)]` needs no nightly feature: its sized fields stay in the order
//! written, padding included, and the tail follows the ends table. That is for a crate that
//! builds on stable, or a struct whose field order matters; write the fields from the most
//! aligned to the least to pack them as the compiler would.
//!
//! # Mutability
//!
//! Values are immutable in shape: nothing can grow, shrink or be reordered once emplaced. Sized
//! fields and the elements of dynamic fields can be mutated in place through `&mut`.
//!
//! # Deriving other traits
//!
//! `#[embed(derive(..))]` implements `Debug`, `Clone`, `PartialEq`, `Eq`, `Hash`, `Allocative`
//! and `Pagable` itself. Any other name is applied to the struct as an ordinary derive, with the
//! value's fields listed for it in a `#[derive_fields(..)]` attribute (the `derive_fields`
//! crate), since the struct's own fields are the layout and a derive cannot see the dynamic
//! ones. A derive that supports that attribute works like it would on any struct;
//! `strong_hash`'s does, so `#[embed(derive(StrongHash))]` hashes the fields in order. A derive
//! that does not support it fails to compile on the attribute, unless another derive in the
//! list declares it; then it is the layout's own field types, which implement nothing, that
//! reject the derive rather than letting it derive over the layout.
//!
//! `Pagable` takes `#[pagable(discard = "expr")]` on a sized field, as pagable's own derive
//! does: the field is not paged out and is `expr` when the value is paged back in. A cache the
//! value can rebuild goes there.

#![deny(missing_docs)]
#![cfg_attr(test, feature(offset_of_slice))]

// Generated code names this crate as `::embed`; make that work for the tests in here too.
#[cfg(test)]
extern crate self as embed;

mod alloc;
mod dyn_slice;
mod map;
#[cfg(feature = "pagable_dep")]
pub mod pagable;
mod slice;
mod slice2;
mod slice_newtype;
mod str_newtype;
#[cfg(feature = "strong_hash")]
mod strong_hash;
mod thin_arc;
mod thin_box;
mod traits;

#[doc(hidden)]
pub mod __private;

pub use embed_derive::Transparent;
pub use embed_derive::embed;

pub use crate::alloc::alloc_arc;
pub use crate::alloc::alloc_box;
pub use crate::alloc::alloc_rc;
pub use crate::dyn_slice::DynSlice;
pub use crate::dyn_slice::DynSliceIter;
pub use crate::map::InsertionMap;
pub use crate::map::SortedMap;
pub use crate::map::UniqueHashed;
pub use crate::slice::FromIter;
pub use crate::slice2::Slice2;
pub use crate::thin_arc::ErasedThinArc;
pub use crate::thin_arc::ThinArc;
pub use crate::thin_arc::ThinArcBorrow;
pub use crate::thin_arc::alloc_thin_arc;
pub use crate::thin_box::ThinBox;
pub use crate::thin_box::alloc_thin_box;
pub use crate::traits::AlignOf;
pub use crate::traits::Embed;
pub use crate::traits::Emplace;
pub use crate::traits::SelfDescribing;
pub use crate::traits::Transparent;

#[cfg(test)]
mod tests;
