/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::collections::hash_map::DefaultHasher;
use std::hash::Hash;
use std::hash::Hasher;
use std::mem;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use mini_map::MiniMutInsertionMap;
use mini_map::MiniMutInsertionSet;

use crate::DynSlice;
use crate::Embed;
use crate::Emplace;
use crate::ErasedThinArc;
use crate::FromIter;
use crate::InsertionMap;
use crate::SelfDescribing;
use crate::Slice2;
use crate::SortedMap;
use crate::ThinArc;
use crate::ThinArcBorrow;
use crate::ThinBox;
use crate::alloc_arc;
use crate::alloc_box;
use crate::alloc_rc;
use crate::embed;

/// Counts drops, to check that embedded values drop their contents exactly once. Equal to and
/// hashes like any other `Counted` sharing its counter.
#[derive(Debug, Clone)]
struct Counted(Arc<AtomicUsize>);

impl Drop for Counted {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

impl PartialEq for Counted {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for Counted {}

impl Hash for Counted {
    fn hash<H: Hasher>(&self, state: &mut H) {
        Arc::as_ptr(&self.0).hash(state)
    }
}

#[derive(Clone)]
struct CountedString {
    text: String,
    _counted: Counted,
}

impl Drop for CountedString {
    fn drop(&mut self) {
        self.text.clear();
    }
}

#[embed(derive(Debug, Clone, PartialEq, Eq, Hash))]
struct Bar {
    x: u16,
    name: str,
}

#[embed(derive(Debug, Clone, PartialEq))]
struct Foo {
    b: u64,
    a: u8,
    xs: [u64],
    name: str,
    #[embed]
    bar: Bar,
    bars: DynSlice<Bar>,
    counted: [Counted],
    map: InsertionMap<u32, String>,
}

fn foo(counter: &Arc<AtomicUsize>) -> Box<Foo> {
    let mut map = MiniMutInsertionMap::new();
    map.insert(3, "three".to_owned());
    map.insert(1, "one".to_owned());
    FooBuilder {
        a: 7,
        b: 1 << 40,
        xs: vec![1, 2, 3],
        name: "hello",
        bar: BarBuilder {
            x: 9,
            name: "inner",
        },
        bars: vec![
            BarBuilder { x: 1, name: "" },
            BarBuilder { x: 2, name: "bb" },
            BarBuilder { x: 3, name: "ccc" },
        ],
        counted: vec![Counted(counter.clone()), Counted(counter.clone())],
        map,
    }
    .into()
}

#[test]
fn fields_round_trip() {
    let counter = Arc::new(AtomicUsize::new(0));
    let f = foo(&counter);
    assert_eq!(f.a, 7);
    assert_eq!(f.b, 1 << 40);
    assert_eq!(f.xs(), &[1, 2, 3]);
    assert_eq!(f.name(), "hello");
    assert_eq!(f.bar().x, 9);
    assert_eq!(f.bar().name(), "inner");
    assert_eq!(f.bars().len(), 3);
    assert_eq!(f.bars()[0].name(), "");
    assert_eq!(f.bars()[1].name(), "bb");
    assert_eq!(f.bars()[2].x, 3);
    assert_eq!(
        f.bars().iter().map(|b| b.x).collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
    assert_eq!(f.counted().len(), 2);
    assert_eq!(f.map().len(), 2);
    assert_eq!(f.map().get(&3).map(String::as_str), Some("three"));
    assert_eq!(f.map().get(&1).map(String::as_str), Some("one"));
    assert_eq!(f.map().get(&2), None);
    assert_eq!(f.map().keys().copied().collect::<Vec<_>>(), vec![3, 1]);
}

#[test]
fn generated_accessors_exclusive_access_and_drop() {
    #[embed]
    struct Holder {
        items: [CountedString],
        name: str,
    }

    for len in 0..3 {
        let counter = Arc::new(AtomicUsize::new(0));
        let mut holder: Box<Holder> = HolderBuilder {
            items: (0..len)
                .map(|i| CountedString {
                    text: i.to_string(),
                    _counted: Counted(counter.clone()),
                })
                .collect::<Vec<_>>(),
            name: "tail",
        }
        .into();
        for i in 0..len {
            assert_eq!(holder.items()[i].text, i.to_string());
            holder.items_mut()[i].text.push('!');
            assert_eq!(holder.items()[i].text, format!("{i}!"));
        }
        holder.name_mut().make_ascii_uppercase();
        assert_eq!(holder.name(), "TAIL");
        assert_eq!(counter.load(Ordering::SeqCst), 0);
        drop(holder);
        assert_eq!(counter.load(Ordering::SeqCst), len);
    }
}

#[test]
fn drops_contents_once() {
    let counter = Arc::new(AtomicUsize::new(0));
    let f = foo(&counter);
    assert_eq!(counter.load(Ordering::SeqCst), 0);
    drop(f);
    assert_eq!(counter.load(Ordering::SeqCst), 2);
}

#[test]
fn layout_is_tight() {
    // `Bar`: `x: u16` at 0, one `u32` end offset at 4, the name at 8, total rounded to 4.
    let b: Box<Bar> = BarBuilder { x: 1, name: "abc" }.into();
    assert_eq!(<Bar as Embed>::ALIGN, 4);
    assert_eq!(mem::size_of_val(&*b), 12);
    assert_eq!(mem::align_of_val(&*b), 4);
    let empty: Box<Bar> = BarBuilder { x: 1, name: "" }.into();
    assert_eq!(mem::size_of_val(&*empty), 8);
    assert_eq!(empty.name(), "");
}

#[test]
fn self_describing() {
    let b: Box<Bar> = BarBuilder {
        x: 1,
        name: "abcde",
    }
    .into();
    let ptr = &*b as *const Bar as *const u8;
    assert_eq!(unsafe { Bar::size_at(ptr) }, mem::size_of_val(&*b));
    let s: Box<DynSlice<str>> = alloc_box(vec!["a", "bcd"]);
    let ptr = &*s as *const DynSlice<str> as *const u8;
    assert_eq!(
        unsafe { <DynSlice<str>>::size_at(ptr) },
        mem::size_of_val(&*s)
    );
}

#[test]
fn arc_and_rc() {
    let counter = Arc::new(AtomicUsize::new(0));
    let a: Arc<Bar> = BarBuilder { x: 5, name: "arc" }.into();
    let a2 = a.clone();
    assert_eq!(Arc::strong_count(&a), 2);
    assert_eq!(a2.name(), "arc");
    assert!(Arc::ptr_eq(&a, &a2));
    drop(a);
    assert_eq!(a2.x, 5);

    let r = alloc_rc::<[Counted]>(vec![Counted(counter.clone())]);
    assert_eq!(r.len(), 1);
    drop(r);
    assert_eq!(counter.load(Ordering::SeqCst), 1);

    let a = alloc_arc::<[Counted]>(vec![Counted(counter.clone()), Counted(counter.clone())]);
    let a2 = a.clone();
    drop(a);
    assert_eq!(counter.load(Ordering::SeqCst), 1);
    drop(a2);
    assert_eq!(counter.load(Ordering::SeqCst), 3);
}

#[test]
fn arc_and_rc_header_alignment() {
    for values in [vec![], vec![1usize], vec![1usize, 2, 3]] {
        let a = alloc_arc::<[usize]>(values.clone());
        let weak = Arc::downgrade(&a);
        assert_eq!(&*weak.upgrade().unwrap(), &values);
        assert_eq!(mem::align_of_val(&*a), mem::align_of::<usize>());
        drop(a);
        assert!(weak.upgrade().is_none());
        drop(weak);

        let r = alloc_rc::<[usize]>(values.clone());
        let weak = Rc::downgrade(&r);
        assert_eq!(&*weak.upgrade().unwrap(), &values);
        assert_eq!(mem::align_of_val(&*r), mem::align_of::<usize>());
        drop(r);
        assert!(weak.upgrade().is_none());
        drop(weak);
    }
}

#[test]
fn clone_eq_hash() {
    let counter = Arc::new(AtomicUsize::new(0));
    let f = foo(&counter);
    let g = f.clone();
    assert_eq!(f, g);
    assert_eq!(f.map(), g.map());
    assert_eq!(f.bars(), g.bars());
    assert_ne!(&*f as *const Foo, &*g as *const Foo);

    let b1: Box<Bar> = BarBuilder { x: 1, name: "a" }.into();
    let b2: Box<Bar> = BarBuilder {
        x: 1,
        name: "a".to_owned(),
    }
    .into();
    let b3: Box<Bar> = BarBuilder { x: 1, name: "b" }.into();
    assert_eq!(b1, b2);
    assert_ne!(b1, b3);
    fn hash<T: ?Sized + Hash>(t: &T) -> u64 {
        let mut h = DefaultHasher::new();
        t.hash(&mut h);
        h.finish()
    }
    assert_eq!(hash(&*b1), hash(&*b2));
    assert_ne!(hash(&*b1), hash(&*b3));

    drop(f);
    drop(g);
    assert_eq!(counter.load(Ordering::SeqCst), 4);
}

#[test]
fn debug() {
    let b: Box<Bar> = BarBuilder { x: 1, name: "a" }.into();
    assert_eq!(format!("{b:?}"), "Bar { x: 1, name: \"a\" }");
    let s: Box<DynSlice<str>> = alloc_box(vec!["x", "yz"]);
    assert_eq!(format!("{s:?}"), "[\"x\", \"yz\"]");
}

#[test]
fn empty_things() {
    let counter = Arc::new(AtomicUsize::new(0));
    let f: Box<Foo> = FooBuilder {
        a: 0,
        b: 0,
        xs: Vec::new(),
        name: String::new(),
        bar: BarBuilder {
            x: 0,
            name: String::new(),
        },
        bars: Vec::<BarBuilder>::new(),
        counted: Vec::new(),
        map: MiniMutInsertionMap::new(),
    }
    .into();
    assert!(f.xs().is_empty());
    assert_eq!(f.name(), "");
    assert_eq!(f.bar().name(), "");
    assert!(f.bars().is_empty());
    assert!(f.map().is_empty());
    assert_eq!(f.map().get(&1), None);
    drop(f);
    assert_eq!(counter.load(Ordering::SeqCst), 0);

    let empty: Box<[u64]> = alloc_box(Vec::<u64>::new());
    assert!(empty.is_empty());
    let empty: Box<str> = alloc_box("");
    assert_eq!(&*empty, "");
    let empty: Box<DynSlice<str>> = alloc_box(Vec::<&str>::new());
    assert_eq!(empty.len(), 0);
    assert_eq!(empty.get(0), None);
}

#[test]
fn slice_builders() {
    let a: Box<[u32]> = alloc_box([1u32, 2, 3]);
    assert_eq!(&*a, &[1, 2, 3]);
    let b: Box<[u32]> = alloc_box(&[4u32, 5][..]);
    assert_eq!(&*b, &[4, 5]);
    let c: Box<[u32]> = alloc_box(FromIter::new((0..4u32).map(|x| x * x)));
    assert_eq!(&*c, &[0, 1, 4, 9]);
    let d: Box<[u32]> = alloc_box(vec![7u32].into_boxed_slice());
    assert_eq!(&*d, &[7]);
    let e: Box<str> = alloc_box(String::from("owned"));
    assert_eq!(&*e, "owned");
    let f: Box<str> = alloc_box(Box::<str>::from("boxed"));
    assert_eq!(&*f, "boxed");
}

#[test]
#[should_panic(expected = "fewer than its 3 items")]
fn from_iter_too_short_panics() {
    struct Lying(std::ops::Range<u32>);
    impl Iterator for Lying {
        type Item = u32;
        fn next(&mut self) -> Option<u32> {
            self.0.next()
        }
        fn size_hint(&self) -> (usize, Option<usize>) {
            (3, Some(3))
        }
    }
    impl ExactSizeIterator for Lying {}
    let b: Box<[u32]> = alloc_box(FromIter::new(Lying(0..1)));
    drop(b);
}

#[test]
#[should_panic(expected = "more than its 1 items")]
fn from_iter_reads_len_once() {
    /// Claims one item the first time it is asked, and all three after that.
    struct Shifty(std::ops::Range<u32>, std::cell::Cell<bool>);
    impl Iterator for Shifty {
        type Item = u32;
        fn next(&mut self) -> Option<u32> {
            self.0.next()
        }
        fn size_hint(&self) -> (usize, Option<usize>) {
            let n = if self.1.replace(true) { 3 } else { 1 };
            (n, Some(n))
        }
    }
    impl ExactSizeIterator for Shifty {}
    let b: Box<[u32]> = alloc_box(FromIter::new(Shifty(0..3, std::cell::Cell::new(false))));
    drop(b);
}

#[test]
fn zero_sized_elements_embed_empty() {
    // There is no length to store for them, so only the empty slice can be embedded.
    let e: Box<[()]> = alloc_box(Vec::<()>::new());
    assert_eq!(e.len(), 0);
}

#[test]
#[should_panic(expected = "zero-sized elements can only be embedded empty")]
fn zero_sized_elements_nonempty_panics() {
    let b: Box<[()]> = alloc_box(vec![(), ()]);
    drop(b);
}

/// Yields `len` `Counted`s, or panics on the `panic_at`th call instead.
struct Yielder {
    counter: Arc<AtomicUsize>,
    len: usize,
    panic_at: Option<usize>,
    n: usize,
}

impl Yielder {
    fn new(counter: &Arc<AtomicUsize>, len: usize, panic_at: Option<usize>) -> FromIter<Yielder> {
        FromIter::new(Yielder {
            counter: counter.clone(),
            len,
            panic_at,
            n: 0,
        })
    }
}

impl Iterator for Yielder {
    type Item = Counted;
    fn next(&mut self) -> Option<Counted> {
        if self.panic_at == Some(self.n) {
            panic!("boom");
        }
        if self.n == self.len {
            return None;
        }
        self.n += 1;
        Some(Counted(self.counter.clone()))
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.len - self.n, Some(self.len - self.n))
    }
}

impl ExactSizeIterator for Yielder {}

#[test]
fn from_iter_drops_written_on_panic() {
    let counter = Arc::new(AtomicUsize::new(0));
    let r = std::panic::catch_unwind(|| {
        let b: Box<[Counted]> = alloc_box(Yielder::new(&counter, 4, Some(2)));
        drop(b);
    });
    assert!(r.is_err());
    assert_eq!(counter.load(Ordering::SeqCst), 2);
}

#[test]
fn struct_emplace_drops_written_fields_on_panic() {
    let counter = Arc::new(AtomicUsize::new(0));
    #[embed]
    struct Two {
        tag: Counted,
        first: [Counted],
        second: [Counted],
    }
    let r = std::panic::catch_unwind(|| {
        let b: Box<Two> = TwoBuilder {
            tag: Counted(counter.clone()),
            first: vec![Counted(counter.clone()), Counted(counter.clone())],
            second: Yielder::new(&counter, 4, Some(2)),
        }
        .into();
        drop(b);
    });
    assert!(r.is_err());
    // The sized field, the two elements of `first`, and the two `second` got to.
    assert_eq!(counter.load(Ordering::SeqCst), 5);
}

#[test]
fn dyn_slice_drops_written_elements_on_panic() {
    let counter = Arc::new(AtomicUsize::new(0));
    #[embed]
    struct Holder {
        items: [Counted],
    }
    let r = std::panic::catch_unwind(|| {
        let b: Box<DynSlice<Holder>> = alloc_box(vec![
            HolderBuilder {
                items: Yielder::new(&counter, 1, None),
            },
            HolderBuilder {
                items: Yielder::new(&counter, 2, None),
            },
            HolderBuilder {
                items: Yielder::new(&counter, 3, Some(1)),
            },
        ]);
        drop(b);
    });
    assert!(r.is_err());
    // Elements 0 and 1 (three items), and the one item element 2 wrote before panicking.
    assert_eq!(counter.load(Ordering::SeqCst), 4);
}

#[test]
fn dyn_slice_of_strings() {
    let words = ["", "a", "bb", "ccc", "dddd"];
    let s: Box<DynSlice<str>> = alloc_box(words.to_vec());
    assert_eq!(s.len(), 5);
    for (i, w) in words.iter().enumerate() {
        assert_eq!(&s[i], *w);
    }
    assert_eq!(s.iter().collect::<Vec<_>>(), words);
    assert_eq!(s.iter().len(), 5);
    assert_eq!(
        s.iter().rev().collect::<Vec<_>>(),
        ["dddd", "ccc", "bb", "a", ""]
    );
    let mut both_ends = s.iter();
    assert_eq!(both_ends.next(), Some(""));
    assert_eq!(both_ends.next_back(), Some("dddd"));
    assert_eq!(both_ends.len(), 3);
    let mut looped = Vec::new();
    for w in &*s {
        looped.push(w);
    }
    assert_eq!(looped, words);
    assert_eq!(s.first(), Some(""));
    assert_eq!(s.last(), Some("dddd"));
    assert_eq!(s.get(5), None);
    // 4 (count) + 5 * 4 (ends) + 10 bytes of text, rounded to 4.
    assert_eq!(mem::size_of_val(&*s), 36);
    let copy: Box<DynSlice<str>> = alloc_box(&*s);
    assert_eq!(copy, s);
}

#[test]
fn dyn_slice_of_structs_drops() {
    let counter = Arc::new(AtomicUsize::new(0));
    #[embed]
    struct Holder {
        items: [Counted],
    }
    let s: Box<DynSlice<Holder>> = alloc_box(vec![
        HolderBuilder {
            items: vec![Counted(counter.clone())],
        },
        HolderBuilder {
            items: vec![Counted(counter.clone()), Counted(counter.clone())],
        },
    ]);
    assert_eq!(s[0].items().len(), 1);
    assert_eq!(s[1].items().len(), 2);
    drop(s);
    assert_eq!(counter.load(Ordering::SeqCst), 3);
}

#[test]
fn dyn_slice_exclusive_access_and_drop() {
    #[embed]
    struct Holder {
        value: CountedString,
        name: str,
    }

    for len in 0..3 {
        let counter = Arc::new(AtomicUsize::new(0));
        let mut s: Box<DynSlice<Holder>> = alloc_box(
            (0..len)
                .map(|i| HolderBuilder {
                    value: CountedString {
                        text: i.to_string(),
                        _counted: Counted(counter.clone()),
                    },
                    name: "tail",
                })
                .collect::<Vec<_>>(),
        );
        for i in 0..len {
            assert_eq!(s.get(i).unwrap().value.text, i.to_string());
            s.get_mut(i).unwrap().value.text.push('!');
            assert_eq!(s.get(i).unwrap().value.text, format!("{i}!"));
            assert_eq!(s.get(i).unwrap().name(), "tail");
        }
        assert!(s.get_mut(len).is_none());
        assert_eq!(counter.load(Ordering::SeqCst), 0);
        drop(s);
        assert_eq!(counter.load(Ordering::SeqCst), len);
    }
}

#[test]
fn maps_exclusive_drop() {
    for len in [0, 1, 100] {
        let counter = Arc::new(AtomicUsize::new(0));
        let mut map = MiniMutInsertionMap::new();
        for i in 0..len {
            map.insert(
                i.to_string(),
                CountedString {
                    text: i.to_string(),
                    _counted: Counted(counter.clone()),
                },
            );
        }
        let insertion: Box<InsertionMap<String, CountedString>> = alloc_box(map.clone());
        let sorted: Box<SortedMap<String, CountedString>> = alloc_box(map);
        for i in 0..len {
            let key = i.to_string();
            assert_eq!(insertion.get(&key).unwrap().text, key);
            assert_eq!(sorted.get(&key).unwrap().text, key);
        }
        assert_eq!(counter.load(Ordering::SeqCst), 0);
        drop(insertion);
        assert_eq!(counter.load(Ordering::SeqCst), len);
        drop(sorted);
        assert_eq!(counter.load(Ordering::SeqCst), len * 2);
    }
}

#[test]
fn sorted_map() {
    let mut map = MiniMutInsertionMap::new();
    for k in [5u32, 1, 4, 2, 3] {
        map.insert(k, k * 10);
    }
    let sorted: Box<SortedMap<u32, u32>> = alloc_box(map);
    assert_eq!(
        sorted.keys().copied().collect::<Vec<_>>(),
        vec![1, 2, 3, 4, 5]
    );
    assert_eq!(sorted.get(&4), Some(&40));
    assert_eq!(sorted.get_index(0), Some((&1, &10)));
    assert_eq!(sorted.get_index_of(&5), Some(4));
    let copy: Box<SortedMap<u32, u32>> = alloc_box(&*sorted);
    assert_eq!(copy, sorted);
}

#[test]
fn slice2() {
    // `u8`s then `u64`s: the second half is realigned after the first.
    let s: Box<Slice2<u8, u64>> = alloc_box(vec![(1u8, 10u64), (2, 20), (3, 30)]);
    assert_eq!(s.len(), 3);
    assert_eq!(s.a(), &[1, 2, 3]);
    assert_eq!(s.b(), &[10, 20, 30]);
    assert_eq!(s.get(1), Some((&2, &20)));
    assert_eq!(s.get(3), None);
    assert_eq!(
        s.iter().collect::<Vec<_>>(),
        vec![(&1, &10), (&2, &20), (&3, &30)]
    );
    assert_eq!(mem::size_of_val(&*s), Slice2::<u8, u64>::size_for(3));
    assert_eq!(
        mem::size_of_val(&*s),
        32,
        "4-byte count, 3 bytes, pad to 8, 24 bytes"
    );

    let halves: Box<Slice2<u8, u64>> = alloc_box((vec![1u8, 2, 3], vec![10u64, 20, 30]));
    assert_eq!(halves, s);
    let iter: Box<Slice2<u8, u64>> = alloc_box(FromIter::new((1u8..=3).zip([10u64, 20, 30])));
    assert_eq!(iter, s);
    let copy: Box<Slice2<u8, u64>> = alloc_box(&*s);
    assert_eq!(copy, s);
    assert_eq!(format!("{s:?}"), "[(1, 10), (2, 20), (3, 30)]");

    let empty: Box<Slice2<u8, u64>> = alloc_box(Vec::new());
    assert!(empty.is_empty());
    assert_eq!(mem::size_of_val(&*empty), 8);
}

#[test]
fn insertion_set_emplaces_in_insertion_order() {
    let set = MiniMutInsertionSet::from([3u32, 1, 2, 1]);
    let s: Box<[u32]> = alloc_box(set);
    assert_eq!(
        &*s,
        &[3, 1, 2],
        "a repeated element keeps its first position"
    );

    let pairs = MiniMutInsertionSet::from([(2u8, 20u64), (1, 10), (2, 20)]);
    let s: Box<Slice2<u8, u64>> = alloc_box(pairs);
    assert_eq!(s.a(), &[2, 1]);
    assert_eq!(s.b(), &[20, 10]);

    let empty: Box<[u32]> = alloc_box(MiniMutInsertionSet::<u32>::new());
    assert!(empty.is_empty());

    let counter = Arc::new(AtomicUsize::new(0));
    let counted = MiniMutInsertionSet::from([
        (1u32, Counted(counter.clone())),
        (2, Counted(counter.clone())),
    ]);
    let s: Box<[(u32, Counted)]> = alloc_box(counted);
    assert_eq!(counter.load(Ordering::SeqCst), 0, "moved, not dropped");
    drop(s);
    assert_eq!(counter.load(Ordering::SeqCst), 2);
}

#[test]
fn slice2_drops_both_halves() {
    let counter = Arc::new(AtomicUsize::new(0));
    let pairs: Vec<(Counted, Counted)> = (0..3)
        .map(|_| (Counted(counter.clone()), Counted(counter.clone())))
        .collect();
    let s: Box<Slice2<Counted, Counted>> = alloc_box(pairs);
    assert_eq!(counter.load(Ordering::SeqCst), 0);
    drop(s);
    assert_eq!(counter.load(Ordering::SeqCst), 6);
}

#[test]
#[should_panic(expected = "equally long")]
fn slice2_halves_must_match() {
    let mismatched: Box<Slice2<u8, u64>> = alloc_box((vec![1u8], vec![10u64, 20]));
    drop(mismatched);
}

// Only a 64-bit `usize` can count more elements than fit.
#[cfg(target_pointer_width = "64")]
#[test]
#[should_panic(expected = "slice too large to embed")]
fn slice2_count_must_fit() {
    // Zero-sized pairs take no bytes, so only the count limits how many there are.
    let pairs = FromIter::new((0..1usize << 32).map(|_| ((), ())));
    let too_many: Box<Slice2<(), ()>> = alloc_box(pairs);
    drop(too_many);
}

#[test]
fn large_map_uses_index() {
    let mut map = MiniMutInsertionMap::new();
    for k in 0..1000u32 {
        map.insert(k, k.to_string());
    }
    let m: Box<InsertionMap<u32, String>> = alloc_box(map);
    assert_eq!(m.len(), 1000);
    for k in 0..1000u32 {
        assert_eq!(m.get(&k).unwrap(), &k.to_string());
    }
    assert_eq!(m.get(&1000), None);
    assert_eq!(m.get_index_of(&999), Some(999));
}

#[test]
fn generic_struct() {
    #[embed(derive(Debug, PartialEq, Clone))]
    struct Gen<T> {
        head: T,
        rest: [T],
    }
    let g: Box<Gen<u16>> = GenBuilder {
        head: 1,
        rest: vec![2, 3],
    }
    .into();
    assert_eq!(g.head, 1);
    assert_eq!(g.rest(), &[2, 3]);
    assert_eq!(format!("{g:?}"), "Gen { head: 1, rest: [2, 3] }");
    assert_eq!(g.clone(), g);
}

#[test]
fn builder_parameters_stay_clear_of_other_names() {
    struct XsBuilder(u8);

    #[embed]
    struct Names {
        // The builder's own name.
        names: [u8],
        // The same name in camel case.
        x_1: [u8],
        x1: [u8],
        // The name of a type another field has.
        held: XsBuilder,
        xs: [u16],
    }
    let n: Box<Names> = NamesBuilder {
        names: vec![1],
        x_1: vec![2],
        x1: vec![3],
        held: XsBuilder(4),
        xs: vec![5],
    }
    .into();
    assert_eq!(n.names(), &[1]);
    assert_eq!(n.x_1(), &[2]);
    assert_eq!(n.x1(), &[3]);
    assert_eq!(n.held.0, 4);
    assert_eq!(n.xs(), &[5]);
}

/// A builder allocates the value it builds behind each handle; a generic struct's parameters
/// come from the fields' builders.
#[test]
fn builder_into_handles() {
    #[embed]
    struct Gen<T> {
        head: T,
        rest: [T],
    }

    assert_eq!(BarBuilder { x: 1, name: "box" }.into_box().name(), "box");
    assert_eq!(BarBuilder { x: 2, name: "arc" }.into_arc().name(), "arc");
    let thin_arc: ThinArc<Bar> = BarBuilder { x: 3, name: "thin" }.into_thin_arc();
    assert_eq!(thin_arc.name(), "thin");
    let thin_box: ThinBox<Bar> = BarBuilder { x: 4, name: "thin" }.into_thin_box();
    assert_eq!(thin_box.x, 4);

    let g = GenBuilder {
        head: 1u16,
        rest: vec![2u16, 3],
    }
    .into_box();
    assert_eq!((g.head, g.rest()), (1, &[2u16, 3][..]));
}

#[test]
fn generic_over_unsized() {
    // `T` and `Tag` appear only in dynamic fields, so the builder has nothing of them.
    #[embed(derive(Debug, PartialEq, Clone))]
    struct Tagged<T: ?Sized + Embed, Tag> {
        tags: [Tag],
        values: DynSlice<T>,
    }
    let t: ThinArc<Tagged<str, u8>> = TaggedBuilder {
        tags: vec![1u8, 2],
        values: vec!["a", "bc"],
    }
    .into();
    assert_eq!(t.tags(), &[1, 2]);
    assert_eq!(&t.values()[1], "bc");
    let copy: Box<Tagged<str, u8>> = alloc_box(&*t);
    assert_eq!(&*copy, &*t);

    fn assert_send_sync<T: ?Sized + Send + Sync>() {}
    fn generic<T: ?Sized + Embed + Send + Sync, Tag: Send + Sync>() {
        assert_send_sync::<Tagged<T, Tag>>();
    }
    generic::<str, u8>();
}

#[test]
fn align_is_neutral() {
    // Generic code proves a value `Send` from its fields alone: the alignment markers contribute
    // nothing, whatever type they take the alignment of.
    fn assert_send_sync<T: ?Sized + Send + Sync>() {}
    fn generic<T: ?Sized + Embed + Send + Sync>() {
        assert_send_sync::<T::Align>();
        assert_send_sync::<DynSlice<T>>();
    }
    generic::<str>();
    assert_send_sync::<embed::AlignOf<std::rc::Rc<u8>>>();
}

#[test]
fn nested_emplace_sizes_agree() {
    // `size()` of a builder must be what gets written; `alloc_box` asserts it, and the nested
    // sizes feed the parents' end tables, so check a deep one.
    #[embed]
    struct Leaf {
        s: str,
    }
    #[embed]
    struct Mid {
        leaves: DynSlice<Leaf>,
        tag: [u8],
    }
    #[embed]
    struct Top {
        mids: DynSlice<Mid>,
        n: u64,
    }
    let builder = TopBuilder {
        n: 1,
        mids: vec![
            MidBuilder {
                leaves: vec![LeafBuilder { s: "a" }, LeafBuilder { s: "bcd" }],
                tag: vec![1u8, 2, 3],
            },
            MidBuilder {
                leaves: vec![],
                tag: vec![],
            },
        ],
    };
    let size = Emplace::<Top>::size(&builder);
    let t: Box<Top> = builder.into();
    assert_eq!(mem::size_of_val(&*t), size);
    assert_eq!(t.n, 1);
    assert_eq!(t.mids()[0].leaves()[1].s(), "bcd");
    assert_eq!(t.mids()[0].tag(), &[1, 2, 3]);
    assert_eq!(t.mids()[1].leaves().len(), 0);
}

/// The example from the crate docs, which buck does not run as a doctest.
#[test]
fn crate_doc_example() {
    #[embed(derive(Debug, PartialEq))]
    pub struct Entry {
        pub mode: u32,
        pub name: str,
    }

    #[embed(derive(Debug, PartialEq))]
    pub struct Dir {
        pub generation: u64,
        pub owner: Arc<str>,
        pub sizes: [u64],
        pub entries: DynSlice<Entry>,
    }

    let dir: Box<Dir> = DirBuilder {
        generation: 7,
        owner: Arc::from("me"),
        sizes: &[1, 2, 3][..],
        entries: vec![
            EntryBuilder {
                mode: 0o644,
                name: "a.txt",
            },
            EntryBuilder {
                mode: 0o755,
                name: "bin",
            },
        ],
    }
    .into();

    assert_eq!(dir.generation, 7);
    assert_eq!(dir.sizes(), &[1, 2, 3]);
    assert_eq!(dir.entries()[1].name(), "bin");
    assert_eq!(dir.entries().len(), 2);
}

#[test]
fn thin_arc() {
    let counter = Arc::new(AtomicUsize::new(0));
    let a: ThinArc<Bar> = BarBuilder { x: 3, name: "thin" }.into();
    assert_eq!(mem::size_of::<ThinArc<Bar>>(), mem::size_of::<usize>());
    assert_eq!(a.x, 3);
    assert_eq!(a.name(), "thin");
    let b = a.clone();
    assert!(ThinArc::ptr_eq(&a, &b));
    assert_eq!(ThinArc::strong_count(&a), 2);
    assert_eq!(a, b);
    assert_eq!(format!("{a:?}"), "Bar { x: 3, name: \"thin\" }");
    drop(a);
    assert_eq!(ThinArc::strong_count(&b), 1);
    assert_eq!(b.name(), "thin");

    let s: ThinArc<str> = ThinArc::new("a string");
    assert_eq!(&*s, "a string");
    let empty: ThinArc<[u64]> = ThinArc::new(Vec::new());
    assert!(empty.is_empty());

    let c = ThinArc::<[Counted]>::new(vec![Counted(counter.clone()), Counted(counter.clone())]);
    let c2 = c.clone();
    drop(c);
    assert_eq!(counter.load(Ordering::SeqCst), 0);
    drop(c2);
    assert_eq!(counter.load(Ordering::SeqCst), 2);
}

#[test]
fn thin_arc_borrowed_drop() {
    struct Borrowed<'a>(&'a AtomicUsize);

