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

//! The Rust types that stand for Starlark type expressions.

use std::convert::Infallible;

use either::Either;

use crate::typing::Ty;
use crate::values::AllocValue;
use crate::values::Heap;
use crate::values::Value;

/// A Rust type that stands for a Starlark type expression.
///
/// The implementers are the statically nameable part of Starlark's type language, realized in
/// Rust's: a nominal type is its [`StarlarkType`](crate::values::StarlarkType) impl (a
/// single-representation type is its own, a type with several representations is its view,
/// `bool` is the Rust `bool`), for which
/// [`#[starlark_value]`](crate::values::starlark_value) writes this impl,
/// `list[T]` is [`StarlarkList<'v, T>`](crate::values::list::StarlarkList) and the other
/// containers likewise, `A | B` is `Either<A, B>`, `None | T` is `Either<NoneType, T>`,
/// `typing.Any` is [`Value`], and so on. Each
/// Starlark type has one implementer, so that two Rust spellings never have to be reconciled;
/// unions are the exception, since a union can be spelled in several orders. The handles to a
/// value (`ValueTyped<T>`, `&T`, `&str` and the like) are what a type is read through,
/// not a type.
///
/// Membership and inspection are one operation: [`get`](Self::get) says whether a value is of
/// the type by producing the handle it is read through, so nothing that is not a type can
/// implement this. An `int` that may not fit an `i32`, or a plugin kind that must be bound,
/// is a conversion from a type, which is [`UnpackValue`](crate::values::UnpackValue)'s job.
///
/// A Rust type that is only a conversion, such as `i32` or `Vec<T>`, is not one; it names the
/// type expression it converts from or to as its [`UnpackValue::Type`](crate::values::UnpackValue::Type)
/// or [`AllocValue::Type`].
pub trait StarlarkTypeExpr<'v>: Sized {
    /// The type as a user would write it in a type annotation, which the typechecker and the
    /// documentation go by, and which [`get`](Self::get) agrees with.
    fn starlark_type_repr() -> Ty;

    /// What a value of this type is read through: `ValueTyped<'v, Foo>` for a nominal type with
    /// one representation, the view for one with several, the type itself for a container
    /// ([`StarlarkList`](crate::values::list::StarlarkList) and the other three),
    /// `Either<A::Get, B::Get>` for a union.
    ///
    /// For a [`StarlarkType`](crate::values::StarlarkType) it is copied freely and converts into
    /// the [`ValueOfAndGet`](crate::values::ValueOfAndGet) of the value it was read from: the
    /// handle to that value, with this. It is what the type's methods take as their receiver.
    type Get;

    /// `value` as this type's [`Get`](Self::Get), if it is of this type: exactly what a Starlark
    /// type annotation of [`starlark_type_repr`](Self::starlark_type_repr) accepts at runtime,
    /// and nothing stricter.
    fn get(value: Value<'v>) -> Option<Self::Get>;

    /// Whether `value` is of this type: `get(value).is_some()`. An impl does not override
    /// this; [`get`](Self::get) alone decides what is of the type.
    #[inline]
    fn matches(value: Value<'v>) -> bool {
        Self::get(value).is_some()
    }

    /// Whether `value` is of the nominal type that this type's values are of, its
    /// [key](Keyed): for `list[str]`, whether `value` is a list. For a type without a key,
    /// whether `value` is of it. An error uses it to find the arm of a union that a value
    /// was for.
    fn has_key(value: Value<'v>) -> bool {
        Self::matches(value)
    }

    /// For the error about a `value` that is not of this type: the type to say was expected,
    /// and what about the value is not of it, where that can be said. A union says the arm
    /// that has the value's key and not all of itself, and a list or a tuple at an item type
    /// says which item is wrong.
    #[cold]
    fn mismatch(value: Value<'v>) -> (Ty, Option<String>) {
        let _ = value;
        (Self::starlark_type_repr(), None)
    }
}

/// What a container says, for [`StarlarkTypeExpr::mismatch`], of the entry `value` that is not
/// of its entry type `T`. `what` names the entry in the container.
#[cold]
pub(crate) fn wrong_entry<'v, T: StarlarkTypeExpr<'v>>(what: &str, value: Value<'v>) -> String {
    let (ty, why) = T::mismatch(value);
    format!(
        "{what} is `{}`, not a `{ty}`{}",
        value.to_string_for_type_error(),
        match why {
            Some(why) => format!(": {why}"),
            None => String::new(),
        },
    )
}

