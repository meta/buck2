/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::any::TypeId;
use std::cmp::Reverse;
use std::collections::HashMap;
use std::hash::BuildHasherDefault;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::thread;
use std::thread::Thread;
use std::time::Duration;
use std::time::Instant;

use dashmap::DashMap;
use dashmap::mapref::entry::Entry;
use dupe::Dupe;
use either::Either;
use once_cell::sync::OnceCell;
use parking_lot::Mutex;

use crate::arc_erase::ArcErase;
use crate::arc_erase::ArcEraseDyn;
use crate::arc_erase::ArcSerializeOutcome;
use crate::arc_erase::WeakEraseDyn;
use crate::hashers::TypeIdDashMap;
use crate::hashers::TypeIdHasher;
use crate::storage::data::DataKey;
use crate::storage::data::PagableData;
use crate::storage::support::SerializerForPaging;
use crate::traits::PagableSerializer;
use crate::traits::StorageContext;

/// Shards for the binding map. It changes mostly in bulk, at page-out and at
/// the sweep after it, and page-ins of one key are already serialized by
/// [`DeserializedArcCache::get_or_page_in`], so a few shards are enough and
/// the rounding waste of many power-of-two tables is not paid.
const SHARDS: usize = 64;

/// Thread-safe cache of arcs keyed by `(TypeId, DataKey)`.
///
/// Each key is bound to at most one allocation, held weakly: the cache hands
/// out the identity every live referrer shares without keeping it resident.
/// Once the allocation is dropped, the next page-in binds a fresh one and
/// [`evict_expired`](Self::evict_expired) discards the stale entry.
///
/// A bound key costs its map bucket and the boxed weak, with no allocation of
/// its own: a page-out of a large graph leaves millions of bindings behind.
pub struct DeserializedArcCache {
    map: DashMap<(TypeId, DataKey), Slot>,
    next_binding_order: AtomicU64,
}

/// What [`DeserializedArcCache::evict_expired`] did. Concurrent page-ins can bind and rebind
/// keys while it runs, so the counts describe this call, not the cache.
#[derive(Debug, Default)]
pub struct EvictExpiredStats {
    /// Passes over the map, including the last one, which removes nothing.
    pub passes: usize,
    /// Bindings visited across all passes.
    pub entries_examined: usize,
    pub removed: usize,
    pub elapsed: Duration,
}

/// What a `(TypeId, DataKey)` holds: its binding, or the gate of the page-in
/// about to bind it. Concurrent page-ins of one key wait on the gate, so the
/// key deserializes at most once between them.
enum Slot {
    Bound {
        weak: Box<dyn WeakEraseDyn>,
        /// When the key was bound, so eviction can visit newer bindings first. Only a hint:
        /// rebinding a key out of order costs extra passes, never correctness.
        order: u64,
    },
    PagingIn(Arc<Mutex<()>>),
}

impl Slot {
    fn live(&self) -> Option<Box<dyn ArcEraseDyn>> {
        match self {
            Slot::Bound { weak, .. } => weak.upgrade(),
            Slot::PagingIn(_) => None,
        }
    }

    fn expired(&self) -> bool {
        matches!(self, Slot::Bound { weak, .. } if weak.is_expired())
    }
}

/// Per-allocation serialization slots for one type view.
type IdentityDashMap = DashMap<usize, Arc<ArcSerSlot>>;

/// Completed and in-progress Arc serializations shared across page-out workers.
pub struct ArcSerCache {
    /// One allocation can be serialized through multiple type views, such as
    /// `Arc<T>` and `Arc<dyn Trait>`. They share a pointer identity but have
    /// different wire formats, so each view needs a distinct slot. Partitioning
    /// by type also avoids storing a `TypeId` in every per-allocation key.
    by_type: TypeIdDashMap<Arc<IdentityDashMap>>,
    /// Arcs written during this page-out, waiting to be bound to their key
    /// until the rows the key depends on have committed. Bound earlier, a later
    /// page-out would reference a row that a discarded queue never wrote.
    ///
    /// A worker pushes an arc before the arc's slot has its result, so that the arc is
    /// here by the time anything that points to it is handed back. Each worker pushes to
    /// one of these lists, and a worker that shared a list with another would contend
    /// with it on every arc. `take_covered` moves entries to `waiting` before it scans
    /// them, so a scan of everything waiting never holds up a worker.
    unbound: Box<[IsolatedCacheLine<Mutex<Vec<UnboundArc>>>]>,
    /// How many arcs `unbound` holds, so that `take_covered` locks its lists only if
    /// they hold any. A worker counts an arc as it pushes it, so whoever sees an item
    /// handed back also sees the arcs that the item's row points to counted.
    unbound_len: AtomicUsize,
    /// The list of `unbound` that the next worker pushes to.
    next_unbound: AtomicUsize,
    waiting: Mutex<Vec<UnboundArc>>,
    /// The tasks that workers have handed over, and the workers that wait for one.
    shared: Mutex<SharedTasks>,
    /// How many workers `shared` has idle. A worker hands tasks over only while some are,
    /// and reads this before each task, so it is not behind the lock.
    idle: AtomicUsize,
    /// How many tasks `shared` has. A worker reads this as it finishes each item, to take
    /// the lock only if there is a task.
    handed_over: AtomicUsize,
}

type UnboundArc = (Box<dyn ArcEraseDyn>, DataKey, WriteTicket);

/// How many lists [`ArcSerCache::unbound`] has.
const UNBOUND_LISTS: usize = 512;

/// Puts `T` on its own 128-byte block, so that a write to it does not invalidate the cache
/// line that holds its neighbor. 128 bytes covers a 64-byte line and the line that is
/// prefetched with it.
#[repr(align(128))]
struct IsolatedCacheLine<T>(T);

#[derive(Default)]
struct SharedTasks {
    /// Tasks for any worker to take.
    tasks: Vec<Task>,
    /// The workers that found no task and wait, parked, for their item to be written or
    /// for a task.
    idle: Vec<Thread>,
}

