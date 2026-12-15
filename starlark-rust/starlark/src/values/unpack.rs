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

//! Parameter conversion utilities for `starlark_module` macros.

use std::convert::Infallible;
use std::fmt::Debug;

use either::Either;

use crate::typing::Ty;
use crate::values::StarlarkType;
use crate::values::StarlarkValue;
use crate::values::Value;
use crate::values::ValueOf;
use crate::values::ValueOfAndGet;
use crate::values::ValueTyped;
use crate::values::type_expr::StarlarkTypeExpr;

/// What an error about a `value` that is not of a type says of the type: its
/// [`mismatch`](StarlarkTypeExpr::mismatch), as the type that was expected and what follows the
/// value in the message.
fn expected<'v>(value: Value<'v>, mismatch: Mismatch<'v>) -> (Ty, String) {
    let (ty, why) = mismatch(value);
    let why = match why {
        Some(why) => format!(": {why}"),
        None => String::new(),
    };
    (ty, why)
}

/// [`StarlarkTypeExpr::mismatch`] of a type, as the errors here take it: they are not generic.
pub(crate) type Mismatch<'v> = fn(Value<'v>) -> (Ty, Option<String>);

/// The error for a value that is not of the type whose `mismatch` this is.
#[cold]
pub(crate) fn expected_type_error<'v>(value: Value<'v>, mismatch: Mismatch<'v>) -> crate::Error {
    #[derive(thiserror::Error, Debug)]
    #[error("Expected `{0}`, but got `{1}`{2}")]
    struct IncorrectType(Ty, String, String);

    let (ty, why) = expected(value, mismatch);
    crate::Error::new_runtime_type(
        crate::RuntimeTypeErrorKind::ValueUnpack,
        IncorrectType(ty, value.to_string_for_type_error(), why),
    )
}

/// `matched` is what `T::matches` said about `value`; it must be what the declared type says.
#[cfg(debug_assertions)]
pub(crate) fn check_matches_agreement<'v, T: StarlarkTypeExpr<'v>>(
    value: Value<'v>,
    matched: bool,
) {
    use crate::values::typing::type_compiled::type_matcher::TypeMatcher;

    let by_type = type_matcher::<T>().matches(value);
    if by_type != matched {
        panic!(
            "`get` disagrees with the declared type: Rust type `{rust_type}` declares Starlark \
             type `{ty}`, which {by_type} `{value}`, but `get` {matched} it",
            rust_type = std::any::type_name::<T>(),
            ty = T::starlark_type_repr(),
            by_type = if by_type { "accepts" } else { "rejects" },
            value = value.to_string_for_type_error(),
            matched = if matched { "accepted" } else { "rejected" },
        );
    }
}

/// The error for a `ValueOf<T>` whose value is no longer a `T`: a mutable container that was
/// changed after it was checked.
#[cold]
pub(crate) fn changed_since_checked_error<'v, T: StarlarkTypeExpr<'v>>(
    value: Value<'v>,
) -> crate::Error {
    #[derive(thiserror::Error, Debug)]
    #[error("Value `{1}` was changed after it was checked: it is no longer a `{0}`")]
    struct ChangedSinceChecked(Ty, String);

    crate::Error::new_runtime_type(
        crate::RuntimeTypeErrorKind::ValueUnpack,
        ChangedSinceChecked(T::starlark_type_repr(), value.to_string_for_type_error()),
    )
}

