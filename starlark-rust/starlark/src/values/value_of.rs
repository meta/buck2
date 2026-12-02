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

//! `ValueOf`: a value known to be of a Starlark type.

use std::convert::Infallible;
use std::fmt;
use std::fmt::Debug;
use std::fmt::Display;
use std::fmt::Formatter;
use std::marker::PhantomData;
use std::ops::Deref;

use allocative::Allocative;
use dupe::Clone_;
use dupe::Copy_;
use dupe::Dupe_;
use serde::Serialize;
use starlark_derive::StarlarkPagable;

use crate as starlark;
use crate::any::IsStaticType;
use crate::any::ProvidesStaticType;
use crate::any::ReinfectStatic;
use crate::collections::StarlarkHasher;
use crate::values::AllocFrozenValue;
use crate::values::AllocValue;
use crate::values::Freeze;
use crate::values::FreezeError;
use crate::values::FreezeResult;
use crate::values::Freezer;
use crate::values::FrozenHeap;
use crate::values::Heap;
use crate::values::HeapEdge;
use crate::values::StarlarkType;
use crate::values::StarlarkValue;
use crate::values::Trace;
use crate::values::Tracer;
use crate::values::UnpackValue;
use crate::values::UnpackValueError;
use crate::values::UnpackValueErrorInfallible;
use crate::values::Value;
use crate::values::ValueTyped;
use crate::values::type_expr::StarlarkTypeExpr;
use crate::values::type_expr::StarlarkTypeExprHashable;
use crate::values::type_expr::StarlarkTypeExprStable;

