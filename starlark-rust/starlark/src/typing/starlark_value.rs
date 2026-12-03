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

use std::cmp::Ordering;
use std::fmt;
use std::fmt::Debug;
use std::fmt::Display;
use std::fmt::Formatter;
use std::hash::Hash;
use std::hash::Hasher;
use std::marker::PhantomData;

use allocative::Allocative;
use dupe::Dupe;
use starlark_map::Hashed;
use starlark_syntax::codemap::Span;

use crate::docs::DocType;
use crate::environment::NativeMethod;
use crate::typing::Ty;
use crate::typing::TyBasic;
use crate::typing::TypingBinOp;
use crate::typing::TypingOracleCtx;
use crate::typing::TypingUnOp;
use crate::typing::error::TypingError;
use crate::typing::error::TypingNoContextError;
use crate::typing::error::TypingNoContextOrInternalError;
use crate::values::StarlarkType;
use crate::values::StarlarkTypeExpr;
use crate::values::StarlarkValue;
use crate::values::StringValue;
use crate::values::Value;
use crate::values::dict::value::FrozenDict;
use crate::values::float::StarlarkFloat;
use crate::values::function::NativeConstructor;
use crate::values::list::value::FrozenList;
use crate::values::none::NoneType;
use crate::values::predicate::AnyRepresentation;
use crate::values::predicate::Membership;
use crate::values::predicate::Memberships;
use crate::values::predicate::Predicate;
use crate::values::predicate::is_predicate;
use crate::values::set::value::FrozenSet;
use crate::values::starlark_type_id::StarlarkTypeId;
use crate::values::string::str_type::StarlarkStr;
use crate::values::traits::StarlarkTypeVTable;
use crate::values::traits::StarlarkTypeVTableGet;
use crate::values::tuple::value::Tuple;
use crate::values::types::bigint::StarlarkBigInt;
use crate::values::types::bool::value::StarlarkBool;
use crate::values::typing::type_compiled::alloc::TypeMatcherAlloc;
use crate::values::typing::type_compiled::matchers::StarlarkTypeIdMatcher;

#[derive(Debug, thiserror::Error)]
enum TyStarlarkValueError {
    #[error("Type `{0}` is not callable")]
    NotCallable(TyStarlarkValue),
}

// This is a bit suboptimal for binary size:
// we have two vtable instances for each type: this one, and the one within `AValue` vtable.
#[doc(hidden)]
pub struct TyStarlarkValueVTable {
    type_name: &'static str,
    vtable: StarlarkTypeVTable,
    starlark_type_id: StarlarkTypeId,
    /// What the vtable of a representation holds: the typechecker reads the list that the
    /// runtime check reads.
    memberships: &'static [Membership<AnyRepresentation>],
    /// The type's `starlark_type_repr`, `DOCS` and `CONSTRUCTOR`.
    type_repr: fn() -> Ty,
    docs: Option<&'static str>,
    constructor: Option<NativeConstructor>,
    /// Never called: a function whose compilation emits the program constructor that
    /// registers this vtable for paging, see [`registry`]. Being named here is what keeps it
    /// in a binary that has the vtable.
    #[cfg(feature = "pagable")]
    #[allow(dead_code)]
    registration: extern "C" fn(),
}

/// The typing vtables that are in the binary, by index: a [`TyStarlarkValue`] is paged as
/// the index of its vtable.
///
/// A vtable gets here by itself. There is no entry point to register it from, as there is
/// for the vtable of a value: a vtable is made in a `const fn`, mostly in a constant. So the
/// vtable holds the address of [`anchor`], which is never called. A vtable that is in the
/// binary keeps the function in it, and compiling the function emits a program constructor,
/// one per monomorphization, that pushes the vtable when the image loads.
#[cfg(feature = "pagable")]
mod registry {
    use std::collections::HashMap;
    use std::sync::LazyLock;
    use std::sync::Mutex;

