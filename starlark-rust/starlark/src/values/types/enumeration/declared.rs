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

//! An enum that is declared in Rust.

use dupe::Dupe;

use crate::environment::GlobalsBuilder;
use crate::environment::GlobalsStatic;
use crate::typing::Ty;
use crate::values::AllocFrozenValue;
use crate::values::FrozenHeap;
use crate::values::StarlarkTypeExpr;
use crate::values::Value;
use crate::values::ValueOf;
use crate::values::enumeration::EnumTypeView;
use crate::values::enumeration::EnumValue;
use crate::values::enumeration::enum_type::FrozenEnumType;
use crate::values::types::type_instance_id::StarlarkTypeIdDomain;
use crate::values::types::type_instance_id::TypeInstanceId;

/// An enum that is declared in Rust: an enum of unit variants with
/// [`#[derive(Enum)]`](derive@crate::values::enumeration::Enum).
///
/// ```
/// use starlark::values::enumeration::Enum;
///
/// #[derive(Enum, Clone, Copy, PartialEq, Debug)]
/// enum Color {
///     Red,
///     #[enumeration(value = "GREEN")]
///     Green,
/// }
/// ```
///
/// To a Starlark program this is the enum type that `Color = enum("red", "GREEN")` makes,
/// and its values are the values of that type: there is nothing by which a program can tell
/// that the type was not made by `enum(..)`. So what a declared enum has is what a Starlark
/// one has: elements that are strings, and nothing else.
///
/// The element of a variant is its name in snake case, or what
/// `#[enumeration(value = "..")]` says.
///
/// From Rust:
///
/// - The enum is the type expression, and it is what a value of the type is read as: a
///   parameter `color: Color` takes a value of the enum type and is the variant.
/// - A variant is a value: it is an [`AllocValue`](crate::values::AllocValue), an
///   [`AllocFrozenValue`] and a [`ParamDefault`](crate::values::ParamDefault), so a native
///   function returns `Color::Red` and has `#[starlark(default = Color::Red)]`. Nothing is
///   allocated for it.
/// - [`GlobalsBuilder::enum_type`] sets the type as a global, for a Starlark program to
///   call and to write in a type annotation.
///
/// The type and its values are built once in the process and are never dropped, where a type
/// made by `enum(..)` is a value of the module that makes it.
pub trait DeclaredEnum: Sized + 'static {
    /// What the enum type is built from.
    #[doc(hidden)]
    const TYPE: DeclaredEnumType;

    /// The static heap that holds the enum type, as its one global, and the type's values.
    #[doc(hidden)]
    fn type_static() -> &'static GlobalsStatic;

    /// Which of the elements of [`TYPE`](Self::TYPE) this variant is.
    #[doc(hidden)]
    fn index(&self) -> usize;

    /// The variant that is the element at `index`.
    #[doc(hidden)]
    fn from_index(index: usize) -> Option<Self>;
}

/// What the enum type of a [`DeclaredEnum`] is built from, once, by [`set_type`].
#[doc(hidden)]
pub struct DeclaredEnumType {
    /// The type's name: a value prints as `Name("element")`.
    pub name: &'static str,
    /// What tells this type from every other, in this process and any other: unlike the
    /// name, no two declared types have the same.
    pub identity: &'static str,
    /// The elements, in the order of the variants.
    pub elements: &'static [&'static str],
}

/// Allocating one in a frozen heap builds the enum type and its values.
struct BuildType(DeclaredEnumType);

impl<'fv> AllocFrozenValue<'fv> for BuildType {
    type Type = EnumTypeView<'fv>;

    fn alloc_frozen_value(self, heap: FrozenHeap<'fv>) -> ValueOf<'fv, Self::Type> {
        let BuildType(typ) = self;
        let id = TypeInstanceId::from_identity(StarlarkTypeIdDomain::DeclaredEnum, &typ.identity);
        ValueOf::from_representation(
            FrozenEnumType::named(typ.name, id, typ.elements, heap)
                .expect("the elements of a declared enum are distinct"),
        )
    }
}

/// The initializer of [`DeclaredEnum::type_static`]: the enum type, under its name.
#[doc(hidden)]
pub fn set_type<E: DeclaredEnum>(globals: &mut GlobalsBuilder) {
    globals.set(E::TYPE.name, BuildType(E::TYPE));
}

/// The enum type of `E`, at any brand: it is never dropped.
fn enum_type<'a, E: DeclaredEnum>() -> &'a FrozenEnumType<'a> {
    let typ: Value<'a> = E::type_static().function();
    typ.downcast_ref::<FrozenEnumType>()
        .expect("the type of a declared enum is a frozen enum type")
}

/// [`StarlarkTypeExpr::starlark_type_repr`] of `E`.
#[doc(hidden)]
pub fn ty<E: DeclaredEnum>() -> Ty {
    enum_type::<E>()
        .ty_enum_data()
        .expect("the type of a declared enum has its name from the start")
        .ty_enum_value
        .dupe()
}

/// [`StarlarkTypeExpr::get`] of `E`: `value` as an `E`, if it is a value of the enum type of
/// `E`. There is one such type object in the process, so this is what a type annotation of
/// `E` accepts.
#[doc(hidden)]
#[inline]
pub fn get<'v, E: DeclaredEnum>(value: Value<'v>) -> Option<E> {
    let value = EnumValue::from_value(value)?;
    if !value.typ.ptr_eq(E::type_static().function()) {
        return None;
    }
    E::from_index(value.index as usize)
}

/// The value that `variant` is, at any brand: it is never dropped.
#[doc(hidden)]
pub fn value<'a, E: DeclaredEnum + StarlarkTypeExpr<'a>>(variant: &E) -> ValueOf<'a, E> {
    let (_element, value) = enum_type::<E>()
        .elements()
        .get_index(variant.index())
        .expect("a declared enum has a value for each variant");
    ValueOf::new_unchecked(*value)
}

impl GlobalsBuilder {
    /// Sets the enum type of `E` as a global of the type's name: what `Name = enum(..)` is
    /// to a module, for an enum that is [declared in Rust](DeclaredEnum).
    pub fn enum_type<E: DeclaredEnum>(&mut self) {
        E::type_static().populate_values(self);
    }
}