impl ArcSerCache {
    pub fn new() -> Self {
        Self {
            by_type: TypeIdDashMap::default(),
            unbound: (0..UNBOUND_LISTS)
                .map(|_| IsolatedCacheLine(Mutex::new(Vec::new())))
                .collect(),
            unbound_len: AtomicUsize::new(0),
            next_unbound: AtomicUsize::new(0),
            waiting: Mutex::new(Vec::new()),
            shared: Mutex::new(SharedTasks::default()),
            idle: AtomicUsize::new(0),
            handed_over: AtomicUsize::new(0),
        }
    }

    /// Removes and returns the written arcs whose rows `frontier` covers, for
    /// the caller to bind with [`PagableStorage::associate_arc_with_data_key`].
    pub fn take_covered(&self, frontier: &CommitFrontier) -> Vec<(Box<dyn ArcEraseDyn>, DataKey)> {
        let mut waiting = self.waiting.lock();
        if self.unbound_len.load(Ordering::Relaxed) > 0 {
            for unbound in &self.unbound {
                let mut unbound = unbound.0.lock();
                self.unbound_len.fetch_sub(unbound.len(), Ordering::Relaxed);
                waiting.append(&mut unbound);
            }
        }
        waiting
            .extract_if(.., |(_, _, ticket)| frontier.covers(ticket))
            .map(|(arc, key, _)| (arc, key))
            .collect()
    }

    /// Hands `tasks` over to the idle workers.
    fn share(&self, tasks: impl Iterator<Item = Task>) {
        let woken: Vec<Thread> = {
            let mut shared = self.shared.lock();
            let before = shared.tasks.len();
            shared.tasks.extend(tasks);
            self.handed_over.store(shared.tasks.len(), Ordering::SeqCst);
            let wake = (shared.tasks.len() - before).min(shared.idle.len());
            let at = shared.idle.len() - wake;
            let woken = shared.idle.split_off(at);
            self.idle.store(shared.idle.len(), Ordering::Relaxed);
            woken
        };
        for thread in woken {
            thread.unpark();
        }
    }

    /// A task that was handed over. With none and `or_idle`, the caller is idle until it
    /// calls [`leave_idle`](Self::leave_idle): `share` and `abandon` unpark it.
    fn take_shared(&self, or_idle: bool) -> Option<Task> {
        if !or_idle && self.handed_over.load(Ordering::SeqCst) == 0 {
            return None;
        }
        let mut shared = self.shared.lock();
        let task = shared.tasks.pop();
        self.handed_over.store(shared.tasks.len(), Ordering::SeqCst);
        if task.is_none() && or_idle {
            shared.idle.push(thread::current());
            self.idle.store(shared.idle.len(), Ordering::Relaxed);
        }
        task
    }

    fn leave_idle(&self) {
        let mut shared = self.shared.lock();
        let me = thread::current().id();
        shared.idle.retain(|thread| thread.id() != me);
        self.idle.store(shared.idle.len(), Ordering::Relaxed);
    }

    /// A worker gives up with `tasks` left. The others take them over, and the idle ones
    /// are unparked to look again at whether they are cancelled.
    fn abandon(&self, tasks: Vec<Task>) {
        let woken = {
            let mut shared = self.shared.lock();
            shared.tasks.extend(tasks);
            self.handed_over.store(shared.tasks.len(), Ordering::SeqCst);
            self.idle.store(0, Ordering::Relaxed);
            std::mem::take(&mut shared.idle)
        };
        for thread in woken {
            thread.unpark();
        }
    }

    /// Binds every written arc whose rows `frontier` covers to its key.
    pub fn bind_covered<S: PagableStorage + ?Sized>(&self, storage: &S, frontier: &CommitFrontier) {
        for (arc, key) in self.take_covered(frontier) {
            storage.associate_arc_with_data_key(&*arc, key);
        }
    }

    /// Forgets the arcs still waiting to be bound, for a page-out whose queued
    /// rows are being discarded.
    pub fn discard_unbound(&self) {
        for unbound in &self.unbound {
            let mut unbound = unbound.0.lock();
            self.unbound_len.fetch_sub(unbound.len(), Ordering::Relaxed);
            unbound.clear();
        }
        self.waiting.lock().clear();
    }

    fn by_identity(&self, type_id: TypeId) -> Arc<IdentityDashMap> {
        match self.by_type.get(&type_id) {
            Some(entry) => entry.dupe(),
            None => self
                .by_type
                .entry(type_id)
                .or_insert_with(|| Arc::new(IdentityDashMap::default()))
                .dupe(),
        }
    }

    pub fn len(&self) -> usize {
        self.by_type.iter().map(|entry| entry.value().len()).sum()
    }

    /// Consumes the cache and returns its slots in chunks of at most `chunk_size`, so that the
    /// caller can drop them on several threads.
    pub fn into_slot_chunks(self, chunk_size: usize) -> Vec<SlotChunk> {
        let mut slots = self
            .by_type
            .into_iter()
            // Every view of the cache borrows it, so no other holder of a map is left.
            .filter_map(|(type_id, by_identity)| Some((type_id, Arc::into_inner(by_identity)?)))
            .flat_map(|(type_id, by_identity)| {
                let slots = by_identity.into_iter();
                slots.map(move |(identity, slot)| (type_id, identity, slot))
            });
        std::iter::from_fn(|| {
            let mut chunk = SlotChunk::default();
            for (type_id, identity, slot) in slots.by_ref().take(chunk_size) {
                match chunk.by_type.last_mut() {
                    Some((last, of_type)) if *last == type_id => of_type.push((identity, slot)),
                    _ => chunk.by_type.push((type_id, vec![(identity, slot)])),
                }
            }
            (!chunk.by_type.is_empty()).then_some(chunk)
        })
        .collect()
    }
}

/// Some of the slots of an [`ArcSerCache`], for a thread to drop.
#[derive(Default)]
pub struct SlotChunk {
    /// The slots by the type of their arcs, each with the identity it is the slot of.
    by_type: Vec<(TypeId, Vec<(usize, Arc<ArcSerSlot>)>)>,
}

impl SlotChunk {
    pub fn len(&self) -> usize {
        self.by_type.iter().map(|(_, slots)| slots.len()).sum()
    }

