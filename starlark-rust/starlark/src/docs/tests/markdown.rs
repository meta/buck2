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
use derive_more::Display;
use itertools::Itertools;
use serde::Serialize;
use starlark::starlark_simple_value;
use starlark_derive::NoSerialize;
use starlark_derive::StarlarkPagable;
use starlark_derive::starlark_module;
use starlark_derive::starlark_value;
use starlark_syntax::golden_test_template::golden_test_template;

use crate as starlark;
use crate::any::ProvidesStaticType;
use crate::assert;
use crate::docs::DocItem;
use crate::docs::DocMember;
use crate::docs::DocType;
use crate::docs::markdown::render_doc_item_no_link;
use crate::docs::multipage::DocModuleInfo;
use crate::docs::multipage::render_markdown_multipage;
use crate::environment::Globals;
use crate::environment::GlobalsBuilder;
use crate::values::Absent;
use crate::values::EmptyList;
use crate::values::Heap;
use crate::values::StarlarkValue;
use crate::values::Value;
use crate::values::ValueOf;
use crate::values::dict::StarlarkDict;
use crate::values::list::StarlarkList;
use crate::values::none::NoneType;
use crate::values::string::StarlarkStr;
use crate::values::tuple::StarlarkTuple;
use crate::values::types::int::view::IntView;

fn docs_golden_test(test_file_name: &str, doc: DocItem) -> String {
    assert!(test_file_name.ends_with(".golden.md"));
    assert!(!test_file_name.contains('/'));

    let output = render_doc_item_no_link("name", &doc);

    golden_test_template(&format!("src/docs/tests/golden/{test_file_name}"), &output);

    output
}

const STARLARK_CODE: &str = r#"
"""
This is the summary of the module's docs

Some extra details can go here,
    and indentation is kept as expected
"""

def f1(a, b: str, c: int = 5, *, d: str = "some string", **kwargs) -> list[str]:
    """
    Summary line goes here

    Args:
        a: The docs for a
        b: The docs for b
        c: The docs for c, but these
           go onto two lines
        **kwargs: Docs for the keyword args

    Returns:
        A string repr of the args
    """
    return [str((a, b, c, d, repr(kwargs)))]

def f2(a, *args: list[str]):
    """
    This is a function with *args, and no return type

    Args:
        *args: Only doc this arg
    """
    return None

def f3(a: str) -> str:
    return a

def f4(a: str) -> str:
    """ This is a docstring with no 'Args:' section """
    return a

# Not public, so shouldn't show up
def _do_not_export():
    pass
"#;

#[derive(
    Debug,
    derive_more::Display,
    ProvidesStaticType,
    Allocative,
    NoSerialize,
    StarlarkPagable
)]
#[display("magic")]
struct Magic;

starlark_simple_value!(Magic);

#[starlark_value(type = "magic")]
impl<'v> StarlarkValue<'v> for Magic {
    /// A function with only positional arguments.
    ///
    /// And a slightly longer description. With some example code:
    ///
    /// ```python
    /// Magic(1)
    /// ```
    ///
    /// And some assertions:
    ///
    /// ```rust
    /// # starlark::assert::all_true(r#"
    /// 1 == 1
    /// # "#);
    /// ```
    #[starlark(constructor)]
    fn Magic(
        #[starlark(require = pos)] a1: i32,
        #[starlark(require = pos, default = Absent)] a2: Option<i32>,
        #[starlark(require = pos, default = 1)] step: i32,
    ) -> anyhow::Result<String> {
        let _ = (a1, a2, step);
        Ok("func3".to_owned())
    }
}

