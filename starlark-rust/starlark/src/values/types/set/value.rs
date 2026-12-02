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

use std::cell::Ref;
use std::cell::RefCell;
use std::fmt;
use std::fmt::Debug;
use std::fmt::Display;
use std::mem;
use std::ops::Deref;

use allocative::Allocative;
use display_container::fmt_container;
use dupe::Dupe;
use either::Either;
use serde::Serialize;
use starlark_map::Hashed;
use starlark_map::small_set::SmallSet;
use starlark_syntax::value_error;

use super::refs::SetMut;
use super::refs::SetRef;
use crate as starlark;
use crate::typing::Ty;
use crate::util::refcell::unleak_borrow;
use crate::values::AllocValue;
use crate::values::EmptyList;
use crate::values::Freeze;
use crate::values::FreezeResult;
use crate::values::Freezer;
use crate::values::Heap;
use crate::values::ProvidesStaticType;
use crate::values::StarlarkPagable;
use crate::values::StarlarkType;
use crate::values::StarlarkValue;
use crate::values::Trace;
use crate::values::Value;
use crate::values::ValueError;
use crate::values::ValueOf;
use crate::values::ValueTyped;
use crate::values::comparison::equals_small_set;
use crate::values::function::SpecialBuiltinFunction;
use crate::values::none::NoneType;
use crate::values::set::StarlarkSet;
use crate::values::starlark_value;
use crate::values::tuple::StarlarkTuple;
use crate::values::typing::StarlarkIter;

#[derive(
    Clone,
    Default,
    Trace,
    Debug,
    ProvidesStaticType,
    Allocative,
    StarlarkPagable
)]
#[repr(transparent)]
pub(crate) struct SetGen<T>(pub(crate) T);

/// Define the set type.
#[derive(
    Default,
    Trace,
    Debug,
    ProvidesStaticType,
    Allocative,
    Clone,
    StarlarkPagable
)]
pub(crate) struct SetData<'v> {
    /// The data stored by the list.
    pub(crate) content: SmallSet<Value<'v>>,
}

impl<'v> SetData<'v> {
    pub fn clear(&mut self) {
        self.content.clear();
    }

    /// Iterate through the values in the set.
    pub fn iter<'a>(&'a self) -> impl ExactSizeIterator<Item = Value<'v>> + 'a {
        self.content.iter().copied()
    }

    /// Iterate through the values in the set, but retaining the hash of the values.
    pub fn iter_hashed<'a>(&'a self) -> impl Iterator<Item = Hashed<Value<'v>>> + 'a
    where
        'v: 'a,
    {
        self.content.iter_hashed().map(|h| h.copied())
    }

    /// Check if the set contains an hashed element.
    pub(crate) fn contains_hashed(&self, key: Hashed<Value<'v>>) -> bool {
        self.content.contains_hashed(key.as_ref())
    }

    pub(crate) fn add_hashed(&mut self, value: Hashed<Value<'v>>) -> bool {
        self.content.insert_hashed(value)
    }

    pub fn remove_hashed(&mut self, value: Hashed<&Value<'v>>) -> bool {
        self.content.shift_remove_hashed(value)
    }
}

pub(crate) type MutableSet<'v> = SetGen<RefCell<SetData<'v>>>;

/// A frozen set is a `SetData` without the `RefCell`: the two variants differ only in whether
/// mutation is possible, and nothing ever hands out a `&mut` to the frozen one.
pub(crate) type FrozenSet = SetGen<SetData<'static>>;

impl<'v> AllocValue<'v> for SetData<'v> {
    type Type = StarlarkSet<'v>;

    fn alloc_value(self, heap: Heap<'v>) -> ValueOf<'v, Self::Type> {
        ValueOf::alloc(heap, SetGen(RefCell::new(self)))
    }
}

// TODO Add optimizations not to allocate empty set.
impl<'v> Freeze<'v> for MutableSet<'v> {
    type Frozen<'fv> = SetGen<SetData<'fv>>;
    fn freeze<'fv>(self, freezer: &Freezer<'v, 'fv>) -> FreezeResult<Self::Frozen<'fv>> {
        let values = self.0.into_inner().content;
        let mut content = SmallSet::with_capacity(values.len());
        for value in values.into_iter_hashed() {
            // Freezing does not change the hash.
            let value = Hashed::new_unchecked(value.hash(), freezer.freeze(value.into_key())?);
            content.insert_hashed_unique_unchecked(value);
        }
        Ok(SetGen(SetData { content }))
    }
}

trait SetLike<'v>: Debug + Allocative {
    type ContentRef<'a>: Deref<Target = SmallSet<Value<'v>>>
    where
        Self: 'a,
        'v: 'a;
    fn content<'a>(&'a self) -> Self::ContentRef<'a>;

    // These functions are unsafe for the same reason
    // `StarlarkValue` iterator functions are unsafe.
    unsafe fn iter_start(&self) -> crate::Result<()>;
    unsafe fn content_unchecked(&self) -> &SmallSet<Value<'v>>;
    unsafe fn iter_stop(&self);
    // fn set_at(&self, index: Hashed<Value<'v>>, value: Value<'v>) -> crate::Result<()>;
}

impl<'v> SetLike<'v> for RefCell<SetData<'v>> {
    type ContentRef<'a>
        = Ref<'a, SmallSet<Value<'v>>>
    where
        Self: 'a,
        'v: 'a;

    fn content<'a>(&'a self) -> Ref<'a, SmallSet<Value<'v>>> {
        Ref::map(self.borrow(), |x| &x.content)
    }

    #[inline]
    unsafe fn iter_start(&self) -> crate::Result<()> {
        // A method may hold this value mutably borrowed while it iterates one of its
        // arguments, e.g. `d.update([d])`; that is an error, not a panic.
        match self.try_borrow() {
            Ok(borrow) => {
                mem::forget(borrow);
                Ok(())
            }
            Err(_) => Err(crate::Error::new_other(ValueError::MutationDuringIteration)),
        }
    }

    #[inline]
    unsafe fn iter_stop(&self) {
        unsafe {
            unleak_borrow(self);
        }
    }

    #[inline]
    unsafe fn content_unchecked(&self) -> &SmallSet<Value<'v>> {
        unsafe { &self.try_borrow_unguarded().ok().unwrap_unchecked().content }
    }
}