    /// Drops the slots, but for those of the arcs whose rows `frontier` covers and that took
    /// at least `min_rows` rows to write: an arc's own row and the rows of the arcs below it,
    /// where an arc that several point to counts for each of them.
    ///
    /// What is left of the chunks of a cache makes a cache again, and a page-out that starts
    /// from that one does not write those arcs again. For the page-out after one that was
    /// cancelled, which reaches what that one wrote: most of the arcs are small, and most of
    /// the rows are below a few large ones.
    ///
    /// An arc that is kept stays allocated, also once nothing else holds it, until the cache
    /// it goes to is dropped.
    pub fn retain_covered_with_rows(&mut self, frontier: &CommitFrontier, min_rows: u32) {
        for (_, slots) in &mut self.by_type {
            slots.retain(|(_, slot)| {
                slot.rows.load(Ordering::Relaxed) >= min_rows
                    && matches!(slot.result.get(), Some(Some((_, ticket))) if frontier.covers(ticket))
            });
        }
    }
}

impl FromIterator<SlotChunk> for ArcSerCache {
    fn from_iter<I: IntoIterator<Item = SlotChunk>>(chunks: I) -> Self {
        let cache = ArcSerCache::new();
        let by_type = chunks.into_iter().flat_map(|chunk| chunk.by_type);
        for (type_id, slots) in by_type.filter(|(_, slots)| !slots.is_empty()) {
            let by_identity = cache.by_identity(type_id);
            for (identity, slot) in slots {
                by_identity.insert(identity, slot);
            }
        }
        cache
    }
}

/// A value that is not one of the values a page-out exists to write, for the page-out to write
/// as a row of its own. It goes through the page-out's [`ArcSerCache`], so what it shares with
/// the other values through `Arc`s is written once.
pub trait PageOutRoot: Send {
    /// Writes the value.
    fn serialize(&self, serializer: &mut dyn PagableSerializer) -> crate::Result<()>;

    /// The row `key` holds the value and has committed. Not called when the page-out is
    /// cancelled, or fails, before the row commits.
    fn committed(self: Box<Self>, key: DataKey);
}

/// One worker's view of a shared [`ArcSerCache`].
///
/// Memoizes the `TypeId` → per-type map resolution: per-type maps are only
/// ever inserted into `by_type`, never replaced, so a resolved handle stays
/// valid for the life of the cache and repeat lookups for a type skip the
/// concurrent outer map (and the refcount traffic of duping its `Arc`).
struct ArcSerCacheLocal<'a> {
    shared: &'a ArcSerCache,
    by_type: HashMap<TypeId, Arc<IdentityDashMap>, BuildHasherDefault<TypeIdHasher>>,
    /// The list of [`ArcSerCache::unbound`] that this worker pushes to.
    unbound: &'a Mutex<Vec<UnboundArc>>,
}

impl<'a> ArcSerCacheLocal<'a> {
    fn new(shared: &'a ArcSerCache) -> Self {
        Self {
            shared,
            by_type: HashMap::default(),
            unbound: &shared.unbound
                [shared.next_unbound.fetch_add(1, Ordering::Relaxed) % UNBOUND_LISTS]
                .0,
        }
    }

    /// Queues a written arc to be bound to its key.
    fn push_unbound(&self, arc: UnboundArc) {
        let mut unbound = self.unbound.lock();
        unbound.push(arc);
        self.shared.unbound_len.fetch_add(1, Ordering::Relaxed);
    }

    fn get_or_insert(&mut self, arc: &dyn ArcEraseDyn) -> Arc<ArcSerSlot> {
        // An arc that only the value being written and its serializer hold is reached
        // through that value alone, so no other worker looks its slot up. Most arcs are
        // such, and a slot in the cache stays for the whole page-out. If something else
        // comes to hold the arc after this, the arc is written again, to the same row.
        if arc.strong_count().is_some_and(|count| count <= 2) {
            return Arc::new(ArcSerSlot::new(None));
        }
        let type_id = arc.as_arc_any().type_id();
        let Self {
            shared, by_type, ..
        } = self;
        let by_identity = by_type
            .entry(type_id)
            .or_insert_with(|| shared.by_identity(type_id));
        // Everything that points to an arc looks up the arc's slot, and `entry` locks out
        // every other lookup in the slot's part of the map, even of a slot that exists.
        if let Some(slot) = by_identity.get(&arc.identity()) {
            return slot.dupe();
        }
        by_identity
            .entry(arc.identity())
            .or_insert_with(|| Arc::new(ArcSerSlot::new(Some(arc.downgrade()))))
            .dupe()
    }
}

impl DeserializedArcCache {
    pub fn new() -> Self {
        Self {
            map: DashMap::with_shard_amount(SHARDS),
            next_binding_order: AtomicU64::new(0),
        }
    }

    /// The live allocation bound to `(type_id, key)`, if any.
    pub fn get(&self, type_id: &TypeId, key: &DataKey) -> Option<Box<dyn ArcEraseDyn>> {
        self.map.get(&(*type_id, *key))?.live()
    }

