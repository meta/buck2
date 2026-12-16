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

use std::sync::LazyLock;

use dupe::Dupe;
use pagable::StaticStr;

use crate::environment::Globals;
use crate::typing::TyStarlarkValue;
use crate::values::Value;
use crate::values::function::NativeFunction;
use crate::values::types::type_object::CallableTypeObject;
use crate::values::typing::callable::TypingCallable;
use crate::values::typing::ty::AbstractType;

/// A global of the standard library that the compiler knows: it writes an instruction of its
/// own for a call of `len`, `type` or `isinstance`, and it reads the type parameters of
/// `dict`, `tuple` and `typing.Callable` itself.
#[derive(Clone, Copy, Dupe, Debug, PartialEq, Eq)]
pub(crate) enum KnownGlobal {
    Len,
    IsInstance,
    Type,
    Dict,
    Tuple,
    TypingCallable,
}

impl KnownGlobal {
    /// Which known global `value` is, if it is one.
    ///
    /// A value is told by what it is, and not by where it is: a type object by its type, and
    /// a function by where it is declared. So a `Globals` that defines its own `len` has
    /// another function, and nothing here applies to it.
    pub(crate) fn of(value: Value) -> Option<KnownGlobal> {
        if let Some(function) = value.downcast_ref::<NativeFunction>() {
            KnownFunctions::get().of(function)
        } else if let Some(object) = value.downcast_ref::<CallableTypeObject>() {
            let ty = object.ty();
            if ty == TyStarlarkValue::new::<AbstractType>() {
                Some(KnownGlobal::Type)
            } else if ty.is_dict() {
                Some(KnownGlobal::Dict)
            } else if ty.is_tuple() {
                Some(KnownGlobal::Tuple)
            } else {
                None
            }
        } else if value.downcast_ref::<TypingCallable>().is_some() {
            Some(KnownGlobal::TypingCallable)
        } else {
            None
        }
    }
}

/// Where the functions among the known globals are declared.
struct KnownFunctions {
    len: StaticStr,
    isinstance: StaticStr,
}

impl KnownFunctions {
    fn get() -> &'static KnownFunctions {
        static RES: LazyLock<KnownFunctions> = LazyLock::new(|| {
            let globals = Globals::extended_internal();
            let declared_in = |name: &str| {
                globals
                    .get_ref(name)
                    .and_then(|function| {
                        function
                            .value()
                            .downcast_ref::<NativeFunction>()?
                            .declared_in
                    })
                    .unwrap_or_else(|| {
                        panic!("`{name}` is a function of a module of the standard library")
                    })
            };
            KnownFunctions {
                len: declared_in("len"),
                isinstance: declared_in("isinstance"),
            }
        });
        LazyLock::force(&RES)
    }

    fn of(&self, function: &NativeFunction) -> Option<KnownGlobal> {
        if function.is(self.len, "len") {
            Some(KnownGlobal::Len)
        } else if function.is(self.isinstance, "isinstance") {
            Some(KnownGlobal::IsInstance)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use starlark_derive::starlark_module;

    use crate as starlark;
    use crate::assert::Assert;
    use crate::environment::Globals;
    use crate::environment::GlobalsBuilder;
    use crate::eval::compiler::known_global::KnownGlobal;
    use crate::values::ValueTyped;
    use crate::values::namespace::Namespace;

    #[starlark_module]
    fn another_len(globals: &mut GlobalsBuilder) {
        fn len(#[starlark(require = pos)] x: i32) -> anyhow::Result<i32> {
            Ok(x)
        }
    }

    #[test]
    fn test_the_standard_globals_are_known() {
        for globals in [Globals::standard(), Globals::extended_internal()] {
            for (name, known) in [
                ("len", KnownGlobal::Len),
                ("type", KnownGlobal::Type),
                ("dict", KnownGlobal::Dict),
                ("tuple", KnownGlobal::Tuple),
            ] {
                assert_eq!(
                    Some(known),
                    KnownGlobal::of(globals.get(name).unwrap()),
                    "{name}"
                );
            }
            assert_eq!(None, KnownGlobal::of(globals.get("str").unwrap()));
            assert_eq!(None, KnownGlobal::of(globals.get("repr").unwrap()));
        }
        let globals = Globals::extended_internal();
        assert_eq!(
            Some(KnownGlobal::IsInstance),
            KnownGlobal::of(globals.get("isinstance").unwrap())
        );
        let typing = ValueTyped::<Namespace>::new(globals.get("typing").unwrap()).unwrap();
        assert_eq!(
            Some(KnownGlobal::TypingCallable),
            KnownGlobal::of(typing.as_ref().get("Callable").unwrap())
        );
    }

    /// A function is known by where it is declared, so another function of the same name is
    /// not it.
    #[test]
    fn test_another_len_is_not_known() {
        let globals = GlobalsBuilder::standard().with(another_len).build();
        assert_eq!(None, KnownGlobal::of(globals.get("len").unwrap()));
        let mut a = Assert::new();
        a.globals(globals);
        a.eq("7", "len(7)");
    }
}
