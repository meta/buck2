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

//! The `Ty` of a [predicate type](crate::values::predicate).

use std::cmp::Ordering;
use std::fmt;
use std::fmt::Display;
use std::fmt::Formatter;

use allocative::Allocative;
use dupe::Dupe;
use pagable::Pagable;
use pagable::pagable_typetag;

use crate::typing::TyBasic;
use crate::typing::TyStarlarkValue;
use crate::values::Value;
use crate::values::predicate::Predicate;
use crate::values::typing::type_compiled::alloc::TypeMatcherAlloc;
use crate::values::typing::type_compiled::type_matcher::TypeMatcher;
use crate::values::typing::type_compiled::type_matcher::TypeMatcherDyn;

/// Matches the values of a predicate type, by the check its `get` is.
#[derive(Allocative, Debug, Clone, Pagable)]
#[pagable_typetag(TypeMatcherDyn)]
struct IsPredicate {
    predicate: Predicate,
}

impl TypeMatcher for IsPredicate {
    fn matches(&self, value: Value) -> bool {
        self.predicate.matches(value)
    }

    fn is_stable(&self) -> bool {
        true
    }
}

/// A predicate type: a named type whose members are the nominal types that say so, or that its
/// declaration names.
///
/// It is not a union. The members are not enumerable, since a crate downstream of the
/// declaration can add one, so the type answers for one type at a time, and says "maybe" where
/// the answer would need the whole set: an operation on a value of the type is not checked,
/// and two predicate types intersect.
#[derive(Debug, Clone, Copy, Dupe, PartialEq, Eq, Hash, Allocative, Pagable)]
pub struct TyPredicate {
    predicate: Predicate,
}

impl PartialOrd for TyPredicate {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for TyPredicate {
    fn cmp(&self, other: &Self) -> Ordering {
        self.predicate.value().cmp(other.predicate.value())
    }
}

impl TyPredicate {
    pub(crate) fn new(predicate: Predicate) -> TyPredicate {
        TyPredicate { predicate }
    }

    pub(crate) fn predicate(&self) -> Predicate {
        self.predicate
    }

    pub(crate) fn name(&self) -> &'static str {
        self.predicate.name()
    }

    /// Whether the nominal type is a member: its block says so, or the declaration names it.
    pub(crate) fn has_member(&self, ty: TyStarlarkValue) -> bool {
        ty.implements(self.predicate) || self.predicate.upstream_members().contains(&ty)
    }
}

impl Display for TyPredicate {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(self.predicate.name())
    }
}

impl TyPredicate {
    /// Whether a value of this type may be of `other`, as far as this type knows. Not asked
    /// of a type and itself.
    pub(crate) fn intersects_one_side(&self, other: &TyBasic) -> bool {
        match other {
            // The values of a user-defined type are values of its Starlark type, so it is a
            // member if that is.
            TyBasic::Nominal(other) => self.has_member(other.base()),
            TyBasic::Predicate(_) | TyBasic::Callable(_) => true,
            _ => false,
        }
    }

    pub(crate) fn matcher<T: TypeMatcherAlloc>(&self, factory: T) -> T::Result {
        factory.alloc(IsPredicate {
            predicate: self.predicate,
        })
    }
}
