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

//! The type object: the value that is a type where a type is written.

use std::fmt;
use std::fmt::Display;
use std::fmt::Formatter;
use std::hash::Hash;
use std::marker::PhantomData;

use allocative::Allocative;
use dupe::Dupe;
use pagable::PagableDeserialize;
use pagable::PagableSerialize;
use starlark_derive::NoSerialize;
use starlark_derive::StarlarkPagable;
use starlark_derive::starlark_value;
use starlark_map::StarlarkHasher;

use crate as starlark;
use crate::any::ProvidesStaticType;
use crate::docs::DocItem;
use crate::docs::DocType;
use crate::environment::HasTypeSymbol;
use crate::environment::TypeSymbol;
use crate::eval::Arguments;
use crate::eval::Evaluator;
use crate::pagable::StarlarkDeserialize;
use crate::pagable::StarlarkDeserializeContext;
use crate::pagable::StarlarkSerialize;
use crate::pagable::StarlarkSerializeContext;
use crate::private::Private;
use crate::typing::Ty;
use crate::typing::TyBasic;
use crate::typing::TyStarlarkValue;
use crate::typing::arc_ty::ArcTy;
use crate::typing::tuple::TyTuple;
use crate::values::AllocFrozenValue;
use crate::values::AllocValue;
use crate::values::FrozenHeap;
use crate::values::Heap;
use crate::values::HeapEdge;
use crate::values::StarlarkValue;
use crate::values::Value;
use crate::values::ValueOf;
use crate::values::function::NativeConstructorParts;
use crate::values::function::NativeFunc;
use crate::values::types::ellipsis::Ellipsis;
use crate::values::typing::TypeType;
use crate::values::typing::ty::AbstractType;
use crate::values::typing::type_compiled::compiled::TypeCompiled;

/// The type object of the type `T`: the value that is the type where a type is written, and
/// that is called as the type's constructor if the type has one.
///
/// `T` is a nominal type or any of its representations, a declared
/// [predicate type](crate::starlark_predicate_type) or a declared
/// [recursive type](crate::starlark_recursive_type): the types that have a name of their
/// own and a page in the documentation. A type expression that is none of those, such as a
/// union, has no type object; a Starlark program writes the expression.
///
/// The global that names a type is set with
/// [`GlobalsBuilder::type_symbol`](crate::environment::GlobalsBuilder::type_symbol). This is
/// for code that makes a type object as it runs:
///
/// ```
/// use allocative::Allocative;
/// use starlark::any::ProvidesStaticType;
/// use starlark::values::Heap;
/// use starlark::values::NoSerialize;
/// use starlark::values::StarlarkPagable;
/// use starlark::values::StarlarkValue;
/// use starlark::values::starlark_value;
/// use starlark::values::typing::TypeObject;
///
/// #[derive(
///     Debug,
///     derive_more::Display,
///     Allocative,
///     ProvidesStaticType,
///     NoSerialize,
///     StarlarkPagable
/// )]
/// struct StarlarkTemperature;
///
/// #[starlark_value(type = "temperature")]
/// impl<'v> StarlarkValue<'v> for StarlarkTemperature {}
///
/// Heap::temp(|heap| {
///     let ty = heap.alloc(TypeObject::<StarlarkTemperature>::new());
///     assert_eq!(ty.to_value().to_string(), "temperature");
/// });
/// ```
///
/// A type object is told by its type: two of one type are equal wherever each is allocated,
/// and one is written to a page as the type.
pub struct TypeObject<T>(PhantomData<fn(&T)>);

impl<T: HasTypeSymbol> TypeObject<T> {
    /// The type object of `T`.
    pub const fn new() -> TypeObject<T> {
        TypeObject(PhantomData)
    }
}

impl<'v, T: HasTypeSymbol> AllocValue<'v> for TypeObject<T> {
    type Type = TypeType;

    fn alloc_value(self, heap: Heap<'v>) -> ValueOf<'v, TypeType> {
        let object = match CallableTypeObject::new(T::TYPE_SYMBOL) {
            Some(object) => heap.alloc(object).to_value(),
            None => heap.alloc(PlainTypeObject(T::TYPE_SYMBOL)).to_value(),
        };
        // Both values have `eval_type`, which is all `TypeType` tests.
        ValueOf::new_unchecked(object)
    }
}

impl<'fv, T: HasTypeSymbol> AllocFrozenValue<'fv> for TypeObject<T> {
    type Type = TypeType;