/// The frozen half of the pair: `SetGen<SetData<'v>>`. Immutability is structural — there is no
/// `RefCell`, so no caller can obtain the `&mut` the mutators need.
impl<'v> SetLike<'v> for SetData<'v> {
    type ContentRef<'a>
        = &'a SmallSet<Value<'v>>
    where
        Self: 'a,
        'v: 'a;

    fn content(&self) -> &SmallSet<Value<'v>> {
        &self.content
    }

    unsafe fn iter_start(&self) -> crate::Result<()> {
        Ok(())
    }

    unsafe fn iter_stop(&self) {}

    unsafe fn content_unchecked(&self) -> &SmallSet<Value<'v>> {
        &self.content
    }
}

/// Which of its representations a `set` is.
#[derive(Debug, Clone, Copy, Dupe)]
pub(crate) enum SetRepr<'v> {
    Frozen(ValueTyped<'v, SetGen<SetData<'v>>>),
    Unfrozen(ValueTyped<'v, SetGen<RefCell<SetData<'v>>>>),
}

/// `$e` with `$x` bound to the representation's `SetLike`.
macro_rules! with_set {
    ($self:expr, |$x:ident| $e:expr) => {
        match $self {
            SetRepr::Frozen($x) => {
                let $x = &$x.as_ref().0;
                $e
            }
            SetRepr::Unfrozen($x) => {
                let $x = &$x.as_ref().0;
                $e
            }
        }
    };
}

impl<'v> SetRepr<'v> {
    /// `value` as a set, if it is one. The representation is told by whether the value is
    /// frozen, so one representation is tested, not both in turn.
    #[inline(always)] // A step of a conversion: see `unpack_then`.
    pub(crate) fn of_value(value: Value<'v>) -> Option<Self> {
        if value.is_frozen() {
            ValueTyped::new(value).map(SetRepr::Frozen)
        } else {
            ValueTyped::new(value).map(SetRepr::Unfrozen)
        }
    }

    #[inline]
    pub(crate) fn to_value(self) -> Value<'v> {
        match self {
            SetRepr::Frozen(x) => x.to_value(),
            SetRepr::Unfrozen(x) => x.to_value(),
        }
    }

    #[inline]
    pub(crate) fn is_frozen(self) -> bool {
        matches!(self, SetRepr::Frozen(_))
    }

    /// The set, borrowed for as long as the reference lives if it is mutable.
    #[inline]
    pub(crate) fn to_ref(self) -> SetRef<'v> {
        SetRef {
            aref: match self {
                SetRepr::Frozen(x) => Either::Right(&x.as_ref().0),
                SetRepr::Unfrozen(x) => Either::Left(x.as_ref().0.borrow()),
            },
        }
    }

    /// The set, to change it: an error if it is frozen or being iterated.
    ///
    /// The error is an `anyhow::Error` so that each method reports it under the kind it always
    /// has: a method that returns an `anyhow::Result` as a native error, one that returns the
    /// crate's as any other. buck2 names the kind in the category of an error.
    #[inline]
    pub(crate) fn to_mut(self) -> anyhow::Result<SetMut<'v>> {
        match self {
            SetRepr::Unfrozen(x) => match x.as_ref().0.try_borrow_mut() {
                Ok(aref) => Ok(SetMut { aref }),
                Err(_) => Err(cannot_mutate(ValueError::MutationDuringIteration)),
            },
            SetRepr::Frozen(_) => Err(cannot_mutate(ValueError::CannotMutateImmutableValue)),
        }
    }

    #[inline]
    fn content(self) -> Either<Ref<'v, SmallSet<Value<'v>>>, &'v SmallSet<Value<'v>>> {
        match self {
            SetRepr::Frozen(x) => Either::Right(x.as_ref().0.content()),
            SetRepr::Unfrozen(x) => Either::Left(x.as_ref().0.content()),
        }
    }
}

#[cold]
#[inline(never)]
fn cannot_mutate(error: ValueError) -> anyhow::Error {
    error.into()
}

enum SetFromValue<'v> {
    Set(SmallSet<Value<'v>>),
    Ref(SetRef<'v>),
}

impl<'v> SetFromValue<'v> {
    fn from_value(
        value: ValueOf<'v, StarlarkIter<Value<'v>>>,
        heap: Heap<'v>,
    ) -> crate::Result<Self> {
        match StarlarkSet::from_value(value.to_value()) {
            Some(v) => Ok(SetFromValue::Ref(v.borrowed())),
            _ => {
                let mut set = SmallSet::default();
                for elem in value.to_value().iterate(heap)? {
                    set.insert_hashed(elem.get_hashed()?);
                }
                Ok(SetFromValue::Set(set))
            }
        }
    }

    fn get(&self) -> &SmallSet<Value<'v>> {
        match self {
            SetFromValue::Set(set) => set,
            SetFromValue::Ref(set) => &set.aref.content,
        }
    }

    fn into_set(self) -> SmallSet<Value<'v>> {
        match self {
            SetFromValue::Set(set) => set,
            SetFromValue::Ref(set) => set.aref.content.clone(),
        }
    }

    fn contains_hashed(&self, value: Hashed<Value<'v>>) -> bool {
        self.get().contains_hashed(value.as_ref())
    }
}

/// Each of `others` as a set: itself if it is one, and its elements collected otherwise.
fn sets_of<'v>(
    others: ValueOf<'v, StarlarkTuple<'v, StarlarkIter<Value<'v>>>>,
    heap: Heap<'v>,
) -> crate::Result<Vec<SetFromValue<'v>>> {
    others
        .iter()
        .map(|other| SetFromValue::from_value(other?, heap))
        .collect()
}

/// Adds the elements of `other` to `content`.
fn extend_content<'v>(
    content: &mut SmallSet<Value<'v>>,
    other: Value<'v>,
    heap: Heap<'v>,
) -> crate::Result<()> {
    match StarlarkSet::from_value(other) {
        // The elements of a set are hashed already.
        Some(other) => {
            let other = other.borrowed();
            if content.is_empty() {
                *content = other.aref.content.clone();
            } else {
                for hashed in other.aref.content.iter_hashed() {
                    content.insert_hashed(hashed.copied());
                }
            }
        }
        None => {
            for elem in other.iterate(heap)? {
                content.insert_hashed(elem.get_hashed()?);
            }
        }
    }
    Ok(())
}

