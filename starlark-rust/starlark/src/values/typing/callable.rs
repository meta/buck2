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

pub(crate) mod param;

use std::convert::Infallible;
use std::fmt;
use std::fmt::Debug;
use std::fmt::Formatter;
use std::marker::PhantomData;
use std::sync::atomic::AtomicPtr;

use allocative::Allocative;
use dupe::Dupe;
use starlark_derive::NoSerialize;
use starlark_derive::StarlarkPagable;
use starlark_derive::starlark_value;

use crate as starlark;
use crate::any::IsStaticType;
use crate::any::ProvidesStaticType;
use crate::any::ReinfectStatic;
use crate::docs::DocItem;
use crate::docs::DocString;
use crate::docs::DocType;
use crate::eval::Evaluator;
use crate::private::Private;
use crate::static_starlark_value;
use crate::typing::ParamSpec;
use crate::typing::Ty;
use crate::typing::TyBasic;
use crate::typing::callable::TyCallable;
use crate::values::AllocFrozenRepresentation;
use crate::values::AllocRepresentation;
use crate::values::AllocValue;
use crate::values::Allocator;
use crate::values::Freeze;
use crate::values::FreezeResult;
use crate::values::Freezer;
use crate::values::FrozenAllocator;
use crate::values::Heap;
use crate::values::StarlarkValue;
use crate::values::Trace;
use crate::values::Tracer;
use crate::values::UnpackValue;
use crate::values::Value;
use crate::values::ValueOf;
use crate::values::ValueTyped;
use crate::values::list::StarlarkList;
use crate::values::type_expr::StarlarkTypeExpr;
use crate::values::type_expr::StarlarkTypeExprStable;
use crate::values::typing::callable::param::StarlarkCallableParamAny;
use crate::values::typing::callable::param::StarlarkCallableParamSpec;

#[derive(
    Debug,
    derive_more::Display,
    Allocative,
    ProvidesStaticType,
    NoSerialize,
    StarlarkPagable
)]
#[display("{}", Self::TYPE)]
pub(crate) struct TypingCallable;

#[starlark_value(type = "typing.Callable", alloc = by_hand)]
impl<'v> StarlarkValue<'v> for TypingCallable {
    fn documentation(_this: &Self) -> DocItem {
        DocItem::Type(DocType {
            docs: DocString::from_docstring(
                crate::docs::DocStringKind::Rust,
                "\
Type annotation for callable objects (e.g. functions).

This is a generic type whose parameters indicate the argument types and return type of the object.

# Examples

```starlark
def f(i: int, s: str) -> bool:
...

# would be matched by:

typing.Callable[[int, str], bool]
```

See also [`typing.Callable` in the Python documentation][1].

[1]: https://docs.python.org/3/library/typing.html#typing.Callable",
            ),
            ..DocType::from_starlark_value::<Self>()
        })
    }

    fn eval_type(_this: &Self) -> Option<Ty> {
        Some(StarlarkCallable::<StarlarkCallableParamAny, Value<'static>>::starlark_type_repr())
    }

    fn at2(
        _this: &Self,
        param_types: Value<'v>,
        ret: Value<'v>,
        heap: Heap<'v>,
        _private: Private,
    ) -> crate::Result<Value<'v>> {
        let param_types = <StarlarkList>::unpack_value_err(param_types)?;
        let ret = Ty::denoted_by(ret)?;
        let param_types: Vec<Ty> = param_types
            .values()
            .map(Ty::denoted_by)
            .collect::<anyhow::Result<Vec<_>>>()?;

        Ok(heap.alloc_simple(TypingCallableAt2 {
            callable: TyCallable::new(ParamSpec::pos_only(param_types, []), ret),
        }))
    }
}

static_starlark_value!(CALLABLE: TypingCallable = TypingCallable);

/// The one static, which is immortal: nothing is allocated.
impl<'v> AllocRepresentation<'v> for TypingCallable {
    type Repr = Self;

    fn alloc(self, _allocator: Allocator<'v>) -> ValueTyped<'v, Self> {
        CALLABLE.at()
    }
}

impl<'fv> AllocFrozenRepresentation<'fv> for TypingCallable {
    type Repr = Self;

