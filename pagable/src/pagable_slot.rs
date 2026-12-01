/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! A place for a value that is paged out as a root of a page-out.
//!
//! A [`PageOutRoot`] is a value that a page-out writes without it being one of the values the
//! page-out exists for: something a cache beside the graph holds. [`PagableSlot`] is what such a
//! cache keeps the value in. Its owner drives it:
//! - at a page-out, [`PagableSlot::to_page_out`] gives the value as a root;
//! - at an eviction, [`PagableSlot::evict_backed`] drops the value from memory if a row backs
//!   it, which is to say that the row holds the value as it is;
//! - at a lookup, [`PagableSlot::get`] gives the value, or the row to read it from, and
//!   [`PagableSlot::make_resident`] puts the value read back in the slot.
//!
//! The read is the owner's to make, between two uses of the slot, so that a slot behind a lock
//! is not locked across it.
//!
//! # Relation to DICE's `PagableValue`
//!
//! This is the lifecycle DICE keeps for the value of a graph node (`PagableValue`, in
//! `dice/dice/src/core/graph/lifecycle.rs`), for a value that is not one. The names are DICE's:
//!
//! | `PagableSlot` | `PagableValue` |
//! |---|---|
//! | `Resident`, no row backs the value | `NeverPagedOut`, `Recomputed` |
//! | `Resident`, a row backs the value | `Backed` |
//! | `PagedOut` | `PagedOut` |
//! | `to_page_out` gives a root | `is_page_out_candidate` |
//! | the root is told its row committed | `row_committed` |
//! | `evict_backed` | `evict_backed` |
//! | `make_resident` | `make_resident` |
//!
//! They are two types because they differ in where the row is kept, and in what else the
//! state carries:
//! - A node's row is part of the node's state, which only DICE's state thread touches. A
//!   value's row is in the value, behind a lock ([`PagableRowCell`]): the slots are the
//!   owner's to keep, in a concurrent map if it likes, and a row commits without the owner.
//! - A node's value never changes, and a new value is a new version. A value in a slot can
//!   change in place ([`PagableRowCell::changed`]).
//! - `PagableValue` also carries DICE's page-out and eviction policies: values that are never
//!   written, when a value became backed, the size of its row. A slot carries none.

use std::sync::Arc;

use allocative::Allocative;
use dupe::Dupe;
use parking_lot::Mutex;

use crate::Pagable;
use crate::PagableSerializer;
use crate::storage::data::DataKey;
use crate::storage::handle::PagableStorageHandle;
use crate::storage::traits::PageOutRoot;

/// A row that holds a value: its key, and the storage it is in.
#[derive(Clone, Allocative)]
pub struct PagableRow {
    #[allocative(skip)]
    storage: PagableStorageHandle,
    key: DataKey,
}

impl PagableRow {
    /// Reads the value back.
    pub async fn read<T: HasPagableRow>(&self) -> crate::Result<Arc<T>> {
        let value: T = self.storage.deserialize_pagable_data(&self.key).await?;
        *value.pagable_row().0.lock() = Some(self.clone());
        Ok(Arc::new(value))
    }
}