    /// Returns the allocation bound to `(type_id, key)`, or binds the one
    /// `page_in` produces. Concurrent callers for one key run `page_in` at most
    /// once between them; the rest block and share its result.
    pub fn get_or_page_in<E>(
        &self,
        type_id: TypeId,
        key: DataKey,
        page_in: impl FnOnce() -> Result<Box<dyn ArcEraseDyn>, E>,
    ) -> Result<Box<dyn ArcEraseDyn>, E> {
        if let Some(live) = self.get(&type_id, &key) {
            return Ok(live);
        }
        let gate = Arc::new(Mutex::new(()));
        // Locked before it is published and until the binding is, so waiters
        // block on it and find the binding when they retry.
        let held = gate.lock();
        loop {
            let replaced = match self.map.entry((type_id, key)) {
                Entry::Occupied(mut occupied) => {
                    if let Some(live) = occupied.get().live() {
                        return Ok(live);
                    }
                    if let Slot::PagingIn(other) = occupied.get() {
                        let other = other.dupe();
                        drop(occupied);
                        // Wait for the holder, then look again. Never this
                        // thread's own gate: a key is the hash of its row,
                        // nested keys included, so no value can reference
                        // itself and `page_in` cannot reach the same key.
                        drop(other.lock());
                        continue;
                    }
                    Some(occupied.insert(Slot::PagingIn(gate.dupe())))
                }
                Entry::Vacant(vacant) => {
                    vacant.insert(Slot::PagingIn(gate.dupe()));
                    None
                }
            };
            // Dropped outside the shard lock: a strong-as-weak binding frees its value.
            drop(replaced);
            break;
        }
        let result = page_in().map(|arc| self.bind_unless_live(type_id, key, arc));
        if result.is_err() {
            // Unless a page-out bound the key meanwhile, leave it to the next caller.
            self.map.remove_if(
                &(type_id, key),
                |_, slot| matches!(slot, Slot::PagingIn(own) if Arc::ptr_eq(own, &gate)),
            );
        }
        drop(held);
        result
    }

    /// Binds `arc` to `(type_id, key)` and returns it, unless a live allocation
    /// was bound meanwhile, in which case that one is returned instead: a
    /// page-out registered it from a resident object graph, while nothing but
    /// the caller holds `arc` yet. Keys are content hashes, so two allocations
    /// of one key are not a fault, but handing out both would split identity.
    fn bind_unless_live(
        &self,
        type_id: TypeId,
        key: DataKey,
        arc: Box<dyn ArcEraseDyn>,
    ) -> Box<dyn ArcEraseDyn> {
        let previous = match self.map.entry((type_id, key)) {
            Entry::Occupied(mut occupied) => {
                if let Some(live) = occupied.get().live() {
                    drop(occupied);
                    return live;
                }
                Some(occupied.insert(self.bound_slot(&*arc)))
            }
            Entry::Vacant(vacant) => {
                vacant.insert(self.bound_slot(&*arc));
                None
            }
        };
        // Dropped outside the shard lock: a strong-as-weak binding frees its value.
        drop(previous);
        arc
    }

    /// Replaces any earlier binding of `(type_id, key)`: the newest resident
    /// allocation is the one live object graphs hold, so page-in must hand out
    /// that identity rather than an older allocation that happens to survive.
    fn bind(&self, type_id: TypeId, key: DataKey, arc: &dyn ArcEraseDyn) {
        // Dropped outside the shard lock: a strong-as-weak binding frees its value.
        let previous = self.map.insert((type_id, key), self.bound_slot(arc));
        drop(previous);
    }

    fn bound_slot(&self, arc: &dyn ArcEraseDyn) -> Slot {
        Slot::Bound {
            weak: arc.downgrade(),
            order: self.next_binding_order.fetch_add(1, Ordering::Relaxed),
        }
    }

    /// Strong references to every live allocation of type `T` bound to a key.
    pub(crate) fn snapshot<T: ArcErase>(&self) -> Vec<T> {
        let type_id = TypeId::of::<T>();
        self.map
            .iter()
            .filter_map(|entry| {
                if entry.key().0 != type_id {
                    return None;
                }
                let arc = entry.value().live()?;
                Some(
                    arc.as_arc_any()
                        .downcast_ref::<T>()
                        .expect("deserialized Arc cache key must match its value type")
                        .dupe_strong(),
                )
            })
            .collect()
    }

    /// Binds `arc` to `key` when `arc` records `key` as its stored
    /// representation, so a later page-in of `key` reuses this allocation.
    pub fn register_resident(&self, key: DataKey, arc: &dyn ArcEraseDyn) {
        if arc.data_key() != Some(key) {
            return;
        }
        self.bind(arc.as_arc_any().type_id(), key, arc);
    }

    /// Drops entries whose allocation is gone, or that the cache alone keeps
    /// alive. A pass visits every entry, so this runs after a page-out or an
    /// eviction, where values drop in bulk, not per command.
    pub fn evict_expired(&self) -> EvictExpiredStats {
        let started = Instant::now();
        let mut stats = EvictExpiredStats::default();
        // Dropping a strong-as-weak binding frees its value, which may leave
        // the arcs inside it held by the cache alone, so passes repeat until
        // one frees nothing.
        loop {
            let bindings = self.bindings_in_eviction_order();
            stats.passes += 1;
            stats.entries_examined += bindings.len();
            let removed = self.remove_expired(bindings.into_iter().map(|(_, key)| key));
            stats.removed += removed;
            if removed == 0 {
                break;
            }
        }
        if stats.removed != 0 {
            // Removing entries leaves the tables at the size the bindings once needed.
            self.map.shrink_to_fit();
        }
        stats.elapsed = started.elapsed();
        stats
    }

    fn bindings_in_eviction_order(&self) -> Vec<(u64, (TypeId, DataKey))> {
        // Eager page-ins bind children before parents. Visiting the newest
        // bindings first lets dropping a parent make its children eligible in
        // this pass. Only keys and order are copied: another strong-as-weak
        // handle would itself prevent an allocation from becoming unique.
        let mut bindings: Vec<_> = self
            .map
            .iter()
            .filter_map(|entry| match entry.value() {
                Slot::Bound { order, .. } => Some((*order, *entry.key())),
                Slot::PagingIn(_) => None,
            })
            .collect();
        bindings.sort_unstable_by_key(|(order, _)| Reverse(*order));
        bindings
    }

    fn remove_expired(&self, keys: impl IntoIterator<Item = (TypeId, DataKey)>) -> usize {
        keys.into_iter()
            // A page-in may rebind after the snapshot. Eligibility belongs to
            // the current slot, never its snapshotted order or allocation.
            .filter_map(|key| self.map.remove_if(&key, |_, slot| slot.expired()))
            // Drop outside the shard lock and before visiting the next key:
            // a strong-as-weak value may be its children's last referrer.
            .map(|(_, slot)| drop(slot))
            .count()
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn clear(&self) {
        self.map.clear();
    }
}

/// Where a stored row sits in its backend's commit order: a sequence number
/// and the shards that must have committed past it. A row's ticket covers the
/// rows it references too, so a value is durable once [`CommitFrontier::covers`]
/// its ticket.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WriteTicket {
    shards: u64,
    seq: u64,
}

