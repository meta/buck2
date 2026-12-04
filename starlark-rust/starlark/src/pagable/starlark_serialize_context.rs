/*
 * Copyright 2019 The Starlark in Rust Authors.
 * Copyright (c) Facebook, Inc. and its affiliates.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     https://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

//! Implementation of StarlarkSerializeContext.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::collections::HashSet;
use std::mem;
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::RwLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use dashmap::DashMap;
use dupe::Dupe;
use pagable::PagableSerialize;
use pagable::PagableSerializer;
use pagable::StorageContext;
use pagable::StorageState;
use starlark_syntax::internal_error;

use crate::pagable::error::PagableError;
use crate::pagable::heap_ref_id::HeapRefId;
use crate::pagable::serialized_frozen_value::SerializedFrozenValue;
use crate::pagable::starlark_serialize::StarlarkSerializeContext;
use crate::pagable::starlark_serialize::StarlarkSerializeScope;
use crate::pagable::static_value::get_static_value_id;
use crate::values::Value;
use crate::values::layout::heap::arena::ChunkBase;
use crate::values::layout::heap::arena::ChunkInfo;
use crate::values::layout::heap::repr::AValueHeader;
use crate::values::layout::heap::sealed::FrozenHeapArc;
use crate::values::layout::heap::sealed::FrozenHeapPtr;
use crate::values::layout::heap::sealed::FrozenValueOwnerSearchResult;
use crate::values::layout::heap::sealed::WeakFrozenHeapRef;
use crate::values::layout::heap::sealed::register_heap_key_index;
use crate::values::layout::pointer::PointerTags;

/// Per-chunk entry in [`StarlarkSerState::chunks`]. The chunk's base address
/// is the BTreeMap key. Native heaps use `values_before + k`; paged in heaps
/// resolve the wire index through their retained page-in recipe.
pub(crate) struct ChunkEntry {
    /// Chunk size in bytes.
    size: u32,
    /// Heap that owns this chunk.
    heap_id: HeapRefId,
    /// Exact process-local heap allocation that owns this chunk.
    heap_ptr: FrozenHeapPtr,
    /// Whether values in this chunk use indices from a retained page-in recipe
    /// rather than their current physical arena order.
    uses_recipe_indices: bool,
    /// Cumulative count of values in earlier chunks of this heap, in
    /// serialization order (drop bump first, then non-drop).
    values_before: u32,
    /// Sorted within-chunk byte offsets of each value payload pointer.
    /// `binary_search`able for O(log V_c) within-chunk lookup.
    payload_offsets: Box<[u32]>,
    /// Set, with the write lock on [`StarlarkSerState::chunks`] held, when the index stops
    /// holding this entry: its heap is gone, or the heap was registered again.
    removed: AtomicBool,
}

impl ChunkEntry {
    /// The memory a state holds for the chunk: this entry, and its place in each of the
    /// state's two indexes.
    fn retained_bytes(&self) -> usize {
        // The entry is in an `Arc`, with its two counts.
        mem::size_of::<Self>()
            + 2 * mem::size_of::<usize>()
            + mem::size_of_val(&*self.payload_offsets)
            + mem::size_of::<(usize, Arc<Self>)>()
            + mem::size_of::<(ChunkBase, Arc<Self>)>()
    }
}

/// A chunk that a pointer lookup on this thread found.
struct RecentChunk {
    /// [`StarlarkSerState::id`] of the state whose index held the chunk.
    state: u64,
    /// The chunk's addresses: from `base` up to, not including, `end`.
    base: usize,
    end: usize,
    entry: Arc<ChunkEntry>,
}

/// How many chunks a thread remembers.
const RECENT_CHUNKS: usize = 8;

thread_local! {
    /// The chunks this thread's lookups found last, the latest first.
    ///
    /// Serializing a value looks up every value it points to, and those are mostly in a few
    /// chunks: the value's own, and those of what it was built from. Finding a chunk in the
    /// index takes a lock that every serializing thread shares, so a thread asks the chunks
    /// it found last before it asks the index.
    ///
    /// A thread keeps these entries alive until later lookups replace them.
    static RECENT: RefCell<[Option<RecentChunk>; RECENT_CHUNKS]> =
        const { RefCell::new([const { None }; RECENT_CHUNKS]) };
}

/// How many locks a [`ChunkIndex`] has.
const CHUNK_SHARDS: usize = 256;
/// A [`ChunkIndex`] splits addresses into ranges of this many bits.
const CHUNK_RANGE_BITS: u32 = 20;

type ChunkShard = RwLock<BTreeMap<usize, Arc<ChunkEntry>>>;

/// The chunks of the registered heaps, by base address.
///
/// Every serializing thread looks chunks up, while heaps are still being registered. Under
/// one lock the lookups wait for the registrations and for each other, so the index is in
/// shards with a lock each. A shard holds the chunks that overlap its address ranges: a
/// chunk is in the shard of every range it overlaps, and that of a pointer's range holds
/// the chunk the pointer is in. Ranges next to each other are in different shards.
struct ChunkIndex(Box<[ChunkShard]>);

impl ChunkIndex {
    fn new() -> Self {
        Self(
            (0..CHUNK_SHARDS)
                .map(|_| RwLock::new(BTreeMap::new()))
                .collect(),
        )
    }

    fn shard_of_range(&self, range: usize) -> &ChunkShard {
        &self.0[range % CHUNK_SHARDS]
    }

    /// The shards that hold a chunk of `size` bytes at `base`.
    fn shards_of(&self, base: usize, size: u32) -> impl Iterator<Item = &ChunkShard> {
        let last = base + (size as usize).saturating_sub(1);
        ((base >> CHUNK_RANGE_BITS)..=(last >> CHUNK_RANGE_BITS))
            .take(CHUNK_SHARDS)
            .map(|range| self.shard_of_range(range))
    }

    /// Adds a chunk, in place of the one the index holds at `base`, if any. A chunk keeps
    /// its size while a heap is registered, so the one replaced is in the same shards.
    fn insert(&self, base: usize, entry: &Arc<ChunkEntry>) {
        for shard in self.shards_of(base, entry.size) {
            let replaced = shard
                .write()
                .expect("chunks lock poisoned")
                .insert(base, entry.dupe());
            if let Some(replaced) = replaced {
                replaced.removed.store(true, Ordering::Release);
            }
        }
    }

    /// Removes the chunk at `base`, if it is one of the heap at `heap_ptr`.
    fn remove(&self, base: usize, heap_ptr: FrozenHeapPtr) {
        let Some((found, entry)) = self.find(base) else {
            return;
        };
        if found != base || entry.heap_ptr != heap_ptr {
            return;
        }
        for shard in self.shards_of(base, entry.size) {
            shard.write().expect("chunks lock poisoned").remove(&base);
        }
        entry.removed.store(true, Ordering::Release);
    }

    /// The chunk that `raw_ptr` points into, and its base.
    fn find(&self, raw_ptr: usize) -> Option<(usize, Arc<ChunkEntry>)> {
        let shard = self.shard_of_range(raw_ptr >> CHUNK_RANGE_BITS);
        let chunks = shard.read().expect("chunks lock poisoned");
        let (&base, entry) = chunks.range(..=raw_ptr).next_back()?;
        (raw_ptr < base + entry.size as usize).then(|| (base, entry.dupe()))
    }

    /// Every chunk, for a diagnostic.
    fn all(&self) -> BTreeMap<usize, Arc<ChunkEntry>> {
        self.0
            .iter()
            .flat_map(|shard| shard.read().expect("chunks lock poisoned").clone())
            .collect()
    }
}

/// The next [`StarlarkSerState::id`].
static NEXT_STATE_ID: AtomicU64 = AtomicU64::new(0);

/// Where a chunk's entry says the index of one of its values is.
enum ValueIndex {
    /// Here, unless the pointer is to no value of the chunk.
    Known(Option<u32>),
    /// In the page-in recipe that this heap retains.
    InRecipeOf(FrozenHeapPtr),
}

struct ResidentHeapEntry {
    heap: WeakFrozenHeapRef,
    /// Chunks ordered by `values_before` for value-index lookup.
    chunks_by_value_index: Box<[(ChunkBase, Arc<ChunkEntry>)]>,
    /// The memory the state holds for the heap: this registration and its chunks.
    retained_bytes: usize,
}

/// Shared resident-heap state owned by the pagable storage backend.
pub(crate) struct StarlarkSerState {
    /// Unlike that of any other state the process has had.
    id: u64,
    /// Per-chunk index keyed by chunk base address.
    chunks: ChunkIndex,
    /// Exact heap registrations used when resolving pointers for serialization.
    registered_heaps: DashMap<FrozenHeapPtr, ResidentHeapEntry>,
    /// The sum of [`ResidentHeapEntry::retained_bytes`] over `registered_heaps`.
    retained_bytes: AtomicUsize,
}

impl StorageState for StarlarkSerState {}

/// Estimate the memory retained by the Starlark serialization state in this storage: the
/// state, and what it holds for each heap registered with it. The estimate leaves out the
/// spare capacity of the state's maps.
///
/// Returns zero before Starlark serialization has initialized its storage state.
pub fn starlark_serialization_state_retained_bytes(storage: &StorageContext) -> usize {
    storage.get::<StarlarkSerState>().map_or(0, |state| {
        mem::size_of::<StarlarkSerState>() + state.retained_bytes.load(Ordering::Relaxed)
    })
}

impl StarlarkSerState {
    pub(crate) fn new() -> Self {
        Self {
            id: NEXT_STATE_ID.fetch_add(1, Ordering::Relaxed),
            chunks: ChunkIndex::new(),
            registered_heaps: DashMap::new(),
            retained_bytes: AtomicUsize::new(0),
        }
    }

    fn register_heap(
        &self,
        heap_id: HeapRefId,
        heap_ptr: FrozenHeapPtr,
        heap: WeakFrozenHeapRef,
        uses_recipe_indices: bool,
        entries: Vec<ChunkInfo>,
    ) {
        let chunks_by_value_index: Vec<_> = entries
            .into_iter()
            .map(|info| {
                let base = info.base;
                let entry = Arc::new(ChunkEntry {
                    size: info.size,
                    heap_id,
                    heap_ptr,
                    uses_recipe_indices,
                    values_before: info.values_before,
                    payload_offsets: info.payload_offsets.into_boxed_slice(),
                    removed: AtomicBool::new(false),
                });
                (base, entry)
            })
            .collect();

        for (base, entry) in &chunks_by_value_index {
            self.chunks.insert(base.addr(), entry);
        }
        let retained_bytes = mem::size_of::<(FrozenHeapPtr, ResidentHeapEntry)>()
            + chunks_by_value_index
                .iter()
                .map(|(_, entry)| entry.retained_bytes())
                .sum::<usize>();
        self.retained_bytes
            .fetch_add(retained_bytes, Ordering::Relaxed);
        // Publish the heap after its chunks so a completed registration is
        // guaranteed to have a complete pointer index.
        let replaced = self.registered_heaps.insert(
            heap_ptr,
            ResidentHeapEntry {
                heap,
                chunks_by_value_index: chunks_by_value_index.into_boxed_slice(),
                retained_bytes,
            },
        );
        if let Some(replaced) = replaced {
            self.retained_bytes
                .fetch_sub(replaced.retained_bytes, Ordering::Relaxed);
        }
    }

    /// Recursively ensure that chunk indices are registered for a heap
    /// and all of its transitive dependencies.
    ///
    /// This is needed when serializing value pointers outside the
    /// heap serialization flow (e.g. in `OwnedFrozen`), where the
    /// pagable arc mechanism defers heap serialization but we need the
    /// value-index maps immediately to resolve pointers.
    pub(crate) fn ensure_chunk_index_registered(
        self: &Arc<Self>,
        heap_ref: &FrozenHeapArc,
    ) -> pagable::Result<()> {
        self.ensure_chunk_index_registered_impl(heap_ref, true)
    }

    #[cold]
    fn ensure_current_chunk_index_registered(
        self: &Arc<Self>,
        heap_ref: &FrozenHeapArc,
    ) -> pagable::Result<()> {
        // `repair_and_lookup_ptr` owns dependency traversal and deduplication.
        self.ensure_chunk_index_registered_impl(heap_ref, false)
    }

    fn ensure_chunk_index_registered_impl(
        self: &Arc<Self>,
        heap_ref: &FrozenHeapArc,
        ensure_dependencies: bool,
    ) -> pagable::Result<()> {
        let Some(heap_id) = heap_ref.heap_ref_id() else {
            return Ok(());
        };
        let heap = heap_ref
            .downgrade()
            .expect("named heap should have an inner allocation");
        let heap_ptr = heap.heap_ptr();
        let deser_state = heap_ref.deser_state();
        let uses_recipe_indices = deser_state.is_some();
        if self.registered_heaps.contains_key(&heap_ptr) {
            match deser_state {
                Some(state) if state.serialization_index_is_dirty() => {}
                Some(_) | None => return Ok(()),
            }
        }

        if ensure_dependencies {
            for dep in heap_ref.dependency_heaps() {
                self.ensure_chunk_index_registered(&dep)?;
            }
        }

        heap_ref.register_ser_state(self)?;
        if let Some(deser_state) = deser_state {
            deser_state.refresh_serialization_index(
                || self.registered_heaps.contains_key(&heap_ptr),
                |entries| self.register_heap(heap_id, heap_ptr, heap, uses_recipe_indices, entries),
            );
        } else {
            self.register_heap(
                heap_id,
                heap_ptr,
                heap,
                uses_recipe_indices,
                heap_ref.build_chunk_index(),
            );
        }
        Ok(())
    }

    pub(crate) fn unregister_heap(
        &self,
        heap_ptr: FrozenHeapPtr,
        chunk_bases: impl IntoIterator<Item = usize>,
    ) {
        // Let future registrations proceed before removing this still-live
        // arena's addresses, which cannot be reused until Drop completes.
        if let Some((_, removed)) = self.registered_heaps.remove(&heap_ptr) {
            self.retained_bytes
                .fetch_sub(removed.retained_bytes, Ordering::Relaxed);
        }
        for base in chunk_bases {
            self.chunks.remove(base, heap_ptr);
        }
    }

    /// Resolve a value index against one exact registered heap allocation.
    /// The result is handed out at whatever brand the caller asks for: the caller is the
    /// framework resolving a pointer it serialized from a heap that brand reaches.
    pub(crate) fn lookup_registered_value<'v>(
        &self,
        heap_ptr: FrozenHeapPtr,
        value_index: u32,
        is_str: bool,
    ) -> Option<Value<'v>> {
        // Keep the arena alive while converting its indexed payload address
        // back to an AValueHeader pointer.
        let (heap, base, entry) = {
            let resident = self.registered_heaps.get(&heap_ptr)?;
            let chunk_index = resident
                .chunks_by_value_index
                .partition_point(|(_, entry)| entry.values_before <= value_index)
                .checked_sub(1)?;
            let (base, entry) = resident.chunks_by_value_index.get(chunk_index)?;
            (resident.heap.dupe(), *base, entry.dupe())
        };
        let _heap = heap.upgrade()?;
        let within_chunk_index = value_index.checked_sub(entry.values_before)?;
        let payload_offset = entry.payload_offsets.get(within_chunk_index as usize)?;
        let header_ptr = base
            .add(*payload_offset as usize)
            .wrapping_sub(mem::size_of::<AValueHeader>())
            .cast::<AValueHeader>();
        let header_ptr = NonNull::new(header_ptr.cast_mut())?;
        // SAFETY: `_heap` keeps the arena alive, this chunk entry belongs to that resident
        // heap, and the pointer is the chunk's.
        Some(unsafe { Value::new_frozen_ptr(header_ptr, is_str) })
    }

    /// Resolve a raw payload pointer to its `(heap_id, value_index)`.
    /// Native heaps derive the index from allocation order. Restored heaps
    /// retain their original recipe index because lazy allocation order can
    /// differ from serialized order.
    pub(crate) fn lookup_ptr(&self, raw_ptr: usize) -> Option<(HeapRefId, u32)> {
        let (heap_id, value_index) = RECENT.with_borrow_mut(|recent| {
            let found = recent.iter().position(|chunk| {
                chunk.as_ref().is_some_and(|chunk| {
                    (chunk.base..chunk.end).contains(&raw_ptr)
                        && chunk.state == self.id
                        && !chunk.entry.removed.load(Ordering::Acquire)
                })
            });
            match found {
                Some(found) => recent[..=found].rotate_right(1),
                None => {
                    let chunk = self.find_chunk(raw_ptr)?;
                    recent.rotate_right(1);
                    recent[0] = Some(chunk);
                }
            }
            let RecentChunk { base, entry, .. } = recent[0].as_ref()?;
            let value_index = if entry.uses_recipe_indices {
                ValueIndex::InRecipeOf(entry.heap_ptr)
            } else {
                let within_chunk_offset = (raw_ptr - base) as u32;
                // `FrozenFrozenHeap` uses `Arena<ChunkAllocator>` (`Up` direction):
                // sorted-ascending offsets match allocation order, so the
                // binary_search index is the within-chunk alloc index `k`.
                let k = entry.payload_offsets.binary_search(&within_chunk_offset);
                ValueIndex::Known(k.ok().map(|k| entry.values_before + k as u32))
            };
            Some((entry.heap_id, value_index))
        })?;

        let value_index = match value_index {
            ValueIndex::Known(value_index) => value_index?,
            ValueIndex::InRecipeOf(heap_ptr) => {
                let heap = {
                    let resident = self.registered_heaps.get(&heap_ptr)?;
                    resident.heap.dupe()
                }
                .upgrade()?;
                heap.deser_state()?.original_value_index(raw_ptr)?
            }
        };
        Some((heap_id, value_index))
    }

    /// The chunk that `raw_ptr` points into, from the index.
    fn find_chunk(&self, raw_ptr: usize) -> Option<RecentChunk> {
        let (base, entry) = self.chunks.find(raw_ptr)?;
        Some(RecentChunk {
            state: self.id,
            base,
            end: base + entry.size as usize,
            entry,
        })
    }

    /// A value reachable from the source heap may be owned by any transitive heap
    /// dependency, not only the source heap or one of its direct refs. If a restored owner
    /// lazily materialized the value after a clean ancestor was registered, the normal fast
    /// path can leave its chunk index stale. On lookup miss, revisit the source heap's reachable
    /// ownership graph to refresh dirty indices before retrying.
    #[cold]
    fn repair_and_lookup_ptr(
        self: &Arc<Self>,
        root: FrozenHeapPtr,
        raw_ptr: usize,
    ) -> pagable::Result<Option<(HeapRefId, u32)>> {
        let Some(root) = self.registered_heap(root) else {
            return Ok(None);
        };

        let mut pending = vec![root];
        let mut visited = HashSet::new();
        while let Some(heap) = pending.pop() {
            let Some(heap_ptr) = heap.downgrade().map(|heap| heap.heap_ptr()) else {
                continue;
            };
            if !visited.insert(heap_ptr) {
                continue;
            }

            pending.extend(heap.dependency_heaps());
            self.ensure_current_chunk_index_registered(&heap)?;
        }

        Ok(self.lookup_ptr(raw_ptr))
    }

    #[cold]
    fn registered_heap(&self, heap_ptr: FrozenHeapPtr) -> Option<FrozenHeapArc> {
        self.registered_heaps.get(&heap_ptr)?.heap.upgrade()
    }

    #[cfg(all(test, feature = "pagable"))]
    pub(crate) fn chunk_entry_identity_for_ptr(&self, raw_ptr: usize) -> Option<usize> {
        let (_, entry) = self.chunks.find(raw_ptr)?;
        Some(Arc::as_ptr(&entry) as usize)
    }

    /// Indexes a chunk of no values at an address that nothing is read from.
    #[cfg(all(test, feature = "pagable"))]
    pub(crate) fn index_chunk_for_test(
        &self,
        heap_id: HeapRefId,
        heap_ptr: FrozenHeapPtr,
        base: usize,
        size: u32,
    ) {
        let entry = Arc::new(ChunkEntry {
            size,
            heap_id,
            heap_ptr,
            uses_recipe_indices: false,
            values_before: 0,
            payload_offsets: Box::new([]),
            removed: AtomicBool::new(false),
        });
        self.chunks.insert(base, &entry);
    }

    #[cfg(all(test, feature = "pagable"))]
    pub(crate) fn unindex_chunk_for_test(&self, base: usize, heap_ptr: FrozenHeapPtr) {
        self.chunks.remove(base, heap_ptr);
    }
}

// Expensive diagnostics used only after pointer resolution fails.
impl StarlarkSerState {
    #[cold]
    pub(crate) fn lookup_ptr_diagnostic(&self, raw_ptr: usize) -> String {
        let chunks = self.chunks.all();
        let registered_heap_count = self.registered_heaps.len();
        let registered_chunk_count = chunks.len();
        let previous = chunks.range(..=raw_ptr).next_back().map(|(&base, entry)| {
            let end = base + entry.size as usize;
            let offset = raw_ptr.saturating_sub(base);
            let payload_position = entry.payload_offsets.binary_search(&(offset as u32));
            format!(
                "previous chunk: range={base:#x}..{end:#x}, contains_target={}, heap_id={:?}, heap_ptr={:?}, uses_recipe_indices={}, values_before={}, value_count={}, payload_position={payload_position:?}",
                raw_ptr < end,
                entry.heap_id,
                entry.heap_ptr,
                entry.uses_recipe_indices,
                entry.values_before,
                entry.payload_offsets.len(),
            )
        });
        let next = raw_ptr
            .checked_add(1)
            .and_then(|start| chunks.range(start..).next())
            .map(|(&base, entry)| {
                let end = base + entry.size as usize;
                format!(
                    "next chunk: range={base:#x}..{end:#x}, heap_id={:?}, heap_ptr={:?}, uses_recipe_indices={}, values_before={}, value_count={}",
                    entry.heap_id,
                    entry.heap_ptr,
                    entry.uses_recipe_indices,
                    entry.values_before,
                    entry.payload_offsets.len(),
                )
            });

        format!(
            "registered_heaps={registered_heap_count}, registered_chunks={registered_chunk_count}; {}; {}",
            previous.unwrap_or_else(|| "no previous chunk".to_owned()),
            next.unwrap_or_else(|| "no next chunk".to_owned()),
        )
    }

    /// Scans only heaps registered in this serialization state, so the reported
    /// interpretation is evidence about that scope rather than every process heap.
    #[cold]
    pub(crate) fn lookup_live_heap_diagnostic(&self, raw_ptr: usize) -> String {
        match self.find_registered_owner_for_diagnostic(raw_ptr) {
            FrozenValueOwnerSearchResult::Found {
                location,
                heaps_scanned,
            } => format!(
                "{location}; scanned_live_registered_heaps={heaps_scanned}; interpretation: a live registered heap owns the pointer, so its chunk registration or index is missing or inconsistent",
            ),
            FrozenValueOwnerSearchResult::NotFound { heaps_scanned } => format!(
                "target owner was not found among {heaps_scanned} live registered heaps; interpretation: the owner heap is not live and registered in this serialization state, likely due to a missing heap reference or registration",
            ),
        }
    }

    #[cold]
    fn find_registered_owner_for_diagnostic(&self, raw_ptr: usize) -> FrozenValueOwnerSearchResult {
        let mut live_heap_count = 0;
        for entry in self.registered_heaps.iter() {
            let Some(heap) = entry.heap.upgrade() else {
                continue;
            };
            live_heap_count += 1;
            if let Some(location) = heap.locate_value_for_diagnostic(raw_ptr) {
                return FrozenValueOwnerSearchResult::Found {
                    location,
                    heaps_scanned: live_heap_count,
                };
            }
        }
        FrozenValueOwnerSearchResult::NotFound {
            heaps_scanned: live_heap_count,
        }
    }
}

/// Concrete implementation of StarlarkSerializeContext.
///
/// Wraps a `PagableSerializer` and a shared `StarlarkSerState` to
/// resolve value references during serialization.
pub struct StarlarkSerializerImpl<'a> {
    pagable: &'a mut dyn PagableSerializer,
    /// Shared state for heap chunk-index lookups across all heaps.
    state: Arc<StarlarkSerState>,
    /// Root of the ownership graph containing the values serialized by this context.
    ///
    /// It is carried across pagable-only boundaries and used only when pointer lookup must
    /// revisit the source graph to refresh a lazily materialized heap index.
    root: Option<FrozenHeapPtr>,
}

impl<'a> StarlarkSerializerImpl<'a> {
    /// Recover a Starlark serializer after serialization crosses a pagable-only boundary.
    ///
    /// The scope must come from the original `StarlarkSerializeContext` so deferred work retains
    /// the same ownership root used for targeted pointer-index recovery.
    pub(crate) fn recover_from_pagable(
        pagable: &'a mut dyn PagableSerializer,
        state: Arc<StarlarkSerState>,
        scope: StarlarkSerializeScope,
    ) -> Self {
        Self {
            pagable,
            state,
            root: scope.root,
        }
    }

    pub(crate) fn new_with_root(
        pagable: &'a mut dyn PagableSerializer,
        state: Arc<StarlarkSerState>,
        root: &FrozenHeapArc,
    ) -> Self {
        Self::recover_from_pagable(
            pagable,
            state,
            StarlarkSerializeScope {
                root: root.downgrade().map(|heap| heap.heap_ptr()),
            },
        )
    }

    pub(crate) fn new_with_root_ptr(
        pagable: &'a mut dyn PagableSerializer,
        state: Arc<StarlarkSerState>,
        root: FrozenHeapPtr,
    ) -> Self {
        Self::recover_from_pagable(pagable, state, StarlarkSerializeScope { root: Some(root) })
    }

    /// Get or create the storage-owned `StarlarkSerState`. Also the point at
    /// which the storage starts indexing heaps by identity, ahead of any heap
    /// this serialization writes.
    pub(crate) fn get_or_create_state(
        serializer: &mut dyn PagableSerializer,
    ) -> Arc<StarlarkSerState> {
        let context = serializer.storage_context();
        register_heap_key_index(context);
        context.get_or_init(StarlarkSerState::new)
    }
}

impl StarlarkSerializeContext for StarlarkSerializerImpl<'_> {
    fn pagable(&mut self) -> &mut dyn PagableSerializer {
        self.pagable
    }

    fn serialization_scope(&self) -> StarlarkSerializeScope {
        StarlarkSerializeScope { root: self.root }
    }

    fn serialize_value(&mut self, v: Value<'_>) -> crate::Result<()> {
        if !v.is_frozen() {
            // Only frozen heaps are serialized, and they hold no unfrozen values.
            return Err(internal_error!(
                "Attempted to serialize a non-frozen value of type `{}`",
                v.get_type()
            ));
        }
        match v.ptr_value().tags() {
            PointerTags::OtherFrozen | PointerTags::StrFrozen => {
                // Check if this is a static value first.
                if let Some(static_id) = get_static_value_id(v) {
                    let serialized = SerializedFrozenValue::Static(static_id);
                    serialized.pagable_serialize(self.pagable)?;
                    return Ok(());
                }

                let is_str = v.ptr_value().tags() == PointerTags::StrFrozen;
                // Payload pointer, must match the key used in `Arena::build_ptr_to_offset_map`.
                let raw_ptr = v.get_ref().value.ptr as usize;

                let resolved = match self.state.lookup_ptr(raw_ptr) {
                    Some(resolved) => Some(resolved),
                    None => match self.root {
                        Some(root) => self
                            .state
                            .repair_and_lookup_ptr(root, raw_ptr)
                            .map_err(crate::Error::new_other)?,
                        None => None,
                    },
                };
                let Some((heap_id, value_index)) = resolved else {
                    return Err(PagableError::FrozenValueNotRegistered {
                        raw_ptr,
                        target_type: v.get_type(),
                        chunk_index_diagnostic: self.state.lookup_ptr_diagnostic(raw_ptr),
                        live_heap_diagnostic: self.state.lookup_live_heap_diagnostic(raw_ptr),
                    }
                    .into());
                };

                let serialized = SerializedFrozenValue::HeapPtr {
                    heap_id,
                    value_index,
                    is_str,
                };
                serialized.pagable_serialize(self.pagable)?;
                return Ok(());
            }
            PointerTags::Int => {
                let int_val = v.unpack_inline_int().expect("Int tag implies inline int");
                let serialized = SerializedFrozenValue::InlineInt(int_val.to_i32());
                serialized.pagable_serialize(self.pagable)?;
            }
            PointerTags::OtherUnfrozen | PointerTags::StrUnfrozen => {
                unreachable!("checked to be frozen above")
            }
        }
        Ok(())
    }
}
