/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! `#[repr(C)]` embed structs, in a crate that enables no nightly feature.

use std::mem;
use std::rc::Rc;
use std::sync::Arc;

use embed::DynSlice;
use embed::embed;

/// Fields in an order the compiler would not keep.
#[embed(derive(Debug, PartialEq, Clone))]
#[repr(C)]
pub struct Ordered {
    pub first: u8,
    pub second: u64,
    pub third: u16,
    pub numbers: [u32],
    pub text: str,
}

fn ordered() -> Box<Ordered> {
    OrderedBuilder {
        first: 1,
        second: 2,
        third: 3,
        numbers: vec![10, 20, 30],
        text: "ab",
    }
    .into_box()
}

#[test]
fn fields_round_trip() {
    let value = ordered();
    assert_eq!(1, value.first);
    assert_eq!(2, value.second);
    assert_eq!(3, value.third);
    assert_eq!([10, 20, 30], *value.numbers());
    assert_eq!("ab", value.text());
    assert_eq!(*value, *value.clone());
}

#[test]
fn sized_fields_stay_in_the_order_written() {
    assert_eq!(0, mem::offset_of!(Ordered, first));
    assert_eq!(8, mem::offset_of!(Ordered, second));
    assert_eq!(16, mem::offset_of!(Ordered, third));
    // `third` ends at 18; the two ends are `u32`s at 20; the numbers take 28..40 and the text
    // 40..42, rounded up to the alignment of `second`.
    assert_eq!(48, mem::size_of_val(&*ordered()));
}

#[embed(derive(Debug, PartialEq))]
#[repr(C)]
pub struct Generic<T> {
    pub head: T,
    pub items: [T],
}

#[test]
fn generic() {
    let value = GenericBuilder {
        head: 7u16,
        items: vec![1u16, 2, 3],
    }
    .into_box();
    assert_eq!(7, value.head);
    assert_eq!([1, 2, 3], *value.items());
    // The head, padding to the one end, and the items.
    assert_eq!(2 + 2 + 4 + 6 + 2, mem::size_of_val(&*value));
}

/// A `#[repr(C)]` struct inside one that is not, and the other way around, would need the
/// nightly feature in this crate; `#[repr(C)]` ones nest in each other.
#[embed(derive(Debug, PartialEq))]
#[repr(C)]
pub struct Outer {
    pub count: u32,
    #[embed]
    pub one: Ordered,
    pub many: DynSlice<Ordered>,
    pub owners: [Rc<str>],
}

#[test]
fn nested_and_dropped() {
    let owner: Rc<str> = Rc::from("owner");
    let part = || OrderedBuilder {
        first: 1,
        second: 2,
        third: 3,
        numbers: vec![10, 20, 30],
        text: "ab",
    };
    let value = OuterBuilder {
        count: 2,
        one: part(),
        many: vec![part(), part()],
        owners: vec![owner.clone(), owner.clone()],
    }
    .into_box();
    assert_eq!(2, value.count);
    assert_eq!(*ordered(), *value.one());
    assert_eq!(2, value.many().len());
    assert!(value.many().iter().all(|part| *part == *ordered()));
    assert_eq!(3, Rc::strong_count(&owner));
    drop(value);
    assert_eq!(1, Rc::strong_count(&owner));
}

#[test]
fn shared() {
    let value: Arc<Ordered> = OrderedBuilder {
        first: 1,
        second: 2,
        third: 3,
        numbers: vec![10, 20, 30],
        text: "ab",
    }
    .into_arc();
    assert_eq!(*ordered(), *value);
}