impl WriteTicket {
    /// A row the backend wrote through before returning, or one that already existed.
    pub const DURABLE: WriteTicket = WriteTicket { shards: 0, seq: 0 };

    /// Shards are a bit each; a backend with more must check this where it
    /// chooses its shard count.
    pub const MAX_SHARDS: usize = u64::BITS as usize;

    /// The `seq`th row enqueued across the backend, landing in `shard`.
    pub fn new(shard: usize, seq: u64) -> Self {
        assert!(
            shard < Self::MAX_SHARDS,
            "write tickets track at most {} shards",
            Self::MAX_SHARDS
        );
        WriteTicket {
            shards: 1 << shard,
            seq,
        }
    }

    /// A ticket covered only when both are.
    pub fn join(self, other: WriteTicket) -> WriteTicket {
        WriteTicket {
            shards: self.shards | other.shards,
            seq: self.seq.max(other.seq),
        }
    }
}

/// The backend's commit progress as of when it was taken: per shard, the
/// sequence number below which every row has committed. Rows enqueued after
/// the frontier was taken have larger sequence numbers and are never covered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitFrontier {
    committed_before: Vec<u64>,
}

impl CommitFrontier {
    /// Everything ever enqueued has been committed, and always will have been.
    pub fn everything() -> Self {
        Self::new(Vec::new())
    }

    pub fn new(committed_before: Vec<u64>) -> Self {
        CommitFrontier { committed_before }
    }

    /// Whether every row `ticket` depends on had committed when the frontier
    /// was taken.
    pub fn covers(&self, ticket: &WriteTicket) -> bool {
        let mut shards = ticket.shards;
        while shards != 0 {
            let shard = shards.trailing_zeros() as usize;
            shards &= shards - 1;
            let committed_before = self.committed_before.get(shard).copied();
            if committed_before.unwrap_or(u64::MAX) <= ticket.seq {
                return false;
            }
        }
        true
    }
}