/// A [`Value`] known to be of the type `T`: it was checked when it was constructed.
///
/// `T` is a [`StarlarkTypeExpr`], spelled as the type is: `Foo` for a nominal type, its view
/// for a type with several representations,
/// [`StarlarkList<'v, T>`](crate::values::list::StarlarkList) for `list[T]`, [`NoneOr<T>`](crate::values::none::NoneOr) for `None | T`, a
/// `#[derive(UnpackValue)]` enum for a union. A `ValueOf<T>` is an `UnpackValue` and an
/// `AllocValue`, so it is both a parameter binding and a return type; and it is the field type
/// for a Starlark value that Rust code holds on to, because it freezes to a `ValueOf` at the
/// frozen brand after checking that the value still is a `T` (a mutable container may have been
/// changed since it was checked).
///
/// The point is that code which holds a `ValueOf<T>` neither re-checks on every read nor
/// asserts a type it already checked. It is read through [`get`](Self::get), which gives
/// `T`'s handle ([`StarlarkTypeExpr::Get`]) and cannot fail when the check cannot be
/// invalidated ([`StarlarkTypeExprStable`]); where it can, because `T` looks into a mutable
/// container, [`try_get`](Self::try_get) and the container handles' accessors re-check and
/// report an error, which a frozen value never produces. A single-representation nominal `T`
/// also derefs to the `T`.
#[derive(Clone_, Copy_, Dupe_, Allocative)]
#[allocative(bound = "")]
#[derive(pagable::PagablePanic, StarlarkPagable)]
#[repr(transparent)]
pub struct ValueOf<'v, T: StarlarkTypeExpr<'v>>(Value<'v>, PhantomData<fn() -> T>);

impl<'v, T: StarlarkTypeExpr<'v>> ValueOf<'v, T> {
    /// `value` if it is a `T`.
    #[inline(always)] // A step of a conversion: see `unpack_then`.
    pub fn new(value: Value<'v>) -> Option<Self> {
        Self::new_with_get(value).map(|(value, _get)| value)
    }

    /// `value` and what it is read as, if it is a `T`: [`new`](Self::new) and
    /// [`get`](Self::get) in one read.
    #[inline(always)] // A step of a conversion: see `unpack_then`.
    pub fn new_with_get(value: Value<'v>) -> Option<(Self, T::Get)> {
        let get = T::get(value);
        #[cfg(debug_assertions)]
        crate::values::unpack::check_matches_agreement::<T>(value, get.is_some());
        get.map(|get| (Self::new_unchecked(value), get))
    }

    /// `value` if it is a `T`, otherwise an error saying what it is instead.
    #[inline]
    pub fn new_err(value: Value<'v>) -> crate::Result<Self> {
        Self::new(value)
            .ok_or_else(|| crate::values::unpack::expected_type_error(value, T::starlark_type_repr))
    }

    /// `value`, which the caller knows to be a `T`: it was just checked, or just built from
    /// checked parts. Prefer [`alloc`](Self::alloc) and the typed constructors where they apply;
    /// a wrong claim here is caught by [`get`](Self::get) or by freezing, not by the compiler.
    #[inline]
    pub fn new_unchecked(value: Value<'v>) -> Self {
        ValueOf(value, PhantomData)
    }

    /// A slice of values the caller knows to be `T`s, as [`new_unchecked`](Self::new_unchecked)
    /// knows one, without copying.
    #[inline]
    pub fn slice_from_values_unchecked<'a>(values: &'a [Value<'v>]) -> &'a [Self] {
        // SAFETY: `#[repr(transparent)]` over `Value<'v>` at the same lifetime.
        unsafe { std::slice::from_raw_parts(values.as_ptr().cast(), values.len()) }
    }

    /// The value.
    #[inline]
    pub fn to_value(self) -> Value<'v> {
        self.0
    }

    /// The handle this value is read through, for a `T` whose check cannot be invalidated
    /// ([`StarlarkTypeExprStable`]).
    #[inline]
    pub fn get(self) -> T::Get
    where
        T: StarlarkTypeExprStable<'v>,
    {
        match T::get(self.0) {
            Some(x) => x,
            None => self.stopped_being_one(),
        }
    }

    /// Kept out of line. `get` is on the evaluator's hot paths, since every read of a string
    /// handle goes through it, and with the message formatted inline the functions around a
    /// read stopped being inlined: up to 30% on a native call in `benchmark/benchmark.py`.
    #[cold]
    #[inline(never)]
    fn stopped_being_one(self) -> ! {
        unreachable!(
            "`{}` is `StarlarkTypeExprStable`, yet value `{}` stopped being one",
            T::starlark_type_repr(),
            self.0,
        )
    }

    /// The handle this value is read through, re-checked: for a `T` that looks into a mutable
    /// container, the container may have been changed since the check, and this is where that
    /// surfaces. Freezing re-checks too, so a frozen `ValueOf` always gives `Ok`.
    #[inline]
    pub fn try_get(self) -> crate::Result<T::Get> {
        T::get(self.0)
            .ok_or_else(|| crate::values::unpack::changed_since_checked_error::<T>(self.0))
    }

    /// The value as `C`, a conversion from `T`: what a parameter written `C` is bound as. For
    /// a `T` whose check cannot be invalidated ([`StarlarkTypeExprStable`]) and a `C` that
    /// cannot fail, so that a held value is read as the enum or the reference its users want:
    ///
    /// ```ignore
    /// relative_to: ValueOf<'v, TypeOf<'v, RelativeOrigin<'v>>>,
    /// ..
    /// match relative_to.read::<RelativeOrigin>() { .. }
    /// ```
    #[inline]
    pub fn read<C>(self) -> C
    where
        T: StarlarkTypeExprStable<'v>,
        C: UnpackValue<'v, Type = T>,
        C::Error: UnpackValueErrorInfallible,
    {
        match C::unpack(self, self.get()) {
            Ok(x) => x,
            Err(e) => UnpackValueErrorInfallible::into_infallible(e),
        }
    }

    /// The value as `C`, a conversion from `T`, with the value re-checked as for
    /// [`try_get`](Self::try_get). An error if the value is no longer a `T`, or if `C`'s
    /// conversion fails.
    #[inline]
    pub fn convert<C: UnpackValue<'v, Type = T>>(self) -> crate::Result<C> {
        match C::unpack(self, self.try_get()?) {
            Ok(x) => Ok(x),
            Err(e) => Err(UnpackValueError::into_error(e)),
        }
    }

    /// A value of `T` made from `builder`: a representation of `T`, or anything else that
    /// makes one. The value is a `T` by construction. This is [`Heap::alloc`] with the type
    /// named, for where the type is not clear from the builder.
    #[inline]
    pub fn alloc(heap: Heap<'v>, builder: impl AllocValue<'v, Type = T>) -> Self {
        heap.alloc(builder)
    }

    /// [`alloc`](Self::alloc) on a frozen heap.
    #[inline]
    pub fn alloc_frozen(
        heap: FrozenHeap<'v>,
        builder: impl AllocFrozenValue<'v, Type = T>,
    ) -> Self {
        heap.alloc(builder)
    }
}

