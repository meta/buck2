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
use pagable::Pagable;
use starlark_syntax::codemap::Span;

use crate::typing::Ty;
use crate::typing::TyBasic;
use crate::typing::TyStarlarkValue;
use crate::typing::TyUser;
use crate::typing::TypingBinOp;
use crate::typing::TypingOracleCtx;
use crate::typing::TypingUnOp;
use crate::typing::call_args::TyCallArgs;
use crate::typing::error::TypingNoContextError;
use crate::typing::error::TypingNoContextOrInternalError;
use crate::typing::error::TypingOrInternalError;
use crate::values::typing::type_compiled::alloc::TypeMatcherAlloc;

/// A nominal type: every value of one Starlark type, or the values of it that are of one
/// user-defined type. A record type is user-defined: its values are the values of the Starlark
/// type `record` that it made, and it knows their fields.
#[derive(Clone, Dupe, Debug, Eq, PartialEq, Hash, Allocative, Pagable)]
pub struct TyNominal {
    base: TyStarlarkValue,
    user: Option<Arc<TyUser>>,
}

impl Display for TyNominal {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match &self.user {
            Some(user) => Display::fmt(user, f),
            None => Display::fmt(&self.base, f),
        }
    }
}

impl TyNominal {
    /// Every value of the Starlark type `ty`.
    pub(crate) const fn new(ty: TyStarlarkValue) -> TyNominal {
        TyNominal {
            base: ty,
            user: None,
        }
    }

    /// The user-defined type `user`.
    pub(crate) fn user(user: TyUser) -> TyNominal {
        TyNominal {
            base: user.base(),
            user: Some(Arc::new(user)),
        }
    }

    /// The Starlark type whose values the values of this type are. They need not be all of its
    /// values: [`as_starlark_value`](Self::as_starlark_value) is the type that is.
    pub(crate) fn base(&self) -> TyStarlarkValue {
        self.base
    }

    /// The Starlark type, if this type is every value of it.
    pub(crate) fn as_starlark_value(&self) -> Option<TyStarlarkValue> {
        match self.user {
            Some(_) => None,
            None => Some(self.base),
        }
    }

    /// The user-defined type, if this is one.
    pub(crate) fn as_user(&self) -> Option<&TyUser> {
        self.user.as_deref()
    }

    pub(crate) fn as_name(&self) -> &str {
        match &self.user {
            Some(user) => user.name(),
            None => self.base.as_name(),
        }
    }

    pub(crate) fn validate_call(
        &self,
        span: Span,
        args: &TyCallArgs,
        oracle: TypingOracleCtx,
    ) -> Result<Ty, TypingOrInternalError> {
        match &self.user {
            Some(user) => user.validate_call(span, args, oracle),
            None => Ok(self.base.validate_call(span, oracle)?),
        }
    }

    pub(crate) fn iter_item(&self) -> Result<Ty, TypingNoContextError> {
        match &self.user {
            Some(user) => user.iter_item(),
            None => self.base.iter_item(),
        }
    }

    /// The type of `self[index]`.
    pub(crate) fn index(
        &self,
        index: &TyBasic,
        oracle: &TypingOracleCtx,
    ) -> Result<Ty, TypingNoContextOrInternalError> {
        match &self.user {
            Some(user) => user.index(index, oracle),
            None => self.base.index(index, oracle),
        }
    }

    /// The type of a slice of a value of this type.
    pub(crate) fn slice(&self) -> Result<Ty, TypingNoContextError> {
        if self.base.has_slice() {
            // All known implementations of slice return self type.
            Ok(Ty::basic(TyBasic::Nominal(self.dupe())))
        } else {
            Err(TypingNoContextError)
        }
    }

    pub(crate) fn attr(&self, name: &str) -> Result<Ty, TypingNoContextError> {
        match &self.user {
            Some(user) => user.attribute(name),
            None => self.base.attr(name),
        }
    }

    /// Result of applying unary operator to this type.
    pub(crate) fn un_op(&self, un_op: TypingUnOp) -> Result<Ty, TypingNoContextError> {
        self.base.un_op(un_op)
    }

    /// The type of `self op rhs`.
    pub(crate) fn bin_op(
        &self,
        op: TypingBinOp,
        rhs: &TyBasic,
        oracle: &TypingOracleCtx,
    ) -> Result<Ty, TypingNoContextOrInternalError> {
        self.base.bin_op(op, rhs, oracle)
    }

    /// The type of `lhs op self`, when `lhs` does not have the operator for `self`.
    pub(crate) fn rbin_op(
        &self,
        op: TypingBinOp,
        lhs: &TyBasic,
        oracle: &TypingOracleCtx,
    ) -> Result<Ty, TypingNoContextOrInternalError> {
        self.base.rbin_op(op, lhs, oracle)
    }

    /// Whether a value of this type may be of `other`, as far as this type knows. Not asked
    /// of a type and itself.
    pub(crate) fn intersects_one_side(&self, other: &TyBasic) -> bool {
        let base_says = match other {
            TyBasic::Callable(_) => self.base.is_callable(),
            // The values of a user-defined type are values of its Starlark type.
            TyBasic::Nominal(other) => {
                self.user.is_some() && other.as_starlark_value() == Some(self.base)
            }
            _ => false,
        };
        base_says
            || self
                .user
                .as_ref()
                .is_some_and(|user| user.supertypes().contains(other))
    }

    /// Convert to runtime type matcher.
    pub(crate) fn matcher<T: TypeMatcherAlloc>(&self, factory: T) -> T::Result {
        match &self.user {
            Some(user) => user.matcher(factory),
            None => self.base.matcher(factory),
        }
    }
}
