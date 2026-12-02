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

use std::fmt;
use std::fmt::Debug;
use std::fmt::Display;
use std::hash::Hash;
use std::sync::Arc;

use allocative::Allocative;
use display_container::fmt_keyed_container;
use dupe::Dupe;
use mini_map::MiniFixedSortedMap;
use once_cell::unsync::OnceCell;
use starlark_derive::NoSerialize;
use starlark_derive::StarlarkRepresentations;
use starlark_derive::starlark_value;
use starlark_map::StarlarkHasher;
use starlark_map::small_map::SmallMap;

use crate as starlark;
use crate::any::ProvidesStaticType;
use crate::docs::DocFunction;
use crate::docs::DocItem;
use crate::docs::DocMember;
use crate::docs::DocParam;
use crate::docs::DocParams;
use crate::docs::DocProperty;
use crate::docs::DocReturn;
use crate::docs::DocType;
use crate::eval::Arguments;
use crate::eval::Evaluator;
use crate::eval::ParametersSpec;
use crate::eval::ParametersSpecParam;
use crate::eval::runtime::params::spec::ParametersSpecPrototype;
use crate::typing::ParamIsRequired;
use crate::typing::ParamSpec;
use crate::typing::Ty;
use crate::typing::callable::TyCallable;
use crate::typing::starlark_value::TyStarlarkValue;
use crate::typing::user::TyUser;
use crate::typing::user::TyUserFields;
use crate::typing::user::TyUserParams;
use crate::util::ArcStr;
use crate::values::Freeze;
use crate::values::FreezeResult;
use crate::values::Freezer;
use crate::values::StarlarkType;
use crate::values::StarlarkTypeExpr;
use crate::values::StarlarkValue;
use crate::values::Trace;
use crate::values::Value;
use crate::values::ValueTyped;
use crate::values::function::FUNCTION_TYPE;
use crate::values::record::Record;
use crate::values::record::field::Field;
use crate::values::record::matcher::RecordTypeMatcher;
use crate::values::record::ty_record_type::TyRecordData;
use crate::values::types::type_instance_id::StarlarkTypeIdDomain;
use crate::values::types::type_instance_id::TypeInstanceId;
use crate::values::typing::type_compiled::type_matcher_factory::TypeMatcherFactory;

pub trait RecordVariant: Allocative + Debug + 'static {
    fn get_or_init_ty(
        &self,
        f: impl FnOnce() -> crate::Result<Arc<TyRecordData>>,
    ) -> crate::Result<()>;

    fn get_ty(&self) -> Option<&Arc<TyRecordData>>;
}

#[doc(hidden)]
#[derive(Debug, Allocative)]
pub struct RecordVariantUnfrozen {
    #[allocative(skip)] // FIXME(JakobDegen): Allocative OSS release
    ty: OnceCell<Arc<TyRecordData>>,
}

impl RecordVariant for RecordVariantUnfrozen {
    fn get_or_init_ty(
        &self,
        f: impl FnOnce() -> crate::Result<Arc<TyRecordData>>,
    ) -> crate::Result<()> {
        self.ty.get_or_try_init(f)?;
        Ok(())
    }

    fn get_ty(&self) -> Option<&Arc<TyRecordData>> {
        self.ty.get()
    }
}

#[doc(hidden)]
#[derive(Debug, Allocative, starlark_derive::StarlarkPagable)]
pub struct RecordVariantFrozen {
    pub(crate) ty: Option<Arc<TyRecordData>>,
}

impl RecordVariant for RecordVariantFrozen {
    fn get_or_init_ty(
        &self,
        _f: impl FnOnce() -> crate::Result<Arc<TyRecordData>>,
    ) -> crate::Result<()> {
        // `ty` is fixed at freeze time, so this is intentionally a no-op;
        // callers handle `get_ty` returning `None`.
        Ok(())
    }

    fn get_ty(&self) -> Option<&Arc<TyRecordData>> {
        self.ty.as_ref()
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum RecordTypeError {
    #[error(
        "Record instance cannot be created if record type is not assigned to a global variable"
    )]
    RecordTypeNotAssigned,
}

/// The result of `record()`, being the type of records.
#[derive(
    Debug,
    Trace,
    NoSerialize,
    ProvidesStaticType,
    Allocative,
    starlark_derive::StarlarkPagable
)]
#[trace(bound = "")]
pub struct RecordTypeGen<'v, V: RecordVariant + 'static> {
    pub(crate) id: TypeInstanceId,
    #[trace(static)]
    pub(crate) ty_record_data: V,
    /// The V is the type the field must satisfy (e.g. `"string"`)
    pub(crate) fields: SmallMap<String, Field<'v>>,
}