#[starlark_value(type = "set", type_expr = by_hand)]
impl<'v> StarlarkType<'v> for StarlarkSet<'v> {
    #[starlark(
        constructor,
        speculative_exec_safe,
        special_builtin_function = SpecialBuiltinFunction::Set,
    )]
    fn set(
        #[starlark(require = pos, default = EmptyList)] arg: ValueOf<'v, StarlarkIter<Value<'v>>>,
        heap: Heap<'v>,
    ) -> starlark::Result<SetData<'v>> {
        let set = match StarlarkSet::from_value(arg.to_value()) {
            Some(set) => (set.borrowed().aref).clone(),
            None => {
                let it = arg.to_value().iterate(heap)?;
                let mut data = SetData::default();
                for el in it {
                    let el = el.get_hashed()?;
                    data.content.insert_hashed(el);
                }
                data
            }
        };
        Ok(set)
    }

    /// Returns the length of the value, if this value is a sequence.
    fn length(this: Self) -> i32 {
        this.repr().content().len() as i32
    }

    fn is_in(this: Self, other: Value<'v>) -> crate::Result<bool> {
        Ok(this
            .repr()
            .content()
            .contains_hashed(other.get_hashed()?.as_ref()))
    }

    // The operand is a plain value read with `from_value`, not a typed `Self`: read as a
    // `set[typing.Any]` it is borrowed once more, to look at items that there is nothing to
    // check about. Inlined into each representation's entry, as the macro does by itself for
    // a typed method.
    #[inline(always)]
    fn equals(this: Self, other: Value<'v>) -> crate::Result<bool> {
        match StarlarkSet::from_value(other) {
            Some(other) => Ok(equals_small_set(
                &this.repr().content(),
                &other.repr().content(),
            )),
            None => Ok(false),
        }
    }

    unsafe fn iterate(this: Self, _heap: Heap<'v>) -> crate::Result<Value<'v>> {
        unsafe {
            with_set!(this.repr(), |s| s.iter_start())?;
            Ok(this.to_value())
        }
    }

    unsafe fn iter_size_hint(this: Self, index: usize) -> (usize, Option<usize>) {
        let len = this.repr().content().len();
        debug_assert!(index <= len);
        let rem = len - index;
        (rem, Some(rem))
    }

    unsafe fn iter_next(this: Self, index: usize, _heap: Heap<'v>) -> Option<Value<'v>> {
        unsafe {
            with_set!(this.repr(), |s| s
                .content_unchecked()
                .iter()
                .nth(index)
                .copied())
        }
    }

    unsafe fn iter_stop(this: Self) {
        unsafe { with_set!(this.repr(), |s| s.iter_stop()) }
    }

    fn to_bool(this: Self) -> bool {
        !this.repr().content().is_empty()
    }

    // Set union
    // Unlike in `union` it is not possible to `|` `set` and iterable. This is due python semantics.
    fn bit_or(this: Self, rhs: Self) -> SetData<'v> {
        let rhs = rhs.borrowed();
        let content = this.repr().content();
        if content.is_empty() {
            return (*rhs.aref).clone();
        }
        let mut items = content.clone();
        for h in rhs.aref.iter_hashed() {
            items.insert_hashed(h);
        }
        SetData { content: items }
    }

    // Set intersection
    fn bit_and(this: Self, rhs: Self) -> SetData<'v> {
        let rhs = rhs.borrowed();
        let mut items = SmallSet::new();
        let content = this.repr().content();
        if content.is_empty() {
            return SetData { content: items };
        }

        for h in rhs.aref.iter_hashed() {
            if content.contains_hashed(h.as_ref()) {
                items.insert_hashed_unique_unchecked(h);
            }
        }

        SetData { content: items }
    }

    // Set symmetric difference
    fn bit_xor(this: Self, rhs: Self) -> SetData<'v> {
        let rhs = rhs.borrowed();
        let items = this
            .repr()
            .content()
            .symmetric_difference(&rhs.aref.content);
        SetData { content: items }
    }

    // Set difference
    fn sub(this: Self, rhs: Self) -> SetData<'v> {
        let rhs = rhs.borrowed();
        let content = this.repr().content();

        let content = content.difference_with(&rhs.aref.content);
        SetData { content }
    }

    fn get_type_starlark_repr() -> Ty {
        Ty::any_set()
    }

    #[starlark(method)]
    fn clear(this: Self) -> anyhow::Result<NoneType> {
        let mut this = this.mutable()?;
        this.aref.clear();
        Ok(NoneType)
    }

    /// Return a new set with the elements of the set and of all the others. Without an
    /// argument, a copy of the set.
    ///
    /// ```
    /// # starlark::assert::all_true(r#"
    /// set([1, 2, 3]).union([3, 4, 5]) == set([1, 2, 3, 4, 5])
    /// set([1, 2]).union([2, 3], {3: "a", 4: "b"}) == set([1, 2, 3, 4])
    /// set([1, 2]).union() == set([1, 2])
    /// # "#);
    /// ```
    #[starlark(method)]
    fn union(
        this: Self,
        #[starlark(args)] others: ValueOf<'v, StarlarkTuple<'v, StarlarkIter<Value<'v>>>>,
        heap: Heap<'v>,
    ) -> starlark::Result<SetData<'v>> {
        let mut content = this.borrowed().aref.content.clone();
        for other in others.iter() {
            extend_content(&mut content, other?.to_value(), heap)?;
        }
        Ok(SetData { content })
    }

    /// Return a new set with the elements the set and all the others have in common.
    /// Without an argument, a copy of the set.
    ///
    /// ```
    /// # starlark::assert::all_true(r#"
    /// set([1, 2, 3]).intersection([3, 4, 5]) == set([3])
    /// set([1, 2, 3]).intersection([0, 1], [1, 2]) == set([1])
    /// set([1, 2]).intersection() == set([1, 2])
    /// # "#);
    /// ```
    #[starlark(method)]
    fn intersection(
        this: Self,
        #[starlark(args)] others: ValueOf<'v, StarlarkTuple<'v, StarlarkIter<Value<'v>>>>,
        heap: Heap<'v>,
    ) -> starlark::Result<SetData<'v>> {
        let this = this.borrowed();
        let others = sets_of(others, heap)?;
        let mut data = SetData::default();
        for hashed in this.aref.content.iter_hashed() {
            if others
                .iter()
                .all(|other| other.contains_hashed(hashed.copied()))
            {
                data.content.insert_hashed_unique_unchecked(hashed.copied());
            }
        }
        Ok(data)
    }

    /// Returns a new set with elements in either the set or the specified iterable but not both.
    ///
    /// ```
    /// # starlark::assert::is_true(r#"
    /// x = set([1, 2, 3])
    /// y = [3, 4, 5]
    /// x.symmetric_difference(y) == set([1, 2, 4, 5])
    /// # "#);
    /// ```
    #[starlark(method)]
    fn symmetric_difference(
        this: Self,
        #[starlark(require=pos)] other: ValueOf<'v, StarlarkIter<Value<'v>>>,
        heap: Heap<'v>,
    ) -> starlark::Result<SetData<'v>> {
        let this = this.borrowed();
        let other_set = SetFromValue::from_value(other, heap)?;

        let other_set = other_set.into_set();
        let data = this.aref.content.symmetric_difference(&other_set);
        Ok(SetData { content: data })
    }

    /// Add an item to the set.
    ///
    /// ```
    /// # starlark::assert::is_true(r#"
    /// x = set([1, 2, 3])
    /// x.add(4)
    /// x == set([1, 2, 3, 4])
    /// # "#);
    /// ```
    #[starlark(method)]
    fn add(this: Self, #[starlark(require = pos)] value: Value<'v>) -> starlark::Result<NoneType> {
        let mut this = this.mutable()?;
        let hashed = value.get_hashed()?;
        this.aref.add_hashed(hashed);
        Ok(NoneType)
    }

    /// Update the set by adding the elements of all the others. Without an argument, the
    /// set is unchanged.
    ///
    /// ```
    /// # starlark::assert::is_true(r#"
    /// x = set([1, 3, 2])
    /// x.update([4, 3], [5])
    /// list(x) == [1, 3, 2, 4, 5]
    /// # "#);
    /// ```
    #[starlark(method)]
    fn update(
        this: Self,
        #[starlark(args)] others: ValueOf<'v, StarlarkTuple<'v, StarlarkIter<Value<'v>>>>,
        heap: Heap<'v>,
    ) -> starlark::Result<NoneType> {
        let this_value = this.to_value();
        let mut this = this.mutable()?;
        for other in others.iter() {
            let other = other?.to_value();
            // The set itself adds nothing, and cannot be read while it is being changed.
            if other.ptr_eq(this_value) {
                continue;
            }
            extend_content(&mut this.aref.content, other, heap)?;
        }
        Ok(NoneType)
    }

    /// Remove the item from the set. It raises an error if there is no such item.
    ///
    /// `remove` fails if the key is unhashable or if the dictionary is
    /// frozen.
    /// Time complexity of this operation is *O(N)* where *N* is the number of entries in the set.
    ///
    /// ```
    /// # starlark::assert::is_true(r#"
    /// x = set([1, 2, 3])
    /// x.remove(2)
    /// x == set([1, 3])
    /// # "#)
    /// ```
    /// A subsequent call to `x.remove(2)` would yield an error because the
    /// element won't be found.
    ///
    /// ```
    /// # starlark::assert::fail(r#"
    /// x = set([1, 2, 3])
    /// x.remove(2)
    /// x.remove(2) # error: not found
    /// # "#, "not found");
    /// ```
    #[starlark(method)]
    fn remove(
        this: Self,
        #[starlark(require = pos)] value: Value<'v>,
    ) -> starlark::Result<NoneType> {
        let mut set = this.mutable()?;
        let hashed = value.get_hashed()?;
        if set.aref.remove_hashed(hashed.as_ref()) {
            Ok(NoneType)
        } else {
            mem::drop(set);
            Err(value_error!("`{value}` not found in `{this}`"))
        }
    }

    /// Remove the item from the set. It does nothing if there is no such item.
    ///
    /// `discard` fails if the key is unhashable or if the dictionary is
    /// frozen.
    /// Time complexity of this operation is *O(N)* where *N* is the number of entries in the set.
    ///
    /// ```
    /// # starlark::assert::is_true(r#"
    /// x = set([1, 2, 3])
    /// x.discard(2)
    /// x == set([1, 3])
    /// # "#)
    /// ```
    /// A subsequent call to `x.discard(2)` would do nothing.
    ///
    /// ```
    /// # starlark::assert::is_true(r#"
    /// x = set([1, 2, 3])
    /// x.discard(2)
    /// x.discard(2)
    /// x == set([1, 3])
    /// # "#);
    /// ```
    #[starlark(method)]
    fn discard(
        this: Self,
        #[starlark(require = pos)] value: Value<'v>,
    ) -> starlark::Result<NoneType> {
        let mut set = this.mutable()?;
        let hashed = value.get_hashed()?;
        set.aref.remove_hashed(hashed.as_ref());
        Ok(NoneType)
    }

    /// Removes and returns the **last** element of a set.
    ///
    /// `S.pop()` removes and returns the last element of the set S.
    ///
    /// `pop` fails if the set is empty, or if the set is frozen or has active iterators.
    /// Time complexity of this operation is *O(1)*.
    ///
    /// ```
    /// # starlark::assert::is_true(r#"
    /// x = set([1, 2, 3])
    /// # (
    /// x.pop() == 3
    /// # and
    /// x.pop() == 2
    /// # and
    /// x == set([1])
    /// # )"#);
    /// ```
    #[starlark(method)]
    fn pop(this: Self) -> starlark::Result<Value<'v>> {
        let mut set = this.mutable()?;
        match set.aref.content.pop() {
            Some(x) => Ok(x),
            None => Err(value_error!("pop from an empty set")),
        }
    }

    /// Return a new set with the elements of the set that are in none of the others.
    /// Without an argument, a copy of the set.
    ///
    /// ```
    /// # starlark::assert::all_true(r#"
    /// set([1, 2, 3]).difference([3, 4, 5]) == set([1, 2])
    /// set([1, 2, 3]).difference([0, 1], [3, 4]) == set([2])
    /// set([1, 2]).difference() == set([1, 2])
    /// # "#);
    /// ```
    #[starlark(method)]
    fn difference(
        this: Self,
        #[starlark(args)] others: ValueOf<'v, StarlarkTuple<'v, StarlarkIter<Value<'v>>>>,
        heap: Heap<'v>,
    ) -> starlark::Result<SetData<'v>> {
        let this = this.borrowed();
        let others = sets_of(others, heap)?;
        let mut data = SetData::default();
        for hashed in this.aref.content.iter_hashed() {
            if !others
                .iter()
                .any(|other| other.contains_hashed(hashed.copied()))
            {
                data.content.insert_hashed_unique_unchecked(hashed.copied());
            }
        }
        Ok(data)
    }

    /// Remove from the set the elements found in any of the others. Without an argument,
    /// the set is unchanged.
    ///
    /// ```
    /// # starlark::assert::is_true(r#"
    /// x = set([1, 2, 3, 4])
    /// x.difference_update([0, 1], [4, 5])
    /// x == set([2, 3])
    /// # "#);
    /// ```
    #[starlark(method)]
    fn difference_update(
        this: Self,
        #[starlark(args)] others: ValueOf<'v, StarlarkTuple<'v, StarlarkIter<Value<'v>>>>,
        heap: Heap<'v>,
    ) -> starlark::Result<NoneType> {
        let this_value = this.to_value();
        let mut this = this.mutable()?;
        for other in others.iter() {
            let other = other?;
            // The set itself cannot be read while it is being changed.
            if other.to_value().ptr_eq(this_value) {
                this.aref.clear();
                continue;
            }
            let other = SetFromValue::from_value(other, heap)?;
            this.aref.content = this.aref.content.difference_with(other.get());
        }
        Ok(NoneType)
    }

    /// Remove from the set the elements that are not in all of the others. Without an
    /// argument, the set is unchanged.
    ///
    /// ```
    /// # starlark::assert::is_true(r#"
    /// x = set([1, 2, 3, 4])
    /// x.intersection_update([0, 1, 2], [2, 3])
    /// x == set([2])
    /// # "#);
    /// ```
    #[starlark(method)]
    fn intersection_update(
        this: Self,
        #[starlark(args)] others: ValueOf<'v, StarlarkTuple<'v, StarlarkIter<Value<'v>>>>,
        heap: Heap<'v>,
    ) -> starlark::Result<NoneType> {
        let this_value = this.to_value();
        let mut this = this.mutable()?;
        for other in others.iter() {
            let other = other?;
            // The set itself removes nothing, and cannot be read while it is being changed.
            if other.to_value().ptr_eq(this_value) {
                continue;
            }
            let other = SetFromValue::from_value(other, heap)?;
            let mut content = SmallSet::default();
            for hashed in this.aref.content.iter_hashed() {
                if other.contains_hashed(hashed.copied()) {
                    content.insert_hashed_unique_unchecked(hashed.copied());
                }
            }
            this.aref.content = content;
        }
        Ok(NoneType)
    }

    /// Update the set to the elements that are in the set or in the other collection, but
    /// not in both.
    ///
    /// ```
    /// # starlark::assert::is_true(r#"
    /// x = set([1, 2])
    /// x.symmetric_difference_update([2, 3])
    /// x == set([1, 3])
    /// # "#);
    /// ```
    #[starlark(method)]
    fn symmetric_difference_update(
        this: Self,
        #[starlark(require = pos)] other: ValueOf<'v, StarlarkIter<Value<'v>>>,
        heap: Heap<'v>,
    ) -> starlark::Result<NoneType> {
        let this_value = this.to_value();
        let mut this = this.mutable()?;
        // The set itself cannot be read while it is being changed.
        if other.to_value().ptr_eq(this_value) {
            this.aref.clear();
            return Ok(NoneType);
        }
        let other = SetFromValue::from_value(other, heap)?;
        this.aref.content = this.aref.content.symmetric_difference(other.get());
        Ok(NoneType)
    }

    /// Test whether the set and the other collection have no element in common.
    ///
    /// ```
    /// # starlark::assert::all_true(r#"
    /// set([1, 2, 3]).isdisjoint([4, 5])
    /// not set([1, 2, 3]).isdisjoint([3, 4])
    /// # "#);
    /// ```
    #[starlark(method)]
    fn isdisjoint(
        this: Self,
        #[starlark(require = pos)] other: ValueOf<'v, StarlarkIter<Value<'v>>>,
        heap: Heap<'v>,
    ) -> starlark::Result<bool> {
        let this = this.borrowed();
        let other = SetFromValue::from_value(other, heap)?;
        Ok(!this
            .aref
            .content
            .iter_hashed()
            .any(|hashed| other.contains_hashed(hashed.copied())))
    }

    /// Test whether every element other iterable is in the set.
    ///
    /// ```
    /// # starlark::assert::is_true(r#"
    /// x = set([1, 2, 3])
    /// y = [1, 3]
    /// x.issuperset(y) == True
    /// # "#);
    /// ```
    #[starlark(method)]
    fn issuperset(
        this: Self,
        #[starlark(require=pos)] other: ValueOf<'v, StarlarkIter<Value<'v>>>,
        heap: Heap<'v>,
    ) -> starlark::Result<bool> {
        let this = this.borrowed();
        let other_var;
        let other = match StarlarkSet::from_value(other.to_value()).map(StarlarkSet::borrowed) {
            Some(other) => {
                if this.aref.content.len() < other.aref.content.len() {
                    return Ok(false);
                }
                other_var = other;
                Either::Left(other_var.aref.content.iter_hashed().map(|v| Ok(v.copied())))
            }
            _ => Either::Right(other.to_value().iterate(heap)?.map(|v| v.get_hashed())),
        };

        for elem in other {
            if !this.aref.contains_hashed(elem?) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Test whether every element in the set is in other iterable.
    ///
    /// ```
    /// # starlark::assert::is_true(r#"
    /// x = set([1, 2, 3])
    /// y = [3, 1, 2]
    /// x.issubset(y)
    /// # "#);
    /// ```
    #[starlark(method)]
    fn issubset(
        this: Self,
        #[starlark(require=pos)] other: ValueOf<'v, StarlarkIter<Value<'v>>>,
        heap: Heap<'v>,
    ) -> starlark::Result<bool> {
        let this = this.borrowed();
        if this.aref.content.is_empty() {
            other.to_value().iterate(heap)?;
            return Ok(true);
        }
        let rhs = SetFromValue::from_value(other, heap)?;
        if this.aref.content.len() > rhs.get().len() {
            return Ok(false);
        }
        for elem in this.aref.content.iter_hashed() {
            if !rhs.contains_hashed(elem.copied()) {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

#[starlark_value]
impl<'v> StarlarkValue<'v> for SetGen<RefCell<SetData<'v>>> {
    type Type = StarlarkSet<'v>;
}

#[starlark_value(alloc = by_hand)]
impl<'v> StarlarkValue<'v> for SetGen<SetData<'v>> {
    type Type = StarlarkSet<'v>;
}

impl<'v, T: SetLike<'v>> Serialize for SetGen<T> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.collect_seq(self.0.content().iter())
    }
}

impl<'v, T: SetLike<'v>> Display for SetGen<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt_container(f, "set([", "])", self.0.content().iter())
    }
}

