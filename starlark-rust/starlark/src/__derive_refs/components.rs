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

use dupe::Dupe;

use crate::__derive_refs::param_spec::NativeCallableParam;
use crate::__derive_refs::param_spec::NativeCallableParamDefaultValue;
use crate::__derive_refs::param_spec::NativeCallableParamSpec;
use crate::docs::DocFunction;
use crate::docs::DocItem;
use crate::docs::DocMember;
use crate::docs::DocParam;
use crate::docs::DocParams;
use crate::docs::DocStringKind;
use crate::eval::runtime::params::display::PARAM_FMT_OPTIONAL;
use crate::typing::Ty;
use crate::typing::TyCallable;
use crate::typing::TyFunction;
use crate::typing::function::TyCallRule;

/// A wrapper for the parameters to `GlobalsBuilder::set_function` and `MethodBuilder::set_method`
pub struct NativeCallableComponents {
    pub speculative_exec_safe: bool,
    pub rust_docstring: Option<&'static str>,
    pub param_spec: NativeCallableParamSpec,
    pub return_type: Ty,
}

impl NativeCallableComponents {
    fn doc_params(&self) -> DocParams {
        let doc_param = |p: &NativeCallableParam| {
            let NativeCallableParam {
                name,
                ty,
                required,
                doc_hidden: _,
            } = p;
            DocParam {
                name: name.as_str().to_owned(),
                docs: None,
                typ: ty.dupe(),
                default_value: match required {
                    None => None,
                    Some(NativeCallableParamDefaultValue::Absent) => {
                        Some(PARAM_FMT_OPTIONAL.to_owned())
                    }
                    Some(NativeCallableParamDefaultValue::Value(default)) => {
                        Some(default.to_repr())
                    }
                },
            }
        };

        let visible = |p: &&NativeCallableParam| !p.doc_hidden;

        DocParams {
            pos_only: self
                .param_spec
                .pos_only
                .iter()
                .filter(visible)
                .map(doc_param)
                .collect(),
            pos_or_named: self
                .param_spec
                .pos_or_named
                .iter()
                .filter(visible)
                .map(doc_param)
                .collect(),
            args: self.param_spec.args.as_ref().filter(visible).map(doc_param),
            named_only: self
                .param_spec
                .named_only
                .iter()
                .filter(visible)
                .map(doc_param)
                .collect(),
            kwargs: self
                .param_spec
                .kwargs
                .as_ref()
                .filter(visible)
                .map(doc_param),
        }
    }

    /// The documentation of the callable as a function.
    pub(crate) fn into_function_docs(self) -> DocFunction {
        DocFunction::from_docstring(
            DocStringKind::Rust,
            self.doc_params(),
            self.return_type.clone(),
            self.rust_docstring,
        )
    }

    pub(crate) fn into_docs(self) -> DocItem {
        DocItem::Member(DocMember::Function(self.into_function_docs()))
    }

    /// The type of the callable. With `constructs`, it is the type of the type object that
    /// is called as this constructor of the type `constructs`. With `rule`, a call is checked
    /// by it.
    pub(crate) fn make_type(&self, constructs: Option<Ty>, rule: Option<TyCallRule>) -> Ty {
        let params = rule
            .and_then(TyCallRule::params)
            .unwrap_or_else(|| self.param_spec.param_spec());
        Ty::ty_function(TyFunction {
            type_attr: constructs,
            callable: TyCallable::new(params, self.return_type.clone()),
            rule,
        })
    }
}