impl<'v, T: StarlarkTypeExpr<'v>> ValueOf<'v, T> {
    /// Hashes the value into `hasher`, as its type's
    /// [`write_hash`](StarlarkType::write_hash) does: an error if the value does not hash.
    /// For a `T` whose values all hash, [`write_hash`](Self::write_hash) is this without the
    /// `Result`.
    #[inline]
    pub fn try_write_hash(self, hasher: &mut StarlarkHasher) -> crate::Result<()> {
        self.0.write_hash(hasher)
    }

    /// Whether the two values are equal, as `==` in Starlark says. An error only on excessive
    /// recursion.
    #[inline]
    pub fn try_equals(self, other: ValueOf<'v, T>) -> crate::Result<bool> {
        self.0.equals(other.0)
    }
}

impl<'v, T: StarlarkTypeExprHashable<'v>> ValueOf<'v, T> {
    /// Hashes the value into `hasher`, as its type's
    /// [`write_hash`](StarlarkType::write_hash) does. This cannot fail: `T` says that every
    /// value of it hashes. It is how a type that holds a value of `T` hashes it in a
    /// `write_hash` that has no `Result` of its own.
    ///
    /// Not named `hash`: a string handle is [`Hash`](std::hash::Hash) by its content, which is
    /// not what a string writes here, and a method of that name would be called in its place.
    #[inline]
    pub fn write_hash(self, hasher: &mut StarlarkHasher) {
        if let Err(e) = self.0.write_hash(hasher) {
            self.did_not_hash(e)
        }
    }

    #[cold]
    #[inline(never)]
    fn did_not_hash(self, e: crate::Error) -> ! {
        unreachable!(
            "`{}` is `StarlarkTypeExprHashable`, yet value `{}` did not hash: {}",
            T::starlark_type_repr(),
            self.0,
            e,
        )
    }
}

impl<'v, T: StarlarkType<'v>> ValueOf<'v, T> {
    /// A typed value of a representation of `T`, which is a `T` by construction as for
    /// [`alloc`](Self::alloc).
    #[inline]
    pub fn from_representation<R>(value: ValueTyped<'v, R>) -> Self
    where
        R: StarlarkValue<'v, Type = T>,
    {
        Self::new_unchecked(value.to_value())
    }
}

impl<'v, T: StarlarkValue<'v> + StarlarkType<'v, Get = ValueTyped<'v, T>>> ValueOf<'v, T> {
    /// The value's representation, for a type that has exactly one: the handle to such a type
    /// is the handle to its representation, and derefs to it.
    #[inline]
    pub fn as_ref(self) -> &'v T {
        self.get().as_ref()
    }
}

/// A type whose handle derefs to what a value of it is used as: a nominal type with one
/// representation to that representation, a
/// [predicate type](crate::values::predicate) to its trait object.
pub trait DerefHandle<'v>: StarlarkTypeExprStable<'v> {
    /// What the handle derefs to.
    type Target: ?Sized + 'v;

    /// What `value` is used as.
    fn deref_handle(value: ValueOf<'v, Self>) -> &'v Self::Target;
}

impl<'v, T: StarlarkValue<'v> + StarlarkType<'v, Get = ValueTyped<'v, T>>> DerefHandle<'v> for T {
    type Target = T;

    #[inline]
    fn deref_handle(value: ValueOf<'v, T>) -> &'v T {
        value.as_ref()
    }
}

impl<'v, T: DerefHandle<'v>> Deref for ValueOf<'v, T> {
    type Target = T::Target;

    #[inline]
    fn deref(&self) -> &T::Target {
        T::deref_handle(*self)
    }
}

impl<T: StarlarkTypeExpr<'static>> ValueOf<'static, T> {
    /// The value, for use with any heap.
    ///
    /// Data at the `'static` brand is immortal, so it can be used at every brand; see
    /// [`HeapEdge::immortal`]. The type follows the brand: a
    /// `ValueOf<'static, StarlarkList<'static>>` becomes a `ValueOf<'v, StarlarkList<'v>>`.
    #[inline]
    pub fn at<'v>(self) -> ValueOf<'v, ReinfectStatic<'v, T>>
    where
        T: ProvidesStaticType<'static>,
        T::StaticType: StarlarkTypeExpr<'static> + IsStaticType,
        for<'lt> ReinfectStatic<'lt, T>: StarlarkTypeExpr<'lt>,
    {
        HeapEdge::immortal().rebrand(self)
    }
}

/// Every value is a `typing.Any`.
impl<'v> From<Value<'v>> for ValueOf<'v, Value<'v>> {
    #[inline]
    fn from(value: Value<'v>) -> Self {
        Self::new_unchecked(value)
    }
}