/// What a list or a tuple at the item type `T` says of the first of `items` that is not a `T`,
/// for [`StarlarkTypeExpr::mismatch`].
#[cold]
pub(crate) fn wrong_item<'v, T: StarlarkTypeExpr<'v>>(items: &[Value<'v>]) -> Option<String> {
    let (i, item) = items.iter().enumerate().find(|(_, x)| !T::matches(**x))?;
    Some(wrong_entry::<T>(&format!("item {i}"), *item))
}

/// A [`StarlarkTypeExpr`] whose verdict for a value cannot change over the value's lifetime.
///
/// The check depends only on what is fixed once a value exists: its type, the contents of an
/// immutable value, or a property of its type such as implementing a trait. It does not look
/// into a mutable container, whose contents Starlark may change later: `list[int]` is a finer
/// type than the representation `list`, and a check for it is not stable, while a check for
/// `list` is. A [`ValueOf`](crate::values::ValueOf) of such a type is read without
/// re-checking.
///
/// A nominal type's check is stable, so this is a supertrait of
/// [`StarlarkType`](crate::values::StarlarkType), and
/// [`#[starlark_value]`](crate::values::starlark_value) writes the impl.
pub trait StarlarkTypeExprStable<'v>: StarlarkTypeExpr<'v> {}

/// A [`StarlarkTypeExpr`] whose values all hash:
/// [`write_hash`](crate::values::StarlarkType::write_hash) of a value of the type cannot fail.
///
/// A type has this by writing its `write_hash` without a result in its
/// [`#[starlark_value]`](crate::values::starlark_value) block, which implements it; there is
/// nothing to implement by hand for a type. A union has it when both sides do, and a tuple
/// type when its items do.
///
/// It is what lets a handle hash its value without a `Result`:
/// [`ValueOf::write_hash`](crate::values::ValueOf::write_hash).
pub trait StarlarkTypeExprHashable<'v>: StarlarkTypeExpr<'v> {}

impl<'v> StarlarkTypeExpr<'v> for Value<'v> {
    type Get = Value<'v>;

    fn starlark_type_repr() -> Ty {
        Ty::any()
    }

    #[inline]
    fn get(value: Value<'v>) -> Option<Self::Get> {
        Some(value)
    }
}

impl<'v> StarlarkTypeExprStable<'v> for Value<'v> {}

impl<'v, TLeft: StarlarkTypeExpr<'v>, TRight: StarlarkTypeExpr<'v>> StarlarkTypeExpr<'v>
    for Either<TLeft, TRight>
{
    type Get = Either<TLeft::Get, TRight::Get>;

    fn starlark_type_repr() -> Ty {
        Ty::union2(TLeft::starlark_type_repr(), TRight::starlark_type_repr())
    }

    fn get(value: Value<'v>) -> Option<Self::Get> {
        match TLeft::get(value) {
            Some(left) => Some(Either::Left(left)),
            None => TRight::get(value).map(Either::Right),
        }
    }

    fn has_key(value: Value<'v>) -> bool {
        TLeft::has_key(value) || TRight::has_key(value)
    }

    #[cold]
    fn mismatch(value: Value<'v>) -> (Ty, Option<String>) {
        if TLeft::has_key(value) {
            TLeft::mismatch(value)
        } else if TRight::has_key(value) {
            TRight::mismatch(value)
        } else {
            (Self::starlark_type_repr(), None)
        }
    }
}

impl<'v, TLeft: StarlarkTypeExprStable<'v>, TRight: StarlarkTypeExprStable<'v>>
    StarlarkTypeExprStable<'v> for Either<TLeft, TRight>
{
}

impl<'v, TLeft: StarlarkTypeExprHashable<'v>, TRight: StarlarkTypeExprHashable<'v>>
    StarlarkTypeExprHashable<'v> for Either<TLeft, TRight>
{
}

