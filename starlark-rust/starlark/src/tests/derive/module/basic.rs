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

use starlark_derive::starlark_methods;
use starlark_derive::starlark_module;

use crate as starlark;
use crate::assert::Assert;
use crate::environment::GlobalsBuilder;
use crate::environment::MemberTable;
use crate::values::Heap;
use crate::values::StringValue;
use crate::values::ValueOf;
use crate::values::int::IntView;
use crate::values::list_or_tuple::StarlarkListOrTuple;
use crate::values::none::NoneType;
use crate::values::string::StarlarkStr;
use crate::values::typing::StarlarkCallable;

// The examples from the starlark_module documentation.
#[test]
fn test_starlark_module() {
    #[starlark_module]
    fn global(builder: &mut GlobalsBuilder) {
        fn cc_binary<'v>(
            name: &str,
            srcs: ValueOf<'v, StarlarkListOrTuple<'v, StarlarkStr>>,
        ) -> anyhow::Result<String> {
            // real implementation may write it to a global variable
            let srcs = srcs.try_to_vec::<&str>().map_err(|e| e.into_anyhow())?;
            Ok(format!("{name:?} {srcs:?}"))
        }
    }

    let mut a = Assert::new();
    a.globals_add(global);
    let v = a.pass("cc_binary(name='star', srcs=['a.cc', 'b.cc'])");
    assert_eq!(
        v.by_ref(|v| v.unpack_str().unwrap().to_owned()),
        r#""star" ["a.cc", "b.cc"]"#
    );
}

#[test]
fn test_starlark_methods() {
    #[starlark_methods]
    static METHODS: MemberTable<StarlarkStr> = {
        #[starlark(method)]
        fn r#enum<'v>(
            this: &str,
            #[starlark(require = named, default = 3)] index: i32,
            heap: Heap<'v>,
        ) -> anyhow::Result<StringValue<'v>> {
            Ok(heap.alloc(format!("{this} {index}")))
        }
    };

    let members = METHODS.for_type::<StarlarkStr, _>().table().members();
    assert_eq!(1, members.len());
}

#[test]
fn test_static_allowed() {
    #[starlark_module]
    fn globals(globals: &mut GlobalsBuilder) {
        fn test<'v>()
        -> anyhow::Result<ValueOf<'v, StarlarkCallable<'v, (IntView<'static>,), NoneType>>>
        {
            panic!()
        }
    }

    GlobalsBuilder::standard().with(globals).build();
}