/// These are where the module docs go
#[starlark_module]
fn module(builder: &mut GlobalsBuilder) {
    const MAGIC: i32 = 42;

    /// Docs for func1
    ///
    /// # Arguments
    ///     * `foo`: Docs for foo
    ///
    /// # Returns
    /// The string 'func1'
    fn func1(foo: &str) -> anyhow::Result<String> {
        let _ignore = foo;
        Ok("func1".to_owned())
    }

    fn func2() -> anyhow::Result<String> {
        Ok("func2".to_owned())
    }

    fn with_defaults<'v>(
        #[starlark(default = EmptyList)] explicit_default: ValueOf<
            'v,
            StarlarkList<'v, StarlarkStr>,
        >,
        #[starlark(default = Absent)] hidden_default: Option<
            ValueOf<'v, StarlarkList<'v, StarlarkStr>>,
        >,
        #[starlark(default = "my_default")] string_default: &str,
    ) -> anyhow::Result<NoneType> {
        let _unused = (explicit_default, hidden_default, string_default);
        Ok(NoneType)
    }

    fn pos_either_named<'v>(
        #[starlark(require = pos)] a: i32,
        b: i32,
        #[starlark(require = named)] c: i32,
        #[starlark(require = named, default = 0, doc_hidden)] undocumented: i32,
        heap: Heap<'v>,
    ) -> anyhow::Result<ValueOf<'v, Magic>> {
        let _unused = (a, b, c, undocumented);
        Ok(ValueOf::alloc(heap, Magic))
    }

    builder.type_symbol::<Magic>();
    builder.type_symbol_as::<Obj>("Obj");
}

#[starlark_module]
fn submodule(builder: &mut GlobalsBuilder) {
    fn notypes<'v>(a: Value<'v>) -> anyhow::Result<Value<'v>> {
        Ok(a)
    }

    fn starlark_args<'v>(
        #[starlark(args)] args: ValueOf<'v, StarlarkTuple<'v, StarlarkStr>>,
    ) -> anyhow::Result<NoneType> {
        let _ignore = args;
        Ok(NoneType)
    }

    fn starlark_kwargs<'v>(
        #[starlark(kwargs)] kwargs: ValueOf<'v, StarlarkDict<'v, StarlarkStr, IntView<'v>>>,
    ) -> anyhow::Result<NoneType> {
        let _ignore = kwargs;
        Ok(NoneType)
    }

    fn new_obj<'v>(heap: Heap<'v>) -> anyhow::Result<ValueOf<'v, Obj>> {
        Ok(ValueOf::alloc(heap, Obj))
    }
}

fn get_globals() -> Globals {
    GlobalsBuilder::new()
        .with(module)
        .with_namespace("submod", submodule)
        .build()
}

#[derive(
    ProvidesStaticType,
    Debug,
    Display,
    Allocative,
    Serialize,
    StarlarkPagable
)]
#[display("obj")]
struct Obj;

starlark_simple_value!(Obj);

/// These are where the module docs go
#[starlark_value(type = "obj")]
impl<'v> StarlarkValue<'v> for Obj {
    /// Docs for attr1
    #[starlark(attribute)]
    fn attr1(this: &Obj) -> starlark::Result<String> {
        Ok("attr1".to_owned())
    }

    #[starlark(attribute)]
    fn attr2(this: &Obj) -> starlark::Result<String> {
        Ok("attr2".to_owned())
    }

    /// Docs for func1
    ///
    /// # Arguments
    ///     * `foo`: Docs for foo
    ///
    /// # Returns
    /// The string 'func1'
    #[starlark(method)]
    fn func1(this: &Obj, foo: &str) -> anyhow::Result<String> {
        let _ignore = (this, foo);
        Ok("func1".to_owned())
    }

    #[starlark(method)]
    fn func2(this: &Obj) -> anyhow::Result<String> {
        let _ = this;
        Ok("func2".to_owned())
    }

    /// Needs to be escaped when rendered in markdown.
    #[starlark(method)]
    fn __exported__(this: &Obj) -> anyhow::Result<NoneType> {
        let _ = this;
        Ok(NoneType)
    }
}

#[test]
fn golden_docs_starlark() {
    let res = docs_golden_test(
        "starlark.golden.md",
        DocItem::Module(assert::pass_module(STARLARK_CODE).documentation()),
    );
    assert!(!res.contains("_do_not_export"));
}

const RECORD_AND_ENUM_CODE: &str = r#"
"""
A module that makes a record type and an enum type.
"""

IpAddress = record(host = str, port = field(int, 80))

Color = enum("red", "green")

def connect(to: IpAddress, color: Color) -> None:
    pass
