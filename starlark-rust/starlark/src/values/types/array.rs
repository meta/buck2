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

//! Array type used in implementation of `List`.
//!
//! This object is used internally, and not visible outside of `starlark` crate.

use std::cell::UnsafeCell;
use std::fmt;
use std::fmt::Debug;
use std::fmt::Display;
use std::fmt::Formatter;
use std::mem;
use std::mem::MaybeUninit;
use std::ptr;
use std::slice;

use allocative::Allocative;
use serde::Serialize;
use starlark_derive::starlark_value;

use crate as starlark;
use crate::any::ProvidesStaticType;
use crate::private::Private;
use crate::values::AllocStaticSimple;
use crate::values::Heap;
use crate::values::StarlarkValue;
use crate::values::StaticValueRegistered;
use crate::values::Value;
use crate::values::ValueTyped;
use crate::values::types::list::value::display_list;

/// Fixed-capacity list.
///
/// Mutation operations (like `insert`) panic if there's not enough remaining capacity.
#[derive(ProvidesStaticType, Allocative)]
#[repr(C)]
pub(crate) struct Array<'v> {
    // We use `u32` to save some space.
    // `UnsafeCell` is to make this type `Sync` to put an empty array instance into
    // a static variable.
    /// Current number of elements in the array.
    #[allocative(skip)]
    len: UnsafeCell<u32>,
    /// Fixed capacity.
    capacity: u32,
    /// Number of active iterators: when iterator count is non-zero, we cannot modify the array.
    /// Note we track the number of iterators here, but we don't prevent modification here
    /// while iterator count is non-zero: `List` does that.
    // TODO(nga): consider merging this field with `capacity` to save space:
    //   `iter_count_cap >= 0` means capacity
    //   `iter_count_cap < 0` means `-iter_count_cap` active iterators,
    //     and iterator object holds the capacity.
    #[allocative(skip)]
    iter_count: UnsafeCell<u32>,
    /// Elements, which continue past the end of this struct into the arena.
    ///
    /// `UnsafeCell` because the array is mutated through a shared reference: without it, any
    /// pointer reaching the elements would be derived from a shared reference to freeze-able
    /// memory, and writing through such a pointer is undefined behaviour.
    #[allocative(skip)]
    content: [UnsafeCell<Value<'v>>; 0],
}

impl<'v> Debug for Array<'v> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("Array")
            .field("len", &self.len())
            .field("capacity", &self.capacity)
            .field("iter_count", unsafe { &*self.iter_count.get() })
            .field("content", &self.content())
            .finish()
    }
}

// SAFETY: The empty array static (VALUE_EMPTY_ARRAY) is properly registered
// for pagable serialization via inventory::submit!.
unsafe impl StaticValueRegistered for Array<'static> {}

type EmptyArray = AllocStaticSimple<Array<'static>>;

/// The array that every empty list points at.
///
/// It holds an [`EmptyArray`] as bytes, because of where that puts it. `Array` has interior
/// mutability, and a static of such a type is placed in writable memory. Nothing writes to the
/// empty array, but an append that predicts "there is room" starts on its stores before the
/// capacity check resolves, and asking for a cache line in order to write to it takes the line
/// from every core that is reading `len` and `capacity`. That costs percents of the daemon's
/// CPU time on hosts with many cores, more or fewer depending on where the linker puts code.
/// Bytes have no interior mutability, so this static is in read-only memory, where this was
/// measured not to happen.
#[repr(C, align(8))]
pub(crate) struct ValueEmptyArray([MaybeUninit<u8>; mem::size_of::<EmptyArray>()]);

const _: () = assert!(mem::align_of::<ValueEmptyArray>() >= mem::align_of::<EmptyArray>());

pub(crate) static VALUE_EMPTY_ARRAY: ValueEmptyArray = unsafe {
    // SAFETY: Any bytes are valid `MaybeUninit<u8>`s, and the two types have the same size.
    mem::transmute::<EmptyArray, ValueEmptyArray>(AllocStaticSimple::alloc(Array::new(0, 0)))
};

// Manual registration for pagable serialization (can't use macro due to wrapper struct)
inventory::submit! {
    crate::__derive_refs::StaticValueEntry::new(
        file!(),
        line!(),
        || VALUE_EMPTY_ARRAY.get().unpack().to_value()
    )
}

