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

use std::convert::Infallible;
use std::fmt;
use std::fmt::Debug;
use std::fmt::Display;
use std::marker::PhantomData;
use std::ops::Deref;
use std::slice;

use dupe::Clone_;
use dupe::Copy_;
use dupe::Dupe_;
use either::Either;

use crate::any::IsStaticType;
use crate::any::ProvidesStaticType;
use crate::typing::Ty;
use crate::values::UnpackValue;
use crate::values::Value;
use crate::values::ValueOf;
use crate::values::ValueOfAndGet;
use crate::values::ValueTyped;
use crate::values::array::Array;
use crate::values::error::ValueError;
use crate::values::list::value::FrozenListData;
use crate::values::list::value::ListData;
use crate::values::list::value::ListGen;
use crate::values::list::value::ListRepr;
use crate::values::list::value::VALUE_EMPTY_FROZEN_LIST;
use crate::values::tuple::StarlarkTuple;
use crate::values::type_expr::Accepts;
use crate::values::type_expr::StarlarkTypeExpr;
use crate::values::type_expr::StarlarkTypeExprStable;
use crate::values::type_expr::accepts;
use crate::values::type_expr::wrong_item;
use crate::values::typing::StarlarkNever;

/// A Starlark list. `StarlarkList<'v>` is the type `list`, and `StarlarkList<'v, T>` is
/// `list[T]`, a list whose items are of the type `T`.
///
/// # What to write where
///
/// - A parameter of a native function, the operand of a typed operator, a variant of a
///   `#[derive(UnpackValue)]` union: `StarlarkList<'v, T>`. It is the value read as a list,
///   with its items read as `T`s.
/// - A field that keeps a list: `ValueOf<'v, StarlarkList<'v, T>>`, the checked handle, which
///   is traced and frozen. It has the reading methods of this type, and
///   [`list`](ValueOf::list) gives the `StarlarkList`.
/// - A value that may or may not be a list: [`StarlarkList::from_value`].
/// - The items: [`values`](Self::values) as plain values, [`iter`](Self::iter) as `T`s,
///   [`try_items`](Self::try_items) converted. On a hot path, [`content`](Self::content) is
///   the items as a slice.
///
/// # A list changes
///
/// A `StarlarkList` is cheap to copy and holds no reference to the items: each method looks at
/// the list as it is when the method is called, so a list that is changed while a
/// `StarlarkList` is held is read as changed.
///
/// An iterator over the items keeps the list from being changed while it is alive, as a
/// Starlark `for` loop does: a change is then the error Starlark code gets for changing a
/// list it is iterating. So code that iterates a list and runs Starlark code for each item
/// refuses that code a change to the list, and code that wants to allow it collects the items
/// first.
///
/// The slice that [`content`](Self::content) gives is the one thing that does not follow the
/// list and does not keep it from changing. It borrows the `StarlarkList`, so it cannot be
/// stored or returned; do not run Starlark code while holding it.
///
/// The items were `T`s when the value was read. A list that is not frozen may be given other
/// items afterwards by Starlark code, so what reads an item as a `T` checks it, except in a
/// frozen list.
#[derive(Clone_, Copy_, Dupe_)]
pub struct StarlarkList<'v, T = Value<'v>> {
    repr: ListRepr<'v>,
    _item: PhantomData<fn() -> T>,
}

// SAFETY: the static type is the same type with the heap lifetime erased.
unsafe impl<'v, T: ProvidesStaticType<'v>> ProvidesStaticType<'v> for StarlarkList<'v, T>
where
    T::StaticType: Sized,
{
    type StaticType = StarlarkList<'static, T::StaticType>;
}

impl<T: IsStaticType> IsStaticType for StarlarkList<'static, T>
where
    for<'lt> T::Reinfect<'lt>: Sized,
{
    type Reinfect<'lt> = StarlarkList<'lt, T::Reinfect<'lt>>;
}

/// Every list type takes the empty list, which is a `list[typing.Never]`.
impl<'v, T: StarlarkTypeExpr<'v>> Accepts<'v, StarlarkList<'v, StarlarkNever>, accepts::Empty>
    for StarlarkList<'v, T>
{
}

