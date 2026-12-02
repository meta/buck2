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

//! What a Starlark program can observe of a record type and of its instances, as assertions.
//!
//! [`check_record_type`] is run against record types that come to be in different ways. They
//! are the same to a Starlark program if it passes for each.

use crate::assert::Assert;

/// What holds of the record type and its instances, with the typechecker on.
const HOLDS: &str = r#"
r = Rec(host = "a")

# An instance.
assert_eq(type(r), "record")
assert_eq(repr(r), 'record[Rec](host="a", port=80)')
assert_eq(str(r), 'record[Rec](host="a", port=80)')
assert_eq(json.encode(r), '{"host":"a","port":80}')
assert_eq(r.host, "a")
assert_eq(r.port, 80)
assert_eq(getattr(r, "port"), 80)
assert_eq(getattr(r, "nope", 1), 1)
assert_eq(hasattr(r, "host"), True)
assert_eq(hasattr(r, "nope"), False)
assert_eq(dir(r), ["host", "port"])
assert_eq(bool(r), True)

# Equal by fields, and a key of a dict.
assert_eq(r, Rec(host = "a", port = 80))
assert_eq(r == Rec(host = "b"), False)
assert_eq(r == Rec(host = "a", port = 81), False)
assert_eq({r: 1}[Rec(host = "a")], 1)

# The type.
assert_eq(type(Rec), "function")
assert_eq(repr(Rec), "record(host=field(str), port=field(int, 80))")
assert_eq(Rec.type, "Rec")
assert_eq(dir(Rec), ["type"])
assert_eq(Rec == Rec, True)
assert_eq({Rec: 1}[Rec], 1)
assert_eq(isinstance(r, Rec), True)
assert_eq(isinstance(1, Rec), False)

def takes(x: Rec) -> Rec:
    return x

assert_eq(takes(r), r)

# Another name for the type does not rename it.
Alias = Rec
assert_eq(repr(Alias(host = "a")), 'record[Rec](host="a", port=80)')
assert_eq(Alias.type, "Rec")

# A record type with the same fields is another type.
Other = record(host = str, port = field(int, 80))
assert_eq(Other(host = "a") == r, False)
assert_eq(isinstance(Other(host = "a"), Rec), False)
"#;

/// Programs that fail when they run, and what the error says.
const FAILS: &[(&str, &str)] = &[
    (
        "Rec()",
        "Missing named-only parameter `host` for call to `Rec`",
    ),
    (
        "Rec(host = 'a', nope = 1)",
        "Found `nope` extra named parameter(s) for call to Rec",
    ),
    (
        "Rec('a')",
        "Missing named-only parameter `host` for call to `Rec`",
    ),
    (
        "Rec(host = 1)",
        "Value `1` of type `int` does not match the type annotation `str` for argument `host`",
    ),
    (
        "Rec(host = 'a', port = 'b')",
        "Value `b` of type `string` does not match the type annotation `int` for argument `port`",
    ),
    (
        "Rec(host = 'a').nope",
        "Object of type `record` has no attribute `nope`",
    ),
    (
        "r = Rec(host = 'a')\nr.host = 'b'",
        "Operation `.host=` not supported on type `record`",
    ),
    (
        "Rec(host = 'a') < Rec(host = 'b')",
        "Operation `compare` not supported for types `record` and `record`",
    ),
    ("len(Rec(host = 'a'))", "not supported on type `record`"),
    ("list(Rec(host = 'a'))", "typing.Iterable"),
    (
        "json.encode(Rec)",
        "Operation `serde::serialize` not supported on type `function`",
    ),
    (
        "Other = record(host = str, port = field(int, 80))\ndef takes(x: Rec): pass\ntakes(Other(host = 'a'))",
        "Value `record[Other](host=\"a\", port=80)` of type `record` does not match the type annotation `Rec` for argument `x`",
    ),
];

/// Programs that the typechecker refuses, and what the error says.
const DOES_NOT_TYPECHECK: &[(&str, &str)] = &[
    (
        "def f(x: Rec):\n    return x.nope",
        "The attribute `nope` is not available on the type `Rec`",
    ),
    (
        "def f():\n    return Rec(host = 1)",
        "Expected type `str` but got `int`",
    ),
    (
        "def f():\n    return Rec(host = 'a', nope = 1)",
        "Unexpected parameter named `nope`",
    ),
    (
        "def f():\n    return Rec()",
        "Missing required parameter `host`",
    ),
    (
        "Other = record(host = str, port = field(int, 80))\ndef takes(x: Rec): pass\ndef f():\n    takes(Other(host = 'a'))",
        "Expected type `Rec` but got `Other`",
    ),
];

/// Asserts what a Starlark program can observe of the record type `Rec`, whose fields are
/// `host`, a `str`, and `port`, an `int` that defaults to 80, and of its instances.
///
/// `scope` makes `Rec` available to an [`Assert`]'s programs, as a global or as a module to
/// load, and `prelude` is put before each program: the `load`, or the definition itself.
pub(crate) fn check_record_type(scope: impl Fn(&mut Assert), prelude: &str) {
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

const DEFINITION: &str = "Rec = record(host = str, port = field(int, 80))";

#[test]
fn test_record_type_of_the_module() {
    check_record_type(|_| (), DEFINITION);
}

#[test]
fn test_record_type_that_is_loaded() {
    check_record_type(
        |a| {
            a.module("rec", DEFINITION);
        },
        "load('rec', 'Rec')",
    );
}
