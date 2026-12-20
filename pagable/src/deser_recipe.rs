/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! Reconstructable handles to a [`PagableDeserializer`].
//!
//! A [`PagableDeserializerRecipe`] owns enough state to build a fresh
//! deserializer on demand. Stash one and call `open()`
//! Useful for partial-heap deserialization that keeps many bytes-blobs
//! openable without holding their deserializers live.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::RwLock;

use allocative::Allocative;
use once_cell::sync::OnceCell;

use crate::PagableDeserializer;
use crate::StorageState;
use crate::context::PagableDeserializerImpl;
use crate::storage::data::DataKey;
use crate::storage::data::PagableData;
use crate::storage::handle::PagableStorageHandle;
use crate::storage::overlap::row_was_read;

/// Reconstructable handle to a [`PagableDeserializer`].
///
/// `Send + Sync`; cheap to share (typically behind `Arc`).
pub trait PagableDeserializerRecipe: Allocative + Send + Sync {
    /// Build a fresh deserializer positioned at the start of this recipe's data.
    ///
    /// Storage is supplied by the active owner because storage-lifetime state
    /// may itself retain a recipe, and capturing storage here would create an
    /// ownership cycle.
    fn open<'a>(
        &'a self,
        storage: &'a PagableStorageHandle,
    ) -> Box<dyn PagableDeserializer<'a> + 'a>;

    /// Serialized payload bytes this recipe keeps alive so it can be reopened
    /// — the standing memory cost of being able to page a value in lazily.
    /// The retained arc list is not counted.
    fn retained_data_len(&self) -> usize;

    /// Adopt this row into the purgeable cache, if it can be reloaded by key.
    /// Inline/test recipes without a storage key must retain their bytes instead.
    fn reloadable(&self, _storage: &PagableStorageHandle) -> Option<ReloadableRecipeSource> {
        None
    }
}

static_assertions::assert_obj_safe!(PagableDeserializerRecipe);

/// A decoded row, as the recipe that reopens it.
type DecodedRow = Arc<dyn PagableDeserializerRecipe>;

#[derive(Allocative, Default)]
pub(crate) struct DecodedRowCache {
    rows: RwLock<HashMap<DataKey, Arc<OnceCell<DecodedRow>>>>,
}

impl StorageState for DecodedRowCache {}

impl DecodedRowCache {
    fn adopt(&self, key: DataKey, row: DecodedRow) {
        drop(self.cell(key).set(row));
    }

    fn cell(&self, key: DataKey) -> Arc<OnceCell<DecodedRow>> {
        if let Some(cell) = self
            .rows
            .read()
            .expect("decoded row cache poisoned")
            .get(&key)
        {
            return cell.clone();
        }
        self.rows
            .write()
            .expect("decoded row cache poisoned")
            .entry(key)
            .or_default()
            .clone()
    }

    pub(crate) fn purge(&self) -> DetachedRows {
        // Readers retain their cells, so an in-flight load completes into its
        // detached cell and not into the cache.
        DetachedRows(std::mem::take(
            &mut *self.rows.write().expect("decoded row cache poisoned"),
        ))
    }
}

/// Decoded rows a purge took out of the cache. Dropping this frees the rows no read still holds,
/// which can take a while for large rows.
#[must_use]
#[derive(Default)]
pub struct DetachedRows(HashMap<DataKey, Arc<OnceCell<DecodedRow>>>);

impl DetachedRows {
    /// How many rows were decoded, not counting entries whose load had not completed.
    pub fn decoded_count(&self) -> usize {
        self.0.values().filter(|cell| cell.get().is_some()).count()
    }

    /// Whether the purge took no entries, decoded or still loading. A load in flight can still
    /// complete into a detached entry.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// A stored row that retains its identity, but not its decoded bytes.
#[derive(Allocative)]
pub struct ReloadableRecipeSource {
    key: DataKey,
    cache: Arc<DecodedRowCache>,
}

impl ReloadableRecipeSource {
    /// Lease the decoded row for a read, fetching it again after a purge.
    /// The returned recipe keeps its bytes alive even if the cache is purged.
    pub fn acquire(
        &self,
        storage: &PagableStorageHandle,
    ) -> crate::Result<Arc<dyn PagableDeserializerRecipe>> {
        let cell = self.cache.cell(self.key);
        let row = cell.get_or_try_init(|| {
            let data = storage.backing_storage().fetch_data_blocking(&self.key)?;
            // Progress for a reader of a list that waits for its helpers.
            row_was_read();
            let row: DecodedRow = Arc::new(PagableDeserializerRecipeImpl::stored(data, self.key));
            crate::Result::Ok(row)
        })?;
        Ok(row.clone())
    }
}

/// [`PagableDeserializerRecipe`] for
/// [`PagableDeserializerImpl`]: owns
/// its bytes via `Arc<PagableData>`.
#[derive(Allocative, Clone)]
pub struct PagableDeserializerRecipeImpl {
    data: Arc<PagableData>,
    /// The key of the row `data` was fetched from, if it was fetched by key.
    key: Option<DataKey>,
}

impl PagableDeserializerRecipeImpl {
    #[cfg(test)]
    pub(crate) fn new(data: Arc<PagableData>) -> Self {
        Self { data, key: None }
    }