/// `list[T]` for every `T`. At `T = Value` this is the type expression of the type `list`,
/// which is why the list's `StarlarkType` block says `type_expr = by_hand`.
impl<'v, T: StarlarkTypeExpr<'v>> StarlarkTypeExpr<'v> for StarlarkList<'v, T> {
    type Get = Self;

    fn starlark_type_repr() -> Ty {
        Ty::list(T::starlark_type_repr())
    }

    #[inline(always)] // A step of a conversion: see `unpack_then`.
    fn get(value: Value<'v>) -> Option<Self> {
        let repr = ListRepr::of_value(value)?;
        Self::items_are_of_the_type(repr).then_some(StarlarkList::of_repr(repr))
    }

    fn has_key(value: Value<'v>) -> bool {
        ListRepr::of_value(value).is_some()
    }

    #[cold]
    fn mismatch(value: Value<'v>) -> (Ty, Option<String>) {
        // SAFETY: assumed, not checked: a matcher runs no Starlark code and changes no list.
        let why =
            ListRepr::of_value(value).and_then(|repr| wrong_item::<T>(unsafe { repr.content() }));
        (Self::starlark_type_repr(), why)
    }
}

/// Every value is a `typing.Any`, so no change to the list's items can invalidate the check.
impl<'v> StarlarkTypeExprStable<'v> for StarlarkList<'v> {}

impl<'v, T: StarlarkTypeExpr<'v>> UnpackValue<'v> for StarlarkList<'v, T> {
    type Type = Self;
    type Error = Infallible;

    #[inline]
    fn unpack(read: ValueOfAndGet<'v, Self>) -> Result<Self, Infallible> {
        Ok(read.get())
    }
}

impl<'v, T: StarlarkTypeExpr<'v>> From<StarlarkList<'v, T>>
    for ValueOfAndGet<'v, StarlarkList<'v, T>>
{
    #[inline]
    fn from(list: StarlarkList<'v, T>) -> Self {
        // The items were `T`s when this was read, which is all a handle says, and this is
        // what the value was read as.
        ValueOfAndGet::new_unchecked(list.to_value(), list)
    }
}

impl<'v> From<ValueTyped<'v, ListGen<FrozenListData<'v>>>> for StarlarkList<'v> {
    #[inline]
    fn from(list: ValueTyped<'v, ListGen<FrozenListData<'v>>>) -> Self {
        StarlarkList::of_repr(ListRepr::Frozen(list))
    }
}

impl<'v> From<ValueTyped<'v, ListGen<ListData<'v>>>> for StarlarkList<'v> {
    #[inline]
    fn from(list: ValueTyped<'v, ListGen<ListData<'v>>>) -> Self {
        StarlarkList::of_repr(ListRepr::Unfrozen(list))
    }
}

impl<'v> StarlarkList<'v> {
    /// `value` as a list, if it is one. For a `list[T]`, which looks at the items, it is
    /// [`StarlarkTypeExpr::get`], or [`ValueOf::new`] for the handle.
    #[inline(always)] // A step of a conversion: see `unpack_then`.
    pub fn from_value(value: Value<'v>) -> Option<Self> {
        ListRepr::of_value(value).map(StarlarkList::of_repr)
    }
}

impl<'v, T> StarlarkList<'v, T> {
    /// A list that is one of its representations. Its items are not looked at: the caller
    /// read them as `T`s, or `T` is `Value`.
    #[inline]
    pub(crate) fn of_repr(repr: ListRepr<'v>) -> Self {
        StarlarkList {
            repr,
            _item: PhantomData,
        }
    }