    use crate::typing::starlark_value::TyStarlarkValueVTable;
    use crate::typing::starlark_value::TyStarlarkValueVTableGet;
    use crate::values::StarlarkValue;
    use crate::values::starlark_type_id::StarlarkTypeId;

    /// What the constructors push. [`REGISTRY`] drains it when it is first built, strictly
    /// after constructors have run.
    static ACCUMULATOR: Mutex<Vec<&'static TyStarlarkValueVTable>> = Mutex::new(Vec::new());

    extern "C" fn register<'v, T: StarlarkValue<'v>>() {
        ACCUMULATOR
            .lock()
            .expect("typing vtable accumulator mutex should not be poisoned")
            .push(&TyStarlarkValueVTableGet::<T>::VTABLE);
    }

    #[inline(never)]
    pub(super) extern "C" fn anchor<'v, T: StarlarkValue<'v>>() {
        pagable::__pagable_emit_generic_typetag_registration!(register::<'v, T>);
    }

    struct Registry {
        /// Index → vtable.
        vtables: Vec<&'static TyStarlarkValueVTable>,
        /// Type → index.
        indices: HashMap<StarlarkTypeId, u32>,
    }

    static REGISTRY: LazyLock<Registry> = LazyLock::new(|| {
        // One vtable per type. A type is pushed more than once: by each of its
        // representations, whose vtables are equal to the typechecker, and by each crate that
        // instantiated one.
        let mut by_type: HashMap<StarlarkTypeId, &'static TyStarlarkValueVTable> = HashMap::new();
        let pushed = std::mem::take(
            &mut *ACCUMULATOR
                .lock()
                .expect("typing vtable accumulator mutex should not be poisoned"),
        );
        for vtable in pushed {
            by_type.entry(vtable.starlark_type_id).or_insert(vtable);
        }
        // Sorted so that an index depends only on the set of types, which makes it stable
        // across runs of the same binary.
        let mut vtables: Vec<&'static TyStarlarkValueVTable> = by_type.into_values().collect();
        vtables.sort_unstable_by_key(|vtable| vtable.starlark_type_id);
        let indices = vtables
            .iter()
            .enumerate()
            .map(|(index, vtable)| (vtable.starlark_type_id, index as u32))
            .collect();
        Registry { vtables, indices }
    });

    /// The index of the vtable's type.
    ///
    /// A vtable that did not register is found out here and not when the registry is built:
    /// the registry never hears of one. The error names the type.
    pub(super) fn index_of(vtable: &TyStarlarkValueVTable) -> anyhow::Result<u32> {
        REGISTRY
            .indices
            .get(&vtable.starlark_type_id)
            .copied()
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "The typing vtable of `{}` is not registered for paging; {} are. A vtable \
                     registers itself through a program constructor when the binary is loaded, \
                     so this one's did not run",
                    vtable.type_name,
                    REGISTRY.vtables.len(),
                )
            })
    }

    pub(super) fn by_index(index: u32) -> anyhow::Result<&'static TyStarlarkValueVTable> {
        REGISTRY
            .vtables
            .get(index as usize)
            .copied()
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "No typing vtable is registered for paging at index {index}; {} are",
                    REGISTRY.vtables.len(),
                )
            })
    }
}

