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

//! A record that is declared in Rust.

use dupe::Dupe;
use starlark_map::small_map::SmallMap;

use crate::__derive_refs::parse_args::DefaultFor;
use crate::environment::GlobalsBuilder;
use crate::environment::GlobalsStatic;
use crate::typing::Ty;
use crate::values::AllocFrozenValue;
use crate::values::FrozenHeap;
use crate::values::Heap;
use crate::values::HeapEdge;
use crate::values::ParamDefault;
use crate::values::UnpackValue;
use crate::values::Value;
use crate::values::ValueOf;
use crate::values::layout::avalue::TrailingValues;
use crate::values::record::Record;
use crate::values::record::field::Field;
use crate::values::record::record_type::FrozenRecordType;
use crate::values::record::record_type::RecordVariant;
use crate::values::type_expr::DistinctArms;
use crate::values::type_expr::OpenArmLast;
use crate::values::type_expr::StarlarkTypeExpr;
use crate::values::types::type_instance_id::StarlarkTypeIdDomain;
use crate::values::types::type_instance_id::TypeInstanceId;
use crate::values::typing::type_compiled::compiled::TypeCompiled;

/// A record that is declared in Rust: a struct of handles with
/// [`#[derive(Record)]`](derive@crate::values::record::Record).
///
/// ```
/// use starlark::values::ValueOf;
/// use starlark::values::int::IntView;
/// use starlark::values::record::Record;
/// use starlark::values::string::StarlarkStr;
///
/// #[derive(Record)]
/// struct IpAddress<'v> {
///     host: ValueOf<'v, StarlarkStr>,
///     #[record(default = 80)]
///     port: ValueOf<'v, IntView<'v>>,
/// }
/// ```
///
/// To a Starlark program this is the record type that
/// `IpAddress = record(host = str, port = field(int, 80))` makes, and a value of it is a
/// record like any other: there is nothing by which a program can tell that the type was not
/// made by `record(..)`. So what a declared record has is what a Starlark one has: fields with
/// a type and maybe a default, and nothing else. A type that has methods, or whose values
/// have to satisfy more than the types of their fields, is a
/// [`#[starlark_value]`](crate::values::starlark_value) type.
///
/// From Rust:
///
/// - The struct is the type expression: `IpAddress<'v>` is where a Rust type stands for a
///   Starlark type, as in `ValueOf<'v, IpAddress<'v>>` or
///   `StarlarkList<'v, IpAddress<'v>>`.
/// - The struct allocates a record: it is an [`AllocValue`](crate::values::AllocValue) and
///   an [`AllocFrozenValue`], so a native function returns one.
/// - The struct is what a record of the type is read as: a parameter `address: IpAddress<'v>`
///   takes a record of the type, and `ValueOf<'v, IpAddress<'v>>::get` gives the struct. It
///   is a copy of the record's fields, each a handle.
/// - [`GlobalsBuilder::record_type`] sets the type as a global, for a Starlark program to
///   call and to write in a type annotation.
///
/// The type is built once in the process and is never dropped, where a type made by
/// `record(..)` is a value of the module that makes it.
///
/// # A field
///
/// A field is a `ValueOf<'v, T>`, and its type is `T`. `T` cannot be or contain the record
/// itself: the record type is built from the types of its fields.
///
/// A default is written as the default of a parameter of a
/// [`#[starlark_module]`](macro@crate::starlark_module) function is, and has to be of the
/// field's type in the same way ([`ParamDefault`]):
///
/// ```compile_fail
/// # use starlark::values::ValueOf;
/// # use starlark::values::int::IntView;
/// # use starlark::values::record::Record;
/// #[derive(Record)]
/// struct IpAddress<'v> {
///     #[record(default = "http")]
///     port: ValueOf<'v, IntView<'v>>,
/// }
/// ```
pub trait DeclaredRecord<'v>: StarlarkTypeExpr<'v> {
    /// What the record type is built from.
    #[doc(hidden)]
    const TYPE: DeclaredRecordType;

    /// The static heap that holds the record type, as its one value.
    #[doc(hidden)]
    fn type_static() -> &'static GlobalsStatic;

    /// The values of the fields, in the order of the fields of [`TYPE`](Self::TYPE).
    #[doc(hidden)]
    fn field_values(&self) -> impl AsRef<[Value<'v>]>;

    /// The record whose fields have `values`, in the order of [`field_values`](Self::field_values),
    /// if there is one value for each field.
    #[doc(hidden)]
    fn from_field_values(values: &[Value<'v>]) -> Option<Self>;
}

/// A field of a [`DeclaredRecord`]: a `ValueOf<'v, T>`, whose Starlark type is `T`.
#[diagnostic::on_unimplemented(
    message = "a field of a record that is declared in Rust is a `ValueOf<'v, T>`, and `{Self}` is not",
    label = "not a `ValueOf<'v, T>`",
    note = "a field that may be `None` is a `ValueOf<'v, Either<NoneType, T>>`"
)]
pub trait DeclaredRecordField<'v> {
    /// The field's type.
    type Type: StarlarkTypeExpr<'v>;