    pub(crate) fn stored(data: Arc<PagableData>, key: DataKey) -> Self {
        Self {
            data,
            key: Some(key),
        }
    }

    pub fn data(&self) -> &Arc<PagableData> {
        &self.data
    }
}

impl PagableDeserializerRecipe for PagableDeserializerRecipeImpl {
    fn open<'a>(
        &'a self,
        storage: &'a PagableStorageHandle,
    ) -> Box<dyn PagableDeserializer<'a> + 'a> {
        Box::new(PagableDeserializerImpl::new(&self.data, storage))
    }

    fn retained_data_len(&self) -> usize {
        self.data.data.len()
    }

    fn reloadable(&self, storage: &PagableStorageHandle) -> Option<ReloadableRecipeSource> {
        let key = self.key?;
        let cache = storage
            .storage_context()
            .get_or_init(DecodedRowCache::default);
        // Most Arc callbacks discard their recipe. Only consumers that retain
        // one for lazy reads should extend the row's lifetime in this cache.
        cache.adopt(key, Arc::new(self.clone()));
        Some(ReloadableRecipeSource { key, cache })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde::Deserialize;
    use serde::Serialize;

    use super::*;
    use crate::context::PagableSerializerImpl;
    use crate::storage::data::PagableData;
    use crate::storage::handle::PagableStorageHandle;
    use crate::storage::in_memory::InMemoryPagableStorage;

    #[derive(Serialize, Deserialize, Debug, PartialEq, Eq)]
    struct Trio {
        a: u32,
        b: u32,
        c: u32,
    }

    fn make_storage() -> PagableStorageHandle {
        let storage = InMemoryPagableStorage::new();
        PagableStorageHandle::new(storage.handle())
    }

    fn make_data(values: &Trio) -> Arc<PagableData> {
        let mut ser = PagableSerializerImpl::testing_new();
        values
            .serialize(crate::PagableSerializer::serde(&mut ser))
            .unwrap();
        let finished = ser.finish().unwrap();
        Arc::new(PagableData {
            data: finished.data,
            arcs: vec![],
        })
    }

    #[test]
    fn open_at_default_reads_first_field() {
        let trio = Trio {
            a: 11,
            b: 22,
            c: 33,
        };
        let data = make_data(&trio);
        let storage = make_storage();
        let recipe = PagableDeserializerRecipeImpl::new(data);

        let mut de = recipe.open(&storage);
        let a: u32 = u32::deserialize(de.serde()).unwrap();
        assert_eq!(a, 11);
    }

    #[test]
    fn two_opens_on_same_recipe_are_independent() {
        let trio = Trio { a: 1, b: 2, c: 3 };
        let data = make_data(&trio);
        let storage = make_storage();
        let recipe = PagableDeserializerRecipeImpl::new(data);

        let mut d1 = recipe.open(&storage);
        let mut d2 = recipe.open(&storage);

        let v1: u32 = u32::deserialize(d1.serde()).unwrap();
        let v2: u32 = u32::deserialize(d2.serde()).unwrap();

        assert_eq!(v1, 1);
        assert_eq!(v2, 1);
    }

    #[test]
    fn boxed_as_trait_object() {
        let trio = Trio { a: 7, b: 8, c: 9 };
        let storage = make_storage();
        let data = make_data(&trio);
        let recipe: Box<dyn PagableDeserializerRecipe> =
            Box::new(PagableDeserializerRecipeImpl::new(data));

        let mut de = recipe.open(&storage);
        let v: u32 = u32::deserialize(de.serde()).unwrap();
        assert_eq!(v, 7);
    }

    #[test]
    fn only_adopted_rows_are_cached() {
        let storage = make_storage();
        let data = make_data(&Trio { a: 1, b: 2, c: 3 });
        let key = DataKey::from_content_hash(data.content_hash());
        let inline = PagableDeserializerRecipeImpl::new(data.clone());
        assert!(inline.reloadable(&storage).is_none());
        assert_eq!(storage.purge_decoded_rows().decoded_count(), 0);
        let stored = PagableDeserializerRecipeImpl::stored(data, key);
        let _source = stored.reloadable(&storage).unwrap();
        assert_eq!(storage.purge_decoded_rows().decoded_count(), 1);
        assert_eq!(storage.purge_decoded_rows().decoded_count(), 0);
    }

    #[test]
    fn purge_releases_bytes_after_active_reader_finishes() {
        let storage = make_storage();
        let data = make_data(&Trio {
            a: 11,
            b: 22,
            c: 33,
        });
        let weak = Arc::downgrade(&data);
        let key = DataKey::from_content_hash(data.content_hash());
        let recipe = PagableDeserializerRecipeImpl::stored(data, key);
        let source = recipe.reloadable(&storage).unwrap();
        drop(recipe);
        let lease = source.acquire(&storage).unwrap();
        let mut de = lease.open(&storage);
        assert_eq!(storage.purge_decoded_rows().decoded_count(), 1);
        assert!(weak.upgrade().is_some());
        assert_eq!(u32::deserialize(de.serde()).unwrap(), 11);
        drop(de);
        drop(lease);
        assert!(
            weak.upgrade().is_none(),
            "the source must not retain decoded bytes"
        );
    }

    #[test]
    fn reload_uses_row_key() {
        let backing = InMemoryPagableStorage::new();
        let storage = PagableStorageHandle::new(backing.handle());
        let data = make_data(&Trio { a: 17, b: 2, c: 3 });
        let key = storage
            .backing_storage()
            .store_data(PagableData {
                data: data.data.clone(),
                arcs: Vec::new(),
            })
            .unwrap();
        let recipe = storage.fetch_recipe_by_key(key).unwrap();
        assert_eq!(
            storage.purge_decoded_rows().decoded_count(),
            0,
            "a purge before any row was adopted finds no cache"
        );
        let source = recipe.reloadable(&storage).unwrap();
        drop(recipe);
        assert_eq!(storage.purge_decoded_rows().decoded_count(), 1);
        let lease = source.acquire(&storage).unwrap();
        let mut de = lease.open(&storage);
        assert_eq!(u32::deserialize(de.serde()).unwrap(), 17);
        assert_eq!(storage.purge_decoded_rows().decoded_count(), 1);
    }

    #[test]
    fn reload_failure_does_not_poison_cache_entry() {
        let backing = InMemoryPagableStorage::new();
        let storage = PagableStorageHandle::new(backing.handle());
        let data = make_data(&Trio { a: 1, b: 2, c: 3 });
        let key = DataKey::from_content_hash(data.content_hash());
        let recipe = PagableDeserializerRecipeImpl::stored(data.clone(), key);
        let source = recipe.reloadable(&storage).unwrap();
        drop(storage.purge_decoded_rows());
        assert!(
            source.acquire(&storage).is_err(),
            "the row is not stored yet"
        );
        storage
            .backing_storage()
            .store_data(PagableData {
                data: data.data.clone(),
                arcs: data.arcs.clone(),
            })
            .unwrap();
        let lease = source.acquire(&storage).unwrap();
        let mut de = lease.open(&storage);
        assert_eq!(u32::deserialize(de.serde()).unwrap(), 1);
    }

    #[test]
    fn load_finishing_after_purge_does_not_repopulate_cache() {
        let cache = DecodedRowCache::default();
        let data = make_data(&Trio { a: 1, b: 2, c: 3 });
        let key = DataKey::from_content_hash(data.content_hash());
        let weak = Arc::downgrade(&data);
        let cell = cache.cell(key);
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            cell.get_or_init(|| {
                started_tx.send(()).unwrap();
                resume_rx.recv().unwrap();
                Arc::new(PagableDeserializerRecipeImpl::stored(data, key))
            })
            .clone()
        });
        started_rx.recv().unwrap();
        let detached = cache.purge();
        assert_eq!(detached.decoded_count(), 0, "the load had not completed");
        resume_tx.send(()).unwrap();
        let lease = reader.join().unwrap();
        assert_eq!(
            detached.decoded_count(),
            1,
            "the load completed into the detached cell"
        );
        drop(detached);
        assert!(cache.purge().is_empty());
        drop(lease);
        assert!(weak.upgrade().is_none());
    }
}
