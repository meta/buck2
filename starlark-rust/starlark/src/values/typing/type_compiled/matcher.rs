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

//! How a value is tested against a type at run time.

use std::num::NonZeroU32;
use std::sync::OnceLock;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::Ordering;

use allocative::Allocative;
use dupe::Dupe;
use pagable::Pagable;
use starlark_syntax::slice_vec_ext::SliceExt;

use crate::typing::Ty;
use crate::typing::TyBasic;
use crate::typing::TyStarlarkValue;
use crate::typing::nominal::TyNominal;
use crate::typing::tuple::TyTuple;
use crate::values::Value;
use crate::values::dict::StarlarkDict;
use crate::values::dict::value::dict_entries_all_match;
use crate::values::list::StarlarkList;
use crate::values::predicate::Predicate;
use crate::values::recursive_type::RecursiveType;
use crate::values::set::StarlarkSet;
use crate::values::tuple::value::Tuple;
use crate::values::types::int::int_or_big::StarlarkIntRef;
use crate::values::types::type_instance_id::TypeInstanceId;

/// The test of a type at run time. Every type's test is one of these forms; [`Matcher::of`]
/// makes it from the `Ty`.
///
/// Some forms are another form with an argument fixed (`ListOfStr` is `ListOf(Str)`): those
/// are the types written most, and their test is one function with nothing left to look up.
#[derive(Debug, Clone, Allocative, Pagable)]
pub(crate) enum Matcher {
    Any,
    Never,
    None,
    Bool,
    Int,
    Str,
    /// Every value of the Starlark type.
    Nominal(TyStarlarkValue),
    /// The values of the Starlark type whose `type_instance_id` is the id: one user-defined
    /// type.
    User(TyStarlarkValue, TypeInstanceId),
    Iterable,
    Callable,
    Type,
    Predicate(Predicate),
    Recursive(RecursiveType),
    /// A list whose items all match.
    ListOf(Box<Matcher>),
    /// `list[str]`.
    ListOfStr,
    /// A set whose items all match.
    SetOf(Box<Matcher>),
    DictOf(Box<DictOfMatcher>),
    /// `tuple[T, ...]`.
    TupleOf(Box<Matcher>),
    /// A tuple of as many items as there are matchers, each matching its own.
    TupleElems(Box<[Matcher]>),
    /// `None | T`.
    NoneOr(Box<Matcher>),
    /// `None | str`.
    NoneOrStr,
    /// `None | int`.
    NoneOrInt,
    /// `None` or every value of the Starlark type.
    NoneOrNominal(TyStarlarkValue),
    /// A union of two or more alternatives, none of them `typing.Any`.
    AnyOf(Box<[Matcher]>),
}

/// Names one `dict[K, V]` matcher among all the process makes, so that a dict can remember which
/// one has checked it. A clone keeps the id: it matches the same values.
#[derive(Clone, Copy, Dupe, Debug, PartialEq, Eq)]
pub(crate) struct DictMatcherId(NonZeroU32);

impl DictMatcherId {
    /// `None` once the process has made every id there is.
    pub(crate) fn try_new() -> Option<DictMatcherId> {
        static LAST: AtomicU32 = AtomicU32::new(0);
        DictMatcherId::after(&LAST)
    }

    /// The id after `last`, the last one made; `None` after the largest.
    fn after(last: &AtomicU32) -> Option<DictMatcherId> {
        let last = last
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |last| {
                last.checked_add(1)
            })
            .ok()?;
        NonZeroU32::new(last + 1).map(DictMatcherId)
    }
}

/// A dict whose keys and values all match.
#[derive(Debug, Clone, Allocative, Pagable)]
pub(crate) struct DictOfMatcher {
    key: Matcher,
    value: Matcher,
    /// What dicts remember this matcher by, made on first use; `None` if it is not one they can
    /// remember.
    #[pagable(discard = "OnceLock::new()")]
    #[allocative(skip)]
    id: OnceLock<Option<DictMatcherId>>,
}