/// A typed value of a single-representation type is a handle to the type by construction.
impl<'v, T: StarlarkValue<'v, Type = T> + StarlarkType<'v>> From<ValueTyped<'v, T>>
    for ValueOf<'v, T>
{
    #[inline]
    fn from(value: ValueTyped<'v, T>) -> Self {
        Self::from_representation(value)
    }
}

// SAFETY: the static type is the same type with the heap lifetime erased.
unsafe impl<'v, T> ProvidesStaticType<'v> for ValueOf<'v, T>
where
    T: StarlarkTypeExpr<'v> + ProvidesStaticType<'v>,
    T::StaticType: StarlarkTypeExpr<'static>,
{
    type StaticType = ValueOf<'static, T::StaticType>;
}

impl<T> IsStaticType for ValueOf<'static, T>
where
    T: StarlarkTypeExpr<'static> + IsStaticType,
    for<'lt> T::Reinfect<'lt>: StarlarkTypeExpr<'lt>,
{
    type Reinfect<'lt> = ValueOf<'lt, T::Reinfect<'lt>>;
}

impl<'v, T: StarlarkTypeExpr<'v>> PartialEq for ValueOf<'v, T> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        // Strings are compared without the virtual call of `Value`'s equality: they are the keys
        // of the evaluator's maps.
        self.0.ptr_eq(other.0)
            || match (self.0.unpack_starlark_str(), other.0.unpack_starlark_str()) {
                (Some(a), Some(b)) => a == b,
                _ => self.0 == other.0,
            }
    }
}

impl<'v, T: StarlarkTypeExpr<'v>> Eq for ValueOf<'v, T> {}

impl<'v, T: StarlarkTypeExpr<'v>> Debug for ValueOf<'v, T> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_tuple("ValueOf").field(&self.0).finish()
    }
}

impl<'v, T: StarlarkTypeExpr<'v>> Display for ValueOf<'v, T> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        Display::fmt(&self.0, f)
    }
}

impl<'v, T: StarlarkTypeExpr<'v>> Serialize for ValueOf<'v, T> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        self.0.serialize(serializer)
    }
}

impl<'v, T: StarlarkTypeExpr<'v>> UnpackValue<'v> for ValueOf<'v, T> {
    type Type = T;
    type Error = Infallible;

    #[inline]
    fn unpack(value: ValueOf<'v, T>, _get: T::Get) -> Result<Self, Infallible> {
        Ok(value)
    }
}

impl<'v, T: StarlarkTypeExpr<'v>> AllocValue<'v> for ValueOf<'v, T> {
    type Type = T;

    #[inline]
    fn alloc_value(self, _heap: Heap<'v>) -> ValueOf<'v, Self::Type> {
        self
    }
}

impl<'fv, T: StarlarkTypeExpr<'fv>> AllocFrozenValue<'fv> for ValueOf<'fv, T> {
    type Type = T;

    #[inline]
    fn alloc_frozen_value(self, _heap: FrozenHeap<'fv>) -> ValueOf<'fv, Self::Type> {
        self
    }
}

unsafe impl<'v, T: StarlarkTypeExpr<'v>> Trace<'v> for ValueOf<'v, T> {
    fn trace(&mut self, tracer: &Tracer<'v>) {
        self.0.trace(tracer)
    }
}

/// Freezing re-checks the type: the value may be a mutable container that was changed after
/// it was checked, and this is the last chance to say so.
impl<'v, T> Freeze<'v> for ValueOf<'v, T>
where
    T: StarlarkTypeExpr<'v> + ProvidesStaticType<'v>,
    T::StaticType: IsStaticType,
    for<'fv> <T::StaticType as IsStaticType>::Reinfect<'fv>: StarlarkTypeExpr<'fv> + Sized,
{
    type Frozen<'fv> = ValueOf<'fv, <T::StaticType as IsStaticType>::Reinfect<'fv>>;

    fn freeze<'fv>(self, freezer: &Freezer<'v, 'fv>) -> FreezeResult<Self::Frozen<'fv>> {
        let value = self.0.freeze(freezer)?;
        ValueOf::new(value).ok_or_else(|| {
            FreezeError::new(format!(
                "Value `{value}` of type `{}` was changed after it was checked: it is no longer a `{}`",
                value.get_type(),
                T::starlark_type_repr(),
            ))
        })
    }
}