/// The runtime matcher for `T::starlark_type_repr()`, built once per Rust type: what the debug
/// checks compare an implementation against.
#[cfg(any(debug_assertions, test))]
pub(crate) fn type_matcher<'v, T: StarlarkTypeExpr<'v>>()
-> std::sync::Arc<crate::values::typing::type_compiled::type_matcher::TypeMatcherBox> {
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::OnceLock;

    use dupe::Dupe;

    use crate::values::typing::type_compiled::alloc::TypeMatcherAlloc;
    use crate::values::typing::type_compiled::type_matcher::TypeMatcherBox;
    use crate::values::typing::type_compiled::type_matcher::TypeMatcherBoxAlloc;

    // Keyed by the type name: `TypeId::of` wants `'static`, the handle types carry `'v`, and
    // `StarlarkTypeExpr` does not require the `ProvidesStaticType` that would erase it. The name
    // erases lifetimes too, and they cannot change the `Ty`.
    static MATCHERS: OnceLock<Mutex<HashMap<&'static str, Arc<TypeMatcherBox>>>> = OnceLock::new();

    let rust_type = std::any::type_name::<T>();
    let matchers = MATCHERS.get_or_init(Default::default);
    let matcher = matchers
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(rust_type)
        .map(Dupe::dupe);
    match matcher {
        Some(matcher) => matcher,
        None => {
            // Built outside the lock: a type repr may do arbitrary work.
            let matcher = Arc::new(TypeMatcherBoxAlloc.ty(&T::starlark_type_repr()));
            matchers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .entry(rust_type)
                .or_insert(matcher)
                .dupe()
        }
    }
}

/// Error that can be returned by [`UnpackValue`].
pub trait UnpackValueError: Debug + Send + Sync + 'static {
    /// Convert into a crate error.
    fn into_error(this: Self) -> crate::Error;
}

impl UnpackValueError for crate::Error {
    #[cold]
    fn into_error(this: Self) -> crate::Error {
        this
    }
}

impl UnpackValueError for anyhow::Error {
    #[cold]
    fn into_error(this: Self) -> crate::Error {
        crate::Error::new_value(this)
    }
}

impl UnpackValueError for Infallible {
    #[cold]
    fn into_error(this: Self) -> crate::Error {
        match this {}
    }
}

impl<A: UnpackValueError, B: UnpackValueError> UnpackValueError for Either<A, B> {
    #[cold]
    fn into_error(this: Self) -> crate::Error {
        match this {
            Either::Left(a) => UnpackValueError::into_error(a),
            Either::Right(b) => UnpackValueError::into_error(b),
        }
    }
}

/// Never error.
pub trait UnpackValueErrorInfallible: UnpackValueError {
    /// Convert into a never type.
    fn into_infallible(this: Self) -> !;
}

impl UnpackValueErrorInfallible for Infallible {
    fn into_infallible(this: Self) -> ! {
        match this {}
    }
}

impl<A: UnpackValueErrorInfallible, B: UnpackValueErrorInfallible> UnpackValueErrorInfallible
    for Either<A, B>
{
    fn into_infallible(this: Self) -> ! {
        match this {
            Either::Left(a) => UnpackValueErrorInfallible::into_infallible(a),
            Either::Right(b) => UnpackValueErrorInfallible::into_infallible(b),
        }
    }
}

/// The three outcomes of converting `value` to a `T`, each with what follows from it:
/// `converted` for a value that converts, `not_of_type` for a value that is not of
/// [`T::Type`](UnpackValue::Type), and `failed`, with the conversion's error, for a value of the
/// type that does not convert.
///
/// This is the one place a value is converted. [`unpack_value`](UnpackValue::unpack_value),
/// which the parameter conversions are built on, is this with the outcomes returned; a
/// `StarlarkType` method derived from a typed one is this with what its method does for each.
///
/// It is always inlined and takes continuations so that a derived `equals` or `compare`, which
/// are on the evaluator's hot paths, is the code of a hand-written downcast: built on
/// `unpack_value`, they take its `Result<Option<&T>>` apart again with a second null check.
/// The parameter conversions stay on `unpack_value`: with their errors as continuations here,
/// `xs[i]` measured two instructions more, the converted index going through the stack.
///
/// # Inlining
///
/// Every step between a caller and the test of the value's type is `#[inline(always)]`: this
/// function, [`unpack_value`](UnpackValue::unpack_value) and its relatives, [`ValueOf::new`]
/// and [`ValueOfAndGet::new`], a type's `get` and [`ValueTyped::new`]. None of them does
/// anything of its own, and with only the `#[inline]` hint, which of them ends up a call
/// depends on how the crate is split into codegen units. A step that returns a `Result` is
/// an expensive place for the call: with it at `unpack_value`, `xs[i]` measured ten
/// instructions more. What is left for the compiler to place is the test itself,
/// `Value::has_representation` or a view's `from_value`, which answers in registers.
#[inline(always)]
pub(crate) fn unpack_then<'v, T: UnpackValue<'v>, R>(
    value: Value<'v>,
    converted: impl FnOnce(T) -> R,
    not_of_type: impl FnOnce() -> R,
    failed: impl FnOnce(crate::Error) -> R,
) -> R {
    match ValueOfAndGet::<T::Type>::new(value) {
        None => not_of_type(),
        Some(read) => match T::unpack(read) {
            Ok(x) => converted(x),
            Err(e) => failed(T::Error::into_error(e)),
        },
    }
}

