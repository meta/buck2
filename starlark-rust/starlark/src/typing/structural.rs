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
use std::fmt::Display;
use std::fmt::Formatter;
use std::sync::Arc;

use allocative::Allocative;
use dupe::Dupe;
use mini_map::MiniFixedSortedMap;
use pagable::Pagable;
use pagable::pagable_typetag;

use crate::typing::Ty;
use crate::typing::TyBasic;
use crate::typing::TyStarlarkValue;
use crate::typing::TypingBinOp;
use crate::typing::TypingOracleCtx;
use crate::typing::error::TypingNoContextError;
use crate::typing::error::TypingNoContextOrInternalError;
use crate::util::arc_str::ArcStr;
use crate::values::Value;
use crate::values::namespace::Namespace;
use crate::values::starlark_type_id::StarlarkTypeId;
use crate::values::structs::Struct;
use crate::values::typing::type_compiled::alloc::TypeMatcherAlloc;
use crate::values::typing::type_compiled::type_matcher::TypeMatcher;
use crate::values::typing::type_compiled::type_matcher::TypeMatcherDyn;

#[derive(Allocative, Eq, PartialEq, Hash, Debug, Clone, Copy, Dupe, Pagable)]
#[pagable_typetag(TypeMatcherDyn)]
struct StructMatcher;

impl TypeMatcher for StructMatcher {
    fn matches(&self, value: Value) -> bool {
        Struct::is_instance(value)
    }

    fn is_stable(&self) -> bool {
        true
    }
}

#[derive(Allocative, Eq, PartialEq, Hash, Debug, Clone, Copy, Dupe, Pagable)]
#[pagable_typetag(TypeMatcherDyn)]
struct NamespaceMatcher;

impl TypeMatcher for NamespaceMatcher {
    fn matches(&self, value: Value) -> bool {
        value.starlark_type_id() == StarlarkTypeId::of::<Namespace<'static>>()
    }

    fn is_stable(&self) -> bool {
        true
    }
}

/// The Starlark type whose values the values of a [`TyStructural`] are.
#[derive(
    Debug, Clone, Copy, Dupe, PartialEq, Eq, Hash, PartialOrd, Ord, Allocative, Pagable
)]
pub(crate) enum TyStructuralKind {
    Struct,
    Namespace,
}

/// The type of a struct or of a namespace, by the fields it has.
#[derive(
    Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Allocative, Pagable
)]
pub struct TyStructural {
    pub(crate) kind: TyStructuralKind,
    /// The fields that are definitely present in the struct, with their types.
    pub(crate) fields: MiniFixedSortedMap<ArcStr, Ty>,
    /// [`true`] if there might be additional fields not captured above,
    /// [`false`] if this struct has no extra members.
    pub(crate) extra: bool,
}

impl TyStructural {
    /// Any struct.
    pub fn any() -> TyStructural {
        TyStructural {
            kind: TyStructuralKind::Struct,
            fields: MiniFixedSortedMap::new(),
            extra: true,
        }
    }
}

impl TyStructural {
    pub(crate) fn as_name(&self) -> &'static str {
        match self.kind {
            TyStructuralKind::Struct => "struct",
            TyStructuralKind::Namespace => "namespace",
        }
    }

    /// The type of `this op rhs`, where `this` is this type.
    pub(crate) fn bin_op(
        &self,
        this: &TyBasic,
        bin_op: TypingBinOp,
        rhs: &TyBasic,
        ctx: &TypingOracleCtx,
    ) -> Result<Ty, TypingNoContextOrInternalError> {
        match (self.kind, bin_op) {
            // A struct is ordered, a namespace is not.
            (TyStructuralKind::Struct, TypingBinOp::Less) => {
                if ctx.intersects_basic(this, rhs)? {
                    Ok(Ty::bool())
                } else {
                    Err(TypingNoContextOrInternalError::Typing)
                }
            }
            _ => Err(TypingNoContextOrInternalError::Typing),
        }
    }

    pub(crate) fn attribute(&self, attr: &str) -> Result<Ty, TypingNoContextError> {
        match self.fields.get(attr) {
            Some(ty) => Ok(ty.clone()),
            None if self.extra => Ok(Ty::any()),
            _ => Err(TypingNoContextError),
        }
    }

    /// Whether a value of this type may be of `other`, as far as this type knows. Not asked
    /// of a type and itself.
    pub(crate) fn intersects_one_side(&self, other: &TyBasic) -> bool {
        // Not by the fields: any two types of structs are taken to share a value, and any
        // two of namespaces.
        matches!(other, TyBasic::Structural(other) if other.kind == self.kind)
    }

    /// The union of the two as one type, if they are types of structs with the same fields:
    /// each field is then of either's type.
    pub(crate) fn union2(a: Arc<Self>, b: Arc<Self>) -> Result<Arc<Self>, (Arc<Self>, Arc<Self>)> {
        if a == b {
            // Fast path.
            Ok(a)
        } else if a.kind == TyStructuralKind::Struct
            && b.kind == TyStructuralKind::Struct
            && a.extra == b.extra
            && itertools::equal(a.fields.keys(), b.fields.keys())
        {
            let mut fields = Vec::new();
            for ((a_k, a_v), (b_k, b_v)) in a.fields.iter().zip(&b.fields) {
                assert_eq!(a_k, b_k);
                fields.push((a_k.dupe(), Ty::union2(a_v.clone(), b_v.clone())));
            }
            Ok(Arc::new(TyStructural {
                kind: TyStructuralKind::Struct,
                fields: MiniFixedSortedMap::from_iter(fields),
                extra: a.extra,
            }))
        } else {
            Err((a, b))
        }
    }

    /// The Starlark type whose values the values of this type are.
    pub(crate) fn starlark_value(&self) -> TyStarlarkValue {
        match self.kind {
            TyStructuralKind::Struct => TyStarlarkValue::new::<Struct>(),
            TyStructuralKind::Namespace => TyStarlarkValue::new::<Namespace<'static>>(),
        }
    }

    pub(crate) fn matcher<T: TypeMatcherAlloc>(&self, factory: T) -> T::Result {
        match self.kind {
            TyStructuralKind::Struct => factory.alloc(StructMatcher),
            TyStructuralKind::Namespace => factory.alloc(NamespaceMatcher),
        }
    }
}

impl Display for TyStructural {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let TyStructural {
            kind,
            fields,
            extra,
        } = self;
        display_container::fmt_container(
            f,
            match kind {
                TyStructuralKind::Struct => "struct(",
                TyStructuralKind::Namespace => "namespace(",
            },
            ")",
            display_container::iter_display_chain(
                fields.iter().map(|(k, v)| format!("{k} = {v}")),
                extra.then_some(".."),
            ),
        )
    }
}
