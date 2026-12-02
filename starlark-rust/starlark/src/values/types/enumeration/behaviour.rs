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

//! What a Starlark program can observe of an enum type and of its values, as assertions.
//!
//! [`check_enum_type`] is run against enum types that come to be in different ways. They are
//! the same to a Starlark program if it passes for each.

use crate::assert::Assert;

/// What holds of the enum type and its values, with the typechecker on.
const HOLDS: &str = r#"
c = Color("red")

# A value.
assert_eq(type(c), "enum")
assert_eq(repr(c), 'Color("red")')
assert_eq(str(c), 'Color("red")')
assert_eq(json.encode(c), '"red"')
assert_eq(c.value, "red")
assert_eq(c.index, 0)
assert_eq(Color("green").index, 1)
assert_eq(dir(c), ["index", "value"])
assert_eq(bool(c), True)

# Equal to itself only, and a key of a dict.
assert_eq(c == Color("red"), True)
assert_eq(c == Color("green"), False)
assert_eq(c == "red", False)
assert_eq({c: 1}[Color("red")], 1)

# The type.
assert_eq(type(Color), "function")
assert_eq(repr(Color), 'enum("red", "green")')
assert_eq(Color.type, "Color")
assert_eq(dir(Color), ["green", "red", "type", "values"])
assert_eq(Color.red, c)
assert_eq(len(Color), 2)
assert_eq(Color[0], c)
assert_eq(Color[-1], Color("green"))
assert_eq([x for x in Color], [Color("red"), Color("green")])
assert_eq(Color.values(), ["red", "green"])
assert_eq(Color == Color, True)
assert_eq({Color: 1}[Color], 1)
assert_eq(isinstance(c, Color), True)
assert_eq(isinstance("red", Color), False)

def takes(x: Color) -> Color:
    return x

assert_eq(takes(c), c)

# Another name for the type does not rename it.
Alias = Color
assert_eq(repr(Alias("red")), 'Color("red")')
assert_eq(Alias.type, "Color")

# An enum type with the same elements is another type.
Other = enum("red", "green")
assert_eq(Other("red") == c, False)
assert_eq(isinstance(Other("red"), Color), False)
assert_eq({c: 1}.get(Other("red")), None)
"#;

/// Programs that fail when they run, and what the error says.
const FAILS: &[(&str, &str)] = &[
    (
        "Color('blue')",
        "Unknown enum element `blue`, given to `enum(\"red\", \"green\")`",
    ),
    (
        "Color()",
        "Wrong number of positional arguments, expected 1, got 0",
    ),
    (
        "Color(value = 'red')",
        "Found `value` extra named parameter(s) for call to function",
    ),
    (
        "Color.blue",
        "Object of type `function` has no attribute `blue`",
    ),
    ("Color[2]", "Index `2` is out of bound"),
    (
        "Color('red').nope",
        "Object of type `enum` has no attribute `nope`",
    ),
    (
        "Color('red') < Color('green')",
        "Operation `compare` not supported for types `enum` and `enum`",
    ),
    (
        "json.encode(Color)",
        "Operation `serde::serialize` not supported on type `function`",
    ),
    (
        "Other = enum('red', 'green')\ndef takes(x: Color): pass\ntakes(Other('red'))",
        "Value `Other(\"red\")` of type `enum` does not match the type annotation `Color` for argument `x`",
    ),
];

/// Programs that the typechecker refuses, and what the error says.
const DOES_NOT_TYPECHECK: &[(&str, &str)] = &[
    (
        "def f(x: Color):\n    return x.nope",
        "The attribute `nope` is not available on the type `Color`",
    ),
    (
        "def f():\n    return Color.blue",
        "The attribute `blue` is not available on the type `enum[Color]`",
    ),
    (
        "Other = enum('red', 'green')\ndef takes(x: Color): pass\ndef f():\n    takes(Other('red'))",
        "Expected type `Color` but got `Other`",
    ),
];

/// Asserts what a Starlark program can observe of the enum type `Color`, whose elements are
/// `"red"` and `"green"`, and of its values.
///
/// `scope` makes `Color` available to an [`Assert`]'s programs, as a global or as a module
/// to load, and `prelude` is put before each program: the `load`, or the definition itself.
pub(crate) fn check_enum_type(scope: impl Fn(&mut Assert), prelude: &str) {
    let mut typechecked = Assert::new();
    scope(&mut typechecked);
    typechecked.pass(&format!("{prelude}\n{HOLDS}"));
    for (program, error) in DOES_NOT_TYPECHECK {
        typechecked.fail(&format!("{prelude}\n{program}"), error);
    }

    let mut run = Assert::new();
    run.disable_static_typechecking();
    scope(&mut run);
    for (program, error) in FAILS {
        run.fail(&format!("{prelude}\n{program}"), error);
    }
}

const DEFINITION: &str = "Color = enum('red', 'green')";

#[test]
fn test_enum_type_of_the_module() {
    check_enum_type(|_| (), DEFINITION);
}

#[test]
fn test_enum_type_that_is_loaded() {
    check_enum_type(
        |a| {
            a.module("color", DEFINITION);
        },
        "load('color', 'Color')",
    );
}
