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
use std::fmt::Display;
use std::fmt::Formatter;

use allocative::Allocative;
use dupe::Dupe;
use mini_map::MiniFixedSortedMap;
use pagable::Pagable;
use pagable::pagable_typetag;

use crate::codemap::Span;
use crate::codemap::Spanned;
use crate::typing::ParamSpec;
use crate::typing::Ty;
use crate::typing::TyBasic;
use crate::typing::TypingBinOp;
use crate::typing::TypingOracleCtx;
use crate::typing::call_args::TyCallArgs;
use crate::typing::callable::TyCallable;
use crate::typing::custom::TyCustomDyn;
use crate::typing::custom::TyCustomImpl;
use crate::typing::error::TypingNoContextError;
use crate::typing::error::TypingNoContextOrInternalError;
use crate::typing::error::TypingOrInternalError;
use crate::typing::structural::TyStructural;
use crate::typing::structural::TyStructuralKind;
use crate::util::arc_str::ArcStr;
use crate::values::typing::type_compiled::alloc::TypeMatcherAlloc;

/// How a call of a function is checked, for a function whose result type its signature does
/// not say: the type of the result depends on the types of the arguments.
///
/// A native function has one with `#[starlark(call_rule = ..)]`.
#[derive(Debug, Clone, Copy, Dupe, PartialEq, Eq, Hash, Allocative, Pagable)]
pub enum TyCallRule {
    /// `zip`: a list of tuples of the items of the arguments.
    Zip,
    /// `list`: a list of the items of the argument.
    List,
    /// `struct`: a struct with the named arguments as its fields.
    Struct,
    /// `namespace`: a namespace with the named arguments as its fields.
    Namespace,
}

impl TyCallRule {
    /// The parameters of the function, where its Rust signature does not say them: `struct`
    /// and `namespace` take their arguments raw, which reads as `*args, **kwargs`, and take
    /// none by position.
    pub(crate) fn params(self) -> Option<ParamSpec> {
        match self {
            TyCallRule::Zip | TyCallRule::List => None,
            TyCallRule::Struct | TyCallRule::Namespace => Some(ParamSpec::kwargs(Ty::any())),
        }
    }

    /// The type of the result of a call of `function`, whose rule this is.
    fn validate_call(
        self,
        function: &TyCallable,
        span: Span,
        args: &TyCallArgs,
        oracle: TypingOracleCtx,
    ) -> Result<Ty, TypingOrInternalError> {
        match self {
            TyCallRule::Zip => {
                let mut iter_item_types: Vec<Ty> = Vec::new();
                for pos in &args.pos {
                    let item_ty = oracle.iter_item(pos.as_ref())?;
                    iter_item_types.push(item_ty);
                }
                if args.args.is_some() {
                    Ok(Ty::list(Ty::any()))
                } else {
                    Ok(Ty::list(Ty::tuple(iter_item_types)))
                }
            }
            TyCallRule::List => {
                oracle.validate_fn_call(span, function, args)?;

                if let Some(arg) = args.pos.first() {
                    // This is infallible after the check above.
                    let item = oracle.iter_item(Spanned {
                        span,
                        node: &arg.node,
                    })?;
                    return Ok(Ty::list(item));
                }

                Ok(Ty::any_list())
            }
            TyCallRule::Struct => Self::structural(TyStructuralKind::Struct, args, oracle),
            TyCallRule::Namespace => Self::structural(TyStructuralKind::Namespace, args, oracle),
        }
    }

    fn structural(
        kind: TyStructuralKind,
        args: &TyCallArgs,
        oracle: TypingOracleCtx,
    ) -> Result<Ty, TypingOrInternalError> {
        if let [pos, ..] = args.pos.as_slice() {
            return Err(oracle.msg_error(pos.span, "Positional arguments not allowed"));
        }
        let mut fields = Vec::new();
        for named in &args.named {
            let (name, ty) = &named.node;
            fields.push((ArcStr::from(*name), ty.clone()));
        }
        let extra = args.kwargs.is_some();
        Ok(Ty::structural(TyStructural {
            kind,
            fields: MiniFixedSortedMap::from_iter(fields),
            extra,
        }))
    }
}