#[cfg(test)]
mod tests {
    use crate::assert;
    use crate::assert::Assert;

    #[test]
    fn test_bit_or() {
        assert::eq("set([1, 2, 3]) | set([3, 4])", "set([1, 2, 3, 4])")
    }

    #[test]
    fn test_bit_or_lhs_empty() {
        assert::eq("set() | set([3, 4])", "set([3, 4])")
    }

    #[test]
    fn test_bit_or_rhs_empty() {
        assert::eq("set([1, 2, 3]) | set()", "set([1, 2, 3])")
    }

    #[test]
    fn test_bit_or_fail_iter() {
        assert::fail(
            "set([1, 2, 3]) | []",
            "Operation `|` not supported for types `set` and `list`",
        );
    }

    #[test]
    fn test_bit_or_ord() {
        assert::eq("list(set([5, 1, 3]) | set([4, 5, 2]))", "[5, 1, 3, 4, 2]")
    }

    #[test]
    fn test_bit_and() {
        assert::eq("set([1, 2, 3]) & set([3, 4])", "set([3])")
    }

    #[test]
    fn test_bit_and_lhs_empty() {
        assert::eq("set() & set([3, 4])", "set([])")
    }

    #[test]
    fn test_bit_and_rhs_empty() {
        assert::eq("set([1, 2, 3]) & set()", "set([])")
    }