    impl Drop for Borrowed<'_> {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn borrowed(counter: &AtomicUsize) -> ThinArc<[Borrowed<'_>]> {
        ThinArc::new(vec![Borrowed(counter)])
    }

    let counter = AtomicUsize::new(0);
    let arc = borrowed(&counter);
    let arc2 = arc.clone();
    drop(arc);
    assert_eq!(counter.load(Ordering::SeqCst), 0);
    drop(arc2);
    assert_eq!(counter.load(Ordering::SeqCst), 1);
}

#[test]
fn thin_arc_borrow() {
    let a: ThinArc<Bar> = BarBuilder { x: 3, name: "thin" }.into();
    assert_eq!(
        mem::size_of::<ThinArcBorrow<'_, Bar>>(),
        mem::size_of::<usize>()
    );
    let name = {
        let borrow = ThinArc::borrow_arc(&a);
        assert_eq!(ThinArc::strong_count(&a), 1, "a borrow holds no count");
        assert_eq!(borrow.x, 3);
        let copy = borrow;
        assert!(ThinArcBorrow::ptr_eq(&borrow, &copy));
        // Outlives the borrow value, not the arc.
        borrow.get().name()
    };
    assert_eq!(name, "thin");

    let b = ThinArcBorrow::clone_arc(&ThinArc::borrow_arc(&a));
    assert!(ThinArc::ptr_eq(&a, &b));
    assert_eq!(ThinArc::strong_count(&a), 2);
    assert_eq!(format!("{:?}", ThinArc::borrow_arc(&a)), format!("{a:?}"));
}