    #[inline]
    pub(crate) fn repr(self) -> ListRepr<'v> {
        self.repr
    }

    /// The value.
    #[inline]
    pub fn to_value(self) -> Value<'v> {
        self.repr.to_value()
    }

    /// This list as a list of anything, for what takes any list.
    #[inline]
    pub fn untyped(self) -> StarlarkList<'v> {
        StarlarkList::of_repr(self.repr)
    }

    /// The number of items.
    #[inline]
    pub fn len(self) -> usize {
        // SAFETY: only the length is read.
        unsafe { self.repr.content() }.len()
    }

    /// Whether the list has no items.
    #[inline]
    pub fn is_empty(self) -> bool {
        self.len() == 0
    }

    /// The items, as a slice. The list cannot be changed while the slice is alive: a change
    /// is the error it is in a Starlark `for` loop.
    #[inline]
    pub fn content(self) -> ListContent<'v> {
        match self.repr {
            ListRepr::Frozen(list) => ListContent {
                items: list.as_ref().0.content(),
                iterated: None,
            },
            ListRepr::Unfrozen(list) => {
                let array = list.as_ref().0.content.get();
                array.inc_iter_count();
                ListContent {
                    items: array.as_ref().content(),
                    iterated: Some(array),
                }
            }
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
    pub(crate) unsafe fn content_unchecked(self) -> &'v [Value<'v>] {
        // SAFETY: the caller's.
        unsafe { self.repr.content() }
    }

    /// The items, as plain values. The list cannot be changed while the iterator is alive.
    #[inline]
    pub fn values(self) -> ListValues<'v> {
        match self.repr {
            ListRepr::Frozen(list) => ListValues {
                items: list.as_ref().0.content().iter(),
                iterated: None,
            },
            ListRepr::Unfrozen(list) => {
                let array = list.as_ref().0.content.get();
                array.inc_iter_count();
                ListValues {
                    items: array.as_ref().content().iter(),
                    iterated: Some(array),
                }
            }
        }
    }

    /// The list's storage, to change it: an error if the list is frozen or being iterated.
    ///
    /// The error is an `anyhow::Error` so that each method reports it under the kind it always
    /// has: a method that returns an `anyhow::Result` as a native error, one that returns the
    /// crate's as any other. buck2 names the kind in the category of an error.
    #[inline]
    pub(crate) fn mutable(self) -> anyhow::Result<&'v ListData<'v>> {
        match self.repr {
            ListRepr::Unfrozen(list) => {
                let list = &list.as_ref().0;
                list.check_can_mutate()?;
                Ok(list)
            }
            ListRepr::Frozen(_) => Err(cannot_mutate_frozen()),
        }
    }
}

impl<'v, T: StarlarkTypeExpr<'v>> StarlarkList<'v, T> {
    /// Whether every item is a `T` now. Not `#[inline(always)]` as the test of the list in
    /// `get` is: this is a loop, and where it goes is the compiler's to decide.
    #[inline]
    fn items_are_of_the_type(repr: ListRepr<'v>) -> bool {
        // SAFETY: assumed, not checked: a matcher runs no Starlark code and changes no list.
        unsafe { repr.content() }.iter().all(|x| T::matches(*x))
    }

    /// The immutable empty list, which needs no heap.
    #[inline]
    pub fn empty() -> Self {
        Self::of_repr(ListRepr::Frozen(VALUE_EMPTY_FROZEN_LIST.at()))
    }

    /// The handle to this list, for a field or a return.
    #[inline]
    pub fn handle(self) -> ValueOf<'v, Self> {
        ValueOfAndGet::from(self).handle()
    }

    /// The items. Each is checked to be a `T` as it is read, since the list may have been
    /// changed since it was read as a `list[T]`; in a frozen list nothing is checked and
    /// every item is `Ok`. The list cannot be changed while the iterator is alive.
    pub fn iter(self) -> impl Iterator<Item = crate::Result<ValueOf<'v, T>>> + 'v {
        let frozen = matches!(self.repr, ListRepr::Frozen(_));
        self.values().map(move |x| {
            if frozen {
                Ok(ValueOf::new_unchecked(x))
            } else {
                ValueOf::new_err(x)
            }
        })
    }

    /// The items, each converted by `U`, a conversion from `T`. Each is checked, as for
    /// [`iter`](Self::iter). The list cannot be changed while the iterator is alive.
    pub fn try_items<U>(self) -> impl Iterator<Item = crate::Result<U>> + 'v
    where
        U: UnpackValue<'v, Type = T> + 'v,
    {
        self.values().map(U::unpack_value_err)
    }

    /// The items, converted into a `Vec`, as [`try_items`](Self::try_items) gives them.
    pub fn try_to_vec<U>(self) -> crate::Result<Vec<U>>
    where
        U: UnpackValue<'v, Type = T> + 'v,
    {
        self.try_items().collect()
    }
}