    fn alloc_frozen(self, _allocator: FrozenAllocator<'fv>) -> ValueTyped<'fv, Self> {
        CALLABLE.at()
    }
}

#[derive(
    Allocative,
    Debug,
    ProvidesStaticType,
    NoSerialize,
    derive_more::Display,
    StarlarkPagable
)]
#[display("{}", callable)]
pub(crate) struct TypingCallableAt2 {
    #[starlark_pagable(pagable)]
    callable: TyCallable,
}

#[starlark_value(type = "typing.Callable")]
impl<'v> StarlarkValue<'v> for TypingCallableAt2 {
    fn eval_type(this: &Self) -> Option<Ty> {
        Some(Ty::basic(TyBasic::Callable(this.callable.dupe())))
    }
}

/// Marker for a callable value. Can be used in function signatures
/// for better documentation and type checking.
#[derive(Allocative, StarlarkPagable)]
#[allocative(bound = "")]
pub struct StarlarkCallable<
    'v,
    P: StarlarkCallableParamSpec = StarlarkCallableParamAny,
    R: StarlarkTypeExpr<'static> = Value<'static>,
>(
    /// A callable. Only this module builds a `StarlarkCallable`, and only from a value it has
    /// checked or from another `StarlarkCallable`, which is what lets one be turned into a
    /// [`ValueOf`] without checking again.
    Value<'v>,
    PhantomData<PhantomData<AtomicPtr<(P, R)>>>,
);

impl<'v, P: StarlarkCallableParamSpec, R: StarlarkTypeExpr<'static>> Copy
    for StarlarkCallable<'v, P, R>
{
}

impl<'v, P: StarlarkCallableParamSpec, R: StarlarkTypeExpr<'static>> Clone
    for StarlarkCallable<'v, P, R>
{
    fn clone(&self) -> Self {
        *self
    }
}

impl<'v, P: StarlarkCallableParamSpec, R: StarlarkTypeExpr<'static>> Dupe
    for StarlarkCallable<'v, P, R>
{
}

// SAFETY: the static type is the same type with the heap lifetime erased; `P` and `R` only
// describe the signature and carry no heap lifetime.
unsafe impl<'v, P: StarlarkCallableParamSpec + 'static, R: StarlarkTypeExpr<'static> + 'static>
    ProvidesStaticType<'v> for StarlarkCallable<'v, P, R>
{
    type StaticType = StarlarkCallable<'static, P, R>;
}

impl<P: StarlarkCallableParamSpec + 'static, R: StarlarkTypeExpr<'static> + 'static> IsStaticType
    for StarlarkCallable<'static, P, R>
{
    type Reinfect<'lt> = StarlarkCallable<'lt, P, R>;
}

impl<'v, P: StarlarkCallableParamSpec, R: StarlarkTypeExpr<'static>> Debug
    for StarlarkCallable<'v, P, R>
{
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_tuple("StarlarkCallable").field(&self.0).finish()
    }
}

// TODO(nga): implement `#[trace(bound = "")]`.
unsafe impl<'v, P: StarlarkCallableParamSpec, R: StarlarkTypeExpr<'static>> Trace<'v>
    for StarlarkCallable<'v, P, R>
{
    fn trace(&mut self, tracer: &Tracer<'v>) {
        self.0.trace(tracer);
    }
}

impl<'v, P: StarlarkCallableParamSpec, R: StarlarkTypeExpr<'static>> StarlarkCallable<'v, P, R> {
    /// Wrap a value that is callable.
    fn unchecked_new(value: Value<'v>) -> Self {
        StarlarkCallable(value, PhantomData)
    }

    /// The value.
    pub fn to_value(self) -> Value<'v> {
        self.0
    }

    /// Erase parameter and return types.
    pub fn erase(self) -> StarlarkCallable<'v> {
        self.with_signature()
    }

    /// The same callable under another signature. The signature is not looked at when a
    /// value is read as a `typing.Callable`, so this checks nothing.
    pub fn with_signature<P2: StarlarkCallableParamSpec, R2: StarlarkTypeExpr<'static>>(
        self,
    ) -> StarlarkCallable<'v, P2, R2> {
        StarlarkCallable::unchecked_new(self.0)
    }
}