#[test]
fn thin_box() {
    let counter = Arc::new(AtomicUsize::new(0));
    let mut a: ThinBox<Bar> = BarBuilder { x: 3, name: "thin" }.into();
    assert_eq!(mem::size_of::<ThinBox<Bar>>(), mem::size_of::<usize>());
    assert_eq!(
        mem::size_of::<Option<ThinBox<Bar>>>(),
        mem::size_of::<usize>()
    );
    assert_eq!(a.x, 3);
    assert_eq!(a.name(), "thin");
    a.x = 4;
    let b = a.clone();
    assert_eq!(a, b);
    assert_eq!(b.x, 4);
    assert_eq!(format!("{a:?}"), "Bar { x: 4, name: \"thin\" }");

    // The same allocation can be held thin or wide.
    let wide: Box<Bar> = ThinBox::into_box(a);
    assert_eq!(mem::size_of_val(&*wide), mem::size_of_val(&*b));
    assert_eq!(wide.name(), "thin");
    let thin = ThinBox::from(wide);
    assert_eq!(thin.name(), "thin");

    let s: ThinBox<DynSlice<str>> = ThinBox::new(vec!["a", "bc"]);
    assert_eq!(s.len(), 2);
    assert_eq!(&s[1], "bc");
    let empty: ThinBox<DynSlice<str>> = ThinBox::new(Vec::<&str>::new());
    assert!(empty.is_empty());
    let unit: ThinBox<()> = ThinBox::new(());
    assert_eq!(*unit, ());

    let c: ThinBox<Foo> = ThinBox::from(foo(&counter));
    assert_eq!(c.counted().len(), 2);
    drop(c);
    assert_eq!(counter.load(Ordering::SeqCst), 2);
}