/// A type that `[]` belongs to: [`StarlarkList`] and
/// [`StarlarkListOrTuple`](crate::values::list_or_tuple::StarlarkListOrTuple).
pub trait EmptyListType: sealed::Sealed {}

impl<'v, T> EmptyListType for StarlarkList<'v, T> {}
impl<'v, T> EmptyListType for Either<StarlarkList<'v, T>, StarlarkTuple<'v, T>> {}

mod sealed {
    use either::Either;

    use crate::values::list::StarlarkList;
    use crate::values::tuple::StarlarkTuple;

    pub trait Sealed {}
    impl<'v, T> Sealed for StarlarkList<'v, T> {}
    impl<'v, T> Sealed for Either<StarlarkList<'v, T>, StarlarkTuple<'v, T>> {}
}

impl<'v, T: StarlarkTypeExpr<'v> + EmptyListType> ValueOf<'v, T> {
    /// The empty list.
    pub fn empty_list() -> Self {
        Self::new_unchecked(Value::new_empty_list())
    }
}

#[cold]
#[inline(never)]
fn cannot_mutate_frozen() -> anyhow::Error {
    ValueError::CannotMutateImmutableValue.into()
}

impl<'v, T> Debug for StarlarkList<'v, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("StarlarkList").field(&self.repr).finish()
    }
}

impl<'v, T> Display for StarlarkList<'v, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Display::fmt(&self.repr.to_value(), f)
    }
}

/// The items of a list, as a slice.
///
/// While it is alive the list counts as being iterated, so a change to the list is the error
/// it is in a Starlark `for` loop, and the slice stays the list's items. A tuple's items are
/// one too, for code that reads either: a tuple does not change.
pub struct ListContent<'v> {
    items: &'v [Value<'v>],
    /// The array of a mutable list, whose count of iterators this holds one of.
    iterated: Option<ValueTyped<'v, Array<'v>>>,
}

impl<'v> Drop for ListContent<'v> {
    #[inline]
    fn drop(&mut self) {
        if let Some(array) = self.iterated {
            array.dec_iter_count();
        }
    }
}

impl<'v> Deref for ListContent<'v> {
    type Target = [Value<'v>];

    #[inline]
    fn deref(&self) -> &[Value<'v>] {
        self.items
    }
}

impl<'a, 'v> IntoIterator for &'a ListContent<'v> {
    type Item = &'a Value<'v>;
    type IntoIter = slice::Iter<'a, Value<'v>>;

    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.items.iter()
    }
}

impl<'v> Debug for ListContent<'v> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Debug::fmt(self.items, f)
    }
}

impl<'v, T> From<StarlarkList<'v, T>> for ListContent<'v> {
    #[inline]
    fn from(list: StarlarkList<'v, T>) -> Self {
        list.content()
    }
}

impl<'v, T> From<StarlarkTuple<'v, T>> for ListContent<'v> {
    #[inline]
    fn from(tuple: StarlarkTuple<'v, T>) -> Self {
        ListContent {
            items: tuple.content(),
            iterated: None,
        }
    }
}

/// The items of a list as plain values: [`StarlarkList::values`].
///
/// While it is alive the list counts as being iterated, so a change to the list is the error
/// it is in a Starlark `for` loop, and the items the iterator holds stay the list's.
pub struct ListValues<'v> {
    items: slice::Iter<'v, Value<'v>>,
    /// The array of a mutable list, whose count of iterators this holds one of.
    iterated: Option<ValueTyped<'v, Array<'v>>>,
}

impl<'v> Drop for ListValues<'v> {
    #[inline]
    fn drop(&mut self) {
        if let Some(array) = self.iterated {
            array.dec_iter_count();
        }
    }
}

impl<'v> Iterator for ListValues<'v> {
    type Item = Value<'v>;

    #[inline]
    fn next(&mut self) -> Option<Value<'v>> {
        self.items.next().copied()
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.items.size_hint()
    }
}

impl<'v> ExactSizeIterator for ListValues<'v> {}

