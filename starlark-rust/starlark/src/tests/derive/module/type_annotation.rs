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

use allocative::Allocative;
use starlark_derive::NoSerialize;
use starlark_derive::ProvidesStaticType;
use starlark_derive::StarlarkPagable;
use starlark_derive::starlark_value;

use crate as starlark;
use crate::assert::Assert;
use crate::environment::GlobalsBuilder;
use crate::typing::Ty;
use crate::values::StarlarkValue;
use crate::values::types::type_object::CallableTypeObject;

#[derive(
    Debug,
    derive_more::Display,
    ProvidesStaticType,
    NoSerialize,
    Allocative,
    StarlarkPagable
)]
#[display("foo")]
struct Foo;

#[starlark_value(type = "Foo")]
impl<'v> StarlarkValue<'v> for Foo {
    #[starlark(constructor)]
    fn foo() -> anyhow::Result<Self> {
        Ok(Foo)
    }
}

fn type_annotation_functions(globals: &mut GlobalsBuilder) {
    globals.type_symbol::<Foo>();
}

/// Guard against a future type constructor silently regressing.
///
/// The type object of a type with a constructor has a runtime `.type` attribute. Nothing in
/// the type system enforces that a constructor's `TyCustomFunctionImpl` also reports
/// `is_type()`, and getting that wrong is invisible until someone writes `X.type` inside a
/// `def`. This walks every global and checks the two agree, so adding a constructor with a
/// `ty_custom_function` that does not override `is_type()` fails here rather than in a
/// user's build file.
#[test]
fn test_every_type_object_has_a_typecheckable_type_attr() {
    let globals = GlobalsBuilder::extended().build();
    let mut checked = Vec::new();
    for (name, value) in globals.iter() {
        if value.value().downcast_ref::<CallableTypeObject>().is_none() {
            continue;
        }
        // `.type` works at runtime for this global, so it must typecheck too.
        let a = Assert::new();
        a.pass(&format!("def _f():\n    return {name}.type\n"));
        checked.push(name.to_owned());
    }
    // If this trips, the walk stopped finding type objects and is no longer guarding
    // anything.
    assert!(
        checked.len() >= 4,
        "expected to find several type objects, found {checked:?}"
    );
}

/// What the type of a function prints as, for the four functions whose call is checked by a
/// rule of their own and for one checked by its signature, and where each is among the
/// alternatives of a union.
#[test]
fn test_function_types_print_and_their_place_in_a_union() {
    let globals = GlobalsBuilder::extended().build();
    let ty = |name: &str| {
        let (_name, value) = globals
            .iter()
            .find(|(global, _value)| *global == name)
            .unwrap();
        Ty::of_value(value.value())
    };
    let functions = ["zip", "list", "struct", "namespace", "len"].map(ty);
    let printed: Vec<String> = functions.iter().map(Ty::to_string).collect();
    assert_eq!(
        vec![
            "def(*args: typing.Iterable) -> list",
            "def(_: typing.Iterable = ..., /) -> list",
            "def(**kwargs: typing.Any) -> struct(..)",
            "def(**kwargs: typing.Any) -> namespace(..)",
            "def(_: typing.Any, /) -> int",
        ],
        printed
    );
    let [zip, list, struct_, namespace, len] = functions;
    let union = Ty::unions(vec![struct_, namespace, list, len, zip]);
    assert_eq!(
        "def(*args: typing.Iterable) -> list \
         | def(_: typing.Any, /) -> int \
         | def(_: typing.Iterable = ..., /) -> list \
         | def(**kwargs: typing.Any) -> namespace(..) \
         | def(**kwargs: typing.Any) -> struct(..)",
        union.to_string()
    );
}

#[test]
fn test_type_annotation() {
    let mut a = Assert::new();
    a.globals_add(type_annotation_functions);
    a.eq("'Foo'", "foo.type");
    // Same, but from inside a `def`, which is statically typechecked.
    a.eq("'Foo'", "def f():\n    return foo.type\nf()");
}

/// `.type` must resolve for every global that is a type constructor, not just
/// those backed by `TyFunction`. `struct` and `namespace` have hand-written
/// `TyCustomFunctionImpl`s, so they need `is_type()` overridden to match.
#[test]
fn test_type_attr_on_hand_written_type_constructors() {
    let a = Assert::new();
    a.eq("'struct'", "def f():\n    return struct.type\nf()");
    a.eq("'namespace'", "def f():\n    return namespace.type\nf()");
    a.eq("'list'", "def f():\n    return list.type\nf()");
}