#[doc(hidden)]
pub struct TyStarlarkValueVTableGet<'v, T: StarlarkValue<'v>>(PhantomData<&'v T>);

impl<'v, T: StarlarkValue<'v>> TyStarlarkValueVTableGet<'v, T> {
    /// Everything here is the type's, so the representations of a type hold equal vtables,
    /// but for the conversions of `memberships`, which nothing calls from here.
    #[doc(hidden)]
    pub const VTABLE: TyStarlarkValueVTable = TyStarlarkValueVTable {
        type_name: <T::Type as StarlarkType<'v>>::TYPE,
        vtable: StarlarkTypeVTableGet::<T::Type>::VTABLE,
        starlark_type_id: StarlarkTypeId::of::<T>(),
        memberships: Membership::in_vtable(<T::Type as Memberships<'v, T>>::MEMBERSHIPS),
        type_repr: <T::Type as StarlarkTypeExpr<'v>>::starlark_type_repr,
        docs: <T::Type as StarlarkType<'v>>::DOCS,
        constructor: <T::Type as StarlarkType<'v>>::CONSTRUCTOR,
        #[cfg(feature = "pagable")]
        registration: registry::anchor::<'v, T>,
    };
}

/// Internal: emits its body only when `pagable` feature is enabled
#[cfg(feature = "pagable")]
#[doc(hidden)]
#[macro_export]
macro_rules! __starlark_pagable_only {
    ($($body:tt)*) => { $($body)* };
}

#[cfg(not(feature = "pagable"))]
#[doc(hidden)]
#[macro_export]
macro_rules! __starlark_pagable_only {
    ($($body:tt)*) => {};
}

/// Type implementation where typing is handled by the `StarlarkValue` trait implementation.
#[derive(Allocative, Clone, Copy, Dupe)]
pub struct TyStarlarkValue {
    #[allocative(skip)]
    vtable: &'static TyStarlarkValueVTable,
}

impl Debug for TyStarlarkValue {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("TyStarlarkValue")
            .field("type_name", &self.vtable.type_name)
            .finish_non_exhaustive()
    }
}

impl Display for TyStarlarkValue {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(match self.vtable.type_name {
            "string" => "str",
            "NoneType" => "None",
            name => name,
        })
    }
}

impl PartialEq for TyStarlarkValue {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.vtable.starlark_type_id == other.vtable.starlark_type_id
    }
}

impl Eq for TyStarlarkValue {}

impl Hash for TyStarlarkValue {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // Hash type name because type id is not stable.
        // TODO(nga): store hash in vtable.
        self.vtable.type_name.hash(state);
    }
}

impl PartialOrd for TyStarlarkValue {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for TyStarlarkValue {
    fn cmp(&self, other: &Self) -> Ordering {
        self.vtable.type_name.cmp(other.vtable.type_name)
    }
}

// Wrappers derive `Pagable` unconditionally, so these impls must exist in
// both modes; the body is unreachable when `pagable` is off.
impl pagable::PagableSerialize for TyStarlarkValue {
    fn pagable_serialize(
        &self,
        serializer: &mut dyn pagable::PagableSerializer,
    ) -> pagable::Result<()> {
        #[cfg(feature = "pagable")]
        {
            registry::index_of(self.vtable)?.pagable_serialize(serializer)
        }
        #[cfg(not(feature = "pagable"))]
        {
            let _ = serializer;
            unreachable!("pagable serialization requires the `pagable` feature")
        }
    }
}

impl<'de> pagable::PagableDeserialize<'de> for TyStarlarkValue {
    fn pagable_deserialize<D: pagable::PagableDeserializer<'de> + ?Sized>(
        deserializer: &mut D,
    ) -> pagable::Result<Self> {
        #[cfg(feature = "pagable")]
        {
            let index = u32::pagable_deserialize(deserializer)?;
            Ok(TyStarlarkValue {
                vtable: registry::by_index(index)?,
            })
        }
        #[cfg(not(feature = "pagable"))]
        {
            let _ = deserializer;
            unreachable!("pagable deserialization requires the `pagable` feature")
        }
    }
}

impl TyStarlarkValue {
    /// Create a type instance from a representation of the type.
    pub const fn new<'v, T: StarlarkValue<'v>>() -> TyStarlarkValue {
        TyStarlarkValue {
            vtable: &TyStarlarkValueVTableGet::<T>::VTABLE,
        }
    }

    /// The type of `value`.
    ///
    /// Only for paging: a value's vtable says its type to the typechecker in a build that
    /// can page.
    pub(crate) fn of_value(value: Value<'_>) -> TyStarlarkValue {
        #[cfg(feature = "pagable")]
        {
            value.vtable().typing()
        }
        #[cfg(not(feature = "pagable"))]
        {
            let _ = value;
            unreachable!("pagable serialization requires the `pagable` feature")
        }
    }