/// Whether every one of `$values` matches `$item`. The forms whose test is a few instructions
/// have their own loop with the test in it, which calls nothing; any other form goes to
/// `$rest`.
macro_rules! all_match {
    ($item:expr, $values:expr, $rest:expr) => {
        match $item {
            Matcher::Str => $values.all(|v| v.unpack_str().is_some()),
            Matcher::Int => $values.all(|v| StarlarkIntRef::unpack(v).is_some()),
            Matcher::Nominal(ty) => $values.all(|v| v.starlark_type_id() == ty.starlark_type_id()),
            item => $rest(item),
        }
    };
}

impl DictOfMatcher {
    fn new(key: Matcher, value: Matcher) -> DictOfMatcher {
        DictOfMatcher {
            key,
            value,
            id: OnceLock::new(),
        }
    }

    fn id(&self) -> Option<DictMatcherId> {
        *self.id.get_or_init(|| {
            if self.key.is_stable() && self.value.is_stable() {
                DictMatcherId::try_new()
            } else {
                None
            }
        })
    }

    #[inline(never)]
    fn matches<'v>(&self, value: Value<'v>) -> bool {
        match (&self.key, &self.value) {
            (Matcher::Str, Matcher::Any) => {
                dict_entries_all_match(value, || self.id(), |k, _v| k.unpack_str().is_some())
            }
            (Matcher::Str, _) => self.matches_str_keys(value),
            _ => self.matches_any_keys(value),
        }
    }

    #[inline(never)]
    fn matches_str_keys<'v>(&self, value: Value<'v>) -> bool {
        let test = self.value.test();
        dict_entries_all_match(
            value,
            || self.id(),
            |k, v| k.unpack_str().is_some() && test(&self.value, v),
        )
    }

    #[inline(never)]
    fn matches_any_keys<'v>(&self, value: Value<'v>) -> bool {
        let key = self.key.test();
        let test = self.value.test();
        dict_entries_all_match(
            value,
            || self.id(),
            |k, v| key(&self.key, k) && test(&self.value, v),
        )
    }
}

impl Matcher {
    /// The test of `ty`.
    pub(crate) fn of(ty: &Ty) -> Matcher {
        match ty.iter_union() {
            [] => Matcher::Never,
            [ty] => Matcher::of_basic(ty),
            [none, ty] | [ty, none] if *none == TyBasic::none() => match Matcher::of_basic(ty) {
                Matcher::Any => Matcher::Any,
                Matcher::Str => Matcher::NoneOrStr,
                Matcher::Int => Matcher::NoneOrInt,
                Matcher::Nominal(ty) => Matcher::NoneOrNominal(ty),
                ty => Matcher::NoneOr(Box::new(ty)),
            },
            tys => {
                let matchers = tys.map(Matcher::of_basic);
                if matchers.iter().any(Matcher::is_wildcard) {
                    Matcher::Any
                } else {
                    Matcher::AnyOf(matchers.into_boxed_slice())
                }
            }
        }
    }

    fn of_basic(ty: &TyBasic) -> Matcher {
        match ty {
            TyBasic::Any => Matcher::Any,
            TyBasic::Nominal(x) => Matcher::of_nominal(x),
            TyBasic::List(item) => Matcher::list_of(item),
            TyBasic::Set(item) => Matcher::set_of(item),
            TyBasic::Dict(k, v) => Matcher::dict_of(k, v),
            TyBasic::Tuple(TyTuple::Of(item)) => Matcher::tuple_of(item),
            TyBasic::Tuple(TyTuple::Elems(elems)) => {
                Matcher::TupleElems(elems.map(Matcher::of).into_boxed_slice())
            }
            TyBasic::Iter(_) => Matcher::Iterable,
            TyBasic::Callable(_) | TyBasic::Function(_) => Matcher::Callable,
            TyBasic::Type => Matcher::Type,
            TyBasic::Predicate(x) => Matcher::Predicate(x.predicate()),
            TyBasic::Recursive(x) => Matcher::Recursive(x.recursive()),
            TyBasic::Structural(x) => Matcher::Nominal(x.starlark_value()),
        }
    }