#[test]
fn erased_thin_arc() {
    let counter = Arc::new(AtomicUsize::new(0));
    #[embed]
    struct Named {
        tag: Counted,
        name: str,
    }
    let a: ThinArc<Named> = NamedBuilder {
        tag: Counted(counter.clone()),
        name: "hello world",
    }
    .into();
    let offset = ThinArc::offset_of(&a, a.name().as_ptr()).unwrap();
    assert!(ThinArc::offset_of(&a, std::ptr::without_provenance(1)).is_none());
    let erased = ThinArc::erase(a);
    assert_eq!(unsafe { erased.bytes(offset, 5) }, b"hello");
    let erased2 = erased.clone();
    assert!(ErasedThinArc::ptr_eq(&erased, &erased2));
    assert_eq!(ErasedThinArc::strong_count(&erased), 2);
    drop(erased);
    assert_eq!(counter.load(Ordering::SeqCst), 0);
    assert_eq!(unsafe { erased2.bytes(offset + 6, 5) }, b"world");
    drop(erased2);
    assert_eq!(counter.load(Ordering::SeqCst), 1);
}

#[test]
fn dyn_slice_search() {
    let words = ["ant", "bee", "cat", "dog", "eel"];
    let s: Box<DynSlice<str>> = alloc_box(words.to_vec());
    assert_eq!(s.binary_search_by(|w| w.cmp("cat")), Ok(2));
    assert_eq!(s.binary_search_by(|w| w.cmp("cow")), Err(3));
    assert_eq!(s.binary_search_by(|w| w.cmp("")), Err(0));
    assert_eq!(s.binary_search_by(|w| w.cmp("zzz")), Err(5));
    assert_eq!(s.binary_search("dog"), Ok(3));
    assert_eq!(s.partition_point(|w| w < "c"), 2);
    assert_eq!(s.partition_point(|w| w.starts_with(|c: char| c < 'z')), 5);
    let empty: Box<DynSlice<str>> = alloc_box(Vec::<&str>::new());
    assert_eq!(empty.binary_search("x"), Err(0));
}

