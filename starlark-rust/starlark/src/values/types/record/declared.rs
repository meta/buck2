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

//! A record type that is declared in Rust.
//!
//! It is a record type like one that a Starlark program makes with `record(..)`, and its
//! instances are records like any other: a program cannot tell which of the two made a type.
//! What differs is where the type lives. A `record(..)` type is a value of the module that
//! makes it. A declared one is built once in the process, in a heap that is never dropped, so
//! that Rust can name it without holding on to a module.

use starlark_map::small_map::SmallMap;

use crate::typing::Ty;
use crate::values::AllocFrozenValue;
use crate::values::FrozenHeap;
use crate::values::Heap;
use crate::values::HeapEdge;
use crate::values::Value;
use crate::values::ValueOf;
use crate::values::record::field::Field;
use crate::values::record::record_type::FrozenRecordType;
use crate::values::types::type_instance_id::StarlarkTypeIdDomain;
use crate::values::types::type_instance_id::TypeInstanceId;
use crate::values::typing::type_compiled::compiled::TypeCompiled;

/// A field of a [`DeclaredRecordType`].
pub struct DeclaredField {
    /// The field's name.
    pub name: &'static str,
    /// The field's type.
    pub ty: fn() -> Ty,
    /// The value of the field in an instance that is made without one, if the field has a
    /// default. It is of the field's type.
    pub default: Option<fn() -> Value<'static>>,
}

/// A record type that is declared in Rust, as what it is built from. Allocating one in a
/// frozen heap builds the type; a type is built once, in a
/// [`globals_static!`](crate::globals_static).
pub struct DeclaredRecordType {
    /// The type's name: an instance prints as `record[Name](..)`.
    pub name: &'static str,
    /// What tells this type from every other, in this process and any other: unlike the
    /// name, no two declared types have the same.
    pub identity: &'static str,
    /// The fields, in the order of their declaration.
    pub fields: &'static [DeclaredField],
}

impl<'fv> AllocFrozenValue<'fv> for DeclaredRecordType {
    type Type = <FrozenRecordType<'fv> as AllocFrozenValue<'fv>>::Type;

    fn alloc_frozen_value(self, heap: FrozenHeap<'fv>) -> ValueOf<'fv, Self::Type> {
        let fields: SmallMap<String, Field<'fv>> = self
            .fields
            .iter()
            .map(|field| {
                // A field's type is checked by what checks a type annotation, as for a field of
                // a `record(..)`.
                let ty =
                    Heap::temp(|temp| TypeCompiled::from_ty(&(field.ty)(), temp).to_frozen(heap));
                let default = field
                    .default
                    .map(|default| HeapEdge::immortal().rebrand(default()));
                (field.name.to_owned(), Field::new(ty, default))
            })
            .collect();
        let id =
            TypeInstanceId::from_identity(StarlarkTypeIdDomain::DeclaredRecord, &self.identity);
        heap.alloc(
            FrozenRecordType::named(self.name, id, fields)
                .expect("the type of a record's instances and of its type are well formed"),
        )
    }
}

#[cfg(test)]
mod tests {
    use crate as starlark;
    use crate::typing::Ty;
    use crate::values::Value;
    use crate::values::record::behaviour::check_record_type;
    use crate::values::record::declared::DeclaredField;
    use crate::values::record::declared::DeclaredRecordType;

    starlark::globals_static!(
        REC = |globals| {
            globals.set(
                "Rec",
                DeclaredRecordType {
                    name: "Rec",
                    identity: "starlark::values::record::declared::tests::Rec",
                    fields: &[
                        DeclaredField {
                            name: "host",
                            ty: Ty::string,
                            default: None,
                        },
                        DeclaredField {
                            name: "port",
                            ty: Ty::int,
                            default: Some(|| Value::testing_new_int(80)),
                        },
                    ],
                },
            );
        }
    );

    /// A record type that is declared in Rust is to a Starlark program what one made by
    /// `record(..)` is.
    #[test]
    fn test_record_type_that_is_declared() {
        check_record_type(|a| a.globals_add(|globals| REC.populate(globals)), "");
    }
}