impl<'v, P: StarlarkCallableParamSpec, R: StarlarkTypeExpr<'static>> StarlarkTypeExpr<'v>
    for StarlarkCallable<'v, P, R>
{
    type Get = Self;

    fn starlark_type_repr() -> Ty {
        // TODO(nga): implement the same machinery for `typing.Callable`.
        Ty::callable(P::params(), R::starlark_type_repr())
    }

    fn get(value: Value<'v>) -> Option<Self> {
        value
            .vtable()
            .starlark_value
            .ty
            .HAS_invoke
            .then(|| StarlarkCallable::unchecked_new(value))
    }
}

impl<'v, P: StarlarkCallableParamSpec, R: StarlarkTypeExpr<'static>> StarlarkTypeExprStable<'v>
    for StarlarkCallable<'v, P, R>
{
}

impl<'v, P: StarlarkCallableParamSpec, R: StarlarkTypeExpr<'static>> UnpackValue<'v>
    for StarlarkCallable<'v, P, R>
{
    type Type = Self;
    type Error = Infallible;

    #[inline]
    fn unpack(_value: ValueOf<'v, Self>, get: Self) -> Result<Self, Infallible> {
        Ok(get)
    }
}

impl<'v, P: StarlarkCallableParamSpec, R: StarlarkTypeExpr<'static>> AllocValue<'v>
    for StarlarkCallable<'v, P, R>
{
    type Type = Self;

    fn alloc_value(self, _heap: Heap<'v>) -> ValueOf<'v, Self::Type> {
        ValueOf::new_unchecked(self.0)
    }
}

fn _assert_sync_send() {
    fn _assert<T: Sync + Send>() {}
    // Type-repr parameters inside a `Freeze` carrier are written at `'static`, since the
    // carrier's `Frozen<'fv>` passes them through unchanged; frozen values are `Send + Sync`,
    // so the marker has to be both at that brand.
    _assert::<StarlarkCallable<'static, (Value,), Value>>();
}

impl<'v, P: StarlarkCallableParamSpec, R: StarlarkTypeExpr<'static>> Freeze<'v>
    for StarlarkCallable<'v, P, R>
{
    type Frozen<'fv> = StarlarkCallable<'fv, P, R>;

    fn freeze<'fv>(self, freezer: &Freezer<'v, 'fv>) -> FreezeResult<Self::Frozen<'fv>> {
        Ok(StarlarkCallable::unchecked_new(Freeze::freeze(
            self.0, freezer,
        )?))
    }
}

impl<'v, P: StarlarkCallableParamSpec, R: StarlarkTypeExpr<'static>>
    ValueOf<'v, StarlarkCallable<'v, P, R>>
{
    /// Calls the callable, and tests that what it returned is an `R`: the callable's type says
    /// so, and nothing has held the callable to it.
    pub fn invoke(
        self,
        pos: &[Value<'v>],
        named: &[(&str, Value<'v>)],
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> crate::Result<ValueOf<'v, ReinfectStatic<'v, R>>>
    where
        R: ProvidesStaticType<'static>,
        R::StaticType: IsStaticType,
        ReinfectStatic<'v, R>: StarlarkTypeExpr<'v> + Sized,
    {
        let result = eval.eval_function(self.to_value(), pos, named)?;
        ValueOf::new(result).ok_or_else(|| {
            crate::Error::new_value(CallableResultMismatch {
                callable: self.to_value().to_repr(),
                expected: <ReinfectStatic<'v, R>>::starlark_type_repr(),
                actual: result.to_repr(),
                actual_type: result.get_type(),
            })
        })
    }

    /// Fails unless the callable's own signature can be that of a `Callable[P, R]`.
    /// `typing.Callable[P, R]` accepts every callable at runtime, so this is what refuses one
    /// that takes other parameters or says it returns something else.
    ///
    /// The test is the typechecker's, with its limitations: a signature it cannot compare,
    /// such as one with optional parameters on both sides, is let through. It is not cheap:
    /// right for code that runs once per definition (like `rule()`), wrong for code that runs
    /// per call (like `partial()`).
    pub fn check_signature(self) -> crate::Result<()> {
        // We need generic statics to cache this.
        let expected = Ty::callable(P::params(), R::starlark_type_repr());
        let actual = Ty::of_value(self.to_value());
        match actual.check_intersects(&expected)? {
            true => Ok(()),
            false => Err(crate::Error::new_value(CallableSignatureMismatch {
                expected,
                actual,
            })),
        }
    }

    /// The same callable at another signature: at runtime a callable is one of any signature.
    #[inline]
    pub fn with_signature<P2: StarlarkCallableParamSpec, R2: StarlarkTypeExpr<'static>>(
        self,
    ) -> ValueOf<'v, StarlarkCallable<'v, P2, R2>> {
        ValueOf::new_unchecked(self.to_value())
    }

    /// The callable without its signature.
    #[inline]
    pub fn erase(self) -> ValueOf<'v, StarlarkCallable<'v>> {
        self.with_signature()
    }
}

#[derive(thiserror::Error, Debug)]
#[error(
    "Callable `{callable}` returned `{actual}` of type `{actual_type}`, which is not a `{expected}`"
)]
struct CallableResultMismatch {
    callable: String,
    expected: Ty,
    actual: String,
    actual_type: &'static str,
}

/// A callable whose signature has been checked: the conversion from
/// [`StarlarkCallable<P, R>`](StarlarkCallable) that fails for a callable with another
/// signature.
///
/// This is a parameter binding and not a type: `typing.Callable[P, R]` accepts every callable
/// at runtime, so there is no type for this to be a [`ValueOf`] of. Hold the checked callable
/// as the [`StarlarkCallable`] it is ([`to_unchecked`](Self::to_unchecked)).
///
/// The implementation uses starlark-rust typechecker with all its limitations.
/// For example, if there are optional parameters in both value-def and this signature,
/// signature matching is ignored at the time of writing.
///
/// Unpacking with this type is expensive:
/// usually it is OK to use it for code executed once at top-level scope (like `rule()`),
/// but not for code executed many times (like `partial()`).
#[derive(Allocative)]
#[allocative(bound = "")]
pub struct StarlarkCallableChecked<'v, P: StarlarkCallableParamSpec, R: StarlarkTypeExpr<'static>>(
    /// The handle the conversion below was given.
    ValueOf<'v, StarlarkCallable<'v, P, R>>,
);

impl<'v, P: StarlarkCallableParamSpec, R: StarlarkTypeExpr<'static>> Clone
    for StarlarkCallableChecked<'v, P, R>
{
    fn clone(&self) -> Self {
        *self
    }
}

impl<'v, P: StarlarkCallableParamSpec, R: StarlarkTypeExpr<'static>> Copy
    for StarlarkCallableChecked<'v, P, R>
{
}

impl<'v, P: StarlarkCallableParamSpec, R: StarlarkTypeExpr<'static>> Dupe
    for StarlarkCallableChecked<'v, P, R>
{
}

impl<'v, P: StarlarkCallableParamSpec, R: StarlarkTypeExpr<'static>> Debug
    for StarlarkCallableChecked<'v, P, R>
{
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_tuple("StarlarkCallableChecked")
            .field(&self.0)
            .finish()
    }
}

unsafe impl<'v, P: StarlarkCallableParamSpec, R: StarlarkTypeExpr<'static>> Trace<'v>
    for StarlarkCallableChecked<'v, P, R>
{
    fn trace(&mut self, tracer: &Tracer<'v>) {
        self.0.trace(tracer);
    }
}

impl<'v, P: StarlarkCallableParamSpec, R: StarlarkTypeExpr<'static>> AllocValue<'v>
    for StarlarkCallableChecked<'v, P, R>
{
    type Type = StarlarkCallable<'v, P, R>;

    fn alloc_value(self, _heap: Heap<'v>) -> ValueOf<'v, Self::Type> {
        self.0
    }
}

impl<'v, P: StarlarkCallableParamSpec, R: StarlarkTypeExpr<'static>>
    StarlarkCallableChecked<'v, P, R>
{
    /// The value.
    pub fn to_value(self) -> Value<'v> {
        self.0.to_value()
    }

    /// Convert to [`StarlarkCallable`].
    pub fn to_unchecked(self) -> StarlarkCallable<'v, P, R> {
        self.0.get()
    }
}