    #[test]
    fn test_bit_and_ord() {
        assert::eq("list(set([1, 2, 3]) & set([4, 3, 1]))", "[3, 1]")
    }

    #[test]
    fn test_bit_and_fail_iter() {
        assert::fail(
            "set([1, 2, 3]) & []",
            "Operation `&` not supported for types `set` and `list`",
        );
    }

    #[test]
    fn test_bit_xor() {
        assert::eq("set([1, 2, 3]) ^ set([3, 4])", "set([4, 2, 1])")
    }

    #[test]
    fn test_bit_xor_ord() {
        assert::eq("list(set([1, 2, 3, 7]) ^ set([4, 3, 1]))", "[2, 7, 4]")
    }

    #[test]
    fn test_bit_xor_lhs_empty() {
        assert::eq("set() ^ set([3, 4])", "set([3, 4])")
    }

    #[test]
    fn test_bit_xor_rhs_empty() {
        assert::eq("set([1, 2, 3]) ^ set()", "set([3, 2, 1])")
    }

    #[test]
    fn test_bit_xor_fail_iter() {
        assert::fail(
            "set([1, 2, 3]) ^ []",
            "Operation `^` not supported for types `set` and `list`",
        );
    }

    #[test]
    fn test_sub() {
        assert::eq("set([1, 2, 3]) - set([2])", "set([1, 3])")
    }