/// Trait for storage backends that can persist and retrieve paged-out data.
///
/// Implement this trait to provide a custom storage backend for the pagable framework.
/// The storage supports two primary use cases:
/// - Local paging: evicting and reloading data from disk when memory pressure occurs
/// - Remote graph hydration: fetching pre-serialized graphs from remote storage with
///   optional caching of deserialized arcs to avoid repeated deserialization overhead
///
/// # What page-in requires
///
/// Page-in does not check what it reads; see
/// [`PagableDeserialize`](crate::PagableDeserialize). A backend has to return the data it was
/// given, unchanged, and to a reader built from the same code as the writer: stored hashes and
/// orders only hold there.
///
/// # Methods
///
/// - [`fetch_arc_or_data_blocking`](Self::fetch_arc_or_data_blocking): Try to fetch either
///   a cached deserialized arc or raw data synchronously
/// - [`fetch_data`](Self::fetch_data): Fetch raw serialized data asynchronously
/// - [`schedule_for_paging`](Self::schedule_for_paging): Schedule an arc for eviction to storage
#[async_trait::async_trait]
pub trait PagableStorage: Send + Sync + 'static {
    /// Returns the deserialized arcs cache for this storage backend.
    fn arc_cache(&self) -> &DeserializedArcCache;

    /// Associate a stored representation with its resident arc.
    ///
    /// The weak registration lets a later page-in reuse the exact allocation
    /// without keeping it alive or deserializing the stored representation.
    fn associate_arc_with_data_key(&self, arc: &dyn ArcEraseDyn, key: DataKey) {
        arc.set_data_key(key);
        self.arc_cache().register_resident(key, arc);
        self.storage_context().notify_arc_data_key(arc, key);
    }

    /// Attempts to fetch either a cached deserialized arc or raw data synchronously.
    fn fetch_arc_or_data_blocking(
        &self,
        type_id: &TypeId,
        key: &DataKey,
    ) -> anyhow::Result<Either<Box<dyn ArcEraseDyn>, Arc<PagableData>>> {
        if let Some(arc) = self.arc_cache().get(type_id, key) {
            return Ok(Either::Left(arc));
        }
        self.fetch_data_blocking(key).map(Either::Right)
    }

    /// Fetches raw serialized data synchronously.
    fn fetch_data_blocking(&self, key: &DataKey) -> anyhow::Result<Arc<PagableData>>;

    /// Fetches raw serialized data asynchronously.
    async fn fetch_data(&self, key: &DataKey) -> anyhow::Result<Arc<PagableData>>;

    /// Schedules a type-erased arc for background paging to storage.
    ///
    /// Called when a pagable arc becomes fully unpinned and eligible for eviction.
    fn schedule_for_paging(&self, arc: Box<dyn ArcEraseDyn>);

    /// Access state owned by this storage backend.
    fn storage_context(&self) -> &StorageContext;

    /// Stores a single [`PagableData`] blob and returns the [`DataKey`] that reads it
    /// back. The backend chooses the key. Storing the same data twice is expected to
    /// return the same key and write once, unless the first write was dropped
    /// ([`discard_unwritten`](Self::discard_unwritten)) or failed.
    ///
    /// Implementations may buffer writes internally and defer the actual I/O
    /// until [`flush`](Self::flush) is called.
    fn store_data(&self, data: PagableData) -> anyhow::Result<DataKey> {
        self.store_data_ticketed(data).map(|(key, _ticket)| key)
    }

    /// [`store_data`](Self::store_data), also returning where the row sits in
    /// the backend's commit order. Backends that write through return
    /// [`WriteTicket::DURABLE`].
    fn store_data_ticketed(&self, data: PagableData) -> anyhow::Result<(DataKey, WriteTicket)>;

    /// How far each shard's commits have progressed; see [`CommitFrontier`].
    /// Backends that write through return [`CommitFrontier::everything`].
    fn commit_frontier(&self) -> CommitFrontier;

    /// Drops every row stored but not yet committed. A write in progress
    /// takes no further row and commits the ones it has taken, at most one
    /// write buffer. Only sound while nothing refers to those rows: no value
    /// evicted against them and no arc bound to them. Backends that write
    /// through have nothing to drop.
    fn discard_unwritten(&self);

    /// Commit any buffered writes to persistent storage.
    ///
    /// Callers should invoke this after a batch of `store_data` calls to
    /// ensure all data is durably written. The default implementation is a
    /// no-op (for backends that write immediately in `store_data`).
    fn flush(&self) -> anyhow::Result<()> {
        Ok(())
    }

    /// [`flush`](Self::flush) that gives up after `timeout`: the rows not committed by then
    /// stay buffered, or are being written. For a caller that would rather drop them
    /// ([`discard_unwritten`](Self::discard_unwritten)) than wait for all of them. Backends
    /// that write through have nothing buffered.
    fn flush_within(&self, _timeout: Duration) {}

    /// Release memory held by the storage backend (e.g. SQLite page cache).
    fn release_memory(&self) {}

    /// Stores a previously-serialized item (and its transitively reachable arcs)
    /// to storage and returns its content-addressable [`DataKey`].
    ///
    /// The caller is responsible for the initial serialization: obtain
    /// `storage_context()`, build a [`SerializerForPaging`], serialize the value,
    /// `.finish()` to obtain `(item_data, item_arcs)`, then pass them in here
    /// along with the same `&StorageContext` (this method uses it to
    /// recursively serialize nested arcs).
    ///
    /// `finished` is a cache of arc serialization identity → `ArcSerSlot` shared
    /// across workers to prevent duplicate serialization.
    ///
    /// Returns `Err(PageOutError::Failed(e))` when the item's own row, or
    /// that of an arc claimed for it, hit the original error, or
    /// `Err(PageOutError::AlreadyFailed)` when an arc that another item
    /// claimed failed. Nothing cancels it.
    fn page_out_item(
        &self,
        item_data: Vec<u8>,
        item_arcs: Vec<Box<dyn ArcEraseDyn>>,
        finished: &ArcSerCache,
        storage_context: &StorageContext,
    ) -> Result<DataKey, PageOutError> {
        let (key, _ticket, _rows) =
            self.page_out_item_ticketed(item_data, item_arcs, finished, storage_context, &|| {
                false
            })?;
        finished.bind_covered(self, &self.commit_frontier());
        Ok(key)
    }

    /// [`page_out_item`](Self::page_out_item), also returning a ticket that
    /// covers the item's row and every arc row it references, including those
    /// another worker wrote during this page-out, and how many rows were
    /// stored for the item: its own, and one for each arc that no other item
    /// had claimed. The arcs written, also when it returns an error, are left
    /// in `finished` until the caller binds them with
    /// [`ArcSerCache::bind_covered`] once their rows have committed.
    ///
    /// Calls that share `finished` share the work. A call does not wait for an
    /// arc that another has claimed while it has something else to write, and
    /// what points to that arc is stored by the call that writes the arc. A
    /// call whose item waits for arcs of other calls writes, meanwhile, what
    /// those calls hand over: the rows it stores for another item count for
    /// that item.
    ///
    /// `cancelled` is asked before each row is written. Once it returns true the
    /// item's row is not written and this returns [`PageOutError::Cancelled`].
    /// From then on it has to return true to every item that shares `finished`:
    /// what the cancelled call had claimed may stay unwritten, and an item that
    /// waited for it asks `cancelled` why.
    fn page_out_item_ticketed(
        &self,
        item_data: Vec<u8>,
        item_arcs: Vec<Box<dyn ArcEraseDyn>>,
        finished: &ArcSerCache,
        storage_context: &StorageContext,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(DataKey, WriteTicket, usize), PageOutError> {
        let mut cache = ArcSerCacheLocal::new(finished);
        let item_slots: Vec<Arc<ArcSerSlot>> = item_arcs
            .iter()
            .map(|arc| cache.get_or_insert(&**arc))
            .collect();
        let item = Arc::new(ItemResult {
            written: OnceCell::new(),
            failure: Mutex::new(None),
            arc_rows: AtomicUsize::new(0),
            worker: thread::current(),
        });
        let mut tasks = Vec::new();
        let starts = start_unwritten(item_arcs, &item_slots, &item);
        await_arcs(
            NodeKind::Item(item.dupe()),
            item_data,
            &item_slots,
            &mut tasks,
        );
        tasks.extend(starts);

        // No worker waits while it has a task. A node that points to an arc another worker
        // claimed is finished by the worker that writes the last arc it waits for, so this
        // worker can run out of tasks before its item is written. It then takes tasks that
        // others hand over, or parks until there is one or the item is written.
        let written = loop {
            let ran = run_tasks(self, &mut tasks, &mut cache, storage_context, cancelled);
            let written = item.written.get();
            if ran == Ran::Cancelled {
                // The idle workers are unparked whether or not this one leaves tasks: after
                // a cancellation they wait for tasks that no worker is going to run.
                finished.abandon(tasks);
                return match written {
                    // An item that was written is handed back, also by a call that is
                    // cancelled.
                    Some(Some((key, ticket))) => Ok((*key, *ticket, item.rows())),
                    _ => Err(PageOutError::Cancelled),
                };
            }
            // A task that was handed over unparked one idle worker to take it, which may be
            // this one, so a worker whose item is written still looks for a task before it
            // leaves: the workers that wait for the task may all be parked.
            match (finished.take_shared(written.is_none()), written) {
                (Some(task), _) => tasks.push(task),
                (None, Some(written)) => break *written,
                (None, None) => {
                    // Whatever makes one of these true unparks this thread afterwards. If
                    // something were not to, the worker would still find out that it is
                    // cancelled, and the page-out would end.
                    if item.written.get().is_none() && !cancelled() {
                        thread::park_timeout(PARKED_CANCEL_CHECK);
                    }
                    finished.leave_idle();
                }
            }
        };
        // A task of another item that fails does not fail this call: the error is that
        // item's, and comes back from the call it was given to.
        let Some((key, ticket)) = written else {
            return Err(match item.failure.lock().take() {
                Some(e) => PageOutError::Failed(e),
                None => not_written_elsewhere(cancelled),
            });
        };
        Ok((key, ticket, item.rows()))
    }
}