    #[inline]
    pub(crate) fn starlark_type_id(self) -> StarlarkTypeId {
        self.vtable.starlark_type_id
    }

    pub(crate) fn as_name(self) -> &'static str {
        self.vtable.type_name
    }

    /// The type's name as a string value: what `type(x)` is for a value of the type.
    pub(crate) fn type_value(self) -> StringValue<'static> {
        (self.vtable.vtable.get_type_value_static)()
    }

    /// The type as a `Ty`, which for most types is this nominal type, and for a container
    /// or a type that is told apart by more than its Rust type is not.
    pub(crate) fn type_repr(self) -> Ty {
        (self.vtable.type_repr)()
    }

    /// The documentation of the type: its methods and attributes.
    pub(crate) fn documentation(self) -> DocType {
        DocType::of_type(
            self.vtable.docs,
            self.vtable.vtable.members,
            self.type_repr(),
        )
    }

    pub(crate) fn constructor(self) -> Option<NativeConstructor> {
        self.vtable.constructor
    }

    pub(crate) const fn int() -> TyStarlarkValue {
        TyStarlarkValue::new::<StarlarkBigInt>()
    }

    pub(crate) const fn float() -> TyStarlarkValue {
        TyStarlarkValue::new::<StarlarkFloat>()
    }

    pub(crate) const fn tuple() -> TyStarlarkValue {
        TyStarlarkValue::new::<Tuple>()
    }

    pub(crate) fn is_str(self) -> bool {
        self == TyStarlarkValue::new::<StarlarkStr>()
    }

    pub(crate) fn is_int(self) -> bool {
        self == TyStarlarkValue::new::<StarlarkBigInt>()
    }

    pub(crate) fn is_list(self) -> bool {
        self == TyStarlarkValue::new::<FrozenList>()
    }

    pub(crate) fn is_dict(self) -> bool {
        self == TyStarlarkValue::new::<FrozenDict>()
    }

    pub(crate) fn is_tuple(self) -> bool {
        self == TyStarlarkValue::new::<Tuple>()
    }

    pub(crate) fn is_set(self) -> bool {
        self == TyStarlarkValue::new::<FrozenSet>()
    }

    /// Result of applying unary operator to this type.
    pub(crate) fn un_op(self, un_op: TypingUnOp) -> Result<Ty, TypingNoContextError> {
        (self.vtable.vtable.un_op_result)(un_op).ok_or(TypingNoContextError)
    }

    /// The type of `self op rhs`.
    pub(crate) fn bin_op(
        self,
        op: TypingBinOp,
        rhs: &TyBasic,
        oracle: &TypingOracleCtx,
    ) -> Result<Ty, TypingNoContextOrInternalError> {
        oracle.operator_result((self.vtable.vtable.bin_op_signatures)(op), rhs)
    }

    /// The type of `lhs op self`, when `lhs` does not have the operator for `self`.
    pub(crate) fn rbin_op(
        self,
        op: TypingBinOp,
        lhs: &TyBasic,
        oracle: &TypingOracleCtx,
    ) -> Result<Ty, TypingNoContextOrInternalError> {
        oracle.operator_result((self.vtable.vtable.rbin_op_signatures)(op), lhs)
    }

    /// The type of `self[index]`.
    pub(crate) fn index(
        self,
        index: &TyBasic,
        oracle: &TypingOracleCtx,
    ) -> Result<Ty, TypingNoContextOrInternalError> {
        match (self.vtable.vtable.at_signature)() {
            Some(signature) => oracle.operator_result(vec![signature], index),
            None => Err(TypingNoContextOrInternalError::Typing),
        }
    }

    /// Whether a value of this type can be sliced.
    pub(crate) fn has_slice(self) -> bool {
        self.vtable.vtable.HAS_slice
    }

    pub(crate) fn is_indexable(self) -> bool {
        self.vtable.vtable.HAS_at
    }

    /// The predicate types the type says it is a member of.
    pub(crate) fn implemented_predicates(self) -> Vec<Predicate> {
        self.vtable
            .memberships
            .iter()
            .map(|membership| membership.predicate())
            .collect()
    }

    /// Whether the type says it is a member of the predicate type.
    pub(crate) fn implements(self, predicate: Predicate) -> bool {
        self.vtable
            .memberships
            .iter()
            .any(|membership| is_predicate(membership.predicate(), predicate))
    }

    /// The method of the type that is called `name`.
    pub(crate) fn method(self, name: &str) -> Option<&'static NativeMethod> {
        self.vtable
            .vtable
            .members?
            .table()
            .get_str(Hashed::new(name))?
            .as_method()
    }

    pub(crate) fn attr_from_methods(self, name: &str) -> Result<Ty, TypingNoContextError> {
        if let Some(members) = self.vtable.vtable.members {
            if let Some(member) = members.table().get_str(Hashed::new(name)) {
                return Ok(member.ty());
            }
        }
        Err(TypingNoContextError)
    }

    pub(crate) fn attr(self, name: &str) -> Result<Ty, TypingNoContextError> {
        if let Ok(ty) = self.attr_from_methods(name) {
            return Ok(ty);
        }
        if let Some(ty) = (self.vtable.vtable.attr_ty)(name) {
            return Ok(ty);
        }
        Err(TypingNoContextError)
    }

    pub(crate) fn is_callable(self) -> bool {
        self.vtable.vtable.HAS_invoke
    }

    pub(crate) fn validate_call(
        self,
        span: Span,
        oracle: TypingOracleCtx,
    ) -> Result<Ty, TypingError> {
        if self.is_callable() {
            Ok(Ty::any())
        } else {
            Err(oracle.mk_error(span, TyStarlarkValueError::NotCallable(self)))
        }
    }

    #[inline]
    pub(crate) fn is_iterable(vtable: &StarlarkTypeVTable) -> bool {
        vtable.HAS_iterate || vtable.HAS_iterate_collect
    }

    /// Instance of this type can be evaluated as a type.
    #[inline]
    pub(crate) fn is_type_from_vtable(vtable: &StarlarkTypeVTable) -> bool {
        vtable.HAS_eval_type
    }

    pub(crate) fn is_type(self) -> bool {
        Self::is_type_from_vtable(&self.vtable.vtable)
    }

    /// Whether values of this type belong to user-defined types, each of which it tells by
    /// its `type_instance_id`.
    pub(crate) fn has_instance_ids(self) -> bool {
        self.vtable.vtable.HAS_type_instance_id
    }

    pub(crate) fn iter_item(self) -> Result<Ty, TypingNoContextError> {
        if Self::is_iterable(&self.vtable.vtable) {
            Ok(Ty::any())
        } else {
            Err(TypingNoContextError)
        }
    }

    /// Convert to runtime type matcher.
    pub(crate) fn matcher<T: TypeMatcherAlloc>(self, matcher: T) -> T::Result {
        // First handle special cases that can match faster than default matcher.
        // These are optimizations.
        if self.vtable.starlark_type_id == StarlarkTypeId::of::<StarlarkBigInt>() {
            matcher.int()
        } else if self.vtable.starlark_type_id == StarlarkTypeId::of::<StarlarkBool>() {
            matcher.bool()
        } else if self.vtable.starlark_type_id == StarlarkTypeId::of::<NoneType>() {
            matcher.none()
        } else if self.vtable.starlark_type_id == StarlarkTypeId::of::<StarlarkStr>() {
            matcher.str()
        } else {
            matcher.alloc(StarlarkTypeIdMatcher::new(self))
        }
    }
}