mod newtype {
    #[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Hash, crate::Transparent)]
    #[repr(transparent)]
    pub struct Name(str);

    impl Name {
        pub fn new(s: &str) -> &Name {
            // SAFETY: `repr(transparent)`.
            unsafe { &*(s as *const str as *const Name) }
        }
    }

    impl AsRef<str> for Name {
        fn as_ref(&self) -> &str {
            &self.0
        }
    }

    #[derive(crate::Transparent)]
    #[repr(transparent)]
    pub struct NameBuf(pub String);

    crate::str_newtype!(Name, NameBuf);
}

#[test]
fn str_newtype() {
    use newtype::Name;
    use newtype::NameBuf;

    #[embed(derive(Debug, PartialEq))]
    struct Tagged {
        names: DynSlice<Name>,
        #[embed]
        primary: Name,
    }
    let t: Box<Tagged> = TaggedBuilder {
        names: vec![Name::new("b"), Name::new("a")],
        primary: NameBuf("main".to_owned()),
    }
    .into();
    assert_eq!(t.primary(), Name::new("main"));
    assert_eq!(t.names().len(), 2);
    assert_eq!(&t.names()[1], Name::new("a"));
    let owned: Box<DynSlice<Name>> = alloc_box(vec![NameBuf("x".to_owned())]);
    assert_eq!(owned[0].as_ref(), "x");
    let thin: ThinArc<Name> = ThinArc::new(Name::new("thin"));
    assert_eq!(thin.as_ref(), "thin");
    let boxed: Box<Name> = alloc_box(NameBuf("boxed".to_owned()));
    let copied: Box<Name> = alloc_box(boxed);
    assert_eq!(copied.as_ref(), Name::new("boxed"));
    let unicode: Box<Name> = alloc_box(Name::new("é🦀"));
    assert_eq!(unicode.as_ref(), Name::new("é🦀"));
    let empty: Box<Name> = alloc_box(Name::new(""));
    assert_eq!(empty.as_ref(), Name::new(""));
}