/// How often a parked worker asks whether the page-out is cancelled.
const PARKED_CANCEL_CHECK: Duration = Duration::from_millis(100);

/// A step in writing what an item reaches. Any worker can take any step.
enum Task {
    /// Claim the arc and serialize it, unless it is claimed.
    Start {
        arc: Box<dyn ArcEraseDyn>,
        slot: Arc<ArcSerSlot>,
        /// The item that reached the arc, for which its row counts if this claims it.
        item: Arc<ItemResult>,
    },
    /// Store the row of a node, every arc of which has a result.
    Finish(Arc<Waiting>),
}

/// Something serialized, to be stored as a row once the arcs it points to have their keys.
struct Node {
    kind: NodeKind,
    data: Vec<u8>,
    /// The key of each arc it points to, once the arc is written. An arc that was not
    /// written leaves `None`, and then the node is not stored.
    arcs: Vec<Option<DataKey>>,
    /// Covers the rows of the arcs written so far.
    ticket: WriteTicket,
    /// What it took to write the arcs written so far (see [`ArcSerSlot::rows`]).
    arc_rows: u32,
}

enum NodeKind {
    Arc {
        arc: Box<dyn ArcEraseDyn>,
        slot: Arc<ArcSerSlot>,
        /// The item whose task claimed the arc.
        item: Arc<ItemResult>,
    },
    Item(Arc<ItemResult>),
}

/// The row of an item, for the worker that the item was given to.
struct ItemResult {
    /// `None` if an arc the item reaches was not written.
    written: OnceCell<Option<(DataKey, WriteTicket)>>,
    /// The error that kept the item from being written, if it was one in storing the item's
    /// row or in writing an arc that a task of the item claimed: the first, if several.
    /// Set, by the worker that ran the task, before `written` is.
    failure: Mutex<Option<anyhow::Error>>,
    /// How many arc rows are stored for the item: one for each arc that a task of the item
    /// claimed, whichever worker ran the task. They are all stored before the item is
    /// written.
    arc_rows: AtomicUsize,
    /// Unparked when `written` is set.
    worker: Thread,
}

impl ItemResult {
    fn fail(&self, error: anyhow::Error) {
        self.failure.lock().get_or_insert(error);
    }

    /// The rows stored for the item, its own included.
    fn rows(&self) -> usize {
        self.arc_rows.load(Ordering::Relaxed) + 1
    }
}

/// A node that waits for arcs it points to.
struct Waiting {
    /// How many of the arcs have no result yet, and one more while the node is still being
    /// registered with them. Whoever takes it to zero finishes the node.
    remaining: AtomicUsize,
    node: Mutex<Option<Node>>,
}

impl Waiting {
    /// Takes the result of the node's arc number `arc`, which took `rows` rows to write.
    fn deliver(&self, arc: usize, result: Option<(DataKey, WriteTicket)>, rows: u32) {
        let mut node = self.node.lock();
        let node = node
            .as_mut()
            .expect("finished only once every arc has a result");
        node.arc_rows = node.arc_rows.saturating_add(rows);
        if let Some((key, ticket)) = result {
            node.arcs[arc] = Some(key);
            node.ticket = node.ticket.join(ticket);
        }
    }
}

/// The tasks that start the arcs, of `arcs`, that have no result.
fn start_unwritten(
    arcs: Vec<Box<dyn ArcEraseDyn>>,
    slots: &[Arc<ArcSerSlot>],
    item: &Arc<ItemResult>,
) -> Vec<Task> {
    arcs.into_iter()
        .zip(slots)
        .filter(|(_, slot)| slot.result.get().is_none())
        .map(|(arc, slot)| Task::Start {
            arc,
            slot: slot.dupe(),
            item: item.dupe(),
        })
        .collect()
}

/// Makes a node of what `kind` serialized to, to be finished once every arc it points to
/// has a result: by a task pushed to `tasks` if they all have one, and otherwise by the
/// worker that gives the last its result.
fn await_arcs(kind: NodeKind, data: Vec<u8>, slots: &[Arc<ArcSerSlot>], tasks: &mut Vec<Task>) {
    let waiting = Arc::new(Waiting {
        remaining: AtomicUsize::new(1),
        node: Mutex::new(Some(Node {
            kind,
            data,
            arcs: vec![None; slots.len()],
            ticket: WriteTicket::DURABLE,
            arc_rows: 0,
        })),
    });
    for (arc, slot) in slots.iter().enumerate() {
        let result = match slot.result.get() {
            Some(result) => *result,
            None => {
                let mut waiters = slot.waiters.lock();
                match slot.result.get() {
                    Some(result) => *result,
                    None => {
                        waiting.remaining.fetch_add(1, Ordering::Relaxed);
                        waiters.get_or_insert_default().push((waiting.dupe(), arc));
                        continue;
                    }
                }
            }
        };
        waiting.deliver(arc, result, slot.rows.load(Ordering::Relaxed));
    }
    if waiting.remaining.fetch_sub(1, Ordering::AcqRel) == 1 {
        tasks.push(Task::Finish(waiting));
    }
}

/// Gives the arc of `slot` its result, hands the result to the nodes that wait for it, and
/// pushes to `tasks` those that waited for nothing else.
fn complete(slot: &ArcSerSlot, result: Option<(DataKey, WriteTicket)>, tasks: &mut Vec<Task>) {
    let waiters = {
        let mut waiters = slot.waiters.lock();
        let _ = slot.result.set(result);
        waiters.take()
    };
    let rows = slot.rows.load(Ordering::Relaxed);
    for (waiting, arc) in waiters.into_iter().flat_map(|waiters| *waiters) {
        waiting.deliver(arc, result, rows);
        if waiting.remaining.fetch_sub(1, Ordering::AcqRel) == 1 {
            tasks.push(Task::Finish(waiting));
        }
    }
}

