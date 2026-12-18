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

//! Lists of arcs read with helper threads (`#[pagable(overlap_vec)]`) that have Starlark
//! values below them, and such a list below a Starlark value.
//!
//! The reader of a list waits for its helpers, and nothing keeps track of that wait. A
//! thread that builds a Starlark value is one that other threads may come to wait for, so
//! it reads a list alone. A thread that builds none can wait for helpers, and those build
//! values like any other thread.

use std::sync::Barrier;
use std::sync::Mutex;
use std::sync::mpsc;
use std::thread;
use std::thread::ThreadId;
use std::time::Duration;

use dupe::Dupe;
use pagable::PagableDeserializer;
use pagable::PagableSerializer;
use pagable::storage::OverlapListLoads;
use pagable::storage::handle::PagableStorageHandle;
use pagable::storage::in_memory::InMemoryPagableStorage;
use pagable::storage::support::SerializerForPaging;

use super::*;

/// The values in each heap of a tower.
const VALUES: usize = 16;

/// The heaps of a tower above its lowest one.
const HEAPS_ABOVE: usize = 6;

/// The arcs in a list.
const LISTED: usize = 32;

/// The reads of every [`SlowToRead`], as the tag of the one read and the thread that read it.
static READS: Mutex<Vec<(u64, ThreadId)>> = Mutex::new(Vec::new());

/// Takes long enough to read for the list it is in to get helpers, and notes the thread
/// that reads it.
#[derive(Debug)]
struct SlowToRead {
    /// Tells the reads of one test from those of another.
    tag: u64,
}

impl PagableSerialize for SlowToRead {
    fn pagable_serialize(&self, serializer: &mut dyn PagableSerializer) -> pagable::Result<()> {
        self.tag.pagable_serialize(serializer)
    }
}

impl<'de> PagableDeserialize<'de> for SlowToRead {
    fn pagable_deserialize<D: PagableDeserializer<'de> + ?Sized>(
        deserializer: &mut D,
    ) -> pagable::Result<Self> {
        let tag = u64::pagable_deserialize(deserializer)?;
        thread::sleep(Duration::from_millis(1));
        READS.lock().unwrap().push((tag, thread::current().id()));
        Ok(SlowToRead { tag })
    }
}

/// The threads that read a [`SlowToRead`] with `tag`, one entry for each read.
fn read_by(tag: u64) -> Vec<ThreadId> {
    let reads = READS.lock().unwrap();
    let with_tag = reads.iter().filter(|(read, _)| *read == tag);
    with_tag.map(|(_, thread)| *thread).collect()
}

/// What an arc of a list holds: Starlark values in a heap that the other arcs share.
#[derive(Debug, Pagable)]
struct Roots {
    slow: SlowToRead,
    /// Where the arc is in its list. Rows are content addressed, and without it two arcs
    /// with the same roots would be one row.
    index: usize,
    roots: Vec<OwnedFrozen<Value<'static>>>,
}

/// An arc whose `Vec` is read with `deserialize_arc_vec`.
#[derive(Debug, Pagable)]
#[pagable(overlap_vec)]
struct ListedRoots(Arc<Roots>);

/// A Starlark value with a list of arcs below it.
#[derive(
    Debug,
    Display,
    Allocative,
    ProvidesStaticType,
    NoSerialize,
    StarlarkPagable
)]
#[display("ListHolder")]
struct ListHolder {
    #[allocative(skip)]
    #[starlark_pagable(pagable)]
    listed: Vec<ListedRoots>,
}

starlark_simple_value!(ListHolder);

#[starlark_value(type = "ListHolder")]
impl<'v> StarlarkValue<'v> for ListHolder {}

/// A list whose arcs hold values of the top heap of a tower. Value `i` of a heap refers to
/// value `i + 1` of the heap below, so the values reached from two arcs overlap: a thread
/// that builds those of one arc meets values that the threads of other arcs are building.
fn listed_roots(tag: u64, name: &str) -> Vec<ListedRoots> {
    let lowest = ErasingHeap::new();
    let mut values: Vec<_> = (0..VALUES)
        .map(|count| lowest.alloc_simple(SimpleData { flag: true, count }))
        .collect();
    let mut owner = lowest.into_ref_named(TestHeapName::heap_name(&format!("{name}_0")));
    for above in 1..=HEAPS_ABOVE {
        let heap = ErasingHeap::new();
        heap.add_reference(owner.owner());
        values = (0..VALUES)
            .map(|i| heap.alloc_ref_data(i, values[(i + 1) % VALUES]))
            .collect();
        owner = heap.into_ref_named(TestHeapName::heap_name(&format!("{name}_{above}")));
    }
    // SAFETY: `owner` owns the arena hosting every value of the top heap.
    let root = |i: usize| unsafe { OwnedFrozen::from_erased(owner.clone(), values[i % VALUES]) };
    (0..LISTED)
        .map(|i| {
            ListedRoots(Arc::new(Roots {
                slow: SlowToRead { tag },
                index: i,
                roots: vec![root(i), root(i + 5)],
            }))
        })
        .collect()
}

