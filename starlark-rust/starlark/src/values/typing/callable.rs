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

use std::fmt::Debug;
use std::marker::PhantomData;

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
use crate::values::Allocator;
use crate::values::FrozenAllocator;
use crate::values::Heap;
use crate::values::StarlarkValue;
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

/// `typing.Callable[P, R]`, a type expression: a value of it is a
/// `ValueOf<'v, StarlarkCallable<'v, P, R>>`, which [invokes](ValueOf::invoke) it.
///
/// The check is that the value can be called. `P` and `R` are what a signature shows and what
/// the typechecker holds a caller to; at runtime nothing has compared them with the callable
/// until [`check_signature`](ValueOf::check_signature) is asked to.
pub struct StarlarkCallable<
    'v,
    P: StarlarkCallableParamSpec = StarlarkCallableParamAny,
    R: StarlarkTypeExpr<'static> = Value<'static>,
>(PhantomData<(&'v (), fn() -> (P, R))>);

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

impl<'v, P: StarlarkCallableParamSpec, R: StarlarkTypeExpr<'static>> StarlarkTypeExpr<'v>
    for StarlarkCallable<'v, P, R>
{
    /// The handle, which is what is invoked.
    type Get = ValueOf<'v, Self>;

    fn starlark_type_repr() -> Ty {
        Ty::callable(P::params(), R::starlark_type_repr())
    }

    fn get(value: Value<'v>) -> Option<Self::Get> {
        value
            .vtable()
            .starlark_value
            .ty
            .HAS_invoke
            .then(|| ValueOf::new_unchecked(value))
    }
}

impl<'v, P: StarlarkCallableParamSpec, R: StarlarkTypeExpr<'static>> StarlarkTypeExprStable<'v>
    for StarlarkCallable<'v, P, R>
{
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

#[derive(thiserror::Error, Debug)]
#[error("Callable of type `{actual}` does not match the expected signature `{expected}`")]
struct CallableSignatureMismatch {
    expected: Ty,
    actual: Ty,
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
        fn accept_f<'v>(
            #[starlark(require=pos)] _x: ValueOf<
                'v,
                StarlarkCallable<'v, (StarlarkStr,), IntView<'static>>,
            >,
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
            fn accept_f<'v>(
                #[starlark(require=pos)] f: ValueOf<'v, StarlarkCallable<'v, (), NoneType>>,
            ) -> starlark::Result<NoneType> {
                f.check_signature()?;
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