/// A type expression that takes every value of the type expression `T`: a `T` can be used
/// where a `Self` is wanted, without looking at the value.
///
/// It holds for a type and itself, and for a union and whatever one of its alternatives takes:
/// `Either<A, B>` takes what `A` or `B` takes, and a
/// [recursive type](crate::values::recursive_type) what its expression takes.
///
/// The one rule about values is for the empty list and dict, which are `list[typing.Never]`
/// and `dict[typing.Never, typing.Never]`: every list type and every iterable takes the first,
/// and every dict type the second. Otherwise a container takes only its own type: a
/// `list[A | B]` does not take a `list[A]`, which would be wrong for a list that can change.
///
/// `Path` says which of these it is, so that the impls do not overlap, and is always inferred:
/// write `_`. Where a `T` fits in two ways, as `None` does in
/// `Either<NoneType, Either<NoneType, A>>`, there is nothing to infer it from and the relation does not hold. So `typing.Any` inside a
/// union takes only itself, not everything.
#[diagnostic::on_unimplemented(
    message = "a value of type `{T}` is not of type `{Self}`",
    label = "this is a `{T}`, and a `{Self}` is wanted"
)]
pub trait Accepts<'v, T, Path>: StarlarkTypeExpr<'v> {}

/// The paths of [`Accepts`].
pub mod accepts {
    use std::marker::PhantomData;

    /// The type itself.
    pub struct Itself;
    /// What `A` takes, of an `Either<A, B>`.
    pub struct InLeft<P>(PhantomData<P>);
    /// What `B` takes, of an `Either<A, B>`.
    pub struct InRight<P>(PhantomData<P>);
    /// What the expression of a recursive type takes.
    pub struct Unfolded<P>(PhantomData<P>);
    /// The empty list or dict.
    pub struct Empty;
}

impl<'v, T: StarlarkTypeExpr<'v>> Accepts<'v, T, accepts::Itself> for T {}

impl<'v, D, P, TLeft: Accepts<'v, D, P>, TRight: StarlarkTypeExpr<'v>>
    Accepts<'v, D, accepts::InLeft<P>> for Either<TLeft, TRight>
{
}

impl<'v, D, P, TLeft: StarlarkTypeExpr<'v>, TRight: Accepts<'v, D, P>>
    Accepts<'v, D, accepts::InRight<P>> for Either<TLeft, TRight>
{
}

/// A type expression whose values are all of one nominal type, its key. A nominal type is its
/// own key, which [`#[starlark_value]`](crate::values::starlark_value) says for it, and a
/// container at an item type has the container's: `list[str]` has the key `list`.
///
/// A union gives a value to an arm by the value's nominal type; what the arm then asks of
/// the value, such as what a list's items are, is the arm's own check. So no two arms of a
/// union have one key: [`DistinctArms`]. A `list[A] | list[B]` is written as one arm,
/// `list[A | B]`, and what uses it asks the items which it is.
///
/// A type expression without a key is an [`OpenArm`].
pub trait Keyed<'v>: StarlarkTypeExpr<'v> {
    /// The nominal type every value of this type expression is of.
    type Key;
}

/// A type expression that values of any nominal type may be of: a predicate type,
/// `typing.Any`, an iterable, a callable. It has no [key](Keyed).
///
/// A union has at most one open arm, and it is the last: [`OpenArmLast`]. It is the `else` of
/// the union. A value that is of the union and of none of the arms with a key is of the open
/// arm, with nothing asked of the value. Two open arms would have to be told apart by asking
/// the value whether it is of the first, and a value can be of both.
pub trait OpenArm<'v>: StarlarkTypeExpr<'v> {}

/// The paths of [`HasArm`] and [`DistinctArms`]. They are inferred: write `_`.
pub mod arms {
    use std::marker::PhantomData;

    /// The type expression itself, which has a key.
    pub struct Here;
    /// The type expression itself, which is open.
    pub struct HereOpen;
    /// An arm of the left side of an `Either`.
    pub struct Left<P>(PhantomData<P>);
    /// An arm of the right side of an `Either`.
    pub struct Right<P>(PhantomData<P>);
    /// An arm of the expression of a recursive type.
    pub struct Unfolded<P>(PhantomData<P>);
    /// Both sides of a union.
    pub struct Both<A, B>(PhantomData<(A, B)>);
}

/// This type expression has an arm whose key is `K`, or an open arm that is `K`: itself, or
/// for a union one of its alternatives. `P` says which arm; where two arms have the key
/// there is nothing to infer it from, which is how [`DistinctArms`] fails.
pub trait HasArm<'v, K, P> {}