/// A function.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Allocative, Pagable)]
#[pagable_typetag(TyCustomDyn)]
pub struct TyFunction {
    /// The type the function constructs, if it is the constructor of a type: the type of the
    /// type object that is called as the function.
    pub(crate) type_attr: Option<Ty>,
    pub(crate) callable: TyCallable,
    /// How a call is checked, if not by `callable` alone.
    pub(crate) rule: Option<TyCallRule>,
}

impl PartialOrd for TyFunction {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// The order of function types among the alternatives of a union: the type of `zip`, the
/// functions that have no rule, then the types of `list`, `namespace` and `struct`.
impl Ord for TyFunction {
    fn cmp(&self, other: &Self) -> Ordering {
        fn key(function: &TyFunction) -> (u8, &Option<Ty>, &TyCallable) {
            let rule = match function.rule {
                Some(TyCallRule::Zip) => 0,
                None => 1,
                Some(TyCallRule::List) => 2,
                Some(TyCallRule::Namespace) => 3,
                Some(TyCallRule::Struct) => 4,
            };
            (rule, &function.type_attr, &function.callable)
        }
        key(self).cmp(&key(other))
    }
}

impl Display for TyFunction {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "def({}) -> {}",
            self.callable.params(),
            self.callable.result()
        )
    }
}

impl TyFunction {
    /// Constructor.
    pub fn new_with_type_attr(params: ParamSpec, result: Ty, type_attr: Ty) -> Self {
        // TODO(nga): validate params are in correct order.
        TyFunction {
            type_attr: Some(type_attr),
            callable: TyCallable::new(params, result),
            rule: None,
        }
    }

    /// Constructor.
    pub fn new(params: ParamSpec, result: Ty) -> Self {
        TyFunction {
            type_attr: None,
            callable: TyCallable::new(params, result),
            rule: None,
        }
    }

    /// Callable signature of the function.
    pub fn callable(&self) -> &TyCallable {
        &self.callable
    }

    /// Whether the function is the constructor of a type: the type object that is called as
    /// the function has `.type` and is a type in `X | Y`.
    fn is_type(&self) -> bool {
        self.type_attr.is_some()
    }
}

impl TyCustomImpl for TyFunction {
    fn as_name(&self) -> Option<&str> {
        Some("function")
    }

    fn validate_call(
        &self,
        span: Span,
        args: &TyCallArgs,
        oracle: TypingOracleCtx,
    ) -> Result<Ty, TypingOrInternalError> {
        match self.rule {
            Some(rule) => rule.validate_call(&self.callable, span, args, oracle),
            None => oracle.validate_fn_call(span, &self.callable, args),
        }
    }

    fn as_callable(&self) -> Option<TyCallable> {
        Some(self.callable.dupe())
    }

    fn as_function(&self) -> Option<&TyFunction> {
        Some(self)
    }

    fn bin_op(
        &self,
        bin_op: TypingBinOp,
        _rhs: &TyBasic,
        _ctx: &TypingOracleCtx,
    ) -> Result<Ty, TypingNoContextOrInternalError> {
        match bin_op {
            // `str | list`.
            TypingBinOp::BitOr if self.is_type() => Ok(Ty::basic(TyBasic::Type)),
            _ => Err(TypingNoContextOrInternalError::Typing),
        }
    }

    fn index(
        &self,
        _item: &TyBasic,
        _ctx: &TypingOracleCtx,
    ) -> Result<Ty, TypingNoContextOrInternalError> {
        // TODO(nga): this is hack for `enum` (type) which pretends to be a function.
        //   Should be a custom type.
        Ok(Ty::any())
    }

    fn attribute(&self, attr: &str) -> Result<Ty, TypingNoContextError> {
        // The type object of a type with a constructor has a legacy `.type` attribute
        // holding the name of the type. See `CallableTypeObject::get_attr`.
        if attr == "type" && self.is_type() {
            return Ok(Ty::string());
        }
        Err(TypingNoContextError)
    }

    fn intersects(&self, other: &Self) -> bool {
        // Not by the signatures: any two functions without a rule are taken to share a value,
        // and so are two with the same rule.
        self.rule == other.rule
    }

    fn matcher<T: TypeMatcherAlloc>(&self, factory: T) -> T::Result {
        factory.callable()
    }
}