    fn of_nominal(ty: &TyNominal) -> Matcher {
        match ty.as_user() {
            Some(user) if user.base().has_instance_ids() => Matcher::User(user.base(), user.id()),
            _ => Matcher::nominal(ty.base()),
        }
    }

    /// The test of every value of the Starlark type.
    fn nominal(ty: TyStarlarkValue) -> Matcher {
        if ty.is_int() {
            Matcher::Int
        } else if ty.is_str() {
            Matcher::Str
        } else if ty.is_bool() {
            Matcher::Bool
        } else if ty.is_none() {
            Matcher::None
        } else {
            Matcher::Nominal(ty)
        }
    }

    /// `list[item]`.
    fn list_of(item: &Ty) -> Matcher {
        match Matcher::container(
            item,
            TyStarlarkValue::new::<StarlarkList>(),
            Matcher::ListOf,
        ) {
            Matcher::ListOf(item) if matches!(*item, Matcher::Str) => Matcher::ListOfStr,
            list => list,
        }
    }

    /// `set[item]`.
    fn set_of(item: &Ty) -> Matcher {
        Matcher::container(item, TyStarlarkValue::new::<StarlarkSet>(), Matcher::SetOf)
    }

    /// `tuple[item, ...]`.
    fn tuple_of(item: &Ty) -> Matcher {
        Matcher::container(item, TyStarlarkValue::tuple(), Matcher::TupleOf)
    }

    /// `dict[k, v]`.
    fn dict_of(k: &Ty, v: &Ty) -> Matcher {
        match (Matcher::of(k), Matcher::of(v)) {
            (Matcher::Any, Matcher::Any) => {
                Matcher::Nominal(TyStarlarkValue::new::<StarlarkDict>())
            }
            (k, v) => Matcher::DictOf(Box::new(DictOfMatcher::new(k, v))),
        }
    }

    /// A container of `item`s, which is every value of the Starlark type `any` if every value
    /// is an item.
    fn container(item: &Ty, any: TyStarlarkValue, of: fn(Box<Matcher>) -> Matcher) -> Matcher {
        match Matcher::of(item) {
            Matcher::Any => Matcher::Nominal(any),
            item => of(Box::new(item)),
        }
    }