#[cfg(all(test, feature = "pagable"))]
mod tests {
    use allocative::Allocative;
    use pagable::PagableDeserialize;
    use pagable::PagableSerialize;
    use pagable::testing::TestingDeserializer;
    use pagable::testing::TestingSerializer;
    use starlark_derive::ProvidesStaticType;
    use starlark_derive::StarlarkPagable;

    use super::*;
    use crate as starlark;
    use crate::values::any::StarlarkAny;
    use crate::values::any_complex::StarlarkAnyComplex;
    use crate::values::dict::value::FrozenDict;
    use crate::values::list::value::FrozenList;
    use crate::values::none::NoneType;
    use crate::values::tuple::value::Tuple;
    use crate::values::types::any_array::AnyArray;

    #[derive(Allocative, ProvidesStaticType, Debug, StarlarkPagable)]
    struct TestPayloadA;

    #[derive(Allocative, ProvidesStaticType, Debug, StarlarkPagable)]
    struct TestPayloadB;

    fn round_trip(value: TyStarlarkValue) -> TyStarlarkValue {
        let mut ser = TestingSerializer::new();
        value.pagable_serialize(&mut ser).unwrap();
        let bytes = ser.finish();
        let mut de = TestingDeserializer::new(&bytes);
        TyStarlarkValue::pagable_deserialize(&mut de).unwrap()
    }