mod bytes_newtype {
    #[derive(Debug, PartialEq, Eq, crate::Transparent)]
    #[repr(transparent)]
    pub struct Bytes([u8]);

    impl Bytes {
        pub fn new(b: &[u8]) -> &Bytes {
            // SAFETY: `repr(transparent)`.
            unsafe { &*(b as *const [u8] as *const Bytes) }
        }

        pub fn as_slice(&self) -> &[u8] {
            &self.0
        }
    }

    /// The only source of a `Bytes`.
    #[derive(crate::Transparent)]
    #[repr(transparent)]
    pub struct BytesBuf(Vec<u8>);

    impl BytesBuf {
        pub fn new(b: Vec<u8>) -> BytesBuf {
            BytesBuf(b)
        }
    }

    crate::slice_newtype!(Bytes, u8, BytesBuf);
}

#[test]
fn slice_newtype() {
    use bytes_newtype::Bytes;
    use bytes_newtype::BytesBuf;

    #[embed(derive(Debug, PartialEq))]
    struct Blob {
        n: u16,
        #[embed]
        body: Bytes,
    }
    let b: Box<Blob> = BlobBuilder {
        n: 7,
        body: BytesBuf::new(vec![1u8, 2, 3]),
    }
    .into();
    assert_eq!(b.body(), Bytes::new(&[1, 2, 3]));
    let thin: ThinArc<Bytes> = ThinArc::new(BytesBuf::new(vec![9u8]));
    assert_eq!(thin.as_slice(), &[9]);
    let many: Box<DynSlice<Bytes>> = alloc_box(vec![
        BytesBuf::new(vec![1u8]),
        BytesBuf::new(vec![]),
        BytesBuf::new(vec![2u8, 3]),
    ]);
    assert_eq!(many.len(), 3);
    assert_eq!(many[2].as_slice(), &[2, 3]);
}