    fn alloc_frozen_value(self, heap: FrozenHeap<'fv>) -> ValueOf<'fv, TypeType> {
        let object = match CallableTypeObject::new(T::TYPE_SYMBOL) {
            Some(object) => heap.alloc(object).to_value(),
            None => heap.alloc(PlainTypeObject(T::TYPE_SYMBOL)).to_value(),
        };
        // Both values have `eval_type`, which is all `TypeType` tests.
        ValueOf::new_unchecked(object)
    }
}

fn no_type_parameters(of: TypeSymbol) -> crate::Error {
    crate::Error::new_other(anyhow::anyhow!(
        "Type `{}` does not support type parameters",
        of.ty()
    ))
}

/// The type object of a type that has no constructor: an object that is only the type.
///
/// A type object that is called is another type of value, so that a value is callable to a
/// `typing.Callable` exactly if its type is.
#[derive(Debug, ProvidesStaticType, NoSerialize, Allocative, StarlarkPagable)]
struct PlainTypeObject(#[starlark_pagable(pagable)] TypeSymbol);

impl Display for PlainTypeObject {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        Display::fmt(&self.0.ty(), f)
    }
}

#[starlark_value(type = "type")]
impl<'v> StarlarkValue<'v> for PlainTypeObject {
    fn starlark_type_repr() -> Ty {
        AbstractType::starlark_type_repr()
    }

    fn eval_type(this: &Self) -> Option<Ty> {
        Some(this.0.ty())
    }

    fn at(this: &Self, _index: Value<'v>, _heap: Heap<'v>) -> crate::Result<Value<'v>> {
        Err(no_type_parameters(this.0))
    }

    fn documentation(this: &Self) -> DocItem {
        DocItem::Type(this.0.documentation())
    }

    fn equals(this: &Self, other: &Self) -> bool {
        this.0 == other.0
    }

    fn write_hash(this: &Self, hasher: &mut StarlarkHasher) {
        this.0.hash(hasher)
    }
}

/// The type object of a type that has a constructor: the value of `str`, `list` or
/// `cmd_args`. It is the type where a type is written, and it is called as the type's
/// constructor.
///
/// It holds the constructor as a native function holds its function, made from the type's
/// [`CONSTRUCTOR`](crate::values::StarlarkType::CONSTRUCTOR).
#[derive(Debug, ProvidesStaticType, NoSerialize, Allocative)]
pub(crate) struct CallableTypeObject {
    ty: TyStarlarkValue,
    /// At the `'static` brand: the signature of a native function holds no value of a heap.
    constructor: NativeFunc<'static>,
    name: &'static str,
    /// The type of this value to the checker: a function that is the type.
    value_ty: Ty,
    /// Whether the constructor is safe to run speculatively.
    speculative_exec_safe: bool,
}

impl CallableTypeObject {
    /// The type object of the type; `None` if the type has no constructor.
    fn new(of: TypeSymbol) -> Option<CallableTypeObject> {
        let ty = of.as_nominal()?;
        let NativeConstructorParts {
            name,
            components,
            signature,
            ty: value_ty,
            function,
        } = ty.constructor()?.parts();
        Some(CallableTypeObject {
            ty,
            constructor: NativeFunc(function, signature()),
            name,
            value_ty: value_ty.unwrap_or_else(|| components.make_type(Some(ty.type_repr()))),
            speculative_exec_safe: components.speculative_exec_safe,
        })
    }

    /// The type this is the type object of.
    pub(crate) fn ty(&self) -> TyStarlarkValue {
        self.ty
    }

    /// The type's constructor, which calling this runs.
    #[inline]
    pub(crate) fn constructor<'a, 'v>(&'a self) -> &'a NativeFunc<'v> {
        HeapEdge::immortal().rebrand_ref(&self.constructor)
    }

    /// What the constructor is called.
    pub(crate) fn name(&self) -> &'static str {
        self.name
    }

    pub(crate) fn speculative_exec_safe(&self) -> bool {
        self.speculative_exec_safe
    }