    #[test]
    fn test_sub_empty_lhs() {
        assert::eq("set([]) - set([2])", "set([])")
    }

    #[test]
    fn test_sub_empty_rhs() {
        assert::eq("set([1, 2]) - set([])", "set([2, 1])")
    }

    #[test]
    fn test_sub_fail_iter() {
        assert::fail(
            "set([1, 2, 3]) - []",
            "Operation `-` not supported for types `set` and `list`",
        );
    }

    #[test]
    fn test_empty() {
        assert::is_true("s = set(); len(s) == 0")
    }

    #[test]
    fn test_single() {
        assert::is_true("s = set([0, 1]); len(s) == 2")
    }

    #[test]
    fn test_eq() {
        assert::is_true("set([1, 2, 3]) == set([3, 2, 1])")
    }

    #[test]
    fn test_clear() {
        assert::is_true("s = set([1, 2, 3]); s.clear(); s == set()")
    }

    #[test]
    fn test_type() {
        assert::eq("type(set([1, 2, 3]))", "'set'")
    }

    #[test]
    fn test_iter() {
        assert::is_true("list([elem for elem in set([1, 2, 3])]) ==  [1, 2, 3]")
    }

    #[test]
    fn test_bool_true() {
        assert::is_true("bool(set([1, 2, 3]))")
    }

    #[test]
    fn test_bool_false() {
        assert::is_false("bool(set())")
    }

    #[test]
    fn test_union() {
        assert::eq(
            "set([1, 2, 3]).union(set([3, 4, 5]))",
            "set([1, 2, 3, 4, 5])",
        )
    }

    #[test]
    fn test_union_empty() {
        assert::eq("set([1, 2, 3]).union(set([]))", "set([1, 2, 3])")
    }

    #[test]
    fn test_union_iter() {
        assert::eq("set([1, 2, 3]).union([3, 4])", "set([1, 2, 3, 4])")
    }