#[cfg(feature = "pagable_dep")]
mod pagable_tests {
    use std::sync::Arc;

    use dupe::Dupe;
    use mini_map::MiniMutInsertionMap;
    use pagable::Pagable;
    use pagable::PagableDeserialize;
    use pagable::PagableSerialize;
    use pagable::testing::TestingDeserializer;
    use pagable::testing::TestingSerializer;

    use crate::DynSlice;
    use crate::Embed;
    use crate::Emplace;
    use crate::InsertionMap;
    use crate::Slice2;
    use crate::SortedMap;
    use crate::ThinArc;
    use crate::ThinBox;
    use crate::embed;
    use crate::pagable::ErasedThinArc as PagableErasedThinArc;

    #[embed(derive(Debug, PartialEq, Pagable))]
    struct Leaf {
        n: u32,
        s: str,
    }

    #[embed(derive(Debug, PartialEq, Pagable))]
    struct Root {
        a: u8,
        xs: [u64],
        name: str,
        #[embed]
        leaf: Leaf,
        leaves: DynSlice<Leaf>,
        words: DynSlice<str>,
        map: InsertionMap<u32, String>,
        sorted: SortedMap<String, u8>,
        pairs: Slice2<u8, String>,
    }

    fn roundtrip<T: ?Sized + PagableSerialize, O: for<'de> PagableDeserialize<'de>>(v: &T) -> O {
        let mut serializer = TestingSerializer::new();
        v.pagable_serialize(&mut serializer).unwrap();
        let bytes = serializer.finish();
        let mut deserializer = TestingDeserializer::new(&bytes);
        O::pagable_deserialize(&mut deserializer).unwrap()
    }

    fn root() -> impl Into<Box<Root>> + Into<Arc<Root>> + Into<ThinArc<Root>> + Emplace<Root> {
        let mut map = MiniMutInsertionMap::new();
        map.insert(2, "two".to_owned());
        map.insert(1, "one".to_owned());
        let mut sorted = MiniMutInsertionMap::new();
        sorted.insert("b".to_owned(), 2);
        sorted.insert("a".to_owned(), 1);
        RootBuilder {
            a: 9,
            xs: vec![1, 2, 3],
            name: "root",
            leaf: LeafBuilder { n: 1, s: "leaf" },
            leaves: vec![
                LeafBuilder { n: 2, s: "" },
                LeafBuilder { n: 3, s: "third" },
            ],
            words: vec!["x", "yy"],
            map,
            sorted,
            pairs: vec![(1, "one".to_owned()), (2, "two".to_owned())],
        }
    }

    #[test]
    fn roundtrips() {
        let r: Box<Root> = root().into();
        let b: Box<Root> = roundtrip(&*r);
        assert_eq!(b, r);
        assert_eq!(b.map().keys().copied().collect::<Vec<_>>(), vec![2, 1]);
        assert_eq!(b.sorted().get("b"), Some(&2));
        assert_eq!(b.pairs().get(1), Some((&2, &"two".to_owned())));
        // `Arc` has its own framing (identity), so an `Arc` goes in and an `Arc` comes out.
        let a0: Arc<Root> = root().into();
        let a: Arc<Root> = roundtrip(&a0);
        assert_eq!(*a, *r);
        // So does `ThinArc`.
        let t0: ThinArc<Root> = root().into();
        let t: ThinArc<Root> = roundtrip(&t0);
        assert_eq!(*t, *r);
        let tb: ThinBox<Root> = roundtrip(&*r);
        assert_eq!(*tb, *r);
        let leaf: Box<Leaf> = roundtrip(r.leaf());
        assert_eq!(leaf, Box::<Leaf>::from(LeafBuilder { n: 1, s: "leaf" }));
        let words: Box<DynSlice<str>> = roundtrip(r.words());
        assert_eq!(&*words, r.words());
    }

    #[test]
    fn discarded_field_is_rebuilt_on_page_in() {
        #[embed(derive(Debug, PartialEq, Pagable))]
        struct WithCache {
            kept: u32,
            #[pagable(discard = "u32::MAX")]
            cache: u32,
            xs: [u8],
        }

        let w: Box<WithCache> = WithCacheBuilder {
            kept: 1,
            cache: 2,
            xs: vec![3, 4],
        }
        .into();
        let b: Box<WithCache> = roundtrip(&*w);
        assert_eq!(b.kept, 1);
        assert_eq!(b.cache, u32::MAX, "a discarded field is not paged");
        assert_eq!(b.xs(), &[3, 4]);
    }