impl<'v, T: Keyed<'v>> HasArm<'v, T::Key, arms::Here> for T {}

impl<'v, T: OpenArm<'v>> HasArm<'v, T, arms::HereOpen> for T {}

impl<'v, K, P, A: HasArm<'v, K, P>, B> HasArm<'v, K, arms::Left<P>> for Either<A, B> {}

impl<'v, K, P, A, B: HasArm<'v, K, P>> HasArm<'v, K, arms::Right<P>> for Either<A, B> {}

/// Every arm of this type expression is the only arm of the union `U` with its key, and no
/// open arm of it is in `U` twice. A union keeps the rule of [`Keyed`] when
/// `U: DistinctArms<'v, U, _>`. That is asked of the type of every parameter and receiver of a
/// native function, of the expression of a
/// [recursive type](crate::starlark_recursive_type), and of the union a
/// `#[derive(UnpackValue)]` enum converts from:
///
/// ```
/// # use starlark::values::{UnpackValue, ValueOf};
/// # use starlark::values::int::IntView;
/// # use starlark::values::list::StarlarkList;
/// # use starlark::values::string::StarlarkStr;
/// # use either::Either;
/// #[derive(UnpackValue)]
/// enum StrOrList<'v> {
///     Str(&'v str),
///     List(ValueOf<'v, StarlarkList<'v, Either<StarlarkStr, IntView<'v>>>>),
/// }
/// ```
///
/// Two arms that are both a list do not compile:
///
/// ```compile_fail
/// # use starlark::values::{UnpackValue, ValueOf};
/// # use starlark::values::int::IntView;
/// # use starlark::values::list::StarlarkList;
/// # use starlark::values::string::StarlarkStr;
/// #[derive(UnpackValue)]
/// enum StrsOrInts<'v> {
///     Strs(ValueOf<'v, StarlarkList<'v, StarlarkStr>>),
///     Ints(ValueOf<'v, StarlarkList<'v, IntView<'v>>>),
/// }
/// ```
///
/// A union written in place as the type of a parameter is asked as well. This compiles:
///
/// ```
/// # use either::Either;
/// # use starlark::environment::GlobalsBuilder;
/// # use starlark::starlark_module;
/// # use starlark::values::int::IntView;
/// # use starlark::values::list::StarlarkList;
/// # use starlark::values::string::StarlarkStr;
/// #[starlark_module]
/// fn globals(builder: &mut GlobalsBuilder) {
///     fn count<'v>(
///         x: Either<&'v str, StarlarkList<'v, Either<StarlarkStr, IntView<'v>>>>,
///     ) -> starlark::Result<i32> {
///         Ok(x.either(|_| 1, |list| list.len() as i32))
///     }
/// }
/// ```
///
/// and this does not:
///
/// ```compile_fail
/// # use either::Either;
/// # use starlark::environment::GlobalsBuilder;
/// # use starlark::starlark_module;
/// # use starlark::values::int::IntView;
/// # use starlark::values::list::StarlarkList;
/// # use starlark::values::string::StarlarkStr;
/// #[starlark_module]
/// fn globals(builder: &mut GlobalsBuilder) {
///     fn count<'v>(
///         x: Either<StarlarkList<'v, StarlarkStr>, StarlarkList<'v, IntView<'v>>>,
///     ) -> starlark::Result<i32> {
///         Ok(x.either(|list| list.len() as i32, |list| list.len() as i32))
///     }
/// }
/// ```
///
/// The rule is asked of a union whose alternatives are known. Nothing writes a union over a
/// type parameter of its own, so there is no rule for one.
#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot be an arm of a union: it says neither what its key is (`Keyed`) nor that it is open (`OpenArm`)",
    label = "an arm of a union"
)]
pub trait DistinctArms<'v, U, P> {}

impl<'v, U, P, T: Keyed<'v>> DistinctArms<'v, U, (arms::Here, P)> for T where
    U: HasArm<'v, T::Key, P>
{
}

impl<'v, U, P, T: OpenArm<'v>> DistinctArms<'v, U, (arms::HereOpen, P)> for T where
    U: HasArm<'v, T, P>
{
}

impl<'v, U, PA, PB, A: DistinctArms<'v, U, PA>, B: DistinctArms<'v, U, PB>>
    DistinctArms<'v, U, arms::Both<PA, PB>> for Either<A, B>
{
}