/// The row that backs a value, if one does: the row holds the value as it is, because a
/// page-out wrote the value to it, or the value was read back from it. A field of the value,
/// which is not written with it.
#[derive(Default, Allocative)]
pub struct PagableRowCell(#[allocative(skip)] Mutex<Option<PagableRow>>);

impl PagableRowCell {
    /// The value is no longer what its row holds: no row backs it, and the next page-out
    /// writes it again.
    ///
    /// A page-out that is writing the value at that moment still gives it the row of what it
    /// was. An eviction then drops the value, and a read gives it back as it was before the
    /// change. So this is for a change that can be made again.
    pub fn changed(&self) {
        *self.0.lock() = None;
    }
}

/// A value that can be kept in a [`PagableSlot`].
pub trait HasPagableRow: Pagable {
    fn pagable_row(&self) -> &PagableRowCell;
}

/// A value that is resident, which is to say in memory, or what an eviction left of it: its
/// row, and `E`, which is what the owner wants to know of a value without reading it back.
#[derive(Allocative)]
pub enum PagableSlot<T, E = ()> {
    Resident(Arc<T>),
    PagedOut(PagableRow, E),
}

impl<T: HasPagableRow, E> PagableSlot<T, E> {
    pub fn new(value: Arc<T>) -> Self {
        Self::Resident(value)
    }

    /// The value, if it is resident.
    pub fn resident(&self) -> Option<&Arc<T>> {
        match self {
            Self::Resident(value) => Some(value),
            Self::PagedOut(..) => None,
        }
    }

    /// The value, if it is resident and no row backs it, as a root for a page-out to `storage`
    /// to write. The row backs the value once the root is told that the row committed. A root
    /// that is dropped untold leaves the value to the next page-out.
    pub fn to_page_out(&self, storage: &PagableStorageHandle) -> Option<Box<dyn PageOutRoot>> {
        let value = self.resident()?;
        if value.pagable_row().0.lock().is_some() {
            return None;
        }
        Some(Box::new(Root {
            value: value.dupe(),
            storage: storage.dupe(),
        }))
    }

    /// Drops the value from memory if a row backs it, and keeps `keep` of it. Returns whether
    /// it did.
    pub fn evict_backed(&mut self, keep: impl FnOnce(&T) -> E) -> bool {
        let Some(value) = self.resident() else {
            return false;
        };
        let Some(row) = value.pagable_row().0.lock().clone() else {
            return false;
        };
        *self = Self::PagedOut(row, keep(value));
        true
    }

    /// The value if it is resident, else the row to [`read`](PagableRow::read) it from. What is
    /// read goes back into the slot with [`make_resident`](Self::make_resident).
    pub fn get(&self) -> Result<Arc<T>, PagableRow> {
        match self {
            Self::Resident(value) => Ok(value.dupe()),
            Self::PagedOut(row, _) => Err(row.clone()),
        }
    }

    /// Makes `value`, which was read from `row`, the slot's resident value, if the slot is
    /// still paged out to `row`. Returns the value for the reader to use: the slot's resident
    /// value, if it has one by now, else `value`. The slot has another resident value if
    /// another reader was first, or if the owner put a value in the slot.
    ///
    /// A slot that was paged out to another row while `row` was read is left as it is, and
    /// the reader gets `value`: what the slot held when the reader took `row` from it.
    pub fn make_resident(&mut self, row: &PagableRow, value: Arc<T>) -> Arc<T> {
        match self {
            Self::Resident(current) => current.dupe(),
            Self::PagedOut(..) => {
                if self.is_paged_out_to(row) {
                    *self = Self::Resident(value.dupe());
                }
                value
            }
        }
    }

    /// Whether the slot is paged out to `row`: so that an owner who could not read `row` can
    /// drop the slot, and no other.
    pub fn is_paged_out_to(&self, row: &PagableRow) -> bool {
        matches!(self, Self::PagedOut(current, _) if current.key == row.key)
    }
}

/// A value on its way into a row.
struct Root<T> {
    value: Arc<T>,
    storage: PagableStorageHandle,
}

impl<T: HasPagableRow> PageOutRoot for Root<T> {
    fn serialize(&self, serializer: &mut dyn PagableSerializer) -> crate::Result<()> {
        // The value itself, and not the `Arc`, which would go into a row of its own.
        T::pagable_serialize(&self.value, serializer)
    }

    fn committed(self: Box<Self>, key: DataKey) {
        *self.value.pagable_row().0.lock() = Some(PagableRow {
            storage: self.storage,
            key,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate as pagable;
    use crate::storage::in_memory::InMemoryPagableStorage;
    use crate::testing::page_out_roots;

    #[derive(crate::Pagable)]
    struct Value {
        text: String,
        #[pagable(discard = "Default::default()")]
        row: PagableRowCell,
    }

    impl HasPagableRow for Value {
        fn pagable_row(&self) -> &PagableRowCell {
            &self.row
        }
    }

    fn slot(text: &str) -> PagableSlot<Value, usize> {
        PagableSlot::new(Arc::new(Value {
            text: text.to_owned(),
            row: PagableRowCell::default(),
        }))
    }

    /// Writes the slot's value as a page-out does. Returns whether there was something to write.
    fn page_out(storage: &InMemoryPagableStorage, slot: &PagableSlot<Value, usize>) -> bool {
        let root = slot.to_page_out(&PagableStorageHandle::new(storage.handle()));
        page_out_roots(&storage.handle(), root.into_iter().collect()) == 1
    }

    fn evict(slot: &mut PagableSlot<Value, usize>) -> bool {
        slot.evict_backed(|value| value.text.len())
    }

    // `#[tokio::test]` starts tokio's IO driver, which Miri models on Linux only.
    #[cfg(any(not(miri), target_os = "linux"))]
    #[tokio::test]
    async fn a_value_is_written_once_evicted_and_read_back() -> crate::Result<()> {
        let storage = InMemoryPagableStorage::new();
        let mut slot = slot("value");

        // Nothing to drop before a row holds the value.
        assert!(!evict(&mut slot));
        // A root that is dropped untold leaves the value to the next page-out.
        drop(slot.to_page_out(&PagableStorageHandle::new(storage.handle())));
        assert!(page_out(&storage, &slot));
        assert!(!page_out(&storage, &slot), "written once");
        assert!(slot.resident().is_some(), "written, not dropped");

        assert!(evict(&mut slot));
        assert!(!evict(&mut slot), "dropped once");
        assert!(matches!(slot, PagableSlot::PagedOut(_, 5)));

        let row = slot.get().err().expect("the value should be paged out");
        let read: Arc<Value> = row.read().await?;
        assert_eq!(read.text, "value");
        assert!(Arc::ptr_eq(&slot.make_resident(&row, read.dupe()), &read));
        assert!(Arc::ptr_eq(&slot.get().ok().expect("resident"), &read));

        // The row holds the value read from it: nothing to write before the next eviction.
        assert!(!page_out(&storage, &slot));
        assert!(evict(&mut slot));
        Ok(())
    }

    #[test]
    fn a_changed_value_is_written_again() {
        let storage = InMemoryPagableStorage::new();
        let mut slot = slot("value");
        assert!(page_out(&storage, &slot));

        slot.resident().expect("resident").row.changed();

        assert!(!evict(&mut slot), "its row holds what it was");
        assert!(page_out(&storage, &slot));
        assert!(evict(&mut slot));
    }

    #[test]
    fn a_value_that_changes_while_it_is_written_has_the_row_of_what_it_was() {
        let storage = InMemoryPagableStorage::new();
        let mut slot = slot("value");
        let root = slot
            .to_page_out(&PagableStorageHandle::new(storage.handle()))
            .expect("the value should have no row");

        slot.resident().expect("resident").row.changed();
        assert_eq!(page_out_roots(&storage.handle(), vec![root]), 1);

        assert!(!page_out(&storage, &slot), "it has a row");
        assert!(evict(&mut slot));
    }

    #[cfg(any(not(miri), target_os = "linux"))]
    #[tokio::test]
    async fn a_value_read_back_does_not_replace_the_one_the_slot_got_meanwhile() -> crate::Result<()>
    {
        let storage = InMemoryPagableStorage::new();
        let mut slot = slot("value");
        assert!(page_out(&storage, &slot));
        assert!(evict(&mut slot));
        let row = slot.get().err().expect("the value should be paged out");

        // Two readers: the second gets the value of the first.
        let first: Arc<Value> = row.read().await?;
        let second: Arc<Value> = row.read().await?;
        assert!(Arc::ptr_eq(&slot.make_resident(&row, first.dupe()), &first));
        assert!(Arc::ptr_eq(&slot.make_resident(&row, second), &first));

        // The owner put another value in the slot while this one was read.
        assert!(evict(&mut slot));
        let row = slot.get().err().expect("the value should be paged out");
        let read: Arc<Value> = row.read().await?;
        slot = self::slot("another");
        assert_eq!(slot.make_resident(&row, read.dupe()).text, "another");
        assert!(!slot.is_paged_out_to(&row));

        // The owner's value was evicted too, to a row of its own. The slot is left as it is,
        // and the reader gets what it read.
        assert!(page_out(&storage, &slot));
        assert!(evict(&mut slot));
        assert!(Arc::ptr_eq(&slot.make_resident(&row, read.dupe()), &read));
        assert!(slot.resident().is_none());
        assert!(!slot.is_paged_out_to(&row));
        Ok(())
    }
}
