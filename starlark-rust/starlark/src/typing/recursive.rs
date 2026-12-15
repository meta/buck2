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

//! The `Ty` of a [recursive type](crate::values::recursive_type).

use std::cmp::Ordering;
use std::fmt;
use std::fmt::Display;
use std::fmt::Formatter;

use allocative::Allocative;
use dupe::Dupe;
use pagable::Pagable;
use pagable::pagable_typetag;

use crate::typing::Ty;
use crate::typing::TyBasic;
use crate::typing::TypingOracleCtx;
use crate::typing::error::InternalError;
use crate::values::Value;
use crate::values::recursive_type::RecursiveType;
use crate::values::typing::type_compiled::alloc::TypeMatcherAlloc;
use crate::values::typing::type_compiled::type_matcher::TypeMatcher;
use crate::values::typing::type_compiled::type_matcher::TypeMatcherDyn;

/// Matches the values of a recursive type, by the check its `get` is.
#[derive(Allocative, Debug, Clone, Pagable)]
#[pagable_typetag(TypeMatcherDyn)]
struct IsRecursive {
    recursive: RecursiveType,
}

impl TypeMatcher for IsRecursive {
    fn matches(&self, value: Value) -> bool {
        self.recursive.matches(value)
    }
}

/// A recursive type: a named type that stands for a type expression which mentions it.
///
/// It is not the expression: it prints as its name, and it is unfolded to the expression only
/// where it is compared with another type, one step at a time. What is done with a value of
/// the type is not checked. There is one recursive type per name.
#[derive(Debug, Clone, Copy, Dupe, PartialEq, Eq, Hash, Allocative, Pagable)]
pub struct TyRecursive {
    recursive: RecursiveType,
}

impl PartialOrd for TyRecursive {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for TyRecursive {
    fn cmp(&self, other: &Self) -> Ordering {
        self.recursive.value().cmp(other.recursive.value())
    }
}

impl TyRecursive {
    pub(crate) fn new(recursive: RecursiveType) -> TyRecursive {
        TyRecursive { recursive }
    }

    pub(crate) fn recursive(&self) -> RecursiveType {
        self.recursive
    }

    pub(crate) fn name(&self) -> &'static str {
        self.recursive.name()
    }
}

impl Display for TyRecursive {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(self.recursive.name())
    }
}

impl TyRecursive {
    /// Whether a value of this type may be of `other`, as far as this type knows. Not asked
    /// of a type and itself.
    pub(crate) fn intersects_one_side(
        &self,
        other: &TyBasic,
        ctx: TypingOracleCtx,
    ) -> Result<bool, InternalError> {
        // Another recursive type is "maybe": two names could unfold into each other forever.
        if let TyBasic::Recursive(_) = other {
            return Ok(true);
        }
        // The type takes what its expression takes. The expression mentions the type only
        // under a container, and each step into a container looks at an item type of `other`,
        // so this ends.
        Ok(
            ctx.intersects(&self.recursive.unfolded(), &Ty::basic(other.dupe()))?
                || matches!(other, TyBasic::Callable(_)),
        )
    }

    pub(crate) fn matcher<T: TypeMatcherAlloc>(&self, factory: T) -> T::Result {
        factory.alloc(IsRecursive {
            recursive: self.recursive,
        })
    }
}