    /// The field's value.
    fn value(&self) -> Value<'v>;

    /// The field of a record, from its value. The value is of the field's type by the
    /// record's type: it was checked when the record was made.
    fn of_record(value: Value<'v>) -> Self;
}

impl<'v, T: StarlarkTypeExpr<'v>> DeclaredRecordField<'v> for ValueOf<'v, T> {
    type Type = T;

    fn value(&self) -> Value<'v> {
        self.to_value()
    }

    fn of_record(value: Value<'v>) -> Self {
        ValueOf::new_unchecked(value)
    }
}

/// A field of a [`DeclaredRecordType`].
#[doc(hidden)]
pub struct DeclaredField {
    /// The field's name.
    pub name: &'static str,
    /// The field's type.
    pub ty: fn() -> Ty,
    /// The value of the field in an instance that is made without one, if the field has a
    /// default. It is of the field's type.
    pub default: Option<fn() -> Value<'static>>,
}

/// What the record type of a [`DeclaredRecord`] is built from. Allocating one in a frozen
/// heap builds a record type, and the type of a [`DeclaredRecord`] is built once, by
/// [`set_type`].
#[doc(hidden)]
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

/// The initializer of [`DeclaredRecord::type_static`]: the record type, under its name.
#[doc(hidden)]
pub fn set_type<'v, R: DeclaredRecord<'v>>(globals: &mut GlobalsBuilder) {
    globals.set(R::TYPE.name, R::TYPE);
}

/// The type of a field that is held as `F`, for the field table of a [`DeclaredRecord`].
///
/// A field's type is asked the rules of a union, [`DistinctArms`] and [`OpenArmLast`], as the
/// type of a parameter is. `DistinctKeys` and `OpenLast` are their paths, and are inferred.
#[doc(hidden)]
pub fn field_ty<'v, F: DeclaredRecordField<'v>, DistinctKeys, OpenLast>() -> Ty
where
    F::Type: DistinctArms<'v, F::Type, DistinctKeys> + OpenArmLast<'v, OpenLast>,
{
    F::Type::starlark_type_repr()
}

/// The default `default` of a field that is held as `F`, for the field table of a
/// [`DeclaredRecord`]. It is of the field's type by the rule for the default of a parameter
/// that is bound as `F`; `Path` is that rule's, and is inferred.
#[doc(hidden)]
pub fn field_default<'v, F, D, Path>(default: D) -> Value<'static>
where
    F: DeclaredRecordField<'v> + UnpackValue<'v>,
    D: ParamDefault + DefaultFor<'v, F, Path>,
{
    default.param_default()
}

/// The record type of `R`, at any brand: it is never dropped.
fn record_type<'v, 'a, R: DeclaredRecord<'v>>() -> Value<'a> {
    R::type_static().function()
}

/// [`StarlarkTypeExpr::starlark_type_repr`] of `R`.
#[doc(hidden)]
pub fn ty<'v, R: DeclaredRecord<'v>>() -> Ty {
    let typ = record_type::<R>();
    let typ = typ
        .downcast_ref::<FrozenRecordType>()
        .expect("the type of a declared record is a frozen record type");
    typ.ty_record_data
        .get_ty()
        .expect("the type of a declared record has its name from the start")
        .ty_record
        .dupe()
}

/// [`StarlarkTypeExpr::get`] of `R`: `value` as an `R`, if it is a record whose type is the
/// record type of `R`. There is one such type object in the process, so this is what a type
/// annotation of `R` accepts.
#[doc(hidden)]
#[inline]
pub fn get<'v, R: DeclaredRecord<'v>>(value: Value<'v>) -> Option<R> {
    let record = Record::from_value(value)?;
    if !record.typ.ptr_eq(record_type::<R>()) {
        return None;
    }
    R::from_field_values(record.content())
}

/// Allocates `record` as a record of its type. The fields are of their types by the claim of
/// their handles, as wherever a handle is stored.
#[doc(hidden)]
pub fn alloc<'v, R: DeclaredRecord<'v>>(record: R, heap: Heap<'v>) -> ValueOf<'v, R> {
    ValueOf::new_unchecked(heap.alloc_record(record_type::<R>(), record.field_values().as_ref()))
}

/// [`alloc`] on a frozen heap.
#[doc(hidden)]
pub fn alloc_frozen<'fv, R: DeclaredRecord<'fv>>(
    record: R,
    heap: FrozenHeap<'fv>,
) -> ValueOf<'fv, R> {
    ValueOf::new_unchecked(heap.alloc_record(record_type::<R>(), record.field_values().as_ref()))
}

impl GlobalsBuilder {
    /// Sets the record type of `R` as a global of the type's name: what
    /// `Name = record(..)` is to a module, for a record that is
    /// [declared in Rust](DeclaredRecord).
    pub fn record_type<'v, R: DeclaredRecord<'v>>(&mut self) {
        R::type_static().populate_values(self);
    }
}