    #[test]
    fn test_union_ordering_mixed() {
        assert::eq("list(set([1, 3, 5]).union(set([4, 3])))", "[1, 3, 5, 4]");
    }

    #[test]
    fn test_intersection() {
        assert::eq("set([1, 2, 3]).intersection(set([3, 4, 5]))", "set([3])")
    }

    #[test]
    fn test_intersection_empty() {
        assert::eq("set([1, 2, 3]).intersection(set([]))", "set([])")
    }

    #[test]
    fn test_intersection_iter() {
        assert::eq("set([1, 2, 3]).intersection([3, 4])", "set([3])")
    }

    #[test]
    fn test_intersection_order() {
        assert::eq("list(set([1, 2, 3]).intersection([4, 3, 1]))", "[1, 3]")
    }

    #[test]
    fn test_symmetric_difference() {
        assert::eq(
            "set([1, 2, 3]).symmetric_difference(set([3, 4, 5]))",
            "set([1, 2, 4, 5])",
        )
    }

    #[test]
    fn test_symmetric_difference_empty() {
        assert::eq(
            "set([1, 2, 3]).symmetric_difference(set([]))",
            "set([1, 2, 3])",
        )
    }

    #[test]
    fn test_symmetric_difference_iter() {
        assert::eq(
            "set([1, 2, 3]).symmetric_difference([3, 4])",
            "set([1, 2, 4])",
        )
    }

    #[test]
    fn test_symmetric_difference_ord() {
        assert::eq(
            "list(set([1, 2, 3, 7]).symmetric_difference(set([4, 3, 1])))",
            "[2, 7, 4]",
        )
    }