impl<'v, V: RecordVariant> Display for RecordTypeGen<'v, V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt_keyed_container(f, "record(", ")", "=", &self.fields)
    }
}

/// Type of a record in a heap.
pub type RecordType<'v> = RecordTypeGen<'v, RecordVariantUnfrozen>;
/// Type of a record in a frozen heap.
pub type FrozenRecordType<'v> = RecordTypeGen<'v, RecordVariantFrozen>;

impl<'v> RecordType<'v> {
    /// Creates a new `RecordType`.
    pub fn new(fields: SmallMap<String, Field<'v>>, id: TypeInstanceId) -> Self {
        Self {
            id,
            fields,
            ty_record_data: RecordVariantUnfrozen {
                ty: OnceCell::new(),
            },
        }
    }
}

impl<'v> FrozenRecordType<'v> {
    /// A record type that is frozen and called `name` from the start, where one made by
    /// `record(..)` is named by the first variable it is assigned to and frozen with its
    /// module. It is what a record type [declared in Rust](crate::values::record::declared)
    /// is.
    pub(crate) fn named(
        name: &str,
        id: TypeInstanceId,
        fields: SmallMap<String, Field<'v>>,
    ) -> crate::Result<Self> {
        Ok(FrozenRecordType {
            id,
            ty_record_data: RecordVariantFrozen {
                ty: Some(Self::named_type_data(name, id, &fields)?),
            },
            fields,
        })
    }
}

impl<'v> Freeze<'v> for RecordType<'v> {
    type Frozen<'fv> = FrozenRecordType<'fv>;

    fn freeze<'fv>(self, freezer: &Freezer<'v, 'fv>) -> FreezeResult<Self::Frozen<'fv>> {
        Ok(FrozenRecordType {
            id: self.id,
            fields: self.fields.freeze(freezer)?,
            ty_record_data: RecordVariantFrozen {
                ty: self.ty_record_data.ty.into_inner(),
            },
        })
    }
}

impl<'v, V: RecordVariant> RecordTypeGen<'v, V> {
    /// Returns the number of fields in the record type.
    pub fn len(&self) -> usize {
        self.fields.len()
    }

    /// Returns whether the record type has no fields.
    pub fn is_empty(&self) -> bool {
        self.fields.is_empty()
    }

    fn ty_record_data(&self) -> Option<&Arc<TyRecordData>> {
        V::get_ty(&self.ty_record_data)
    }

    /// What `export_as` does: give the type its name, once.
    fn export_as(&self, variable_name: &str) -> crate::Result<()> {
        V::get_or_init_ty(&self.ty_record_data, || {
            Self::named_type_data(variable_name, self.id, &self.fields)
        })
    }

    /// What a record type called `name` knows once it has the name: the name, the types of
    /// an instance and of the type itself, and the constructor's signature.
    fn named_type_data(
        name: &str,
        id: TypeInstanceId,
        fields: &SmallMap<String, Field<'_>>,
    ) -> crate::Result<Arc<TyRecordData>> {
        let field_types: MiniFixedSortedMap<String, Ty> = fields
            .iter()
            .map(|(name, field)| (name.clone(), field.ty()))
            .collect();

        let ty_record = Ty::custom(TyUser::new(
            name.to_owned(),
            TyStarlarkValue::new::<Record>(),
            id,
            TyUserParams {
                matcher: Some(TypeMatcherFactory::new(RecordTypeMatcher { id })),
                fields: TyUserFields {
                    known: field_types,
                    unknown: false,
                },
                ..TyUserParams::default()
            },
        )?);

        let ty_record_type = Ty::custom(TyUser::new(
            format!("record[{name}]"),
            TyStarlarkValue::new::<RecordType>(),
            TypeInstanceId::from_identity(StarlarkTypeIdDomain::RecordTypeOfType, &id),
            TyUserParams {
                callable: Some(TyCallable::new(
                    ParamSpec::new_named_only(fields.iter().map(|(name, field)| {
                        (
                            ArcStr::from(name.as_str()),
                            if field.default.is_some() {
                                ParamIsRequired::No
                            } else {
                                ParamIsRequired::Yes
                            },
                            field.ty(),
                        )
                    }))?,
                    ty_record.dupe(),
                )),
                ..TyUserParams::default()
            },
        )?);

        Ok(Arc::new(TyRecordData {
            name: name.to_owned(),
            ty_record,
            ty_record_type,
            parameter_spec_prototype: Self::make_parameter_spec_prototype(name, fields),
        }))
    }