#[derive(thiserror::Error, Debug)]
#[error("Callable of type `{actual}` does not match the expected signature `{expected}`")]
struct CallableSignatureMismatch {
    expected: Ty,
    actual: Ty,
}

/// The runtime type `typing.Callable` accepts any callable, so a signature mismatch is a
/// conversion failure, not a type mismatch.
impl<'v, P: StarlarkCallableParamSpec, R: StarlarkTypeExpr<'static>> UnpackValue<'v>
    for StarlarkCallableChecked<'v, P, R>
{
    type Type = StarlarkCallable<'v, P, R>;
    type Error = crate::Error;

    fn unpack(
        value: ValueOf<'v, Self::Type>,
        _get: StarlarkCallable<'v, P, R>,
    ) -> crate::Result<Self> {
        value.check_signature()?;
        Ok(StarlarkCallableChecked(value))
    }
}

impl<'v, P: StarlarkCallableParamSpec, R: StarlarkTypeExpr<'static>>
    crate::values::type_expr::OpenArm<'v> for StarlarkCallable<'v, P, R>
{
}

#[cfg(test)]
mod tests {
    use starlark_derive::starlark_module;

    use crate as starlark;
    use crate::assert;
    use crate::assert::Assert;
    use crate::environment::GlobalsBuilder;
    use crate::eval::Evaluator;
    use crate::values::Value;
    use crate::values::ValueOf;
    use crate::values::int::IntView;
    use crate::values::none::NoneType;
    use crate::values::string::StarlarkStr;
    use crate::values::typing::StarlarkCallable;
    use crate::values::typing::StarlarkCallableChecked;

