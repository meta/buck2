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
    /// What the record type is built from, but for the types of its fields, which are those of
    /// [`Fields`](Self::Fields).
    #[doc(hidden)]
    const TYPE: DeclaredRecordType;

    /// The static heap that holds the record type, as its one value.
    #[doc(hidden)]
    fn type_static() -> &'static GlobalsStatic;

    /// The fields, in the order of [`TYPE`](Self::TYPE), as pairs that nest to the right and end
    /// in `()`: `(A, (B, ()))` for a record of an `A` and a `B`.
    ///
    /// The record type is built from the types in this list and a record is read as the list, so
    /// a field is read as the type it was tested against, whoever writes this impl.
    #[doc(hidden)]
    type Fields: DeclaredRecordFields<'v>;

    /// The fields of this record.
    #[doc(hidden)]
    fn into_fields(self) -> Self::Fields;

    /// The record that has `fields`.
    #[doc(hidden)]
    fn from_fields(fields: Self::Fields) -> Self;
}

/// The [`Fields`](DeclaredRecord::Fields) of a declared record: no fields, or a field and the
/// fields after it.
#[doc(hidden)]
pub trait DeclaredRecordFields<'v>: Sized + sealed::Sealed {
    /// How many fields there are.
    const LEN: usize;

    /// Adds the types of the fields to `tys`.
    fn tys(tys: &mut Vec<Ty>);

    /// Sets `values` to the values of the fields.
    fn write(self, values: &mut [Value<'v>]);

    /// The fields from their values, if there is one value for each field. The values are taken
    /// to be of the fields' types without a test: `values` are these fields of a record, so
    /// that each was tested against its type in [`tys`](Self::tys) when the record was made.
    fn of_record(values: &[Value<'v>]) -> Option<Self>;
}

mod sealed {
    pub trait Sealed {}

    impl Sealed for () {}

    impl<F, Rest: Sealed> Sealed for (F, Rest) {}
}

impl<'v> DeclaredRecordFields<'v> for () {
    const LEN: usize = 0;

    fn tys(_tys: &mut Vec<Ty>) {}

    fn write(self, _values: &mut [Value<'v>]) {}

    #[inline]
    fn of_record(values: &[Value<'v>]) -> Option<Self> {
        values.is_empty().then_some(())
    }
}

impl<'v, F: DeclaredRecordField<'v>, Rest: DeclaredRecordFields<'v>> DeclaredRecordFields<'v>
    for (F, Rest)
{
    const LEN: usize = 1 + Rest::LEN;

    fn tys(tys: &mut Vec<Ty>) {
        tys.push(F::Type::starlark_type_repr());
        Rest::tys(tys);
    }

    #[inline]
    fn write(self, values: &mut [Value<'v>]) {
        if let Some((first, rest)) = values.split_first_mut() {
            *first = self.0.value();
            self.1.write(rest);
        }
    }

    #[inline]
    fn of_record(values: &[Value<'v>]) -> Option<Self> {
        let (first, rest) = values.split_first()?;
        Some((F::of_record(*first), Rest::of_record(rest)?))
    }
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

    /// The field of a record, from its value, which is taken to be of the field's type without
    /// a test: it was tested against [`Type`](Self::Type) when the record was made.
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
    /// The value of the field in an instance that is made without one, if the field has a
    /// default. It is of the field's type.
    pub default: Option<fn() -> Value<'static>>,
}

/// What the record type of a [`DeclaredRecord`] is built from, with the types of its
/// [`Fields`](DeclaredRecord::Fields). The type is built once, by [`set_type`].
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

/// A [`DeclaredRecordType`] and the types of its fields. Allocating one in a frozen heap
/// builds the record type.
struct DeclaredRecordTypeOf {
    typ: DeclaredRecordType,
    field_tys: Vec<Ty>,
}

impl<'fv> AllocFrozenValue<'fv> for DeclaredRecordTypeOf {
    type Type = <FrozenRecordType<'fv> as AllocFrozenValue<'fv>>::Type;

    fn alloc_frozen_value(self, heap: FrozenHeap<'fv>) -> ValueOf<'fv, Self::Type> {
        let DeclaredRecordTypeOf { typ, field_tys } = self;
        assert_eq!(
            typ.fields.len(),
            field_tys.len(),
            "the declared record `{}` has a type for each field",
            typ.name,
        );
        let fields: SmallMap<String, Field<'fv>> = typ
            .fields
            .iter()
            .zip(&field_tys)
            .map(|(field, ty)| {
                // A field's type is checked by what checks a type annotation, as for a field of
                // a `record(..)`.
                let ty = Heap::temp(|temp| TypeCompiled::from_ty(ty, temp).to_frozen(heap));
                let default = field
                    .default
                    .map(|default| HeapEdge::immortal().rebrand(default()));
                (field.name.to_owned(), Field::new(ty, default))
            })
            .collect();
        let id = TypeInstanceId::from_identity(StarlarkTypeIdDomain::DeclaredRecord, &typ.identity);
        heap.alloc(
            FrozenRecordType::named(typ.name, id, fields)
                .expect("the type of a record's instances and of its type are well formed"),
        )
    }
}

/// The initializer of [`DeclaredRecord::type_static`]: the record type, under its name.
#[doc(hidden)]
pub fn set_type<'v, R: DeclaredRecord<'v>>(globals: &mut GlobalsBuilder) {
    let mut field_tys = Vec::with_capacity(R::Fields::LEN);
    R::Fields::tys(&mut field_tys);
    globals.set(
        R::TYPE.name,
        DeclaredRecordTypeOf {
            typ: R::TYPE,
            field_tys,
        },
    );
}

/// The type of a field that is held as `F` is asked the rules of a union, [`DistinctArms`] and
/// [`OpenArmLast`], as the type of a parameter is. `DistinctKeys` and `OpenLast` are their
/// paths, and are inferred.
#[doc(hidden)]
pub fn field_type_follows_union_rules<'v, F: DeclaredRecordField<'v>, DistinctKeys, OpenLast>()
where
    F::Type: DistinctArms<'v, F::Type, DistinctKeys> + OpenArmLast<'v, OpenLast>,
{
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
    // The record is of `R`'s record type, which was built from the types of `R::Fields`, and
    // its content is its fields.
    let fields = R::Fields::of_record(record.content())?;
    Some(R::from_fields(fields))
}

/// Allocates `record` as a record of its type. The fields are of their types by the claim of
/// their handles, as wherever a handle is stored.
#[doc(hidden)]
pub fn alloc<'v, R: DeclaredRecord<'v>>(record: R, heap: Heap<'v>) -> ValueOf<'v, R> {
    let fields = record.into_fields();
    let value = heap.alloc_record_with(record_type::<R>(), R::Fields::LEN, |values| {
        fields.write(values)
    });
    ValueOf::new_unchecked(value)
}

/// [`alloc`] on a frozen heap.
#[doc(hidden)]
pub fn alloc_frozen<'fv, R: DeclaredRecord<'fv>>(
    record: R,
    heap: FrozenHeap<'fv>,
) -> ValueOf<'fv, R> {
    let fields = record.into_fields();
    let value = heap.alloc_record_with(record_type::<R>(), R::Fields::LEN, |values| {
        fields.write(values)
    });
    ValueOf::new_unchecked(value)
}

impl GlobalsBuilder {
    /// Sets the record type of `R` as a global of the type's name: what
    /// `Name = record(..)` is to a module, for a record that is
    /// [declared in Rust](DeclaredRecord).
    pub fn record_type<'v, R: DeclaredRecord<'v>>(&mut self) {
        R::type_static().populate_values(self);
    }
}
