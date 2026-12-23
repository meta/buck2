/*
 * Copyright 2018 The Starlark in Rust Authors.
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

use std::any::TypeId;
use std::cell::Cell;
use std::cmp;
use std::cmp::Ordering;
use std::convert::Infallible;
use std::fmt;
use std::fmt::Debug;
use std::fmt::Display;
use std::fmt::Formatter;
use std::mem;
use std::slice;

use allocative::Allocative;
use display_container::fmt_container;
use dupe::Dupe;
use serde::Serialize;
use starlark_derive::Trace;
use starlark_derive::starlark_value;
use starlark_syntax::convert_indices::convert_indices;

use crate as starlark;
use crate::any::ProvidesStaticType;
use crate::hint::likely;
use crate::hint::unlikely;
use crate::private::Private;
use crate::static_starlark_value;
use crate::typing::function::TyCallRule;
use crate::values::Absent;
use crate::values::EmptyList;
use crate::values::Heap;
use crate::values::StarlarkType;
use crate::values::StarlarkValue;
use crate::values::StringValue;
use crate::values::UnpackValue;
use crate::values::Value;
use crate::values::ValueOf;
use crate::values::ValueTyped;
use crate::values::array::Array;
use crate::values::comparison::compare_slice;
use crate::values::comparison::equals_slice;
use crate::values::error::ValueError;
use crate::values::index::apply_slice;
use crate::values::index::convert_index;
use crate::values::list::AllocList;
use crate::values::list::StarlarkList;
use crate::values::none::NoneOr;
use crate::values::none::NoneType;
use crate::values::types::tuple::value::Tuple;
use crate::values::typing::StarlarkIter;

#[derive(Clone, Default, Trace, Debug, ProvidesStaticType, Allocative)]
#[repr(transparent)]
pub(crate) struct ListGen<T>(pub(crate) T);

/// Define the mutable list type.
#[derive(Trace, Debug, ProvidesStaticType, Allocative)]
pub(crate) struct ListData<'v> {
    /// The data stored by the list.
    #[allocative(skip)]
    pub(crate) content: Cell<ValueTyped<'v, Array<'v>>>,
}

/// Define the frozen list type. [`FrozenList`] is an alias for `ListGen<FrozenListData<'static>>`.
#[derive(ProvidesStaticType, Allocative)]
#[repr(C)]
pub(crate) struct FrozenListData<'v> {
    len: usize,
    /// The data stored by the list.
    content: [Value<'v>; 0],
}

impl<'v> Debug for FrozenListData<'v> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("FrozenList")
            .field("content", &self.content())
            .finish()
    }
}

/// Runtime type of frozen list. Alias is used in `StarlarkDocs` derive.
pub(crate) type FrozenList = ListGen<FrozenListData<'static>>;

static_starlark_value!(pub(crate) VALUE_EMPTY_FROZEN_LIST: FrozenList = unsafe { ListGen(FrozenListData::new(0)) });

impl<'v> ListGen<FrozenListData<'v>> {
    pub(crate) fn offset_of_content() -> usize {
        mem::offset_of!(FrozenListData<'v>, content)
    }
}

impl<'v> ListData<'v> {
    #[inline]
    pub(crate) fn from_value_mut(x: Value<'v>) -> anyhow::Result<&'v Self> {
        #[derive(thiserror::Error, Debug)]
        #[error("Value is not list, value type: `{0}`")]
        struct NotListError(&'static str);

        #[cold]
        #[inline(never)]
        fn error<'v>(x: Value<'v>) -> anyhow::Error {
            if x.downcast_ref::<ListGen<FrozenListData<'v>>>().is_some() {
                ValueError::CannotMutateImmutableValue.into()
            } else {
                NotListError(x.get_type()).into()
            }
        }

        if let Some(x) = x.downcast_ref::<ListGen<ListData<'v>>>() {
            x.0.check_can_mutate()?;
            Ok(&x.0)
        } else {
            Err(error(x))
        }
    }

    pub(crate) unsafe fn from_value_unchecked_mut(x: Value<'v>) -> &'v Self {
        unsafe {
            let list = x.downcast_ref_unchecked::<ListGen<ListData<'v>>>();
            debug_assert!(list.0.check_can_mutate().is_ok());
            &list.0
        }
    }

    pub(crate) fn is_list_type(x: TypeId) -> bool {
        x == TypeId::of::<ListGen<ListData>>() || x == TypeId::of::<FrozenList>()
    }

    /// Return an error if there's at least one iterator over the list.
    #[inline]
    pub(crate) fn check_can_mutate(&self) -> anyhow::Result<()> {
        if unlikely(self.content.get().as_ref().iter_count_is_non_zero()) {
            return Err(ValueError::MutationDuringIteration.into());
        }
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn reserve_additional_slow(&self, additional: usize, heap: Heap<'v>) {
        let new_cap = cmp::max(self.len() + additional, self.len() * 2);
        // Size of `Array` is 2 words and size of `List` is one word,
        // so allocating at least 4 words would not be too large waste.
        // Note `Vec` allocates 4 by default.
        // Also note `Array` removes extra capacity on GC.
        let new_cap = cmp::max(new_cap, 4);

        let new_array = heap.alloc_array(new_cap);
        // SAFETY: the items are copied before anything else runs.
        new_array.extend_from_slice(unsafe { self.content() });
        self.content.set(new_array);
    }

    #[inline(always)]
    fn reserve_additional(&self, additional: usize, heap: Heap<'v>) {
        if likely(self.content.get().as_ref().remaining_capacity() >= additional) {
            return;
        }

        self.reserve_additional_slow(additional, heap);
    }

    /// Appends the items of the list to itself: an error if the list is being iterated.
    #[inline]
    pub(crate) fn double(&self, heap: Heap<'v>) -> anyhow::Result<()> {
        self.check_can_mutate()?;
        self.reserve_additional(self.len(), heap);
        self.content.get().double();
        Ok(())
    }

    /// Appends the items of `iter`: an error if the list is being iterated.
    ///
    /// That is checked again for each item. Taking an item from `iter` runs other code,
    /// Starlark or native, and that code can start to iterate this list.
    #[inline]
    pub(crate) fn extend<I: IntoIterator<Item = Value<'v>>>(
        &self,
        iter: I,
        heap: Heap<'v>,
    ) -> anyhow::Result<()> {
        self.check_can_mutate()?;
        let iter = iter
            .into_iter()
            .map(|item| self.check_can_mutate().map(|()| item));
        // SAFETY: checked above, and again after each item is taken from `iter`.
        unsafe { self.try_extend_unchecked(iter, heap) }
    }

    /// Appends the items of `iter` to a list that is known not to be iterated.
    ///
    /// # Safety
    ///
    /// The list is not being iterated, now or when an item has been taken from `iter`.
    #[inline]
    pub(crate) unsafe fn extend_unchecked<I: IntoIterator<Item = Value<'v>>>(
        &self,
        iter: I,
        heap: Heap<'v>,
    ) {
        // SAFETY: the caller's.
        match unsafe { self.try_extend_unchecked(iter.into_iter().map(Ok::<_, Infallible>), heap) }
        {
            Ok(()) => {}
        }
    }

    /// # Safety
    ///
    /// As for [`extend_unchecked`](Self::extend_unchecked).
    #[inline]
    unsafe fn try_extend_unchecked<E, I: Iterator<Item = Result<Value<'v>, E>>>(
        &self,
        iter: I,
        heap: Heap<'v>,
    ) -> Result<(), E> {
        let (lo, hi) = iter.size_hint();
        match hi {
            Some(hi) if lo == hi => {
                // Exact size iterator.
                self.reserve_additional(lo, heap);
                // Extend will panic if upper bound is provided incorrectly.
                self.content.get().try_extend(iter)?;
            }
            Some(hi) if self.content.get().remaining_capacity() >= hi => {
                // Enough capacity for upper bound.
                // Extend will panic if upper bound is provided incorrectly.
                self.content.get().try_extend(iter)?;
            }
            _ => {
                // Default slow version.
                self.reserve_additional(iter.size_hint().0, heap);
                for item in iter {
                    // SAFETY: the caller's.
                    unsafe { self.push_unchecked(item?, heap) };
                }
            }
        }
        Ok(())
    }

    /// Appends `items`, which are not this list's: an error if the list is being iterated.
    #[inline]
    pub(crate) fn extend_from_slice(
        &self,
        items: &[Value<'v>],
        heap: Heap<'v>,
    ) -> anyhow::Result<()> {
        self.check_can_mutate()?;
        self.reserve_additional(items.len(), heap);
        self.content.get().extend_from_slice(items);
        Ok(())
    }

    /// `this.extend(other)` and `this += other`, where `this` is this list as a value.
    #[inline]
    pub(crate) fn extend_from_value(
        &self,
        this: Value<'v>,
        other: Value<'v>,
        heap: Heap<'v>,
    ) -> crate::Result<()> {
        if this.ptr_eq(other) {
            // The list cannot be iterated while it is changed: its items are appended in place.
            self.double(heap)?;
        // SAFETY: `other` is another list, and its items are copied before anything else runs.
        } else if let Some(items) = unsafe { items_as_slice(other) } {
            // Nothing that could start to iterate this list runs between the items of a
            // slice, so the list is checked once.
            self.extend_from_slice(items, heap)?;
        } else {
            self.extend(other.iterate(heap)?, heap)?;
        }
        Ok(())
    }

    /// Appends `value`: an error if the list is being iterated.
    #[inline]
    pub(crate) fn push(&self, value: Value<'v>, heap: Heap<'v>) -> anyhow::Result<()> {
        self.check_can_mutate()?;
        // SAFETY: just checked.
        unsafe { self.push_unchecked(value, heap) };
        Ok(())
    }

    /// Appends `value` to a list that is known not to be iterated.
    ///
    /// # Safety
    ///
    /// The list is not being iterated.
    #[inline]
    pub(crate) unsafe fn push_unchecked(&self, value: Value<'v>, heap: Heap<'v>) {
        self.reserve_additional(1, heap);
        self.content.get().push(value);
    }

    /// Removes every item: an error if the list is being iterated.
    #[inline]
    pub(crate) fn clear(&self) -> anyhow::Result<()> {
        self.check_can_mutate()?;
        self.content.get().clear();
        Ok(())
    }

    /// Puts `value` at `index`: an error if the list is being iterated.
    #[inline]
    pub(crate) fn insert(
        &self,
        index: usize,
        value: Value<'v>,
        heap: Heap<'v>,
    ) -> anyhow::Result<()> {
        self.check_can_mutate()?;
        self.reserve_additional(1, heap);
        self.content.get().insert(index, value);
        Ok(())
    }

    /// Removes and returns the item at `index`: an error if the list is being iterated.
    #[inline]
    pub(crate) fn remove(&self, index: usize) -> anyhow::Result<Value<'v>> {
        self.check_can_mutate()?;
        Ok(self.content.get().remove(index))
    }
}

impl<'v> FrozenListData<'v> {
    pub(crate) const unsafe fn new(len: usize) -> FrozenListData<'v> {
        FrozenListData { len, content: [] }
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn content(&self) -> &[Value<'v>] {
        unsafe { slice::from_raw_parts(self.content.as_ptr(), self.len) }
    }
}

impl<'v> ListData<'v> {
    /// The result of calling `type()` on lists.
    pub const TYPE: &'static str = "list";

    /// Type of list as frozen string value.
    pub fn get_type_value_static() -> StringValue<'static> {
        FrozenList::get_type_value_static()
    }

    pub(crate) fn new(content: ValueTyped<'v, Array<'v>>) -> Self {
        ListData {
            content: Cell::new(content),
        }
    }

    /// Obtain the length of the list.
    pub fn len(&self) -> usize {
        self.content.get().len()
    }

    /// How many items the list holds without growing.
    #[cfg(test)]
    pub(crate) fn capacity(&self) -> usize {
        self.content.get().capacity()
    }

    /// The items as they are now, as a slice that does not keep the list from changing.
    ///
    /// # Safety
    ///
    /// While the slice is held, nothing changes the list and the heap it is in is not
    /// garbage-collected. So no Starlark code runs, which can do either.
    ///
    /// A caller that hands the items to code it does not control (a value's `equals`,
    /// `compare` or `repr`, a type matcher, a serializer) assumes this of that code: nothing
    /// checks it.
    pub(crate) unsafe fn content(&self) -> &[Value<'v>] {
        self.content.get().as_ref().content()
    }
}

impl<'v> Display for ListData<'v> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        display_list(self.content.get().content(), f)
    }
}

impl<'v> Display for FrozenListData<'v> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        display_list(self.content(), f)
    }
}

// This trait need to be `pub(crate)` because `ListGen<T>` is.
pub(crate) trait ListLike<'v>: Debug + Allocative {
    /// The items as they are now, as a slice that does not keep the list from changing.
    ///
    /// # Safety
    ///
    /// While the slice is held, nothing changes the list and the heap it is in is not
    /// garbage-collected. So no Starlark code runs, which can do either.
    ///
    /// A caller that hands the items to code it does not control (a value's `equals`,
    /// `compare` or `repr`, a type matcher, a serializer) assumes this of that code: nothing
    /// checks it.
    unsafe fn content(&self) -> &[Value<'v>];
    fn set_at(&self, i: usize, v: Value<'v>) -> crate::Result<()>;

    // These functions are unsafe for the same reason
    // `StarlarkValue` iterator functions are unsafe.
    unsafe fn new_iter(&self, me: Value<'v>) -> Value<'v>;
    unsafe fn iter_size_hint(&self, index: usize) -> (usize, Option<usize>);
    unsafe fn iter_next(&self, index: usize) -> Option<Value<'v>>;
    unsafe fn iter_stop(&self);
}

impl<'v> ListLike<'v> for ListData<'v> {
    unsafe fn content(&self) -> &[Value<'v>] {
        self.content.get().as_ref().content()
    }

    fn set_at(&self, i: usize, v: Value<'v>) -> crate::Result<()> {
        self.check_can_mutate()?;
        self.content.get().set_at(i, v);
        Ok(())
    }

    unsafe fn new_iter(&self, _me: Value<'v>) -> Value<'v> {
        self.content.get().inc_iter_count();
        self.content.get().to_value()
    }

    unsafe fn iter_size_hint(&self, index: usize) -> (usize, Option<usize>) {
        // Iteration is performed on `Array`, so this is asked of a list before it is iterated.
        let rem = self.len().saturating_sub(index);
        (rem, Some(rem))
    }

    unsafe fn iter_next(&self, _index: usize) -> Option<Value<'v>> {
        panic!("Iteration is performed on Array")
    }

    unsafe fn iter_stop(&self) {
        panic!("Iteration is performed on Array")
    }
}

impl<'v> ListLike<'v> for FrozenListData<'v> {
    unsafe fn content(&self) -> &[Value<'v>] {
        self.content()
    }

    fn set_at(&self, _i: usize, _v: Value<'v>) -> crate::Result<()> {
        Err(crate::Error::new_other(
            ValueError::CannotMutateImmutableValue,
        ))
    }

    unsafe fn iter_size_hint(&self, index: usize) -> (usize, Option<usize>) {
        debug_assert!(index <= self.len());
        let rem = self.len() - index;
        (rem, Some(rem))
    }

    unsafe fn new_iter(&self, me: Value<'v>) -> Value<'v> {
        me
    }

    unsafe fn iter_next(&self, index: usize) -> Option<Value<'v>> {
        self.content().get(index).map(|v| v.to_value())
    }

    unsafe fn iter_stop(&self) {}
}

impl<T: Display> Display for ListGen<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Display::fmt(&self.0, f)
    }
}

pub(crate) fn display_list(xs: &[Value], f: &mut fmt::Formatter<'_>) -> fmt::Result {
    fmt_container(f, "[", "]", xs.iter())
}

/// Which of its representations a list is, with the representation.
#[derive(Debug, Clone, Copy, Dupe)]
pub(crate) enum ListRepr<'v> {
    Frozen(ValueTyped<'v, ListGen<FrozenListData<'v>>>),
    Unfrozen(ValueTyped<'v, ListGen<ListData<'v>>>),
}

/// `$e` with `$x` bound to the representation's `ListLike`.
macro_rules! with_list {
    ($repr:expr, |$x:ident| $e:expr) => {
        match $repr {
            ListRepr::Frozen($x) => {
                let $x = &$x.as_ref().0;
                $e
            }
            ListRepr::Unfrozen($x) => {
                let $x = &$x.as_ref().0;
                $e
            }
        }
    };
}

impl<'v> ListRepr<'v> {
    /// `value` as a list, if it is one. The representation is told by whether the value is
    /// frozen, so one representation is tested, not both in turn.
    #[inline(always)] // A step of a conversion: see `unpack_then`.
    pub(crate) fn of_value(value: Value<'v>) -> Option<Self> {
        if value.is_frozen() {
            ValueTyped::new(value).map(ListRepr::Frozen)
        } else {
            ValueTyped::new(value).map(ListRepr::Unfrozen)
        }
    }

    #[inline]
    pub(crate) fn to_value(self) -> Value<'v> {
        match self {
            ListRepr::Frozen(x) => x.to_value(),
            ListRepr::Unfrozen(x) => x.to_value(),
        }
    }

    /// The items as they are now, as a slice that does not keep the list from changing.
    ///
    /// # Safety
    ///
    /// While the slice is held, nothing changes the list and the heap it is in is not
    /// garbage-collected. So no Starlark code runs, which can do either.
    ///
    /// A caller that hands the items to code it does not control (a value's `equals`,
    /// `compare` or `repr`, a type matcher, a serializer) assumes this of that code: nothing
    /// checks it.
    #[inline]
    pub(crate) unsafe fn content(self) -> &'v [Value<'v>] {
        match self {
            ListRepr::Frozen(list) => list.as_ref().0.content(),
            // SAFETY: the caller's.
            ListRepr::Unfrozen(list) => unsafe { list.as_ref().0.content() },
        }
    }
}

/// The items of `value` as a slice, if it is a list or a tuple.
///
/// # Safety
///
/// As for [`ListRepr::content`].
#[inline]
unsafe fn items_as_slice<'v>(value: Value<'v>) -> Option<&'v [Value<'v>]> {
    if let Some(list) = ListRepr::of_value(value) {
        // SAFETY: the caller's.
        Some(unsafe { list.content() })
    } else {
        Tuple::from_value(value).map(|tuple| tuple.content())
    }
}

/// A list of the items of `list` `times` times over: `list * times` and `times * list`.
// Inlined into `mul` and `rmul`, as `Tuple::repeated` is.
#[inline(always)]
fn repeated<'v>(
    list: StarlarkList<'v>,
    times: i32,
    heap: Heap<'v>,
) -> ValueOf<'v, StarlarkList<'v>> {
    // SAFETY: no Starlark code runs and no list changes while the slice is read.
    let content = unsafe { list.content_unchecked() };
    let mut result = Vec::with_capacity(content.len() * cmp::max(0, times) as usize);
    for _ in 0..times {
        result.extend(content.iter());
    }
    heap.alloc_list(&result)
}

/// The error of `index` and `remove` for an item the list does not have. Out of line, with its
/// arguments by value: formatted in the method, the list and the item are stored for the
/// formatter on every call.
#[cold]
#[inline(never)]
fn not_found<'v>(needle: Value<'v>, list: Value<'v>, what: &str) -> starlark::Error {
    anyhow::anyhow!("Element '{}' not found in {}'{}'", needle, what, list).into()
}

#[starlark_value(type = ListData::TYPE, type_expr = by_hand)]
impl<'v> StarlarkType<'v> for StarlarkList<'v> {
    /// [list](
    /// https://github.com/bazelbuild/starlark/blob/master/spec.md#list
    /// ): construct a list.
    ///
    /// `list(x)` returns a new list containing the elements of the
    /// iterable sequence x.
    ///
    /// With no argument, `list()` returns a new empty list.
    ///
    /// ```
    /// # starlark::assert::all_true(r#"
    /// list()        == []
    /// list((1,2,3)) == [1, 2, 3]
    /// # "#);
    /// # starlark::assert::fail(r#"
    /// list("strings are not iterable") # error: expected `typing.Iterable`
    /// # "#, r#"expected `typing.Iterable`"#);
    /// ```
    #[starlark(
        constructor,
        speculative_exec_safe,
        call_rule = TyCallRule::List,
    )]
    fn list(
        #[starlark(require = pos, default = EmptyList)] a: ValueOf<'v, StarlarkIter<Value<'v>>>,
        heap: Heap<'v>,
    ) -> starlark::Result<ValueOf<'v, StarlarkList<'v>>> {
        Ok(if let Some(xs) = StarlarkList::from_value(a.to_value()) {
            // SAFETY: the items are copied before anything else runs.
            heap.alloc_list(unsafe { xs.content_unchecked() })
        } else {
            let it = a.iterate(heap)?;
            heap.alloc(AllocList(it))
        })
    }

    fn collect_repr(this: Self, s: &mut String) {
        // Fast path as repr() for lists is quite hot
        s.push('[');
        // SAFETY: assumed, not checked: the `repr` of a value runs no Starlark code and changes no list.
        for (i, v) in unsafe { this.content_unchecked() }.iter().enumerate() {
            if i != 0 {
                s.push_str(", ");
            }
            v.collect_repr(s);
        }
        s.push(']');
    }

    fn collect_repr_cycle(_this: Self, collector: &mut String) {
        collector.push_str("[...]");
    }

    fn to_bool(this: Self) -> bool {
        !this.is_empty()
    }

    // The operand's items are read before the list's own, here and in `compare` and `add`: the
    // compiler then tells the operand's representations apart once, where its type is tested,
    // and not again after the list is read (measured: 2 instructions).
    fn equals(this: Self, other: Self) -> crate::Result<bool> {
        // SAFETY: assumed, not checked: the equality of values runs no Starlark code and changes no list.
        let (this, other) = unsafe { (this.content_unchecked(), other.content_unchecked()) };
        equals_slice(this, other, |x, y| x.equals(*y))
    }

    fn compare(this: Self, other: Self) -> crate::Result<Ordering> {
        // SAFETY: assumed, not checked: the comparison of values runs no Starlark code and changes no list.
        let (this, other) = unsafe { (this.content_unchecked(), other.content_unchecked()) };
        compare_slice(this, other, |x, y| x.compare(*y))
    }

    fn at(this: Self, index: i32) -> crate::Result<Value<'v>> {
        // SAFETY: one item is read before anything else runs.
        let content = unsafe { this.content_unchecked() };
        let i = convert_index(index, content.len() as i32)? as usize;
        Ok(content[i])
    }

    fn length(this: Self) -> i32 {
        this.len() as i32
    }

    fn is_in(this: Self, other: Value<'v>) -> crate::Result<bool> {
        // SAFETY: assumed, not checked: the equality of values runs no Starlark code and changes no list.
        for x in unsafe { this.content_unchecked() }.iter() {
            if x.equals(other)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn slice(
        this: Self,
        start: NoneOr<i32>,
        stop: NoneOr<i32>,
        stride: NoneOr<i32>,
        heap: Heap<'v>,
    ) -> crate::Result<ValueOf<'v, StarlarkList<'v>>> {
        // SAFETY: the items are copied before anything else runs.
        let res = apply_slice(
            unsafe { this.content_unchecked() },
            start.into_option(),
            stop.into_option(),
            stride.into_option(),
        )?;
        Ok(heap.alloc_list(&res))
    }

    unsafe fn iterate(this: Self, _heap: Heap<'v>) -> crate::Result<Value<'v>> {
        unsafe { Ok(with_list!(this.repr(), |l| l.new_iter(this.to_value()))) }
    }

    unsafe fn iter_size_hint(this: Self, index: usize) -> (usize, Option<usize>) {
        unsafe { with_list!(this.repr(), |l| l.iter_size_hint(index)) }
    }

    unsafe fn iter_next(this: Self, index: usize, _heap: Heap<'v>) -> Option<Value<'v>> {
        unsafe { with_list!(this.repr(), |l| l.iter_next(index)) }
    }

    unsafe fn iter_stop(this: Self) {
        unsafe { with_list!(this.repr(), |l| l.iter_stop()) }
    }

    fn add(this: Self, other: Self, heap: Heap<'v>) -> ValueOf<'v, StarlarkList<'v>> {
        // SAFETY: the items are copied before anything else runs.
        let (this, other) = unsafe { (this.content_unchecked(), other.content_unchecked()) };
        heap.alloc_list_concat(this, other)
    }

    fn mul(this: Self, times: i32, heap: Heap<'v>) -> ValueOf<'v, StarlarkList<'v>> {
        repeated(this, times, heap)
    }

    fn rmul(this: Self, times: i32, heap: Heap<'v>) -> ValueOf<'v, StarlarkList<'v>> {
        repeated(this, times, heap)
    }

    fn set_at(this: Self, index: Value<'v>, alloc_value: Value<'v>) -> crate::Result<()> {
        let index = i32::unpack_value_err(index)?;
        let i = convert_index(index, this.len() as i32)? as usize;
        with_list!(this.repr(), |l| l.set_at(i, alloc_value))
    }

    /// [list.append](
    /// https://github.com/bazelbuild/starlark/blob/master/spec.md#list·append
    /// ): append an element to a list.
    ///
    /// `L.append(x)` appends `x` to the list L, and returns `None`.
    ///
    /// `append` fails if the list is frozen or has active iterators.
    ///
    /// ```
    /// # starlark::assert::is_true(r#"
    /// x = []
    /// x.append(1)
    /// x.append(2)
    /// x.append(3)
    /// x == [1, 2, 3]
    /// # "#);
    /// ```
    #[starlark(method)]
    fn append(
        this: Self,
        #[starlark(require = pos)] el: Value<'v>,
        heap: Heap<'v>,
    ) -> anyhow::Result<NoneType> {
        let this = this.mutable()?;
        this.push(el, heap)?;
        Ok(NoneType)
    }

    /// [list.clear](
    /// https://github.com/bazelbuild/starlark/blob/master/spec.md#list·clear
    /// ): clear a list
    ///
    /// `L.clear()` removes all the elements of the list L and returns `None`.
    /// It fails if the list is frozen or if there are active iterators.
    ///
    /// ```
    /// # starlark::assert::is_true(r#"
    /// x = [1, 2, 3]
    /// x.clear()
    /// x == []
    /// # "#);
    /// ```
    #[starlark(method)]
    fn clear(this: Self) -> anyhow::Result<NoneType> {
        let this = this.mutable()?;
        this.clear()?;
        Ok(NoneType)
    }

    /// [list.extend](
    /// https://github.com/bazelbuild/starlark/blob/master/spec.md#list·extend
    /// ): extend a list with another iterable's content.
    ///
    /// `L.extend(x)` appends the elements of `x`, which must be iterable, to
    /// the list L, and returns `None`.
    ///
    /// `extend` fails if `x` is not iterable, or if the list L is frozen or has
    /// active iterators.
    ///
    /// ```
    /// # starlark::assert::is_true(r#"
    /// x = []
    /// x.extend([1, 2, 3])
    /// x.extend(["foo"])
    /// x == [1, 2, 3, "foo"]
    /// # "#);
    /// ```
    #[starlark(method)]
    fn extend(
        this: Self,
        #[starlark(require = pos)] other: ValueOf<'v, StarlarkIter<Value<'v>>>,
        heap: Heap<'v>,
    ) -> starlark::Result<NoneType> {
        this.mutable()?
            .extend_from_value(this.to_value(), other.to_value(), heap)?;
        Ok(NoneType)
    }

    /// [list.index](
    /// https://github.com/bazelbuild/starlark/blob/master/spec.md#list·index
    /// ): get the index of an element in the list.
    ///
    /// `L.index(x[, start[, end]])` finds `x` within the list L and returns its
    /// index.
    ///
    /// The optional `start` and `end` parameters restrict the portion of
    /// list L that is inspected.  If provided and not `None`, they must be list
    /// indices of type `int`. If an index is negative, `len(L)` is effectively
    /// added to it, then if the index is outside the range `[0:len(L)]`, the
    /// nearest value within that range is used; see [Indexing](https://github.com/bazelbuild/starlark/blob/master/spec.md#indexing).
    ///
    /// `index` fails if `x` is not found in L, or if `start` or `end`
    /// is not a valid index (`int` or `None`).
    ///
    /// ```
    /// # starlark::assert::is_true(r#"
    /// x = ["b", "a", "n", "a", "n", "a"]
    /// # (
    /// x.index("a") == 1      # bAnana
    /// # and
    /// x.index("a", 2) == 3   # banAna
    /// # and
    /// x.index("a", -2) == 5  # bananA
    /// # )"#);
    /// ```
    #[starlark(method, speculative_exec_safe)]
    fn index(
        this: Self,
        #[starlark(require = pos)] needle: Value<'v>,
        #[starlark(require = pos, default = NoneType)] start: NoneOr<i32>,
        #[starlark(require = pos, default = NoneType)] end: NoneOr<i32>,
    ) -> starlark::Result<i32> {
        // SAFETY: assumed, not checked: the equality of values runs no Starlark code and changes no list.
        let content = unsafe { this.content_unchecked() };
        let (start, end) =
            convert_indices(content.len() as i32, start.into_option(), end.into_option());
        if let Some(haystack) = content.get(start..end) {
            for (i, x) in haystack.iter().enumerate() {
                if x.equals(needle)? {
                    return Ok((i + start) as i32);
                }
            }
        }
        Err(not_found(needle, this.to_value(), ""))
    }

    /// [list.insert](
    /// https://github.com/bazelbuild/starlark/blob/master/spec.md#list·insert
    /// ): insert an element in a list.
    ///
    /// `L.insert(i, x)` inserts the value `x` in the list L at index `i`,
    /// moving higher-numbered elements along by one.  It returns `None`.
    ///
    /// As usual, the index `i` must be an `int`. If its value is negative,
    /// the length of the list is added, then its value is clamped to the
    /// nearest value in the range `[0:len(L)]` to yield the effective index.
    ///
    /// `insert` fails if the list is frozen or has active iterators.
    ///
    /// ```
    /// # starlark::assert::is_true(r#"
    /// x = ["b", "c", "e"]
    /// x.insert(0, "a")
    /// x.insert(-1, "d")
    /// x == ["a", "b", "c", "d", "e"]
    /// # "#);
    /// ```
    #[starlark(method)]
    fn insert(
        this: Self,
        #[starlark(require = pos)] index: i32,
        #[starlark(require = pos)] el: Value<'v>,
        heap: Heap<'v>,
    ) -> anyhow::Result<NoneType> {
        let this = this.mutable()?;
        let index = starlark_syntax::convert_indices::convert_index(this.len() as i32, index);
        this.insert(index, el, heap)?;
        Ok(NoneType)
    }

    /// [list.pop](
    /// https://github.com/bazelbuild/starlark/blob/master/spec.md#list·pop
    /// ): removes and returns the last element of a list.
    ///
    /// `L.pop([index])` removes and returns the last element of the list L, or,
    /// if the optional index is provided, at that index.
    ///
    /// `pop` fails if the index is negative or not less than the length of
    /// the list, of if the list is frozen or has active iterators.
    ///
    /// ```
    /// # starlark::assert::is_true(r#"
    /// x = [1, 2, 3]
    /// # (
    /// x.pop() == 3
    /// # and
    /// x.pop() == 2
    /// # and
    /// x == [1]
    /// # )"#);
    /// ```
    #[starlark(method)]
    fn pop(
        this: Self,
        #[starlark(require = pos, default = Absent)] index: Option<i32>,
    ) -> anyhow::Result<Value<'v>> {
        let this = this.mutable()?;
        let index = match index {
            Some(index) => index,
            None if this.len() == 0 => {
                return Err(anyhow::anyhow!("Cannot .pop() on an empty list"));
            }
            None => (this.len() as i32) - 1,
        };
        if index < 0 || index >= this.len() as i32 {
            return Err(ValueError::IndexOutOfBound(index).into());
        }
        this.remove(index as usize)
    }

    /// [list.remove](
    /// https://github.com/bazelbuild/starlark/blob/master/spec.md#list·remove
    /// ): remove a value from a list
    ///
    /// `L.remove(x)` removes the first occurrence of the value `x` from the
    /// list L, and returns `None`.
    ///
    /// `remove` fails if the list does not contain `x`, is frozen, or has
    /// active iterators.
    ///
    /// ```
    /// # starlark::assert::is_true(r#"
    /// x = [1, 2, 3, 2]
    /// x.remove(2)
    /// # t = (
    /// x == [1, 3, 2]
    /// # )
    /// x.remove(2)
    /// # (t and (
    /// x == [1, 3]
    /// # ))"#);
    /// ```
    ///
    /// A subsequent call to `x.remove(2)` would yield an error because the
    /// element won't be found.
    ///
    /// ```
    /// # starlark::assert::fail(r#"
    /// x = [1, 2, 3, 2]
    /// x.remove(2)
    /// x.remove(2)
    /// x.remove(2) # error: not found
    /// # "#, "not found");
    /// ```
    #[starlark(method)]
    fn remove(
        this: Self,
        #[starlark(require = pos)] needle: Value<'v>,
    ) -> starlark::Result<NoneType> {
        let mut position = None;
        // SAFETY: assumed, not checked: the equality of values runs no Starlark code and changes no list.
        for (i, v) in unsafe { this.content_unchecked() }.iter().enumerate() {
            // Starlark equality can fail (e.g. on recursive values); report that rather
            // than treating the element as unequal.
            if v.equals(needle)? {
                position = Some(i);
                break;
            }
        }
        let Some(position) = position else {
            return Err(not_found(needle, this.to_value(), "list "));
        };
        this.mutable()?.remove(position)?;
        Ok(NoneType)
    }
}

#[starlark_value]
impl<'v> StarlarkValue<'v> for ListGen<ListData<'v>> {
    type Type = StarlarkList<'v>;

    fn is_special(_: Private) -> bool
    where
        Self: Sized,
    {
        true
    }
}

#[starlark_value]
impl<'v> StarlarkValue<'v> for ListGen<FrozenListData<'v>> {
    type Type = StarlarkList<'v>;

    fn is_special(_: Private) -> bool
    where
        Self: Sized,
    {
        true
    }
}

impl<'v, T: ListLike<'v>> Serialize for ListGen<T> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        // SAFETY: assumed, not checked: serializing values runs no Starlark code and changes no list.
        serializer.collect_seq(unsafe { self.0.content() }.iter())
    }
}

#[cfg(test)]
mod tests {
    use crate::assert;
    use crate::assert::Assert;

    #[test]
    fn test_extend() {
        assert::all_true(
            r#"
xs = [1]; xs.extend([2, 3]); xs == [1, 2, 3]
xs = [1]; xs.extend((2, 3)); xs == [1, 2, 3]
xs = [1]; xs.extend({2: "a", 3: "b"}); xs == [1, 2, 3]
xs = [1]; xs.extend(range(2, 4)); xs == [1, 2, 3]
xs = [1]; xs.extend([]); xs.extend(()); xs == [1]
xs = [1]; xs += [2, 3]; xs == [1, 2, 3]
xs = [1]; xs += (2, 3); xs == [1, 2, 3]
xs = [1, 2]; xs.extend(xs); xs += xs; xs == [1, 2, 1, 2, 1, 2, 1, 2]
ys = [2, 3]; xs = [1]; xs.extend(ys); ys.append(4); xs == [1, 2, 3]
"#,
        );
        // A list that grows past the room it has.
        assert::is_true("xs = []\nfor i in range(100): xs.extend([i, i])\nlen(xs) == 200");
        // A list is not extended while it is iterated, whatever it is extended with.
        assert::fail(
            "xs = [1]\nfor x in xs: xs.extend([2])",
            "mutates an iterable",
        );
        assert::fail(
            "xs = [1]\nfor x in xs: xs.extend((2,))",
            "mutates an iterable",
        );
        assert::fail(
            "xs = [1]\nfor x in xs: xs.extend(range(2))",
            "mutates an iterable",
        );
        assert::fail("xs = [1]\nfor x in xs: xs += [2]", "mutates an iterable");
        // The list it is extended with can be.
        assert::is_true("ys = [1, 2]\nxs = []\nfor y in ys: xs.extend(ys)\nxs == [1, 2, 1, 2]");
    }

    #[test]
    fn test_to_str() {
        assert::all_true(
            r#"
str([1, 2, 3]) == "[1, 2, 3]"
str([1, [2, 3]]) == "[1, [2, 3]]"
str([]) == "[]"
"#,
        );
    }

    #[test]
    fn test_repr_cycle() {
        assert::eq("l = []; l.append(l); repr(l)", "'[[...]]'");
        assert::eq("l = []; l.append(l); str(l)", "'[[...]]'");
    }

    #[test]
    fn test_mutate_list() {
        assert::is_true(
            r#"
v = [1, 2, 3]
v[1] = 1
v[2] = [2, 3]
v == [1, 1, [2, 3]]
"#,
        );
    }

    #[test]
    fn test_arithmetic_on_list() {
        assert::all_true(
            r#"
[1, 2, 3] + [2, 3] == [1, 2, 3, 2, 3]
[1, 2, 3] * 3 == [1, 2, 3, 1, 2, 3, 1, 2, 3]
"#,
        );
    }

    #[test]
    fn test_value_alias() {
        assert::is_true(
            r#"
v1 = [1, 2, 3]
v2 = v1
v2[2] = 4
v1 == [1, 2, 4] and v2 == [1, 2, 4]
"#,
        );
    }

    #[test]
    fn test_mutating_imports() {
        let mut a = Assert::new();
        a.module(
            "x",
            r#"
frozen_list = [1, 2]
frozen_list += [4]
def frozen_list_result():
    return frozen_list
def list_result():
    return [1, 2, 4]
"#,
        );
        a.fail("load('x','frozen_list')\nfrozen_list += [1]", "Immutable");
        a.fail(
            "load('x','frozen_list_result')\nx = frozen_list_result()\nx += [1]",
            "Immutable",
        );
        a.is_true("load('x','list_result')\nx = list_result()\nx += [8]\nx == [1, 2, 4, 8]");
    }

    #[test]
    fn test_compare() {
        // Lexicographic comparison.
        assert::is_true("[1, 2] < [10]");
    }

    /// `L.remove(x)` compares with the fallible Starlark equality, so an element whose
    /// comparison fails reports the error, like `index` and `in`.
    #[test]
    fn test_remove_equality_error() {
        let prog = "a = []\na.append(a)\nb = []\nb.append(b)\nl = [a, b]\n";
        assert::fail(&format!("{prog}l.remove(b)"), "Too many recursion levels");
        assert::fail(&format!("{prog}l.index(b)"), "Too many recursion levels");
        assert::fail(
            "a = []\na.append(a)\nb = []\nb.append(b)\n[a].remove(b)",
            "Too many recursion levels",
        );
    }

    #[test]
    fn test_error_codes() {
        assert::fail(
            "x = [1, 2, 3, 2]; x.remove(2); x.remove(2); x.remove(2)",
            "not found in list",
        );
    }

    #[test]
    fn test_the_error_of_pop_on_an_empty_list() {
        assert::fail("[].pop()", "Cannot .pop() on an empty list");
        assert::fail("[1].pop(1)", "Index `1` is out of bound");
    }

    #[test]
    fn test_index() {
        // Should fail, but should not panic.
        assert::fail("[True].index(True, 1, 0)", "not found");
    }

    /// The errors of `index` and `remove` print the list as `repr` does: a list that contains
    /// itself is cut short where it comes round.
    #[test]
    fn test_index_error_prints_a_list_that_contains_itself() {
        let prog = "a = []\na.append(a)\n";
        assert::fail(&format!("{prog}a.index(1)"), "not found in '[[...]]'");
        assert::fail(&format!("{prog}a.remove(1)"), "not found in list '[[...]]'");
    }

    #[test]
    fn recursive_list() {
        assert::is_true(
            r#"
cyclic = [1, 2, 3]
cyclic[1] = cyclic
len(cyclic) == 3 and len(cyclic[1]) == 3
    "#,
        )
    }
}