    pub(super) fn instance_ty(&self) -> Ty {
        self.ty_record_data()
            .expect("Instances can only be created if named are assigned")
            .ty_record
            .dupe()
    }

    /// See [`TyRecordData::parameter_spec_prototype`].
    pub(crate) fn make_parameter_spec_prototype(
        name: &str,
        fields: &SmallMap<String, Field<'_>>,
    ) -> triomphe::Arc<ParametersSpecPrototype> {
        ParametersSpec::<()>::new_named_only(
            name,
            fields.iter().map(|(name, field)| {
                (
                    name.as_str(),
                    match field.default {
                        None => ParametersSpecParam::Required,
                        Some(_default) => ParametersSpecParam::Optional,
                    },
                )
            }),
        )
        .prototype()
    }
}

/// A record type in either of its representations.
#[derive(Debug, Clone, Copy, StarlarkRepresentations)]
pub enum RecordTypeView<'v> {
    Frozen(ValueTyped<'v, FrozenRecordType<'v>>),
    Unfrozen(ValueTyped<'v, RecordType<'v>>),
}

/// `$e` with `$x` bound to the representation's `RecordTypeGen`.
macro_rules! with_record_type {
    ($self:expr, |$x:ident| $e:expr) => {
        match $self {
            RecordTypeView::Frozen($x) => {
                let $x = $x.as_ref();
                $e
            }
            RecordTypeView::Unfrozen($x) => {
                let $x = $x.as_ref();
                $e
            }
        }
    };
}

impl<'v> RecordTypeView<'v> {
    pub(super) fn fields(self) -> &'v SmallMap<String, Field<'v>> {
        with_record_type!(self, |r| &r.fields)
    }

    pub(super) fn ty_record_data(self) -> Option<&'v Arc<TyRecordData>> {
        with_record_type!(self, |r| r.ty_record_data())
    }

    pub(super) fn id(self) -> TypeInstanceId {
        with_record_type!(self, |r| r.id)
    }

    pub(super) fn instance_ty(self) -> Ty {
        with_record_type!(self, |r| r.instance_ty())
    }
}

#[starlark_value(type = FUNCTION_TYPE)]
impl<'v> StarlarkType<'v> for RecordTypeView<'v> {
    fn write_hash(this: Self, hasher: &mut StarlarkHasher) {
        // Record types compare by identity, so the identity is enough, and unlike the fields it
        // cannot fail to hash (a field default may be a list or a dict).
        with_record_type!(&this, |r| r.id.hash(hasher));
    }

    fn invoke(
        this: Self,
        args: &Arguments<'v, '_>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> crate::Result<Value<'v>> {
        let Some(ty_record_data) = this.ty_record_data() else {
            return Err(crate::Error::new_other(
                RecordTypeError::RecordTypeNotAssigned,
            ));
        };

        let fields = this.fields();

        ParametersSpec::<Value<'v>>::from_prototype(
            ty_record_data.parameter_spec_prototype.clone(),
            Vec::new(),
        )
        .parser(args, eval, |param_parser, eval| {
            eval.alloca_init(fields.len(), Value::new_none, |values, eval| {
                for ((name, field), slot) in fields.iter().zip(values.iter_mut()) {
                    *slot = match field.default {
                        None => {
                            let v: Value = param_parser.next()?;
                            field.typ.check_type(v, Some(name))?;
                            v
                        }
                        Some(default) => {
                            let v: Option<Value> = param_parser.next_opt()?;
                            match v {
                                None => {
                                    // The default was checked by `field()`, but it may have been
                                    // mutated since if the module is not frozen yet.
                                    field.typ.check_type(default, Some(name))?;
                                    default
                                }
                                Some(v) => {
                                    field.typ.check_type(v, Some(name))?;
                                    v
                                }
                            }
                        }
                    };
                }
                Ok(eval.heap().alloc_record(this.into(), values))
            })
        })
    }

    fn eval_type(this: Self) -> Option<Ty> {
        this.ty_record_data().map(|t| t.ty_record.dupe())
    }

    fn typechecker_ty(this: Self) -> Ty {
        match this.ty_record_data() {
            Some(t) => t.ty_record_type.dupe(),
            None => Self::starlark_type_repr(),
        }
    }

    fn export_as(
        this: Self,
        variable_name: &str,
        _eval: &mut Evaluator<'v, '_, '_>,
    ) -> crate::Result<()> {
        with_record_type!(&this, |r| r.export_as(variable_name))
    }

    /// The type's page: its fields, and how an instance is made.
    fn documentation(this: Self) -> DocItem {
        let Some(ty_record_data) = this.ty_record_data() else {
            // A record type that was never given a name makes no instance.
            return DocItem::Member(DocMember::Property(DocProperty {
                docs: None,
                typ: Self::starlark_type_repr(),
            }));
        };
        let fields = this.fields();
        DocItem::Type(DocType {
            docs: None,
            members: fields
                .iter()
                .map(|(name, field)| {
                    let property = DocProperty {
                        docs: None,
                        typ: field.ty(),
                    };
                    (name.clone(), DocMember::Property(property))
                })
                .collect(),
            ty: ty_record_data.ty_record.dupe(),
            constructor: Some(DocFunction {
                docs: None,
                params: DocParams {
                    named_only: fields
                        .iter()
                        .map(|(name, field)| DocParam {
                            name: name.clone(),
                            docs: None,
                            typ: field.ty(),
                            default_value: field.default.map(|default| default.to_repr()),
                        })
                        .collect(),
                    ..DocParams::default()
                },
                ret: DocReturn {
                    docs: None,
                    typ: ty_record_data.ty_record.dupe(),
                },
            }),
        })
    }

    #[starlark(attribute)]
    fn r#type(this: RecordTypeView<'v>) -> starlark::Result<&'v str> {
        Ok(this
            .ty_record_data()
            .map_or(Record::TYPE, |s| s.name.as_str()))
    }
}