    #[test]
    fn test_callable_runtime() {
        assert::is_true("isinstance(lambda: None, typing.Callable)");
        assert::is_true("isinstance(len, typing.Callable)");
        assert::is_true("Rec = record(); isinstance(Rec, typing.Callable)");
        assert::is_false("isinstance(37, typing.Callable)");
    }

    #[test]
    fn test_callable_pass_compile_time() {
        assert::pass(
            r#"
Rec = record()

def foo(x: typing.Callable):
    pass

def bar():
    foo(len)
    foo(lambda x: 1)
    foo(Rec)
"#,
        );
    }

    #[test]
    fn test_callable_fail_compile_time() {
        assert::fail(
            r#"
def foo(x: typing.Callable):
    pass

def bar():
    foo(1)
"#,
            "Expected type",
        );
    }

    #[starlark_module]
    fn my_module(globals: &mut GlobalsBuilder) {
        fn accept_f(
            #[starlark(require=pos)] _x: StarlarkCallable<(StarlarkStr,), IntView<'static>>,
        ) -> anyhow::Result<NoneType> {
            Ok(NoneType)
        }
    }

    #[test]
    fn test_native_callable_pass() {
        let mut a = Assert::new();
        a.globals_add(my_module);
        a.pass(
            r#"
def f(x: str) -> int:
    return len(x)

def test():
    accept_f(f)
"#,
        );
    }

    #[test]
    fn test_native_callable_fail_compile_time_wrong_param_type() {
        let mut a = Assert::new();
        a.globals_add(my_module);
        a.fail(
            r#"
def f(x: list) -> int:
    return 1

def test():
    accept_f(f)
"#,
            "Expected type `typing.Callable[[str], int]` but got",
        );
    }

    #[test]
    fn test_native_callable_fail_compile_time_wrong_param_count() {
        let mut a = Assert::new();
        a.globals_add(my_module);
        a.fail(
            r#"
def f() -> int:
    return 1

def test():
    accept_f(f)
"#,
            "Expected type `typing.Callable[[str], int]` but got",
        );
    }