    /// Whether the value is of the type.
    #[inline]
    pub(crate) fn matches<'v>(&self, value: Value<'v>) -> bool {
        (self.test())(self, value)
    }

    /// The function that tests a value against a matcher of this matcher's form, to be called
    /// with this matcher.
    ///
    /// A check is a call of it: its cost is the call and the form's own test, and no check runs
    /// code that tells the forms apart. A loop over the items of a container finds the function
    /// before the loop.
    #[inline]
    fn test(&self) -> for<'v> fn(&Matcher, Value<'v>) -> bool {
        // The function of a form without data is `test_of_any_form` of that matcher. The
        // function of a form with data is `test_of_any_form` of the matcher it is called with,
        // after asking that the matcher is of the form. Either way the form is known in the
        // function, and the compiler leaves of `test_of_any_form` only that form's test.
        macro_rules! of {
            ($form:pat) => {
                |m, v| matches!(m, $form) && m.test_of_any_form(v)
            };
        }
        match self {
            Matcher::Any => |_, v| Matcher::Any.test_of_any_form(v),
            Matcher::Never => |_, v| Matcher::Never.test_of_any_form(v),
            Matcher::None => |_, v| Matcher::None.test_of_any_form(v),
            Matcher::Bool => |_, v| Matcher::Bool.test_of_any_form(v),
            Matcher::Int => |_, v| Matcher::Int.test_of_any_form(v),
            Matcher::Str => |_, v| Matcher::Str.test_of_any_form(v),
            Matcher::Iterable => |_, v| Matcher::Iterable.test_of_any_form(v),
            Matcher::Callable => |_, v| Matcher::Callable.test_of_any_form(v),
            Matcher::Type => |_, v| Matcher::Type.test_of_any_form(v),
            Matcher::ListOfStr => |_, v| Matcher::ListOfStr.test_of_any_form(v),
            Matcher::NoneOrStr => |_, v| Matcher::NoneOrStr.test_of_any_form(v),
            Matcher::NoneOrInt => |_, v| Matcher::NoneOrInt.test_of_any_form(v),
            Matcher::NoneOrNominal(_) => of!(Matcher::NoneOrNominal(_)),
            Matcher::Nominal(_) => of!(Matcher::Nominal(_)),
            Matcher::User(..) => of!(Matcher::User(..)),
            Matcher::Predicate(_) => of!(Matcher::Predicate(_)),
            Matcher::Recursive(_) => of!(Matcher::Recursive(_)),
            Matcher::ListOf(_) => of!(Matcher::ListOf(_)),
            Matcher::SetOf(_) => of!(Matcher::SetOf(_)),
            Matcher::DictOf(_) => of!(Matcher::DictOf(_)),
            Matcher::TupleOf(_) => of!(Matcher::TupleOf(_)),
            Matcher::TupleElems(_) => of!(Matcher::TupleElems(_)),
            Matcher::NoneOr(_) => of!(Matcher::NoneOr(_)),
            Matcher::AnyOf(_) => of!(Matcher::AnyOf(_)),
        }
    }

    /// What each form tests. `test` makes of it one function per form, and a check calls one
    /// of those; this is never called to find out the form.
    #[inline(always)]
    fn test_of_any_form<'v>(&self, value: Value<'v>) -> bool {
        match self {
            Matcher::Any => true,
            Matcher::Never => false,
            Matcher::None => value.is_none(),
            Matcher::Bool => value.unpack_bool().is_some(),
            Matcher::Int => StarlarkIntRef::unpack(value).is_some(),
            Matcher::Str => value.unpack_str().is_some(),
            Matcher::Nominal(ty) => value.starlark_type_id() == ty.starlark_type_id(),
            Matcher::User(base, id) => {
                value.starlark_type_id() == base.starlark_type_id()
                    && value.get_ref().type_instance_id() == Some(*id)
            }
            Matcher::Iterable => TyStarlarkValue::is_iterable(&value.vtable().starlark_value.ty),
            Matcher::Callable => value.vtable().starlark_value.ty.HAS_invoke,
            Matcher::Type => {
                TyStarlarkValue::is_type_from_vtable(&value.vtable().starlark_value.ty)
            }
            Matcher::Predicate(predicate) => predicate.matches(value),
            Matcher::Recursive(recursive) => recursive.matches(value),
            Matcher::ListOfStr => Matcher::list_of_str_matches(value),
            Matcher::ListOf(item) => Matcher::list_matches(item, value),
            Matcher::SetOf(item) => Matcher::set_matches(item, value),
            Matcher::DictOf(dict) => dict.matches(value),
            Matcher::TupleOf(item) => Matcher::tuple_of_matches(item, value),
            Matcher::TupleElems(elems) => Matcher::tuple_elems_match(elems, value),
            Matcher::NoneOr(ty) => value.is_none() || ty.matches(value),
            Matcher::NoneOrStr => value.is_none() || value.unpack_str().is_some(),
            Matcher::NoneOrInt => value.is_none() || StarlarkIntRef::unpack(value).is_some(),
            Matcher::NoneOrNominal(ty) => {
                value.is_none() || value.starlark_type_id() == ty.starlark_type_id()
            }
            Matcher::AnyOf(alternatives) => Matcher::any_matches(alternatives, value),
        }
    }

    #[inline(never)]
    fn list_of_str_matches<'v>(value: Value<'v>) -> bool {
        match StarlarkList::from_value(value) {
            // SAFETY: no Starlark code runs and no list changes while the items are read.
            Some(list) => unsafe { list.content_unchecked() }
                .iter()
                .all(|v| v.unpack_str().is_some()),
            None => false,
        }
    }

    #[inline(never)]
    fn list_matches<'v>(item: &Matcher, value: Value<'v>) -> bool {
        match StarlarkList::from_value(value) {
            // SAFETY: assumed, not checked: a matcher runs no Starlark code and changes no list.
            Some(list) => Matcher::slice_matches(item, unsafe { list.content_unchecked() }),
            None => false,
        }
    }

    #[inline(never)]
    fn tuple_of_matches<'v>(item: &Matcher, value: Value<'v>) -> bool {
        match Tuple::from_value(value) {
            Some(tuple) => Matcher::slice_matches(item, tuple.content()),
            None => false,
        }
    }

    #[inline(always)]
    fn slice_matches<'v>(item: &Matcher, values: &[Value<'v>]) -> bool {
        all_match!(item, values.iter().copied(), |item| {
            Matcher::slice_matches_rest(item, values)
        })
    }

    #[inline(never)]
    fn slice_matches_rest<'v>(item: &Matcher, values: &[Value<'v>]) -> bool {
        let test = item.test();
        values.iter().all(|v| test(item, *v))
    }

    #[inline(never)]
    fn set_matches<'v>(item: &Matcher, value: Value<'v>) -> bool {
        match StarlarkSet::from_value(value) {
            Some(set) => {
                let set = set.borrowed();
                all_match!(item, set.aref.iter(), |item: &Matcher| {
                    let test = item.test();
                    set.aref.iter().all(|v| test(item, v))
                })
            }
            None => false,
        }
    }

    #[inline]
    fn tuple_elems_match<'v>(elems: &[Matcher], value: Value<'v>) -> bool {
        match (elems, Tuple::from_value(value).map(|tuple| tuple.content())) {
            // Most tuple types are pairs, and without the loop a pair is two calls.
            ([a, b], Some([x, y])) => a.matches(*x) && b.matches(*y),
            (elems, Some(values)) if values.len() == elems.len() => values
                .iter()
                .zip(elems.iter())
                .all(|(v, elem)| elem.matches(*v)),
            _ => false,
        }
    }

    #[inline]
    fn any_matches<'v>(alternatives: &[Matcher], value: Value<'v>) -> bool {
        match alternatives {
            // Most unions are of two, and without the loop less is kept across the calls.
            [a, b] => a.matches(value) || b.matches(value),
            alternatives => Matcher::any_matches_rest(alternatives, value),
        }
    }

    #[inline(never)]
    fn any_matches_rest<'v>(alternatives: &[Matcher], value: Value<'v>) -> bool {
        alternatives.iter().any(|m| m.matches(value))
    }

    /// Whether this matcher matches every value.
    pub(crate) fn is_wildcard(&self) -> bool {
        matches!(self, Matcher::Any)
    }

    /// Whether the answer for a value can never change while the value lives: the matcher looks
    /// at nothing a mutation can alter. `list[int]` is not stable, appending to the list can
    /// change its answer.
    ///
    /// A matcher that says true and whose answer does change makes `dict[K, V]` accept dicts
    /// it must reject.
    pub(crate) fn is_stable(&self) -> bool {
        match self {
            Matcher::Any
            | Matcher::Never
            | Matcher::None
            | Matcher::Bool
            | Matcher::Int
            | Matcher::Str
            | Matcher::Nominal(_)
            | Matcher::User(..)
            | Matcher::Iterable
            | Matcher::Callable
            | Matcher::Type
            | Matcher::NoneOrStr
            | Matcher::NoneOrInt
            | Matcher::NoneOrNominal(_)
            | Matcher::Predicate(_) => true,
            // A recursive type is as stable as its expression, which this does not look into.
            Matcher::Recursive(_)
            | Matcher::ListOf(_)
            | Matcher::ListOfStr
            | Matcher::SetOf(_)
            | Matcher::DictOf(_) => false,
            Matcher::TupleOf(item) | Matcher::NoneOr(item) => item.is_stable(),
            Matcher::TupleElems(items) | Matcher::AnyOf(items) => {
                items.iter().all(Matcher::is_stable)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicU32;

    use num_bigint::BigInt;

    use crate::typing::Ty;
    use crate::typing::TyBasic;
    use crate::values::Heap;
    use crate::values::Value;
    use crate::values::dict::AllocDict;
    use crate::values::list::AllocList;
    use crate::values::structs::AllocStruct;
    use crate::values::tuple::AllocTuple;
    use crate::values::types::set::value::SetData;
    use crate::values::typing::type_compiled::matcher::DictMatcherId;
    use crate::values::typing::type_compiled::matcher::Matcher;

    fn types() -> Vec<Ty> {
        let int_or_str = Ty::union2(Ty::int(), Ty::string());
        vec![
            Ty::any(),
            Ty::never(),
            Ty::none(),
            Ty::bool(),
            Ty::int(),
            Ty::string(),
            Ty::float(),
            Ty::any_list(),
            Ty::list(Ty::int()),
            Ty::list(Ty::string()),
            Ty::list(int_or_str.clone()),
            Ty::list(Ty::list(Ty::string())),
            Ty::set(Ty::any()),
            Ty::set(Ty::string()),
            Ty::set(Ty::list(Ty::int())),
            Ty::dict(Ty::any(), Ty::any()),
            Ty::dict(Ty::string(), Ty::int()),
            Ty::dict(Ty::string(), Ty::any()),
            Ty::dict(Ty::int(), Ty::string()),
            Ty::dict(Ty::string(), Ty::list(Ty::string())),
            Ty::any_tuple(),
            Ty::tuple_of(Ty::int()),
            Ty::tuple_of(Ty::string()),
            Ty::tuple_of(Ty::list(Ty::int())),
            Ty::tuple(vec![]),
            Ty::tuple(vec![Ty::string()]),
            Ty::tuple2(Ty::int(), Ty::int()),
            Ty::tuple2(Ty::int(), Ty::string()),
            Ty::tuple(vec![Ty::int(), Ty::string(), Ty::none()]),
            Ty::union2(Ty::none(), Ty::string()),
            Ty::union2(Ty::none(), Ty::int()),
            Ty::union2(Ty::none(), Ty::float()),
            Ty::union2(Ty::none(), Ty::bool()),
            Ty::union2(Ty::none(), Ty::list(Ty::string())),
            Ty::union2(Ty::none(), Ty::any_list()),
            int_or_str.clone(),
            Ty::union2(int_or_str, Ty::bool()),
            Ty::iter(Ty::any()),
            Ty::any_callable(),
            Ty::basic(TyBasic::Type),
            Ty::any_struct(),
        ]
    }

    fn values<'v>(heap: Heap<'v>) -> Vec<Value<'v>> {
        vec![
            Value::new_none(),
            Value::new_bool(true),
            heap.alloc(1i32).to_value(),
            heap.alloc(BigInt::from(1u64 << 40)).to_value(),
            heap.alloc(1.5).to_value(),
            heap.alloc("s").to_value(),
            heap.alloc(AllocList(Vec::<i32>::new())).to_value(),
            heap.alloc(AllocList(vec![1i32, 2i32])).to_value(),
            heap.alloc(AllocList(vec!["a", "b"])).to_value(),
            heap.alloc(AllocList(vec![heap.alloc(AllocList(vec!["a"])).to_value()]))
                .to_value(),
            heap.alloc(AllocDict(Vec::<(i32, i32)>::new())).to_value(),
            heap.alloc(AllocDict([(1i32, "a")])).to_value(),
            heap.alloc(AllocDict([("a", 1i32)])).to_value(),
            heap.alloc(AllocDict([(
                "a",
                heap.alloc(AllocList(vec!["b"])).to_value(),
            )]))
            .to_value(),
            heap.alloc(AllocTuple(Vec::<i32>::new())).to_value(),
            heap.alloc(("a",)).to_value(),
            heap.alloc((1i32, 2i32)).to_value(),
            heap.alloc((1i32, "a")).to_value(),
            heap.alloc((1i32, "a", Value::new_none())).to_value(),
            heap.alloc(SetData::default()).to_value(),
            heap.alloc(AllocStruct([("a", 1i32)])).to_value(),
        ]
    }

    /// The forms that are another form with an argument fixed are made where they apply, and
    /// containers of anything are their nominal type.
    #[test]
    fn test_forms() {
        #[track_caller]
        fn form(ty: Ty) -> Matcher {
            Matcher::of(&ty)
        }

        assert!(matches!(form(Ty::any()), Matcher::Any));
        assert!(matches!(form(Ty::never()), Matcher::Never));
        assert!(matches!(form(Ty::none()), Matcher::None));
        assert!(matches!(form(Ty::bool()), Matcher::Bool));
        assert!(matches!(form(Ty::int()), Matcher::Int));
        assert!(matches!(form(Ty::string()), Matcher::Str));
        assert!(matches!(form(Ty::float()), Matcher::Nominal(_)));
        assert!(matches!(form(Ty::any_struct()), Matcher::Nominal(_)));
        assert!(matches!(form(Ty::any_list()), Matcher::Nominal(_)));
        assert!(matches!(form(Ty::set(Ty::any())), Matcher::Nominal(_)));
        assert!(matches!(
            form(Ty::dict(Ty::any(), Ty::any())),
            Matcher::Nominal(_)
        ));
        assert!(matches!(form(Ty::any_tuple()), Matcher::Nominal(_)));
        assert!(matches!(form(Ty::list(Ty::string())), Matcher::ListOfStr));
        assert!(matches!(form(Ty::list(Ty::int())), Matcher::ListOf(_)));
        assert!(matches!(form(Ty::set(Ty::int())), Matcher::SetOf(_)));
        assert!(matches!(
            form(Ty::dict(Ty::string(), Ty::any())),
            Matcher::DictOf(_)
        ));
        assert!(matches!(form(Ty::tuple_of(Ty::int())), Matcher::TupleOf(_)));
        assert!(matches!(form(Ty::tuple(vec![])), Matcher::TupleElems(_)));
        assert!(matches!(form(Ty::iter(Ty::int())), Matcher::Iterable));
        assert!(matches!(form(Ty::any_callable()), Matcher::Callable));
        assert!(matches!(form(Ty::basic(TyBasic::Type)), Matcher::Type));
        assert!(matches!(
            form(Ty::union2(Ty::string(), Ty::none())),
            Matcher::NoneOrStr
        ));
        assert!(matches!(
            form(Ty::union2(Ty::none(), Ty::int())),
            Matcher::NoneOrInt
        ));
        assert!(matches!(
            form(Ty::union2(Ty::none(), Ty::float())),
            Matcher::NoneOrNominal(_)
        ));
        assert!(matches!(
            form(Ty::union2(Ty::none(), Ty::list(Ty::int()))),
            Matcher::NoneOr(_)
        ));
        assert!(matches!(
            form(Ty::union2(Ty::int(), Ty::string())),
            Matcher::AnyOf(_)
        ));
    }

    /// A matcher is written out and read back as one that says the same.
    #[cfg(feature = "pagable")]
    #[test]
    fn test_pagable_round_trip() {
        use pagable::PagableDeserialize;
        use pagable::PagableSerialize;
        use pagable::testing::TestingDeserializer;
        use pagable::testing::TestingSerializer;

        Heap::temp(|heap| {
            let values = values(heap);
            for ty in types() {
                let matcher = Matcher::of(&ty);
                let mut ser = TestingSerializer::new();
                matcher.pagable_serialize(&mut ser).unwrap();
                let bytes = ser.finish();
                let mut de = TestingDeserializer::new(&bytes);
                let restored = Matcher::pagable_deserialize(&mut de).unwrap();
                for &value in &values {
                    assert_eq!(
                        matcher.matches(value),
                        restored.matches(value),
                        "`{ty}` on `{value}`"
                    );
                }
            }
        });
    }

    #[test]
    fn test_dict_matcher_ids_run_out_rather_than_repeat() {
        let last = AtomicU32::new(u32::MAX - 2);
        let next = || DictMatcherId::after(&last).map(|id| id.0.get());
        assert_eq!(Some(u32::MAX - 1), next());
        assert_eq!(Some(u32::MAX), next());
        assert_eq!(None, next());
        assert_eq!(None, next());
    }
}