/// Compiles if the union `U` keeps the rule of [`DistinctArms`]. For generated code.
#[doc(hidden)]
pub const fn union_arms_have_distinct_keys<'v, U: DistinctArms<'v, U, P>, P>() {}

/// Every arm of this type expression has a key: none is [open](OpenArm). It is what the arms
/// before the last of a union have to be, for [`OpenArmLast`].
#[diagnostic::on_unimplemented(
    message = "`{Self}` has no key, so it can only be the last arm of a union",
    label = "an arm that is not the last",
    note = "a union has at most one arm that values of any type may be of (a predicate type, `typing.Any`, an iterable, a callable), and it comes after the arms that are chosen by a value's type"
)]
pub trait KeyedArms<'v, P> {}

impl<'v, T: Keyed<'v>> KeyedArms<'v, arms::Here> for T {}

impl<'v, PA, PB, A: KeyedArms<'v, PA>, B: KeyedArms<'v, PB>> KeyedArms<'v, arms::Both<PA, PB>>
    for Either<A, B>
{
}

/// The arms of this type expression are arms with a key, and then at most one
/// [open](OpenArm) arm. It is asked where [`DistinctArms`] is, as of the union a
/// `#[derive(UnpackValue)]` enum converts from:
///
/// ```
/// # use starlark::values::{UnpackValue, Value, ValueOf};
/// # use starlark::values::string::StarlarkStr;
/// #[derive(UnpackValue)]
/// enum StrOrElse<'v> {
///     Str(ValueOf<'v, StarlarkStr>),
///     Else(Value<'v>),
/// }
/// ```
///
/// With the open arm first, it does not compile:
///
/// ```compile_fail
/// # use starlark::values::{UnpackValue, Value, ValueOf};
/// # use starlark::values::string::StarlarkStr;
/// #[derive(UnpackValue)]
/// enum ElseOrStr<'v> {
///     Else(Value<'v>),
///     Str(ValueOf<'v, StarlarkStr>),
/// }
/// ```
///
/// Neither does a parameter whose open arm is first. With the arms the other way around, it
/// does:
///
/// ```compile_fail
/// # use either::Either;
/// # use starlark::environment::GlobalsBuilder;
/// # use starlark::starlark_module;
/// # use starlark::values::Value;
/// #[starlark_module]
/// fn globals(builder: &mut GlobalsBuilder) {
///     fn is_str<'v>(x: Either<Value<'v>, &'v str>) -> starlark::Result<bool> {
///         Ok(x.is_right())
///     }
/// }
/// ```
///
/// ```
/// # use either::Either;
/// # use starlark::environment::GlobalsBuilder;
/// # use starlark::starlark_module;
/// # use starlark::values::Value;
/// #[starlark_module]
/// fn globals(builder: &mut GlobalsBuilder) {
///     fn is_str<'v>(x: Either<&'v str, Value<'v>>) -> starlark::Result<bool> {
///         Ok(x.is_left())
///     }
/// }
/// ```
#[diagnostic::on_unimplemented(
    message = "the arms of `{Self}` are not arms with a key and then at most one open arm",
    label = "an open arm has to be the last arm",
    note = "a union has at most one arm that values of any type may be of (a predicate type, `typing.Any`, an iterable, a callable), and it comes after the arms that are chosen by a value's type"
)]
pub trait OpenArmLast<'v, P> {}

impl<'v, T: Keyed<'v>> OpenArmLast<'v, arms::Here> for T {}

impl<'v, T: OpenArm<'v>> OpenArmLast<'v, arms::HereOpen> for T {}

impl<'v, PA, PB, A: KeyedArms<'v, PA>, B: OpenArmLast<'v, PB>> OpenArmLast<'v, arms::Both<PA, PB>>
    for Either<A, B>
{
}

/// Compiles if the union `U` keeps the rule of [`OpenArmLast`]. For generated code.
#[doc(hidden)]
pub const fn union_has_its_open_arm_last<'v, U: OpenArmLast<'v, P>, P>() {}

impl<'v> OpenArm<'v> for Value<'v> {}

impl<'v> Keyed<'v> for crate::values::typing::StarlarkNever {
    type Key = Self;
}

/// `typing.Never`: nothing is of it, so its handle has no values either.
impl<'v> StarlarkTypeExpr<'v> for crate::values::typing::StarlarkNever {
    type Get = Infallible;