#[starlark_value]
impl<'v> StarlarkValue<'v> for RecordType<'v> {
    type Type = RecordTypeView<'v>;
}

#[starlark_value(alloc = frozen)]
impl<'v> StarlarkValue<'v> for FrozenRecordType<'v> {
    type Type = RecordTypeView<'v>;
}

#[cfg(test)]
mod tests {
    use crate::assert;
    use crate::assert::Assert;

    #[test]
    fn test_record_type_as_type_pass() {
        assert::pass(
            r"
RecPass = record(a = field(int), b = field(int))

def f_pass(x: RecPass):
    return x.a

f_pass(RecPass(a = 1, b = 2))
",
        );
    }

    #[test]
    fn test_record_type_as_type_compile_time() {
        assert::fail_golden(
            "src/values/types/record/record_type/record_type_as_type_compile_time.golden",
            r"
RecFailCt1 = record(a = field(int), b = field(int))
RecFailCt2 = record(a = field(int), b = field(int))

def f_fail_ct(x: RecFailCt1):
    return x.a

def test():
    f_fail_ct(RecFailCt2(a = 1, b = 2))
",
        );
    }

    #[test]
    fn test_record_type_as_type_runtime() {
        assert::fail_golden(
            "src/values/types/record/record_type/record_type_as_type_runtime.golden",
            r"
RecFailRt1 = record(a = field(int), b = field(int))
RecFailRt2 = record(a = field(int), b = field(int))

def f_fail_rt(x: RecFailRt1):
    return x.a

noop(f_fail_rt)(RecFailRt2(a = 1, b = 2))
",
        );
    }

    /// Two record types that one function makes, at one call of `record`.
    #[test]
    fn test_record_types_made_at_one_call_site() {
        assert::pass(
            r#"
def make(t):
    return record(a = t)

A = make(int)
B = make(str)

def takes_a(x: A):
    return x.a

# The two are one type: a `B` is an `A`, and is taken where an `A` is annotated.
assert_true(isinstance(B(a = "x"), A))
assert_eq("x", noop(takes_a)(B(a = "x")))

def test():
    # To the typechecker too.
    takes_a(B(a = "x"))
"#,
        );
    }

    /// Two record types of one name that one function makes for two modules.
    #[test]
    fn test_record_types_made_at_one_call_site_for_two_modules() {
        let mut a = Assert::new();
        a.module("make", "def make(t):\n    return record(a = t)\n");
        a.module("other", "load('make', 'make')\nT = make(int)\n");
        a.pass(
            r#"
load("make", "make")
load("other", Other = "T")

T = make(str)

# The two are one type.
assert_true(isinstance(T(a = "x"), Other))
"#,
        );
    }

    #[test]
    fn test_anon_record() {
        assert::fail_golden(
            "src/values/types/record/record_type/anon_record.golden",
            "record(a = field(int))(a = 1)",
        );
    }

    #[test]
    fn test_missing_field_error() {
        assert::fail_golden(
            "src/values/types/record/record_type/missing_field_error.golden",
            r#"
RecFail = record(a = field(int), b = field(int))

_x = RecFail(a = 1)
"#,
        );
    }
}
