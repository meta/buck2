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

use allocative::Allocative;
use starlark_derive::NoSerialize;
use starlark_derive::ProvidesStaticType;
use starlark_derive::StarlarkPagablePanic;
use starlark_derive::starlark_value;

use crate as starlark;
use crate::typing::Ty;
use crate::typing::TyBasic;
use crate::values::StarlarkValue;
use crate::values::StringValue;
use crate::values::Value;

/// Type of type.
#[doc(hidden)]
#[derive(
    Debug,
    derive_more::Display,
    Allocative,
    ProvidesStaticType,
    NoSerialize,
    StarlarkPagablePanic
)]
#[display("type")]
#[allow(clippy::empty_enums)]
pub enum AbstractType {}

#[starlark_value(type = "type")]
impl<'v> StarlarkValue<'v> for AbstractType {
    /// [type](
    /// https://github.com/bazelbuild/starlark/blob/master/spec.md#type
    /// ): returns a string describing the type of its operand.
    ///
    /// ```
    /// # starlark::assert::all_true(r#"
    /// type(None)              == "NoneType"
    /// type(0)                 == "int"
    /// type(1)                 == "int"
    /// type(())                == "tuple"
    /// type("hello")           == "string"
    /// # "#);
    /// ```
    #[starlark(constructor, speculative_exec_safe)]
    fn r#type(#[starlark(require = pos)] a: Value) -> anyhow::Result<StringValue<'v>> {
        Ok(a.get_type_value().at())
    }

    fn starlark_type_repr() -> Ty {
        Ty::basic(TyBasic::Type)
    }

    fn eval_type(this: &Self) -> Option<Ty> {
        // This is unreachable, but this function is needed
        // so `TyStarlarkValue` could think this is a type".
        match *this {}
    }
}

#[cfg(test)]
mod tests {
    use crate::assert;

    #[test]
    fn test_isinstance() {
        assert::is_true("isinstance(int, type)");
        assert::is_false("isinstance(1, type)");
        assert::is_true("isinstance(list[str], type)");
        assert::is_true("isinstance(eval_type(list), type)");
    }

    /// What a program sees of the global that names a type with a constructor.
    #[test]
    fn test_global_of_a_type_with_a_constructor() {
        assert::eq("'type'", "type(str)");
        assert::eq("'type'", "type(list)");
        assert::fail("str + 1", "not supported for types `type` and `int`");
        assert::is_true("hasattr(str, 'type')");
        assert::eq("'string'", "str.type");
        assert::eq("['type']", "dir(str)");
        assert::eq("'str'", "repr(str)");
        assert::eq("'list'", "str(list)");
        assert::is_true("str == str");
        assert::is_false("str == list");
        assert::is_false("str == len");
        assert::eq("1", "{str: 1}[str]");
        assert::is_true("isinstance(str, type)");
        assert::eq("'list[int]'", "repr(list[int])");
        assert::eq("'int | str'", "repr(int | str)");
        assert::eq("'str'", "repr(eval_type(str))");
        assert::eq("'1'", "f = str\nf(1)");
        assert::is_true("bool(str)");
    }

    /// A function is not a type anywhere a type is written.
    #[test]
    fn test_function_is_not_a_type() {
        assert::is_false("isinstance(len, type)");
        assert::is_false("hasattr(len, 'type')");
        assert::eq("[]", "dir(len)");
        assert::fail(
            "len.type",
            "Object of type `function` has no attribute `type`",
        );
        assert::fail(
            "eval_type(len)",
            "expected `type`, actual `function (repr: len)`",
        );
        assert::fail(
            "len | int",
            "Operation `|` not supported for types `function` and `type`",
        );
        assert::fail(
            "len[int]",
            "Operation `[]` not supported for types `function` and `type`",
        );
        assert::fail(
            "def f(x: len): pass",
            "Type `len` is not a valid type annotation",
        );
        assert::fail(
            "isinstance(1, len)",
            "expected `type`, actual `function (repr: len)`",
        );
    }

    /// A record type and an enum type that have no name: they were never assigned to a
    /// global.
    #[test]
    fn test_record_and_enum_types_without_a_name() {
        assert::is_true("isinstance([record(a = int)][0], type)");
        assert::is_true("isinstance([enum('a', 'b')][0], type)");
        assert::fail(
            "eval_type([record(a = int)][0])",
            "Type `record(a=field(int))` is not a valid type annotation",
        );
        assert::fail(
            "eval_type([enum('a', 'b')][0])",
            "Type `enum(\"a\", \"b\")` is not a valid type annotation",
        );
        assert::fail(
            "isinstance(1, [record(a = int)][0])",
            "Type `record(a=field(int))` is not a valid type annotation",
        );
        assert::fail(
            "list[[enum('a', 'b')][0]]",
            "Type `enum(\"a\", \"b\")` is not a valid type annotation",
        );
    }

    /// Two record types that are made at one call site are one type under two names: a record
    /// type is told by its id, which is the call site's.
    #[test]
    fn test_record_types_made_at_one_call_site() {
        assert::pass(
            r#"
def make():
    return record(a = int)

A = make()
B = make()
assert_eq("A", repr(eval_type(A)))
assert_eq("B", repr(eval_type(B)))
assert_eq(eval_type(A), eval_type(B))
# The two are equal and do not hash alike.
assert_false(eval_type(B) in {eval_type(A): 1})
"#,
        );
    }

    /// What a type object answers to `[]`.
    #[test]
    fn test_type_parameters() {
        assert::eq("'list[int]'", "repr(list[int])");
        assert::eq("'set[int]'", "repr(set[int])");
        assert::eq("'(int,)'", "repr(tuple[int])");
        assert::eq("'(int, str)'", "repr(tuple[int, str])");
        assert::eq("'tuple[int, ...]'", "repr(tuple[int, ...])");
        assert::eq("'dict[str, int]'", "repr(dict[str, int])");
        assert::fail("str[int]", "Type `str` does not support type parameters");
        assert::fail("dict[int]", "Type `dict` takes 2 type parameters, not 1");
        assert::fail(
            "list[int, str]",
            "Type `list` takes 1 type parameter, not 2",
        );
        assert::fail(
            "str[int, str]",
            "Type `str` does not support type parameters",
        );
    }

    #[test]
    fn test_pass() {
        assert::pass(
            r#"
def accepts_type(t: type):
    pass

def test():
    accepts_type(int)
    accepts_type(list[str])
    accepts_type(None | int)

test()
"#,
        );
    }

    #[test]
    fn test_fail_compile_time() {
        assert::fail(
            r#"
def accepts_type(t: type):
    pass

def test():
    accepts_type(1)
"#,
            "Expected type `type` but got `int`",
        );
    }
}