/// The type that the conversion `C` converts from, for where a type is written: a value that
/// `C` converts is held as a `ValueOf<'v, TypeOf<'v, C>>`, and a list of them is a
/// `StarlarkList<'v, TypeOf<'v, C>>`.
pub type TypeOf<'v, C> = <C as UnpackValue<'v>>::Type;

/// A conversion from a Starlark type to a Rust type: how a parameter of a
/// [`#[starlark_module]`](macro@crate::starlark_module) function is bound.
///
/// [`Type`](Self::Type) is the Starlark type converted from, which is what the typechecker and
/// the documentation go by, and [`unpack`](Self::unpack) is handed a value that was read as
/// it. A conversion can fail, but it cannot accept or reject differently from its type.
///
/// Most Rust types are conversions from themselves: a [`StarlarkTypeExpr`] whose
/// [`Get`](StarlarkTypeExpr::Get) is itself, such as a view or [`Value`], and `&T` for a
/// type `T` with one representation, which a blanket impl covers.
/// A Rust type that is not a type expression writes the impl:
///
/// ```
/// # use either::Either;
/// # use starlark::values::{ValueOfAndGet, UnpackValue};
/// # use starlark::values::int::IntView;
///
/// struct BoolOrInt(i32);
///
/// impl<'v> UnpackValue<'v> for BoolOrInt {
///     type Type = Either<bool, IntView<'v>>;
///     type Error = starlark::Error;
///
///     fn unpack(read: ValueOfAndGet<'v, Self::Type>) -> starlark::Result<Self> {
///         match read.get() {
///             Either::Left(b) => Ok(BoolOrInt(b as i32)),
///             Either::Right(int) => Ok(BoolOrInt(int.to_integer()?)),
///         }
///     }
/// }
/// ```
///
/// An enum whose variants each hold a conversion derives the conversion from the union of
/// their types: [`#[derive(UnpackValue)]`](macro@crate::values::UnpackValue).
#[diagnostic::on_unimplemented(
    note = "an optional parameter of a native function is, in order of preference: a parameter with a default (`#[starlark(default = 0)] x: i32`); a `NoneOr<T>` with `default = NoneType`; an `Option<T>` with `default = Absent`, where `None` must not be accepted (see `starlark::values::Absent`)"
)]
pub trait UnpackValue<'v>: Sized {
    /// The Starlark type converted from: what a parameter of this Rust type accepts.
    type Type: StarlarkTypeExpr<'v>;

    /// The error for a value that is of [`Type`](Self::Type) but does not convert, such as an
    /// `int` that does not fit an `i32`.
    ///
    /// Typically [`starlark::Error`](crate::Error), [`anyhow::Error`], or [`Infallible`].
    type Error: UnpackValueError;

    /// Converts a value of [`Type`](Self::Type) from `read`: its handle, and what the type
    /// read it as.
    ///
    /// [`read.get()`](ValueOfAndGet::get) is the reading that found the value to be of the type. It
    /// is handed on because a `ValueOf` of a type that is not
    /// [`StarlarkTypeExprStable`](crate::values::StarlarkTypeExprStable) cannot be read again
    /// without the reading possibly failing; with it, a conversion from such a type, and the
    /// `Either`, `NoneOr` and tuple combinators, stay total.
    /// [`read.handle()`](ValueOfAndGet::handle) is for a conversion that keeps the value.
    fn unpack(read: ValueOfAndGet<'v, Self::Type>) -> Result<Self, Self::Error>;

    /// `value` converted, if it is of [`Type`](Self::Type): `None` if it is not, an error if it
    /// is but does not convert.
    #[inline(always)] // A step of a conversion: see `unpack_then`.
    fn unpack_value(value: Value<'v>) -> crate::Result<Option<Self>> {
        unpack_then(value, |x| Ok(Some(x)), || Ok(None), Err)
    }

    /// [`unpack_value`](Self::unpack_value) for a conversion that cannot fail.
    #[inline(always)] // A step of a conversion: see `unpack_then`.
    fn unpack_value_opt(value: Value<'v>) -> Option<Self>
    where
        Self::Error: UnpackValueErrorInfallible,
    {
        match Self::unpack(ValueOfAndGet::new(value)?) {
            Ok(x) => Some(x),
            Err(e) => Self::Error::into_infallible(e),
        }
    }

    /// [`unpack_value`](Self::unpack_value), with an error instead of `None`.
    #[inline(always)] // A step of a conversion: see `unpack_then`.
    fn unpack_value_err(value: Value<'v>) -> crate::Result<Self> {
        Self::unpack_value(value)?.ok_or_else(|| expected_type_error(value, Self::Type::mismatch))
    }

    /// [`unpack_value`](Self::unpack_value), with an error about a parameter's type instead of
    /// `None`.
    #[inline(always)] // A step of a conversion: see `unpack_then`.
    fn unpack_param(value: Value<'v>) -> crate::Result<Self> {
        #[cold]
        fn error<'v>(value: Value<'v>, mismatch: Mismatch<'v>) -> crate::Error {
            #[derive(thiserror::Error, Debug)]
            #[error("Type of parameters mismatch, expected `{0}`, actual `{1}`{2}")]
            struct IncorrectParameterTypeWithExpected(Ty, String, String);

            let (ty, why) = expected(value, mismatch);
            crate::Error::new_runtime_type(
                crate::RuntimeTypeErrorKind::Parameter,
                IncorrectParameterTypeWithExpected(ty, value.to_string_for_type_error(), why),
            )
        }

        Self::unpack_value(value)?.ok_or_else(|| error(value, Self::Type::mismatch))
    }

    /// [`unpack_value`](Self::unpack_value), with an error about the named parameter's type
    /// instead of `None`.
    #[inline(always)] // A step of a conversion: see `unpack_then`.
    fn unpack_named_param(value: Value<'v>, param_name: &str) -> crate::Result<Self> {
        #[cold]
        #[inline(never)]
        fn not_of_type<'v>(
            value: Value<'v>,
            param_name: &str,
            mismatch: Mismatch<'v>,
        ) -> crate::Error {
            #[derive(thiserror::Error, Debug)]
            #[error("Type of parameter `{0}` doesn't match, expected `{1}`, actual `{2}`{3}")]
            struct IncorrectParameterTypeNamedWithExpected(String, Ty, String, String);

            let (ty, why) = expected(value, mismatch);
            crate::Error::new_runtime_type(
                crate::RuntimeTypeErrorKind::Parameter,
                IncorrectParameterTypeNamedWithExpected(
                    param_name.to_owned(),
                    ty,
                    value.to_string_for_type_error(),
                    why,
                ),
            )
        }

        #[cold]
        #[inline(never)]
        fn failed(e: crate::Error, param_name: &str, ty: fn() -> Ty) -> crate::Error {
            e.into_anyhow()
                .context(format!(
                    "Error unpacking value for parameter `{}` of type `{}`",
                    param_name,
                    ty()
                ))
                .into()
        }

        // The errors are built out of line by functions that are not generic, and the
        // conversion's own error gets its context there: this is inlined into every native
        // function once per parameter, and `with_context` on the result here is a call that
        // returns the converted value through memory, which measured 25 to 75 instructions
        // per argument.
        match Self::unpack_value(value) {
            Ok(Some(x)) => Ok(x),
            Ok(None) => Err(not_of_type(value, param_name, Self::Type::mismatch)),
            Err(e) => Err(failed(e, param_name, Self::Type::starlark_type_repr)),
        }
    }
}