impl ValueEmptyArray {
    fn get(&'static self) -> &'static EmptyArray {
        // SAFETY: The static holds an `EmptyArray` and is aligned for one. Nothing writes to
        // the empty array (see `Array::is_statically_allocated`), which is what makes a shared
        // reference to it sound from any thread, `Array` not being `Sync`.
        unsafe { &*(self as *const ValueEmptyArray as *const EmptyArray) }
    }

    pub(crate) fn unpack<'v>(&'static self) -> ValueTyped<'v, Array<'v>> {
        self.get().at()
    }
}

impl<'v> Array<'v> {
    pub(crate) fn offset_of_content() -> usize {
        mem::offset_of!(Self, content)
    }

    /// Create an array with specified length and capacity.
    /// This function is `unsafe` because it does not populate array content.
    pub(crate) const unsafe fn new(len: u32, capacity: u32) -> Array<'v> {
        debug_assert!(len <= capacity);
        Array {
            len: UnsafeCell::new(len),
            capacity,
            iter_count: UnsafeCell::new(0),
            content: [],
        }
    }

    pub(crate) fn len(&self) -> usize {
        unsafe { *self.len.get() as usize }
    }

    pub(crate) fn capacity(&self) -> usize {
        self.capacity as usize
    }

    fn is_statically_allocated(&self) -> bool {
        self.capacity == 0
    }

    /// Remaining capacity in the array.
    pub(crate) fn remaining_capacity(&self) -> usize {
        debug_assert!(self.capacity as usize >= self.len());
        // This function is called only when modifying.
        debug_assert!(!self.iter_count_is_non_zero());
        self.capacity as usize - self.len()
    }

    /// Get an array content.
    ///
    /// Note this function takes `&self` not `&mut self`, so it does not prevent
    /// modification of the array while holding content reference.
    /// This is memory-safe, because we never overwrite content with
    /// invalid `Value` values.
    pub(crate) fn content(&self) -> &[Value<'v>] {
        unsafe { slice::from_raw_parts(self.ptr_at(0), self.len()) }
    }

    pub(crate) fn content_mut(&mut self) -> &mut [Value<'v>] {
        unsafe { slice::from_raw_parts_mut(self.ptr_at(0), self.len()) }
    }

    /// Pointer to an element at given offset.
    ///
    /// Goes through the `UnsafeCell` so the result is valid to write through, which the
    /// mutating operations rely on since they only hold a shared reference.
    fn ptr_at(&self, index: usize) -> *mut Value<'v> {
        unsafe { UnsafeCell::raw_get(self.content.as_ptr().add(index)) }
    }

    unsafe fn get_unchecked(&self, index: usize) -> Value<'v> {
        unsafe {
            debug_assert!(index < self.len());
            *self.ptr_at(index)
        }
    }

    pub(crate) fn set_at(&self, index: usize, value: Value<'v>) {
        debug_assert!(!self.iter_count_is_non_zero());
        assert!(index < self.len());
        unsafe {
            *self.ptr_at(index) = value;
        }
    }

    /// Has at leave one iterator over the array.
    pub(crate) fn iter_count_is_non_zero(&self) -> bool {
        unsafe { *self.iter_count.get() != 0 }
    }

    pub(crate) fn inc_iter_count(&self) {
        // When array is statically allocated, `iter_count` variable
        // is shared between threads.
        if !self.is_statically_allocated() {
            unsafe {
                *self.iter_count.get() += 1;
            };
        }
    }

    pub(crate) fn dec_iter_count(&self) {
        unsafe {
            if !self.is_statically_allocated() {
                debug_assert!(*self.iter_count.get() >= 1);
                *self.iter_count.get() -= 1;
            } else {
                debug_assert!(*self.iter_count.get() == 0);
            }
        }
    }

    pub(crate) fn insert(&self, index: usize, value: Value<'v>) {
        assert!(self.remaining_capacity() >= 1);
        assert!(index <= self.len());
        unsafe {
            ptr::copy(
                self.ptr_at(index),
                self.ptr_at(index + 1),
                self.len() - index,
            );
            *self.ptr_at(index) = value;
            *self.len.get() += 1;
        }
    }

    pub(crate) fn push(&self, value: Value<'v>) {
        assert!(self.remaining_capacity() >= 1);
        unsafe {
            *self.ptr_at(self.len()) = value;
            *self.len.get() += 1;
        }
    }

    /// `self.extend_from_within(..)`.
    pub(crate) fn double(&self) {
        assert!(self.remaining_capacity() >= self.len());
        if self.is_statically_allocated() {
            // The shared empty array: doubling it is a no-op, and a store to it is a
            // cache line bouncing between every thread that evaluates an empty list.
            return;
        }
        unsafe {
            ptr::copy_nonoverlapping(self.ptr_at(0), self.ptr_at(self.len()), self.len());
            *self.len.get() *= 2;
        }
    }

    /// Extend with given elements.
    ///
    /// Return `Err` if any of the elements is an error.
    /// Panic if there's not enough capacity.
    pub(crate) fn try_extend<E>(
        &self,
        iter: impl IntoIterator<Item = Result<Value<'v>, E>>,
    ) -> Result<(), E> {
        for item in iter {
            self.push(item?);
        }
        Ok(())
    }

    pub(crate) fn extend_from_slice(&self, slice: &[Value<'v>]) {
        assert!(self.remaining_capacity() >= slice.len());
        if slice.is_empty() {
            // Also keeps the shared empty array (the only array a list of capacity 0 can
            // have) unwritten; see `double`.
            return;
        }
        unsafe {
            ptr::copy_nonoverlapping(slice.as_ptr(), self.ptr_at(self.len()), slice.len());
            *self.len.get() += slice.len() as u32;
        }
    }

    pub(crate) fn clear(&self) {
        debug_assert!(!self.iter_count_is_non_zero());
        if self.is_statically_allocated() {
            // Already empty; see `double`.
            return;
        }
        unsafe {
            *self.len.get() = 0;
        }
    }

    pub(crate) fn remove(&self, index: usize) -> Value<'v> {
        debug_assert!(!self.iter_count_is_non_zero());
        unsafe {
            assert!(index < self.len());
            let r = self.get_unchecked(index);
            ptr::copy(
                self.ptr_at(index + 1),
                self.ptr_at(index),
                self.len() - 1 - index,
            );
            *self.len.get() -= 1;
            r
        }
    }
}