"#;

/// The pages of a module that makes a record type and an enum type.
#[test]
fn golden_docs_record_and_enum() {
    let module = assert::pass_module(RECORD_AND_ENUM_CODE).documentation();
    let pages = render_markdown_multipage(
        vec![DocModuleInfo {
            module: &module,
            name: "module".to_owned(),
            page_path: "".to_owned(),
        }],
        None,
        false,
    );
    assert_eq!(
        vec!["", "Color", "IpAddress"],
        pages.keys().sorted().collect::<Vec<_>>()
    );
    for (path, page) in pages {
        let path = if path.is_empty() { "module" } else { &path };
        golden_test_template(
            &format!("src/docs/tests/golden/record_and_enum/{path}.golden.md"),
            &page,
        );
    }
}

#[test]
fn native_docs_module() {
    let res = docs_golden_test(
        "native.golden.md",
        DocItem::Module(get_globals().documentation()),
    );
    assert!(!res.contains("starlark::assert::all_true"));
    assert!(res.contains(r#"string_default: str = "my_default"#));
}

#[test]
fn doc_hidden_param_is_accepted_but_undocumented() {
    let mut a = assert::Assert::new();
    a.globals(get_globals());
    a.pass("pos_either_named(1, 2, c = 3, undocumented = 4)");

    let docs = get_globals().documentation();
    let Some(DocItem::Member(DocMember::Function(f))) = docs.members.get("pos_either_named") else {
        panic!("`pos_either_named` should be documented as a function");
    };
    assert!(f.params.doc_params().all(|p| p.name != "undocumented"));
}

fn test_globals_docs_render(with_linked_type: bool, render_signature_at_bottom: bool) {
    let global = get_globals().documentation();
    let modules_info = DocModuleInfo {
        module: &global,
        name: "globals".to_owned(),
        page_path: "".to_owned(),
    };
    fn linked_ty_mapper(path: &str, type_name: &str) -> String {
        format!("<a to=\"/path/to/{path}\">{type_name}</a>")
    }
    let linked_ty_mapper: Option<fn(&str, &str) -> String> = if with_linked_type {
        Some(linked_ty_mapper)
    } else {
        None
    };
    let res = render_markdown_multipage(
        vec![modules_info],
        linked_ty_mapper,
        render_signature_at_bottom,
    );
    let subfolder_name = match (with_linked_type, render_signature_at_bottom) {
        (true, true) => "multipage_linked_type_and_render_signature_at_bottom",
        (true, false) => "multipage_linked_type",
        (false, true) => "multipage_render_signature_at_bottom",
        (false, false) => "multipage",
    };
    let expected_keys = vec!["", "Magic", "Obj", "submod"];
    assert_eq!(&res.keys().sorted().collect::<Vec<_>>(), &expected_keys);
    for (k, v) in res {
        let k = if k.is_empty() { "globals" } else { &k };
        golden_test_template(
            &format!("src/docs/tests/golden/{subfolder_name}/{k}.golden.md"),
            &v,
        );
    }
}

#[test]
fn globals_render_default() {
    test_globals_docs_render(false, false);
}

#[test]
fn globals_render_default_with_linked_type() {
    test_globals_docs_render(true, false);
}

#[test]
fn globals_render_signature_at_bottom() {
    test_globals_docs_render(false, true);
}

#[test]
fn globals_render_signature_at_bottom_with_linked_type() {
    test_globals_docs_render(true, true);
}

/// An item rendered alone that is a type is headed "`name` type", and its constructor is
/// printed with the type's name.
#[test]
fn constructor_of_a_type_rendered_alone_has_the_name_of_the_type() {
    let docs = get_globals().get("Magic").unwrap().documentation();
    let res = render_doc_item_no_link("Magic", &docs);
    assert!(res.starts_with("# `Magic` type"), "{res}");
    assert!(res.contains("def Magic("), "{res}");
}

#[test]
fn golden_docs_object() {
    let docs = DocType::from_starlark_value::<Obj>();
    let res = docs_golden_test("object.golden.md", DocItem::Type(docs));

    assert!(res.contains(r#"name.__exported__"#));
}