impl<'v> UnpackValue<'v> for Value<'v> {
    type Type = Value<'v>;
    type Error = Infallible;

    #[inline]
    fn unpack(read: ValueOfAndGet<'v, Value<'v>>) -> Result<Self, Infallible> {
        Ok(read.get())
    }
}

/// A reference to the one representation of a type, which is what a parameter of a type
/// declared with [`#[starlark_value]`](crate::values::starlark_value) is bound as. A type with
/// several representations has no reference to "the" representation; it is bound as its view
/// or as a [`ValueOf`].
impl<'v, T> UnpackValue<'v> for &'v T
where
    T: StarlarkValue<'v> + StarlarkType<'v, Get = ValueTyped<'v, T>>,
{
    type Type = T;
    type Error = Infallible;

    #[inline]
    fn unpack(read: ValueOfAndGet<'v, T>) -> Result<Self, Infallible> {
        Ok(read.get().as_ref())
    }
}

impl<'v, TLeft: UnpackValue<'v>, TRight: UnpackValue<'v>> UnpackValue<'v>
    for Either<TLeft, TRight>
{
    type Type = Either<TLeft::Type, TRight::Type>;
    type Error = Either<TLeft::Error, TRight::Error>;

    #[inline]
    fn unpack(read: ValueOfAndGet<'v, Self::Type>) -> Result<Self, Self::Error> {
        match read.split() {
            Either::Left(left) => TLeft::unpack(left).map(Either::Left).map_err(Either::Left),
            Either::Right(right) => TRight::unpack(right)
                .map(Either::Right)
                .map_err(Either::Right),
        }
    }
}