    #[test]
    fn test_typing_callable_pass() {
        let a = Assert::new();
        a.pass(
            r#"
def accept_f(x: typing.Callable[[str], int]) -> None:
    pass

def f(x: str) -> int:
    return len(x)

def test():
    accept_f(f)
"#,
        );
    }

    #[test]
    fn test_typing_callable_fail_compile_time_wrong_param_type() {
        let a = Assert::new();
        a.fail(
            r#"
def accept_f(x: typing.Callable[[str], int]) -> None:
    pass

def f(x: list) -> int:
    return 1

def test():
    accept_f(f)
"#,
            "Expected type `typing.Callable[[str], int]` but got",
        );
    }

    #[test]
    fn test_typing_callable_fail_compile_time_wrong_param_count() {
        let a = Assert::new();
        a.fail(
            r#"
def accept_f(x: typing.Callable[[str], int]) -> None:
    pass

def f() -> int:
    return 1

def test():
    accept_f(f)
"#,
            "Expected type `typing.Callable[[str], int]` but got",
        );
    }

    #[test]
    fn test_callable_checked_runtime() {
        #[starlark_module]
        fn module(globals: &mut GlobalsBuilder) {
            fn accept_f(
                #[starlark(require=pos)] _f: StarlarkCallableChecked<(), NoneType>,
            ) -> anyhow::Result<NoneType> {
                Ok(NoneType)
            }

            fn good() -> anyhow::Result<NoneType> {
                Ok(NoneType)
            }

            fn bad() -> anyhow::Result<i32> {
                Ok(10)
            }
        }

        let mut a = Assert::new();
        a.globals_add(module);

        a.pass("accept_f(good)");

        a.fail(
            r#"
def test():
    x = noop(bad) # Hide the type from static typechecker.
    accept_f(x)

test()
        "#,
            "does not match the expected signature `typing.Callable[[], None]`",
        );
    }
    #[starlark_module]
    fn handle_globals(globals: &mut GlobalsBuilder) {
        fn call_for_int<'v>(
            f: ValueOf<'v, StarlarkCallable<'v, (StarlarkStr,), IntView<'static>>>,
            x: Value<'v>,
            eval: &mut Evaluator<'v, '_, '_>,
        ) -> starlark::Result<ValueOf<'v, IntView<'v>>> {
            f.invoke(&[x], &[], eval)
        }

        fn check_signature<'v>(
            f: ValueOf<'v, StarlarkCallable<'v, (StarlarkStr,), IntView<'static>>>,
        ) -> starlark::Result<NoneType> {
            f.check_signature()?;
            Ok(NoneType)
        }
    }

    /// The handle's `invoke` gives the result as the type the callable's signature names, and
    /// fails for a result that is not of it.
    #[test]
    fn test_invoke_tests_the_result() {
        let mut a = Assert::new();
        a.globals_add(handle_globals);
        a.eq("call_for_int(len, 'abc')", "3");
        a.eq("call_for_int(lambda x: 7, 'abc')", "7");
        a.fail(
            "call_for_int(noop(lambda x: x), 'abc')",
            "returned `\"abc\"` of type `string`, which is not a `int`",
        );
        // An error of the call itself is that error.
        a.fail(
            "call_for_int(noop(lambda x: fail('inside')), 'abc')",
            "inside",
        );
    }

    /// `typing.Callable[P, R]` takes every callable at runtime; `check_signature` is what
    /// refuses one whose own signature cannot be that.
    #[test]
    fn test_check_signature() {
        let mut a = Assert::new();
        a.globals_add(handle_globals);
        a.pass("def f(x: str) -> int:\n    return 1\ncheck_signature(noop(f))");
        a.pass("check_signature(noop(lambda x: x))");
        a.fail(
            "def f(x: list) -> int:\n    return 1\ncheck_signature(noop(f))",
            "does not match the expected signature `typing.Callable[[str], int]`",
        );
        a.fail(
            "def f(x: str, y: str) -> int:\n    return 1\ncheck_signature(noop(f))",
            "does not match the expected signature",
        );
        a.fail(
            "def f(x: str) -> str:\n    return x\ncheck_signature(noop(f))",
            "does not match the expected signature",
        );
    }
}