/// The count of the `SimpleData` at the bottom of the tower below `root`.
fn count_below(root: &OwnedFrozen<Value<'static>>) -> usize {
    let mut value = root.as_ref().value();
    while let Some(above) = value.downcast_ref::<RefData>() {
        value = above.target;
    }
    let lowest = value.downcast_ref::<SimpleData>();
    lowest.expect("a tower ends in a SimpleData").count
}

/// Checks that `listed` holds what [`listed_roots`] made.
fn assert_listed_roots(listed: &[ListedRoots]) {
    assert_eq!(listed.len(), LISTED);
    for (i, ListedRoots(arc)) in listed.iter().enumerate() {
        assert_eq!(arc.index, i);
        let counts: Vec<_> = arc.roots.iter().map(count_below).collect();
        let below = |i: usize| (i + HEAPS_ABOVE) % VALUES;
        assert_eq!(counts, [below(i), below(i + 5)], "the roots of arc {i}");
    }
}

/// Several threads read one list at the same time, each with helper threads, and every
/// thread builds values that others are building. Each arc is read once and no thread is
/// left waiting.
#[test]
fn test_threads_read_a_list_with_starlark_values_below_it_on_helper_threads() -> crate::Result<()> {
    const READERS: usize = 4;
    const ROUNDS: u64 = 5;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .build()
        .expect("test runtime");
    let mut read_on_helpers = 0;

    for round in 0..ROUNDS {
        let tag = 1000 + round;
        let listed = listed_roots(tag, &format!("listed_by_threads_{round}"));
        let backing = InMemoryPagableStorage::new();
        let storage = backing.handle();
        let mut ser = SerializerForPaging::new(storage.storage_context());
        listed
            .pagable_serialize(&mut ser)
            .map_err(crate::Error::new_other)?;
        let (data, arcs) = ser.finish();
        let key = storage
            .page_out_item(data, arcs, &ArcSerCache::new(), storage.storage_context())
            .map_err(crate::Error::new_other)?;
        storage.flush().map_err(crate::Error::new_other)?;
        drop(listed);
        storage.arc_cache().clear();

        let handle = PagableStorageHandle::new(storage.clone());
        handle.storage_context().get_or_init(|| OverlapListLoads);
        let data = storage
            .fetch_data_blocking(&key)
            .map_err(crate::Error::new_other)?;

        let start = Arc::new(Barrier::new(READERS));
        let (done, results) = mpsc::channel();
        for _ in 0..READERS {
            let (runtime, handle, data) = (runtime.handle().clone(), handle.dupe(), data.dupe());
            let (start, done) = (start.clone(), done.clone());
            thread::spawn(move || {
                let _entered = runtime.enter();
                start.wait();
                let mut de = handle.root_deserializer(key, &data);
                let listed = Vec::<ListedRoots>::pagable_deserialize(&mut de);
                // The test has given up on this reader if nothing receives.
                drop(done.send((thread::current().id(), listed)));
            });
        }
        drop(done);

        // Not joined, so that readers that wait for each other fail the test and do not
        // hang it.
        let mut readers = Vec::new();
        let mut read = Vec::new();
        for _ in 0..READERS {
            let (reader, listed) = results
                .recv_timeout(Duration::from_secs(60))
                .expect("a reader does not finish: it panicked, or threads wait for each other");
            let listed = listed.map_err(crate::Error::new_other)?;
            assert_listed_roots(&listed);
            readers.push(reader);
            read.push(listed);
        }

        let read_by = read_by(tag);
        assert_eq!(read_by.len(), LISTED, "each arc is read once");
        let on_helpers = read_by.iter().filter(|thread| !readers.contains(thread));
        read_on_helpers += on_helpers.count();
    }
    // Over the rounds, as a helper gets its thread late on a busy machine.
    assert!(read_on_helpers > 0, "no arc was read on a helper thread");
    Ok(())
}

/// A thread that builds a Starlark value reads a list below that value alone, although the
/// list is slow enough to get helpers: other threads may come to wait for the value.
#[test]
fn test_a_list_below_a_starlark_value_is_read_by_the_thread_that_builds_the_value()
-> crate::Result<()> {
    let tag = 2000;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .build()
        .expect("test runtime");
    let _entered = runtime.enter();

    let heap = ErasingHeap::new();
    let holder = heap.alloc_simple(ListHolder {
        listed: listed_roots(tag, "listed_below_a_value"),
    });
    let owner = heap.into_ref_named(TestHeapName::heap_name("list_holder"));
    // SAFETY: `owner` owns the arena hosting `holder`.
    let holder: OwnedFrozen<Value> = unsafe { OwnedFrozen::from_erased(owner, holder) };

    let backing = InMemoryPagableStorage::new();
    let storage = backing.handle();
    let handle = PagableStorageHandle::new(storage.clone());
    handle.storage_context().get_or_init(|| OverlapListLoads);
    let key = ser_owned_frozen_value_into_storage(&backing, &holder)?;
    storage.flush().map_err(crate::Error::new_other)?;
    drop(holder);
    storage.arc_cache().clear();

    let restored = deser_owned_frozen_from_storage(&backing, &handle, &key)?;

    let holder = restored.as_ref().value().downcast_ref::<ListHolder>();
    assert_listed_roots(&holder.expect("the restored root is a ListHolder").listed);
    assert_eq!(read_by(tag), [thread::current().id(); LISTED]);
    Ok(())
}