    #[test]
    fn test_add() {
        assert::eq(r#"x = set([1, 2, 3]);x.add(0);x"#, "set([0, 1, 2, 3])")
    }

    #[test]
    fn test_add_empty() {
        assert::eq(r#"x = set([]);x.add(0);x"#, "set([0])")
    }

    #[test]
    fn test_add_existing() {
        assert::eq(r#"x = set([0]);x.add(0);x"#, "set([0])")
    }

    #[test]
    fn test_add_order() {
        assert::eq(r#"x = set([1, 2, 3]);x.add(2);list(x)"#, "[1, 2, 3]");
        assert::eq(r#"x = set([1, 2, 3]);x.add(0);list(x)"#, "[1, 2, 3, 0]")
    }

    #[test]
    fn test_remove() {
        assert::eq("x = set([0, 1]);x.remove(1);x", "set([0])")
    }

    #[test]
    fn test_remove_empty() {
        assert::fail("set([]).remove(0)", "`0` not found in `set([])`");
    }

    #[test]
    fn test_remove_not_existing() {
        assert::fail("set([1]).remove(0)", "`0` not found in `set([1])`");
    }

    #[test]
    fn test_discard() {
        assert::eq("x = set([0, 1]);x.discard(1);x", "set([0])")
    }

    #[test]
    fn test_discard_multiple_times() {
        assert::eq("x = set([0, 1]); x.discard(0); x.discard(0); x", "set([1])");
    }

    #[test]
    fn test_pop() {
        assert::is_true("x = set([1, 0]); (x.pop() == 0 and x.pop() == 1 and x == set())");
    }

    #[test]
    fn test_pop_empty() {
        assert::fail("x = set([]); x.pop()", "pop from an empty set");
    }

    #[test]
    fn test_difference() {
        assert::eq("set([1, 2, 3]).difference(set([2]))", "set([1, 3])")
    }

    #[test]
    fn test_difference_iter() {
        assert::eq("set([1, 2, 3]).difference([3, 2])", "set([1])")
    }

    #[test]
    fn test_difference_order() {
        assert::eq("list(set([3, 2, 1]).difference([2]))", "[3, 1]")
    }

    #[test]
    fn test_difference_empty_lhs() {
        assert::eq("set([]).difference(set([2]))", "set([])")
    }

    #[test]
    fn test_difference_empty_rhs() {
        assert::eq("set([1, 2]).difference(set([]))", "set([2, 1])")
    }

    #[test]
    fn test_is_superset() {
        assert::is_true("set([1, 2, 3, 4]).issuperset(set([1, 3, 2]))")
    }

    #[test]
    fn test_is_not_superset() {
        assert::is_false("set([1, 2]).issuperset(set([1, 3, 5]))")
    }

    #[test]
    fn test_is_not_superset_empty_lhs() {
        assert::is_false("set([]).issuperset(set([1]))");
    }

    #[test]
    fn test_is_superset_empty_rhs() {
        assert::is_true("set([1, 2]).issuperset(set([]))");
        assert::is_true("set([]).issuperset(set([]))")
    }

    #[test]
    fn test_is_superset_iter() {
        assert::is_true("set([1, 2, 3]).issuperset([3, 1])")
    }

    #[test]
    fn test_is_subset() {
        assert::is_true("set([1, 2]).issubset(set([1, 3, 2]))")
    }

    #[test]
    fn test_is_not_subset() {
        assert::is_false("set([1, 2]).issubset(set([1, 3, 5]))")
    }

    #[test]
    fn test_is_subset_empty_lhs() {
        assert::is_true("set([]).issubset(set([1, 3, 5]))");
        assert::is_true("set([]).issubset(set([]))")
    }

    #[test]
    fn test_is_not_subset_empty_rhs() {
        assert::is_false("set([1, 2]).issubset(set([]))")
    }

    #[test]
    fn test_is_subset_iter() {
        assert::is_true("set([1, 2]).issubset([1, 3, 2])")
    }

    #[test]
    fn test_update() {
        assert::eq(
            "x = set([1, 3, 2]); x.update([4, 3]); list(x)",
            "[1, 3, 2, 4]",
        )
    }

    #[test]
    fn test_update_empty() {
        assert::eq("x = set([1, 3, 2]); x.update([]); list(x)", "[1, 3, 2]");
        assert::eq("x = set(); x.update(set([4, 3])); list(x)", "[4, 3]");
        assert::eq("x = set(); x.update([]); x", "set()");
    }

    #[test]
    fn test_update_self() {
        assert::eq("x = set([1, 3, 2]); x.update(x); list(x)", "[1, 3, 2]")
    }

    #[test]
    fn test_union_intersection_difference_and_update_take_any_number_of_collections() {
        assert::all_true(
            r#"
list(set([1, 2]).union()) == [1, 2]
list(set([1, 2]).union([3, 2], (4,), {5: "a"}, set([6]))) == [1, 2, 3, 4, 5, 6]
list(set().union(set([2, 1]), [3])) == [2, 1, 3]
list(set([1, 2, 3]).intersection()) == [1, 2, 3]
list(set([1, 2, 3]).intersection([3, 2, 0], set([2, 3]), {3: 1})) == [3]
list(set([1, 2, 3]).intersection([1], [])) == []
list(set([1, 2, 3]).difference()) == [1, 2, 3]
list(set([1, 2, 3, 4]).difference([1], set([3]), {5: 1})) == [2, 4]
"#,
        );
        assert::eq(
            "x = set([1]); x.update(); x.update([2], set([3]), x, {4: 1}); list(x)",
            "[1, 2, 3, 4]",
        );
        // Without an argument, the result is a copy.
        assert::eq("x = set([1]); y = x.union(); y.add(2); list(x)", "[1]");
        // Every collection is read, also where the result is known without it.
        for call in [
            "union([1], [[2]])",
            "intersection([], [[2]])",
            "difference([1, 2, 3], [[2]])",
            "update([4], [[2]])",
        ] {
            assert::fail(&format!("set([1, 2, 3]).{call}"), "not hashable");
        }
        assert::fail(
            "set([1]).union([2], 3)",
            "item 1 is `int (repr: 3)`, not a `typing.Iterable`",
        );
    }

    /// `update` fails on a set that cannot be changed, also where it has nothing to add.
    #[test]
    fn test_update_without_arguments_fails_on_a_frozen_set_and_during_iteration() {
        let mut a = Assert::new();
        a.module("s.star", "S = set([1, 2, 3])");
        a.fail("load('s.star', 'S')\nS.update()", "Immutable");
        assert::fail(
            r#"
def f(x):
    for _ in x:
        x.update()
f(set([1]))
"#,
            "mutates an iterable",
        );
    }

    #[test]
    fn test_difference_update() {
        assert::eq(
            "x = set([1, 2, 3, 4]); x.difference_update([2]); list(x)",
            "[1, 3, 4]",
        );
        assert::eq(
            "x = set([1, 3, 4]); x.difference_update([0, 1], set([4, 5])); list(x)",
            "[3]",
        );
        assert::eq("x = set([1, 2]); x.difference_update(); list(x)", "[1, 2]");
        assert::eq("x = set([1, 2]); x.difference_update(x); list(x)", "[]");
        assert::eq("set([1]).difference_update([1])", "None");
    }

    #[test]
    fn test_intersection_update() {
        assert::eq(
            "x = set([1, 2, 3, 4]); x.intersection_update([0, 1, 2]); list(x)",
            "[1, 2]",
        );
        assert::eq(
            "x = set([1, 2, 3]); x.intersection_update([0, 1], set([1, 2])); list(x)",
            "[1]",
        );
        assert::eq(
            "x = set([1, 2]); x.intersection_update(); list(x)",
            "[1, 2]",
        );
        assert::eq(
            "x = set([1, 2]); x.intersection_update(x); list(x)",
            "[1, 2]",
        );
        assert::eq("set([1]).intersection_update([1])", "None");
    }

    #[test]
    fn test_symmetric_difference_update() {
        assert::eq(
            "x = set([1, 2]); x.symmetric_difference_update([2, 3]); list(x)",
            "[1, 3]",
        );
        assert::eq(
            "x = set([1, 2]); x.symmetric_difference_update(set([4, 2, 3])); list(x)",
            "[1, 4, 3]",
        );
        assert::eq(
            "x = set([1, 2]); x.symmetric_difference_update(x); list(x)",
            "[]",
        );
        assert::eq("set([1]).symmetric_difference_update([1])", "None");
        assert::fail(
            "set([1]).symmetric_difference_update()",
            "Wrong number of positional arguments",
        );
        assert::fail(
            "set([1]).symmetric_difference_update([1], [2])",
            "Wrong number of positional arguments",
        );
    }

    #[test]
    fn test_isdisjoint() {
        assert::all_true(
            r#"
set([1, 2, 3]).isdisjoint([4, 5])
set([1, 2, 3]).isdisjoint(set())
set().isdisjoint([1])
not set([1, 2, 3]).isdisjoint([5, 3])
not set([1, 2, 3]).isdisjoint(set([3]))
not set([1, 2, 3]).isdisjoint({2: "a"})
x = set([1]); not x.isdisjoint(x)
"#,
        );
        assert::fail(
            "set([1]).isdisjoint()",
            "Wrong number of positional arguments",
        );
    }

    /// The four fail on an element that is not hashable, also where the answer is known
    /// without it, and the three that change the set fail on a set that cannot be changed,
    /// also where they would change nothing.
    #[test]
    fn test_what_the_update_methods_and_isdisjoint_fail_on() {
        for call in [
            "difference_update([1, 2, 3], [[2]])",
            "intersection_update([], [[2]])",
            "symmetric_difference_update([1, [2]])",
            "isdisjoint([1, [2]])",
        ] {
            assert::fail(&format!("set([1, 2, 3]).{call}"), "not hashable");
        }
        for call in [
            "difference_update()",
            "intersection_update()",
            "symmetric_difference_update([])",
        ] {
            let mut a = Assert::new();
            a.module("s.star", "S = set([1, 2, 3])");
            a.fail(&format!("load('s.star', 'S')\nS.{call}"), "Immutable");
            assert::fail(
                &format!("def f(x):\n    for _ in x:\n        x.{call}\nf(set([1]))"),
                "mutates an iterable",
            );
        }
        // Reading does not change the set.
        assert::pass("def f(x):\n    for _ in x:\n        x.isdisjoint([])\nf(set([1]))");
    }

    #[test]
    fn test_update_frozen_set_cannot_be_updated_with_self() {
        let mut a = Assert::new();
        a.module("s.star", "S = set([1, 2, 3])");
        a.fail(
            r#"
load('s.star', 'S')

S.update(S)
"#,
            "Immutable",
        );
    }
}