    /// The error of `[]` with `given` type parameters, which the type does not take.
    fn wrong_type_parameters(&self, given: usize) -> crate::Error {
        let takes = if self.ty.is_list() || self.ty.is_set() {
            "1 type parameter"
        } else if self.ty.is_dict() {
            "2 type parameters"
        } else {
            return no_type_parameters(TypeSymbol::nominal(self.ty));
        };
        crate::Error::new_other(anyhow::anyhow!(
            "Type `{}` takes {takes}, not {given}",
            self.ty
        ))
    }
}

impl Display for CallableTypeObject {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(self.name)
    }
}

// A type object is paged as its type, and made from the type again when it is read back.
impl StarlarkSerialize for CallableTypeObject {
    fn starlark_serialize(&self, ctx: &mut dyn StarlarkSerializeContext) -> crate::Result<()> {
        self.ty.pagable_serialize(ctx.pagable())?;
        Ok(())
    }
}

impl<'v> StarlarkDeserialize<'v> for CallableTypeObject {
    fn starlark_deserialize(
        ctx: &mut dyn StarlarkDeserializeContext<'_, 'v>,
    ) -> crate::Result<Self> {
        let ty = TyStarlarkValue::pagable_deserialize(ctx.pagable())?;
        CallableTypeObject::new(TypeSymbol::nominal(ty)).ok_or_else(|| {
            crate::Error::new_other(anyhow::anyhow!(
                "The type object of `{ty}` was paged out, and `{ty}` has no constructor"
            ))
        })
    }
}

#[starlark_value(type = "type")]
impl<'v> StarlarkValue<'v> for CallableTypeObject {
    fn starlark_type_repr() -> Ty {
        AbstractType::starlark_type_repr()
    }

    fn invoke(
        this: &Self,
        args: &Arguments<'v, '_>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> crate::Result<Value<'v>> {
        this.constructor().invoke(eval, args)
    }

    fn eval_type(this: &Self) -> Option<Ty> {
        Some(this.ty.type_repr())
    }

    fn get_attr(this: &Self, attribute: &str, _heap: Heap<'v>) -> Option<Value<'v>> {
        // `str.type` is what `type("")` is.
        (attribute == "type").then(|| this.ty.type_value().at().to_value())
    }

    fn dir_attr(_this: &Self) -> Vec<String> {
        vec!["type".to_owned()]
    }

    fn documentation(this: &Self) -> DocItem {
        DocItem::Type(DocType {
            constructor: this
                .ty
                .constructor()
                .map(|constructor| constructor.parts().components.into_function_docs()),
            ..this.ty.documentation()
        })
    }

    fn value_ty(this: &Self) -> Ty {
        this.value_ty.dupe()
    }

    fn at(this: &Self, index: Value<'v>, heap: Heap<'v>) -> crate::Result<Value<'v>> {
        let ty = if this.ty.is_list() {
            Ty::list(Ty::denoted_by(index)?)
        } else if this.ty.is_set() {
            Ty::set(Ty::denoted_by(index)?)
        } else if this.ty.is_tuple() {
            // The 1-tuple type, whatever the element type is: a tuple of types is itself a
            // type (the tuple of those types), so it is not read as a list of elements here.
            Ty::tuple(vec![Ty::denoted_by(index)?])
        } else {
            return Err(this.wrong_type_parameters(1));
        };
        Ok(TypeCompiled::from_ty(&ty, heap).to_inner())
    }

    fn at2(
        this: &Self,
        index0: Value<'v>,
        index1: Value<'v>,
        heap: Heap<'v>,
        _private: Private,
    ) -> crate::Result<Value<'v>> {
        let ty = if this.ty.is_dict() {
            Ty::dict(Ty::denoted_by(index0)?, Ty::denoted_by(index1)?)
        } else if this.ty.is_tuple() {
            let item = Ty::denoted_by(index0)?;
            if index1.downcast_ref::<Ellipsis>().is_some() {
                Ty::basic(TyBasic::Tuple(TyTuple::Of(ArcTy::new(item))))
            } else {
                Ty::tuple(vec![item, Ty::denoted_by(index1)?])
            }
        } else {
            return Err(this.wrong_type_parameters(2));
        };
        Ok(TypeCompiled::from_ty(&ty, heap).to_inner())
    }

    fn equals(this: &Self, other: &Self) -> bool {
        this.ty == other.ty
    }

    fn write_hash(this: &Self, hasher: &mut StarlarkHasher) {
        this.ty.hash(hasher)
    }
}