    #[test]
    fn thin_arc_identity_survives_paging() {
        let shared: ThinArc<Root> = root().into();
        let other: ThinArc<Root> = root().into();
        let handles = vec![shared.dupe(), other, shared];
        let restored: Vec<ThinArc<Root>> = roundtrip(&handles);
        assert_eq!(restored.len(), 3);
        assert!(ThinArc::ptr_eq(&restored[0], &restored[2]));
        assert!(!ThinArc::ptr_eq(&restored[0], &restored[1]));
        assert_eq!(ThinArc::strong_count(&restored[0]), 2);
        assert_eq!(*restored[0], *restored[1]);
    }

    /// An allocation carries paging hooks exactly when its type is known to be erasable and
    /// pageable where its `Embed` impl is written.
    #[test]
    fn paging_hooks_follow_the_type() {
        #[embed(derive(Debug, PartialEq))]
        struct NotPaged {
            xs: [u32],
        }
        #[embed(derive(Debug, PartialEq, Pagable))]
        struct Unbounded<T> {
            xs: [T],
        }
        #[embed(derive(Debug, PartialEq, Pagable))]
        struct Bounded<T: Pagable + Send + Sync + 'static> {
            xs: [T],
        }
        fn has_hooks<T: ?Sized + Embed>() -> bool {
            T::THIN_ARC_VTABLE.paging.is_some()
        }
        assert!(has_hooks::<Root>());
        assert!(has_hooks::<str>());
        assert!(has_hooks::<Bounded<u32>>());
        assert!(!has_hooks::<NotPaged>());
        assert!(!has_hooks::<Unbounded<u32>>());
        assert!(!has_hooks::<[u32]>());
        assert!(!has_hooks::<u32>());
    }

    /// Typed and erased handles to one allocation, paged in one stream in the given order,
    /// come back as handles to one allocation.
    // Erased handles find their deserializer through program constructors, which Miri does not run.
    #[cfg(not(miri))]
    #[test]
    fn erased_thin_arc_pages_as_a_handle_into_its_owner() {
        let owner: ThinArc<Root> = ThinArc::new(root());
        let offset = ThinArc::offset_of(&owner, owner.name().as_ptr()).unwrap();
        let erased = ThinArc::erase_pagable(owner.dupe());
        let erased_too = erased.dupe();

        // Erased first, so the reader has to learn the type from the stream.
        let mut serializer = TestingSerializer::new();
        erased.pagable_serialize(&mut serializer).unwrap();
        owner.pagable_serialize(&mut serializer).unwrap();
        erased_too.pagable_serialize(&mut serializer).unwrap();
        let bytes = serializer.finish();
        let mut deserializer = TestingDeserializer::new(&bytes);
        let e1 = PagableErasedThinArc::pagable_deserialize(&mut deserializer).unwrap();
        let o: ThinArc<Root> = ThinArc::pagable_deserialize(&mut deserializer).unwrap();
        let e2 = PagableErasedThinArc::pagable_deserialize(&mut deserializer).unwrap();
        // The deserializer's arc cache holds a handle of its own.
        assert_eq!(ThinArc::strong_count(&o), 4);
        drop(deserializer);

        assert_eq!(ThinArc::strong_count(&o), 3);
        assert!(crate::ErasedThinArc::ptr_eq(&e1, &e2));
        assert_eq!(e1.payload(), ThinArc::as_ptr(&o).cast::<u8>());
        assert_eq!(unsafe { e1.bytes(offset, 4) }, b"root");
        let fresh: Box<Root> = root().into();
        assert_eq!(*o, *fresh);
        drop(o);
        drop(e2);
        assert_eq!(crate::ErasedThinArc::strong_count(&e1), 1);
    }

    /// A generic owner registers per instantiation. Its allocations carry paging hooks because
    /// its definition bounds its parameter so that it is `ThinArcPagable`.
    // Erased handles find their deserializer through program constructors, which Miri does not run.
    #[cfg(not(miri))]
    #[test]
    fn erased_generic_owners_page() {
        #[embed(derive(Debug, PartialEq, Pagable))]
        struct Gen<T: Pagable + Send + Sync + 'static> {
            xs: [T],
        }
        let a: ThinArc<Gen<u32>> = ThinArc::new(GenBuilder { xs: vec![1u32, 2] });
        let b: ThinArc<Gen<u8>> = ThinArc::new(GenBuilder { xs: vec![7u8] });
        let xs_of_b = ThinArc::offset_of(&b, b.xs().as_ptr()).unwrap();
        let ea = ThinArc::erase_pagable(a);
        let eb = ThinArc::erase_pagable(b);
        let ra: PagableErasedThinArc = roundtrip(&ea);
        let rb: PagableErasedThinArc = roundtrip(&eb);
        assert_eq!(ra.payload_size(), ea.payload_size());
        assert_eq!(rb.payload_size(), eb.payload_size());
        assert_ne!(ra.payload_size(), rb.payload_size());
        assert_eq!(unsafe { rb.bytes(xs_of_b, 1) }, &[7]);
    }

    mod tag {
        use pagable::Pagable;

        #[derive(Debug, PartialEq, Eq, crate::Transparent)]
        #[repr(transparent)]
        pub struct Tag(str);

        impl Tag {
            pub fn new(s: &str) -> &Tag {
                // SAFETY: `repr(transparent)`.
                unsafe { &*(s as *const str as *const Tag) }
            }
        }

        impl AsRef<str> for Tag {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }

        #[derive(Pagable, crate::Transparent)]
        #[repr(transparent)]
        pub struct TagBuf(pub String);

        crate::str_newtype!(Tag, TagBuf, pagable);
    }

    /// The `pagable` arm of `str_newtype!` pages the newtype as its `str`.
    #[test]
    fn str_newtype_pages() {
        use self::tag::Tag;
        use self::tag::TagBuf;

        #[embed(derive(Debug, PartialEq, Pagable))]
        struct Labelled {
            tags: DynSlice<Tag>,
            #[embed]
            main: Tag,
        }
        let l: Box<Labelled> = LabelledBuilder {
            tags: vec![Tag::new("b"), Tag::new("a")],
            main: TagBuf("main".to_owned()),
        }
        .into();
        let back: Box<Labelled> = roundtrip(&*l);
        assert_eq!(back, l);
        // The newtype and its owned form share an encoding.
        let owned: TagBuf = roundtrip(l.main());
        assert_eq!(owned.0, "main");
        let s: String = roundtrip(Tag::new("x"));
        assert_eq!(s, "x");
    }
}