/// This type is not visible to user, but still add meaningful `Display` for consistency.
impl<'v> Display for Array<'v> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "array(")?;
        display_list(self.content(), f)?;
        write!(f, ", cap={})", self.capacity)?;
        Ok(())
    }
}

#[starlark_value(type = "array")]
impl<'v> StarlarkValue<'v> for Array<'v> {
    fn is_special(_: Private) -> bool
    where
        Self: Sized,
    {
        true
    }

    fn length(this: &Self) -> i32 {
        this.len() as i32
    }

    unsafe fn iter_next(this: &Self, index: usize, _heap: Heap<'v>) -> Option<Value<'v>> {
        debug_assert!(this.len() == 0 || this.iter_count_is_non_zero());
        this.content().get(index).copied()
    }

    unsafe fn iter_stop(this: &Self) {
        this.dec_iter_count();
    }

    unsafe fn iter_size_hint(this: &Self, index: usize) -> (usize, Option<usize>) {
        debug_assert!(index <= this.len());
        let rem = this.len() - index;
        (rem, Some(rem))
    }
}

impl<'v> Serialize for Array<'v> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.collect_seq(self.content().iter())
    }
}

#[cfg(test)]
mod tests {
    use crate::values::Heap;
    use crate::values::Value;

    #[cfg(target_os = "linux")]
    #[test]
    fn empty_array_is_in_read_only_memory() {
        use crate::values::types::array::VALUE_EMPTY_ARRAY;
        use crate::values::types::array::ValueEmptyArray;

        let block = &VALUE_EMPTY_ARRAY as *const ValueEmptyArray as usize;
        let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
        let permissions = maps
            .lines()
            .find_map(|line| {
                let (range, rest) = line.split_once(' ')?;
                let (start, end) = range.split_once('-')?;
                let start = usize::from_str_radix(start, 16).ok()?;
                let end = usize::from_str_radix(end, 16).ok()?;
                (start..end)
                    .contains(&block)
                    .then(|| rest.split(' ').next().unwrap())
            })
            .unwrap();
        assert!(!permissions.contains('w'), "{permissions}");
    }

    #[test]
    fn debug() {
        Heap::temp(|heap| {
            let array = heap.alloc_array(10);
            array.push(heap.alloc(23i32).to_value());
            // Just check it does not crash.
            drop(array.to_string());
        });
    }

    #[test]
    fn display() {
        Heap::temp(|heap| {
            let array = heap.alloc_array(10);
            array.push(heap.alloc(29i32).to_value());
            array.push(Value::new_none());
            assert_eq!("array([29, None], cap=10)", array.to_string());
        });
    }

    #[test]
    fn push() {
        Heap::temp(|heap| {
            let array = heap.alloc_array(10);
            array.push(heap.alloc(17i32).to_value());
            array.push(heap.alloc(19i32).to_value());
            assert_eq!(heap.alloc(19i32).to_value(), array.content()[1]);
        });
    }
}