    #[test]
    fn test_round_trip_simple_type() {
        // Simple non-generic type.
        let ty = TyStarlarkValue::new::<NoneType>();
        let restored = round_trip(ty);
        assert_eq!(ty, restored);
        assert_eq!(ty.to_string(), restored.to_string());
    }

    #[test]
    fn test_round_trip_frozen_generic() {
        // V-parameterized frozen variant.
        let ty = TyStarlarkValue::new::<FrozenDict>();
        let restored = round_trip(ty);
        assert_eq!(ty, restored);
    }

    #[test]
    fn test_round_trip_live_generic_matches_frozen_canonical() {
        // `Tuple<'static>` and `Tuple<'v>` are the same representation at two brands; they
        // should be indistinguishable.
        let ty_frozen = TyStarlarkValue::new::<Tuple<'static>>();
        let ty_live = TyStarlarkValue::new::<Tuple>();
        assert_eq!(ty_frozen, ty_live);
        assert_eq!(round_trip(ty_frozen), ty_frozen);
        assert_eq!(round_trip(ty_live), ty_live);
    }

    #[test]
    fn test_distinct_types_are_distinct() {
        // Different types must produce distinct TyStarlarkValues and distinct
        // pagable indices (otherwise round-tripping would mix them up).
        let a = TyStarlarkValue::new::<NoneType>();
        let b = TyStarlarkValue::new::<FrozenDict>();
        let c = TyStarlarkValue::new::<FrozenList>();
        assert_ne!(a, b);
        assert_ne!(a, c);
        assert_ne!(b, c);
        assert_eq!(round_trip(a), a);
        assert_eq!(round_trip(b), b);
        assert_eq!(round_trip(c), c);
    }

    #[test]
    fn test_starlark_any_per_t_distinct() {
        // Different T's must each get their own typing vtable entry.
        use starlark_syntax::codemap::CodeMap;

        use crate::environment::Globals;

        let any_codemap = TyStarlarkValue::new::<StarlarkAny<CodeMap>>();
        let any_globals = TyStarlarkValue::new::<StarlarkAny<Globals>>();
        assert_ne!(any_codemap, any_globals);
        assert_eq!(round_trip(any_codemap), any_codemap);
        assert_eq!(round_trip(any_globals), any_globals);

        // And neither collides with a non-wrapped registered type.
        assert_ne!(any_codemap, TyStarlarkValue::new::<NoneType>());
    }

    #[test]
    fn test_any_array_per_t_distinct() {
        // Same contract for `AnyArray<T>`: different T gets different entry.
        use crate::eval::bc::stack_ptr::BcSlotOut;
        use crate::eval::runtime::slots::LocalSlotId;

        let arr_slot = TyStarlarkValue::new::<AnyArray<LocalSlotId>>();
        let arr_bc = TyStarlarkValue::new::<AnyArray<BcSlotOut>>();
        assert_ne!(arr_slot, arr_bc);
        assert_eq!(round_trip(arr_slot), arr_slot);
        assert_eq!(round_trip(arr_bc), arr_bc);
    }