/// How [`run_tasks`] stopped.
#[derive(PartialEq, Eq)]
enum Ran {
    /// No task is left.
    All,
    /// The page-out is cancelled. The tasks not yet run are left.
    Cancelled,
}

/// Runs `tasks`, and the tasks they lead to, until none are left. A task that fails is
/// its item's failure, and the rest are still run.
fn run_tasks<S: PagableStorage + ?Sized>(
    storage: &S,
    tasks: &mut Vec<Task>,
    cache: &mut ArcSerCacheLocal<'_>,
    storage_context: &StorageContext,
    cancelled: &dyn Fn() -> bool,
) -> Ran {
    let finished = cache.shared;
    loop {
        // One item reaches every arc below it, which can be most of what a page-out
        // writes, so a check between items alone would not stop it.
        if cancelled() {
            return Ran::Cancelled;
        }
        // The oldest are the ones this worker would reach last.
        if tasks.len() > 1 && finished.idle.load(Ordering::Relaxed) > 0 {
            finished.share(tasks.drain(..tasks.len() / 2));
        }
        let Some(task) = tasks.pop() else {
            return Ran::All;
        };
        match task {
            Task::Start { arc, slot, item } => {
                if !slot.try_claim() {
                    continue;
                }

                if let Some(key) = arc.data_key() {
                    storage.associate_arc_with_data_key(&*arc, key);
                    complete(&slot, Some((key, WriteTicket::DURABLE)), tasks);
                    continue;
                }

                let mut serializer = SerializerForPaging::new(storage_context);
                let (data, arcs) = match arc.serialize(&mut serializer) {
                    Ok(ArcSerializeOutcome::Serialized) => serializer.finish(),
                    Ok(ArcSerializeOutcome::ReuseDataKey(key)) => {
                        storage.associate_arc_with_data_key(&*arc, key);
                        complete(&slot, Some((key, WriteTicket::DURABLE)), tasks);
                        continue;
                    }
                    Err(e) => {
                        item.fail(e);
                        complete(&slot, None, tasks);
                        continue;
                    }
                };

                let child_slots: Vec<Arc<ArcSerSlot>> =
                    arcs.iter().map(|arc| cache.get_or_insert(&**arc)).collect();
                let starts = start_unwritten(arcs, &child_slots, &item);
                let node = NodeKind::Arc { arc, slot, item };
                await_arcs(node, data, &child_slots, tasks);
                tasks.extend(starts);
            }
            Task::Finish(waiting) => {
                let Node {
                    kind,
                    data,
                    arcs,
                    ticket,
                    arc_rows,
                } = waiting.node.lock().take().expect("finished once");
                let item = match &kind {
                    NodeKind::Arc { item, .. } | NodeKind::Item(item) => item,
                };
                let arcs: Option<Vec<DataKey>> = arcs.into_iter().collect();
                let written = arcs.and_then(|arcs| {
                    match storage.store_data_ticketed(PagableData { data, arcs }) {
                        Ok((key, own)) => Some((key, ticket.join(own))),
                        Err(e) => {
                            item.fail(e);
                            None
                        }
                    }
                });
                match kind {
                    NodeKind::Arc { arc, slot, item } => {
                        if let Some((key, ticket)) = written {
                            item.arc_rows.fetch_add(1, Ordering::Relaxed);
                            // Binding an arc that keeps no key does nothing, and most arcs
                            // keep none.
                            if arc.keeps_data_key() {
                                cache.push_unbound((arc, key, ticket));
                            }
                            // Before the result: whoever finds the result reads this.
                            slot.rows
                                .store(arc_rows.saturating_add(1), Ordering::Relaxed);
                        }
                        complete(&slot, written, tasks);
                    }
                    NodeKind::Item(item) => {
                        let _ = item.written.set(written);
                        item.worker.unpark();
                    }
                }
            }
        }
    }
}

/// Why an arc that another item claimed was not written.
fn not_written_elsewhere(cancelled: &dyn Fn() -> bool) -> PageOutError {
    if cancelled() {
        PageOutError::Cancelled
    } else {
        PageOutError::AlreadyFailed
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PageOutError {
    /// The item, or an arc claimed for it, hit an error (serialization or storage).
    #[error("page-out failed: {0}")]
    Failed(anyhow::Error),
    /// An arc that another item claimed failed, error already propagated.
    #[error("page-out already failed on another worker")]
    AlreadyFailed,
    /// The page-out was cancelled before the item was written.
    #[error("page-out cancelled")]
    Cancelled,
}

/// Slot for tracking an in-progress or completed arc serialization.
pub struct ArcSerSlot {
    /// Set to `true` by the first worker to claim this arc.
    claimed: AtomicBool,
    /// The key and the ticket covering the arc's row and its children on
    /// success, `None` on failure. Set with `waiters` locked.
    result: OnceCell<Option<(DataKey, WriteTicket)>>,
    /// The nodes that point to the arc and wait for its result, each with which of its
    /// arcs this is. Boxed: a page-out has tens of millions of slots, and few have a node
    /// waiting at a time.
    waiters: Mutex<Option<Box<Vec<(Arc<Waiting>, usize)>>>>,
    /// How many rows it takes to write the arc where none of them is stored: its own, and
    /// those of the arcs below it, an arc that several point to counted for each of them.
    /// Zero until the arc is written, and for an arc whose row was there already.
    rows: AtomicU32,
    /// Keeps the allocation, and so the identity this slot is keyed by, from being reused by
    /// another arc while the cache lives. `None` for a slot that is not in the cache.
    _keep: Option<Box<dyn WeakEraseDyn>>,
}

impl ArcSerSlot {
    fn new(keep: Option<Box<dyn WeakEraseDyn>>) -> Self {
        Self {
            claimed: AtomicBool::new(false),
            result: OnceCell::new(),
            waiters: Mutex::new(None),
            rows: AtomicU32::new(0),
            _keep: keep,
        }
    }

    /// Claims this slot for the caller, unless it is claimed already.
    fn try_claim(&self) -> bool {
        !self.claimed.swap(true, Ordering::AcqRel)
    }
}

#[cfg(test)]
mod tests;
