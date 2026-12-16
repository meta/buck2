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

// What `#[derive(Record)]` writes into a crate has no `unsafe` in it.
#![forbid(unsafe_code)]

use either::Either;
use starlark_derive::starlark_module;

use crate as starlark;
use crate::assert;
use crate::assert::Assert;
use crate::docs::DocModule;
use crate::docs::multipage::DocModuleInfo;
use crate::docs::multipage::render_markdown_multipage;
use crate::environment::GlobalsBuilder;
use crate::values::FrozenHeapName;
use crate::values::Heap;
use crate::values::OwnedFrozen;
use crate::values::Value;
use crate::values::ValueOf;
use crate::values::int::IntView;
use crate::values::record::Record;
use crate::values::record::behaviour::check_record_type;
use crate::values::string::StarlarkStr;

/// What `Rec = record(host = str, port = field(int, 80))` is in Starlark.
#[derive(Record)]
struct Rec<'v> {
    host: ValueOf<'v, StarlarkStr>,
    #[record(default = 80)]
    port: ValueOf<'v, IntView<'v>>,
}

#[starlark_module]
fn rec_functions(globals: &mut GlobalsBuilder) {
    fn make_rec<'v>(
        host: ValueOf<'v, StarlarkStr>,
        port: ValueOf<'v, IntView<'v>>,
    ) -> anyhow::Result<Rec<'v>> {
        Ok(Rec { host, port })
    }

    fn takes_rec<'v>(rec: ValueOf<'v, Rec<'v>>) -> anyhow::Result<ValueOf<'v, Rec<'v>>> {
        Ok(rec)
    }

    /// Reads the fields of a record that is a parameter.
    fn rec_url<'v>(rec: Rec<'v>) -> anyhow::Result<String> {
        Ok(format!(
            "{}:{}",
            rec.host.get().as_str(),
            rec.port.to_value()
        ))
    }

    /// Reads a field of a record that is held as a handle.
    fn rec_host<'v>(rec: ValueOf<'v, Rec<'v>>) -> anyhow::Result<ValueOf<'v, StarlarkStr>> {
        Ok(rec.get().host)
    }

    /// A declared record is an arm of a union next to the type of every record. A `Rec` is of
    /// both, and goes to the arm that comes first.
    fn which_record<'v>(
        record: Either<ValueOf<'v, Rec<'v>>, ValueOf<'v, Record<'v>>>,
    ) -> anyhow::Result<&'static str> {
        Ok(match record {
            Either::Left(_) => "Rec",
            Either::Right(_) => "record",
        })
    }
}

fn rec_globals(globals: &mut GlobalsBuilder) {
    globals.record_type::<Rec>();
    rec_functions(globals);
}

/// A record type that is derived is to a Starlark program what one made by `record(..)` is.
#[test]
fn test_record_type_that_is_derived() {
    check_record_type(|a| a.globals_add(rec_globals), "");
}

/// A record that Rust allocates is one that the type's constructor could have made.
#[test]
fn test_record_that_rust_allocates() {
    let mut a = Assert::new();
    a.globals_add(rec_globals);
    a.pass(
        r#"
r = make_rec("a", 81)
assert_eq(r, Rec(host = "a", port = 81))
assert_eq(repr(r), 'record[Rec](host="a", port=81)')
assert_eq(isinstance(r, Rec), True)
assert_eq(r.port, 81)

def takes(x: Rec) -> Rec:
    return x

assert_eq(takes(r), r)
assert_eq(takes_rec(Rec(host = "a")), make_rec("a", 80))
assert_eq(which_record(r), "Rec")
Other = record(host = str)
assert_eq(which_record(Other(host = "a")), "record")
"#,
    );

    let frozen: OwnedFrozen<Value<'static>> =
        OwnedFrozen::build(FrozenHeapName::user("test_record_derive"), |heap| {
            heap.alloc(Rec {
                host: ValueOf::alloc_frozen(heap, "a"),
                port: ValueOf::alloc_frozen(heap, 81),
            })
            .to_value()
        });
    Heap::temp(|heap| {
        let allocated = heap.alloc(Rec {
            host: ValueOf::alloc(heap, "a"),
            port: ValueOf::alloc(heap, 81),
        });
        let frozen = frozen.add_to_heap(heap);
        assert_eq!(frozen.to_repr(), "record[Rec](host=\"a\", port=81)");
        assert!(ValueOf::<Rec>::new(frozen).is_some());
        assert!(allocated.to_value().equals(frozen).unwrap());
    });
}

/// Rust reads the fields of a record of a declared type.
#[test]
fn test_record_that_rust_reads() {
    let mut a = Assert::new();
    a.globals_add(rec_globals);
    a.pass(
        r#"
assert_eq(rec_url(Rec(host = "a")), "a:80")
assert_eq(rec_url(make_rec("b", 81)), "b:81")
assert_eq(rec_host(Rec(host = "a")), "a")
"#,
    );
    a.fail(
        "def f():\n    rec_url(1)",
        "Expected type `Rec` but got `int`",
    );
    a.disable_static_typechecking();
    a.fail(
        "Other = record(host = str, port = field(int, 80))\nrec_url(Other(host = 'a'))",
        "Type of parameter `rec` doesn't match, expected `Rec`, actual `record (repr: record[Other](host=\"a\", port=80))`",
    );
}

/// A parameter that is a declared record takes what a parameter annotated with the type
/// takes, and says so to the typechecker.
#[test]
fn test_parameter_that_is_a_declared_record() {
    let mut a = Assert::new();
    a.globals_add(rec_globals);
    a.fail(
        "def f():\n    takes_rec(1)",
        "Expected type `Rec` but got `int`",
    );
    a.disable_static_typechecking();
    a.fail(
        "Other = record(host = str, port = field(int, 80))\ntakes_rec(Other(host = 'a'))",
        "Type of parameter `rec` doesn't match, expected `Rec`, actual `record (repr: record[Other](host=\"a\", port=80))`",
    );
}

/// A record type that is derived is documented as one made by `record(..)` is.
#[test]
fn test_documentation_of_a_record_type_that_is_derived() {
    fn page_of_rec(module: &DocModule) -> String {
        render_markdown_multipage(
            vec![DocModuleInfo {
                module,
                name: "module".to_owned(),
                page_path: "".to_owned(),
            }],
            None,
            false,
        )
        .remove("Rec")
        .expect("a record type has a page")
    }

    let derived = GlobalsBuilder::new()
        .with(|globals| globals.record_type::<Rec>())
        .build()
        .documentation();
    let made =
        assert::pass_module("Rec = record(host = str, port = field(int, 80))").documentation();
    assert_eq!(page_of_rec(&derived), page_of_rec(&made));
}