    #[test]
    fn test_starlark_any_complex_per_t_distinct() {
        // Per-T typing vtable registration for `StarlarkAnyComplex<T>`: each
        // concrete `T` gets its own entry, round-trip preserves identity.
        let ty_a = TyStarlarkValue::new::<StarlarkAnyComplex<TestPayloadA>>();
        let ty_b = TyStarlarkValue::new::<StarlarkAnyComplex<TestPayloadB>>();
        assert_ne!(ty_a, ty_b);
        assert_eq!(round_trip(ty_a), ty_a);
        assert_eq!(round_trip(ty_b), ty_b);
    }

    #[test]
    fn test_any_vs_any_array_same_t_distinct() {
        // `StarlarkAny<LocalSlotId>` and `AnyArray<LocalSlotId>` wrap the same T but are
        // different container types — their entries must not alias.
        use crate::eval::runtime::slots::LocalSlotId;

        let any_slot = TyStarlarkValue::new::<StarlarkAny<LocalSlotId>>();
        let arr_slot = TyStarlarkValue::new::<AnyArray<LocalSlotId>>();
        assert_ne!(any_slot, arr_slot);
        assert_eq!(round_trip(any_slot), any_slot);
        assert_eq!(round_trip(arr_slot), arr_slot);
    }

    #[test]
    fn test_multiple_values_in_one_stream() {
        // Two distinct types serialized/deserialized in one stream must each
        // round-trip to their own entry without cross-contamination.
        let none_ty = TyStarlarkValue::new::<NoneType>();
        let tuple_ty = TyStarlarkValue::new::<Tuple<'static>>();

        let mut ser = TestingSerializer::new();
        none_ty.pagable_serialize(&mut ser).unwrap();
        tuple_ty.pagable_serialize(&mut ser).unwrap();
        let bytes = ser.finish();

        let mut de = TestingDeserializer::new(&bytes);
        let restored_none = TyStarlarkValue::pagable_deserialize(&mut de).unwrap();
        let restored_tuple = TyStarlarkValue::pagable_deserialize(&mut de).unwrap();
        assert_eq!(restored_none, none_ty);
        assert_eq!(restored_tuple, tuple_ty);
        assert_ne!(restored_none, restored_tuple);
    }

    /// A type whose `TyStarlarkValue` is made in a constant and nowhere else. Its block
    /// writes `starlark_type_repr`, so `#[starlark_value]` does not write the one call of
    /// `TyStarlarkValue::new` that runs for an ordinary type.
    mod made_in_a_constant {
        use allocative::Allocative;
        use starlark_derive::NoSerialize;
        use starlark_derive::ProvidesStaticType;
        use starlark_derive::StarlarkPagable;
        use starlark_derive::starlark_value;

        use crate as starlark;
        use crate::typing::Ty;
        use crate::typing::starlark_value::TyStarlarkValue;
        use crate::values::StarlarkValue;

        #[derive(
            Debug,
            derive_more::Display,
            Allocative,
            ProvidesStaticType,
            NoSerialize,
            StarlarkPagable
        )]
        #[display("MadeInAConstant")]
        struct MadeInAConstant;

        #[starlark_value(type = "MadeInAConstant")]
        impl<'v> StarlarkValue<'v> for MadeInAConstant {
            fn starlark_type_repr() -> Ty {
                Ty::any()
            }
        }

        static MADE_IN_A_CONSTANT: TyStarlarkValue = TyStarlarkValue::new::<MadeInAConstant>();

        /// The vtable is in the binary as the data of the static, and no code that runs
        /// makes it. It is registered all the same: this is the case that a registration
        /// from where the vtable is made, in the `const fn`, would miss.
        #[test]
        fn test_round_trip_type_made_only_in_a_constant() {
            assert_eq!(super::round_trip(MADE_IN_A_CONSTANT), MADE_IN_A_CONSTANT);
        }
    }
}