    fn starlark_type_repr() -> Ty {
        Ty::never()
    }

    fn get(_value: Value<'v>) -> Option<Self::Get> {
        None
    }
}

impl<'v> StarlarkTypeExprStable<'v> for crate::values::typing::StarlarkNever {}

/// Derive macros generate a reference to this method to be able to get the `type_repr` of types
/// they can't name
#[doc(hidden)]
pub fn type_repr_from_attr_impl<'v, T: AllocValue<'v>, V, E>(
    _f: fn(V, Heap<'v>) -> Result<T, E>,
) -> Ty {
    T::Type::starlark_type_repr()
}

#[cfg(test)]
mod tests {
    use std::marker::PhantomData;

    use either::Either;
    use num_bigint::BigInt;

    use crate::eval::compiler::def::Def;
    use crate::typing::Ty;
    use crate::values::Heap;
    use crate::values::Value;
    use crate::values::dict::AllocDict;
    use crate::values::dict::StarlarkDict;
    use crate::values::list::AllocList;
    use crate::values::list::StarlarkList;
    use crate::values::none::NoneType;
    use crate::values::set::StarlarkSet;
    use crate::values::string::str_type::StarlarkStr;
    use crate::values::tuple::StarlarkTuple;
    use crate::values::type_expr::StarlarkTypeExpr;
    use crate::values::type_expr::StarlarkTypeExprHashable;
    use crate::values::type_expr::StarlarkTypeExprStable;
    use crate::values::types::bytes::value::StarlarkBytes;
    use crate::values::types::float::StarlarkFloat;
    use crate::values::types::int::view::IntView;
    use crate::values::types::record::field::Field;
    use crate::values::types::record::record_type::RecordTypeView;
    use crate::values::types::set::value::SetData;
    use crate::values::typing::StarlarkIter;
    use crate::values::typing::TypeCompiled;
    use crate::values::typing::type_compiled::matcher::Matcher;
    use crate::values::typing::type_compiled::type_matcher::TypeMatcher;
    use crate::values::unpack::type_matcher;

    fn values<'v>(heap: Heap<'v>) -> Vec<Value<'v>> {
        vec![
            Value::new_none(),
            Value::new_bool(true),
            heap.alloc(1i32).to_value(),
            heap.alloc(BigInt::from(1u64 << 40)).to_value(),
            heap.alloc(1.5).to_value(),
            heap.alloc("s").to_value(),
            heap.alloc(AllocList(vec![1i32, 2i32])).to_value(),
            heap.alloc(AllocList(vec!["a"])).to_value(),
            heap.alloc(AllocList(Vec::<i32>::new())).to_value(),
            heap.alloc(AllocDict([(1i32, "a")])).to_value(),
            heap.alloc(AllocDict([("a", 1i32)])).to_value(),
            heap.alloc((1i32, 2i32)).to_value(),
            heap.alloc((1i32, "a")).to_value(),
        ]
    }

    /// The direct check and the one compiled from the `Ty` say the same thing.
    fn agrees<'v, T: StarlarkTypeExpr<'v>>(values: &[Value<'v>]) {
        for &value in values {
            assert_eq!(
                T::matches(value),
                type_matcher::<T>().matches(value),
                "`{}` on `{value}`",
                T::starlark_type_repr()
            );
        }
    }

    /// A value of a type that knows nothing finer about its values is typed as the type.
    #[test]
    fn test_ty_of_value_is_the_type() {
        #[track_caller]
        fn typed_as<'v, T: StarlarkTypeExpr<'v>>(value: Value<'v>) {
            assert_eq!(Ty::of_value(value), T::starlark_type_repr(), "`{value}`");
        }

        Heap::temp(|heap| {
            typed_as::<NoneType>(Value::new_none());
            typed_as::<bool>(Value::new_bool(true));
            typed_as::<IntView>(heap.alloc(1i32).to_value());
            typed_as::<IntView>(heap.alloc(BigInt::from(1u64 << 40)).to_value());
            typed_as::<StarlarkFloat>(heap.alloc(1.5).to_value());
            typed_as::<StarlarkStr>(heap.alloc("s").to_value());
            typed_as::<StarlarkBytes>(heap.alloc(StarlarkBytes::new(b"b")).to_value());
            typed_as::<StarlarkList>(heap.alloc(AllocList([1i32])).to_value());
            typed_as::<StarlarkDict>(heap.alloc(AllocDict([(1i32, "a")])).to_value());
            typed_as::<StarlarkSet>(heap.alloc(SetData::default()).to_value());
            typed_as::<StarlarkTuple>(heap.alloc((1i32, "a")).to_value());
            let field = Field::new(TypeCompiled::from_ty(&Ty::int(), heap), None);
            typed_as::<Field>(heap.alloc(field).to_value());
        });
    }

    /// The types whose `write_hash` is written without a result, and what is built from them.
    #[test]
    fn test_types_that_always_hash() {
        fn always_hashes<'v, T: StarlarkTypeExprHashable<'v>>() {}

        always_hashes::<bool>();
        always_hashes::<NoneType>();
        always_hashes::<StarlarkStr>();
        always_hashes::<StarlarkBytes>();
        always_hashes::<TypeCompiled>();
        always_hashes::<RecordTypeView>();
        always_hashes::<Def>();
        always_hashes::<Either<bool, StarlarkStr>>();
        always_hashes::<(StarlarkStr, NoneType)>();
        always_hashes::<StarlarkTuple<StarlarkBytes>>();
    }

    /// The runtime matcher of a type expression is stable where the expression says it is,
    /// except that a recursive type's matcher never is.
    #[test]
    fn test_matcher_is_stable_where_the_type_expr_is() {
        // Whether the type implements `StarlarkTypeExprStable`, found by method resolution:
        // the impl on `Probe<T>` is found before the one on `&Probe<T>` when it applies.
        struct Probe<T>(PhantomData<T>);
        trait Unstable {
            fn is_stable(&self) -> bool {
                false
            }
        }
        impl<T> Unstable for &Probe<T> {}
        trait Stable {
            fn is_stable(&self) -> bool {
                true
            }
        }
        impl<'v, T: StarlarkTypeExprStable<'v>> Stable for Probe<T> {}

        macro_rules! agrees {
            ($t:ty) => {
                assert_eq!(
                    (&Probe::<$t>(PhantomData)).is_stable(),
                    Matcher::of(&<$t>::starlark_type_repr()).is_stable(),
                    "`{}`",
                    stringify!($t),
                );
            };
        }

        agrees!(bool);
        agrees!(NoneType);
        agrees!(StarlarkStr);
        agrees!(IntView);
        agrees!(Value);
        agrees!(TypeCompiled);
        agrees!(StarlarkList);
        agrees!(StarlarkList<IntView>);
        agrees!(StarlarkList<StarlarkStr>);
        agrees!(StarlarkDict);
        agrees!(StarlarkDict<IntView, StarlarkStr>);
        agrees!(StarlarkSet);
        agrees!(StarlarkSet<StarlarkStr>);
        agrees!(StarlarkTuple<IntView>);
        agrees!(StarlarkTuple<StarlarkList<IntView>>);
        agrees!((IntView, StarlarkStr));
        agrees!((IntView, StarlarkList<IntView>));
        agrees!(Either<NoneType, StarlarkStr>);
        agrees!(Either<NoneType, StarlarkList<StarlarkStr>>);
        agrees!(StarlarkIter<IntView>);
    }

    #[test]
    fn test_get_agrees_with_the_type() {
        Heap::temp(|heap| {
            let vs = values(heap);
            agrees::<bool>(&vs);
            agrees::<NoneType>(&vs);
            agrees::<StarlarkStr>(&vs);
            agrees::<IntView>(&vs);
            agrees::<Value>(&vs);
            agrees::<StarlarkList<IntView>>(&vs);
            agrees::<StarlarkList<StarlarkStr>>(&vs);
            agrees::<StarlarkDict<IntView, StarlarkStr>>(&vs);
            agrees::<StarlarkDict<StarlarkStr, IntView>>(&vs);
            agrees::<StarlarkTuple<IntView>>(&vs);
            agrees::<(IntView, IntView)>(&vs);
            agrees::<(IntView, StarlarkStr)>(&vs);
            agrees::<Either<NoneType, StarlarkStr>>(&vs);
            agrees::<Either<bool, StarlarkStr>>(&vs);
            agrees::<StarlarkIter<IntView>>(&vs);
        });
    }
}