/// The handle to a list reads it as the list does: these are [`StarlarkList`]'s methods of
/// the same names, so that a field is read without a step in between.
impl<'v, T: StarlarkTypeExpr<'v>> ValueOf<'v, StarlarkList<'v, T>> {
    /// The list. Its items are not checked here: what reads them as `T`s checks each, as
    /// [`StarlarkList::iter`] says. ([`try_get`](ValueOf::try_get) is this with every item
    /// checked first.)
    #[inline]
    pub fn list(self) -> StarlarkList<'v, T> {
        StarlarkList::of_repr(
            ListRepr::of_value(self.to_value()).expect("a value's type does not change"),
        )
    }

    /// [`StarlarkList::len`].
    #[inline]
    pub fn len(self) -> usize {
        self.list().len()
    }

    /// [`StarlarkList::is_empty`].
    #[inline]
    pub fn is_empty(self) -> bool {
        self.list().is_empty()
    }

    /// [`StarlarkList::content`].
    #[inline]
    pub fn content(self) -> ListContent<'v> {
        self.list().content()
    }

    /// [`StarlarkList::values`].
    #[inline]
    pub fn values(self) -> ListValues<'v> {
        self.list().values()
    }

    /// [`StarlarkList::iter`].
    pub fn iter(self) -> impl Iterator<Item = crate::Result<ValueOf<'v, T>>> + 'v {
        self.list().iter()
    }

    /// [`StarlarkList::try_items`].
    pub fn try_items<U>(self) -> impl Iterator<Item = crate::Result<U>> + 'v
    where
        U: UnpackValue<'v, Type = T> + 'v,
    {
        self.list().try_items()
    }

    /// [`StarlarkList::try_to_vec`].
    pub fn try_to_vec<U>(self) -> crate::Result<Vec<U>>
    where
        U: UnpackValue<'v, Type = T> + 'v,
    {
        self.list().try_to_vec()
    }
}

impl<'v, T: StarlarkTypeExpr<'v>> crate::values::type_expr::Keyed<'v> for StarlarkList<'v, T> {
    type Key = StarlarkList<'v>;
}

#[cfg(test)]
mod tests {
    use crate::values::Heap;
    use crate::values::StarlarkTypeExpr;
    use crate::values::UnpackValue;
    use crate::values::Value;
    use crate::values::ValueOf;
    use crate::values::ValueOfAndGet;
    use crate::values::int::IntView;
    use crate::values::list::AllocList;
    use crate::values::list::ListContent;
    use crate::values::list::StarlarkList;
    use crate::values::string::StarlarkStr;
    use crate::values::tuple::AllocTuple;
    use crate::values::tuple::StarlarkTuple;

    #[test]
    fn test_a_list_cannot_be_changed_while_its_content_is_held() {
        Heap::temp(|heap| {
            let value = heap.alloc(AllocList([1, 2, 3])).to_value();
            let list = StarlarkList::from_value(value).unwrap();
            let content = list.content();
            let again = ListContent::from(list);
            assert!(list.mutable().is_err());
            assert_eq!(Some(2), content[1].unpack_i32());
            assert_eq!(3, (&content).into_iter().count());
            // The list can be changed once the last of them is gone.
            drop(content);
            assert!(list.mutable().is_err());
            drop(again);
            list.mutable()
                .unwrap()
                .push(heap.alloc(4i32).to_value(), heap)
                .unwrap();
            assert_eq!(4, list.content().len());
        });
    }

    #[test]
    fn test_the_content_of_a_tuple_and_of_the_empty_list() {
        Heap::temp(|heap| {
            let value = heap.alloc(AllocTuple([1, 2])).to_value();
            let tuple = StarlarkTuple::from_value(value).unwrap();
            assert_eq!(2, ListContent::from(tuple).len());
            // The empty list is shared and immutable: nothing is counted.
            assert!(StarlarkList::<Value>::empty().content().is_empty());
        });
    }