impl<'v, A: StarlarkTypeExpr<'v>, B: StarlarkTypeExpr<'v>> ValueOfAndGet<'v, Either<A, B>> {
    /// The side of the union that the value was read as: the value as a value of that side, with
    /// that side's read of it.
    #[inline(always)]
    pub fn split(self) -> Either<ValueOfAndGet<'v, A>, ValueOfAndGet<'v, B>> {
        let value = self.handle().to_value();
        // A union's `get` gives a side's read of the value it was asked about.
        match self.get() {
            Either::Left(left) => Either::Left(ValueOfAndGet::new_unchecked(value, left)),
            Either::Right(right) => Either::Right(ValueOfAndGet::new_unchecked(value, right)),
        }
    }
}

impl<'v, A: StarlarkTypeExpr<'v>, B: StarlarkTypeExpr<'v>> ValueOf<'v, Either<A, B>> {
    /// A value of `A`, as a value of the union.
    #[inline]
    pub fn left(value: ValueOf<'v, A>) -> Self {
        Self::new_unchecked(value.to_value())
    }

    /// A value of `B`, as a value of the union.
    #[inline]
    pub fn right(value: ValueOf<'v, B>) -> Self {
        Self::new_unchecked(value.to_value())
    }

    /// Which side of the union this value is, trying `A` first as [`get`](ValueOf::get) does,
    /// as handles rather than as [`get`](ValueOf::get)'s `Either` of the sides' handles.
    /// Fallible for the same reason as [`try_get`](ValueOf::try_get).
    pub fn split(self) -> crate::Result<Either<ValueOf<'v, A>, ValueOf<'v, B>>> {
        let value = self.to_value();
        if let Some(a) = ValueOf::<A>::new(value) {
            Ok(Either::Left(a))
        } else if let Some(b) = ValueOf::<B>::new(value) {
            Ok(Either::Right(b))
        } else {
            Err(expected_type_error(value, Either::<A, B>::mismatch))
        }
    }
}
