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

use either::Either;
use starlark_derive::starlark_module;

use crate as starlark;
use crate::assert;
use crate::assert::Assert;
use crate::docs::DocModule;
use crate::docs::multipage::DocModuleInfo;
use crate::docs::multipage::render_markdown_multipage;
use crate::environment::GlobalsBuilder;
use crate::values::ValueOf;
use crate::values::enumeration::Enum;
use crate::values::enumeration::EnumValue;
use crate::values::enumeration::behaviour::check_enum_type;

/// What `Color = enum("red", "green")` is in Starlark.
#[derive(Enum, Clone, Copy, PartialEq, Debug)]
enum Color {
    Red,
    Green,
}

/// An enum whose elements are not all the names of its variants.
#[derive(Enum, Clone, Copy, PartialEq, Debug)]
enum TraversalOrder {
    PreOrder,
    #[enumeration(value = "BFS")]
    BreadthFirst,
}

#[starlark_module]
fn color_functions(globals: &mut GlobalsBuilder) {
    fn other_color(#[starlark(default = Color::Red)] color: Color) -> anyhow::Result<Color> {
        Ok(match color {
            Color::Red => Color::Green,
            Color::Green => Color::Red,
        })
    }

    fn takes_color<'v>(color: ValueOf<'v, Color>) -> anyhow::Result<&'static str> {
        Ok(match color.get() {
            Color::Red => "it is red",
            Color::Green => "it is green",
        })
    }

    /// A declared enum is an arm of a union next to the type of every enum value. A `Color`
    /// is of both, and goes to the arm that comes first.
    fn which_enum<'v>(
        value: Either<Color, ValueOf<'v, EnumValue<'v>>>,
    ) -> anyhow::Result<&'static str> {
        Ok(match value {
            Either::Left(_) => "Color",
            Either::Right(_) => "enum",
        })
    }
}

fn color_globals(globals: &mut GlobalsBuilder) {
    globals.enum_type::<Color>();
    globals.enum_type::<TraversalOrder>();
    color_functions(globals);
}

/// An enum type that is derived is to a Starlark program what one made by `enum(..)` is.
#[test]
fn test_enum_type_that_is_derived() {
    check_enum_type(|a| a.globals_add(color_globals), "");
}

/// A variant is the value that the type's constructor gives, and a value is read as its
/// variant.
#[test]
fn test_variants_are_values() {
    let mut a = Assert::new();
    a.globals_add(color_globals);
    a.pass(
        r#"
assert_eq(other_color(Color("red")), Color("green"))
assert_eq(other_color(Color.green), Color.red)
assert_eq(other_color(), Color("green"))
assert_eq(takes_color(Color("green")), "it is green")
assert_eq(which_enum(Color("red")), "Color")
Other = enum("red", "green")
assert_eq(which_enum(Other("red")), "enum")

assert_eq(TraversalOrder.values(), ["pre_order", "BFS"])
"#,
    );
    a.fail(
        "def f():\n    other_color('red')",
        "Expected type `Color` but got `str`",
    );
    a.disable_static_typechecking();
    a.fail(
        "Other = enum('red', 'green')\nother_color(Other('red'))",
        "Type of parameter `color` doesn't match, expected `Color`, actual `enum (repr: Other(\"red\"))`",
    );
}

/// An enum type that is derived is documented as one made by `enum(..)` is.
#[test]
fn test_documentation_of_an_enum_type_that_is_derived() {
    fn page_of_color(module: &DocModule) -> String {
        render_markdown_multipage(
            vec![DocModuleInfo {
                module,
                name: "module".to_owned(),
                page_path: "".to_owned(),
            }],
            None,
            false,
        )
        .remove("Color")
        .expect("an enum type has a page")
    }

    let derived = GlobalsBuilder::new()
        .with(|globals| globals.enum_type::<Color>())
        .build()
        .documentation();
    let made = assert::pass_module("Color = enum('red', 'green')").documentation();
    assert_eq!(page_of_color(&derived), page_of_color(&made));
}