    #[test]
    fn test_reading() {
        Heap::temp(|heap| {
            let list = heap.alloc(AllocList([1, 2, 3])).to_value();
            let read = ValueOfAndGet::<StarlarkList<IntView>>::new(list).unwrap();
            let (handle, reading) = (read.handle(), read.get());
            assert!(reading.to_value().ptr_eq(list));
            assert!(reading.handle().to_value().ptr_eq(list));
            assert_eq!(3, reading.len());
            assert_eq!(3, reading.iter().count());
            assert_eq!(vec![1, 2, 3], reading.try_to_vec::<i32>().unwrap());
            // The handle reads the list as the list does.
            assert_eq!(3, handle.len());
            assert_eq!(vec![1, 2, 3], handle.try_to_vec::<i32>().unwrap());
            assert!(std::ptr::eq(&*handle.content(), &*handle.list().content()));
            // A parameter spelled as the type is the reading.
            let unpacked = StarlarkList::from_value(list).unwrap();
            assert!(std::ptr::eq(&*reading.content(), &*unpacked.content()));
            assert!(<StarlarkList<StarlarkStr>>::unpack_value_opt(list).is_none());
        });
    }

    /// `StarlarkList<'v>` is the type `list` and `list[typing.Any]`; they are one type.
    #[test]
    fn test_the_list_type_and_a_list_of_anything_are_one() {
        assert_eq!(
            <StarlarkList as StarlarkTypeExpr>::starlark_type_repr(),
            crate::typing::Ty::any_list(),
        );
        Heap::temp(|heap| {
            let list = heap.alloc(AllocList(["a"])).to_value();
            let typed = <StarlarkList<StarlarkStr>>::unpack_value_opt(list).unwrap();
            assert!(typed.untyped().to_value().ptr_eq(list));
            assert!(ValueOf::<StarlarkList>::new(list).is_some());
        });
    }

    /// A reading that is held does not keep the list from changing and reads it as changed:
    /// a list that grows moves its items to a new array, which a reference to the items would
    /// not see. An iterator does keep the list from changing, and the change is an error.
    #[test]
    fn test_storage_obtained_before_an_iteration_cannot_change_the_list() {
        Heap::temp(|heap| {
            let list = heap.alloc(AllocList([1, 2])).to_value();
            let reading = <StarlarkList<IntView>>::unpack_value_opt(list).unwrap();
            let item = heap.alloc(3i32).to_value();
            let storage = reading.mutable().unwrap();
            {
                let _values = reading.values();
                assert!(storage.push(item, heap).is_err());
                assert!(storage.insert(0, item, heap).is_err());
                assert!(storage.remove(0).is_err());
                assert!(storage.clear().is_err());
                assert!(storage.double(heap).is_err());
                assert!(storage.extend([item], heap).is_err());
                assert_eq!(2, reading.len());
            }
            storage.push(item, heap).unwrap();
            assert_eq!(3, reading.len());

            // An iteration that starts while the list is extended stops the extension there.
            let mut values = None;
            let items = (0..3i32).map(|i| {
                if i == 1 {
                    values = Some(reading.values());
                }
                heap.alloc(i).to_value()
            });
            assert!(storage.extend(items, heap).is_err());
            assert_eq!(4, reading.len());
        });
    }

    #[test]
    fn test_reading_and_changing() {
        Heap::temp(|heap| {
            let list = heap.alloc(AllocList([1])).to_value();
            let reading = <StarlarkList<IntView>>::unpack_value_opt(list).unwrap();
            let storage = reading.mutable().unwrap();
            for i in 0..100i32 {
                storage.push(heap.alloc(i).to_value(), heap).unwrap();
            }
            assert_eq!(101, reading.len());
            assert_eq!(
                Some(99),
                reading.content().last().and_then(|x| x.unpack_i32())
            );
            {
                let mut values = reading.values();
                assert_eq!(Some(1), values.next().and_then(Value::unpack_i32));
                let e = reading.mutable().err().unwrap();
                assert!(e.to_string().contains("mutates an iterable"), "{e}");
                assert_eq!(100, values.len());
            }
            // An item that is no longer a `T` is an error where it is read, not a wrong `T`.
            reading
                .mutable()
                .unwrap()
                .push(heap.alloc("s").to_value(), heap)
                .unwrap();
            assert!(reading.iter().last().unwrap().is_err());
            assert!(reading.try_to_vec::<i32>().is_err());
        });
    }
}
