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

mod fun;

use dupe::Dupe;
use syn::Attribute;
use syn::Expr;
use syn::ExprLit;
use syn::FnArg;
use syn::Item;
use syn::ItemConst;
use syn::ItemFn;
use syn::Meta;
use syn::MetaNameValue;
use syn::PatType;
use syn::Stmt;
use syn::Type;
use syn::TypeReference;
use syn::Visibility;
use syn::spanned::Spanned;

use crate::module::parse::fun::parse_fun;
use crate::module::parse::fun::parse_member;
use crate::module::typ::StarConst;
use crate::module::typ::StarGenerics;
use crate::module::typ::StarModule;
use crate::module::typ::StarStmt;
use crate::module::typ::StarTable;
use crate::module::util::is_type_name;

#[derive(Debug, Copy, Clone, Dupe, PartialEq, Eq)]
pub(crate) enum ModuleKind {
    Globals,
    Methods,
}

pub(crate) fn parse(mut input: ItemFn) -> syn::Result<StarModule> {
    let module_docstring = parse_module_docstring(&input)?;

    if input.sig.inputs.len() != 1 {
        return Err(syn::Error::new(
            input.sig.span(),
            "function must have exactly one argument",
        ));
    }
    let arg = input.sig.inputs.last_mut().unwrap();
    let arg_span = arg.span();

    let (pat, module_kind) = match arg {
        FnArg::Typed(PatType { ty, pat, .. }) if is_mut_globals_builder(ty) => {
            (pat, ModuleKind::Globals)
        }
        FnArg::Typed(PatType { ty, pat, .. }) if is_mut_methods_builder(ty) => {
            (pat, ModuleKind::Methods)
        }
        _ => {
            return Err(syn::Error::new(
                arg_span,
                "Expected a mutable globals or methods builder",
            ));
        }
    };
    // FIXME(JakobDegen): Pick one form and enforce it
    let builder = match &**pat {
        syn::Pat::Ident(ident) => Some(ident.ident.clone()),
        syn::Pat::Wild(_) => None,
        _ => return Err(syn::Error::new(pat.span(), "Expected ident")),
    };
    // Replace the argument with a known one - the user can't depend on it anyway
    **pat = syn::Pat::Ident(syn::PatIdent {
        attrs: Default::default(),
        by_ref: None,
        mutability: None,
        ident: syn::Ident::new("globals_builder", pat.span()),
        subpat: None,
    });

    let stmts = std::mem::replace(
        &mut input.block,
        Box::new(syn::Block {
            brace_token: Default::default(),
            stmts: Vec::new(),
        }),
    )
    .stmts
    .into_iter()
    .map(|stmt| parse_stmt(stmt, module_kind, builder.as_ref()))
    .collect::<syn::Result<_>>()?;

    Ok(StarModule {
        generics: StarGenerics::new(input.sig.generics.clone()),
        module_kind,
        input,
        docstring: module_docstring,
        stmts,
    })
}

/// `MemberTable<T>` as a path, and its `T`.
fn table_type(ty: Type) -> syn::Result<(syn::TypePath, Type)> {
    let err = syn::Error::new(
        ty.span(),
        "a table of members is a `MemberTable<T>`, for the type `T` the members are declared for",
    );
    let Type::Path(path) = ty else {
        return Err(err);
    };
    let Some(last) = path.path.segments.last() else {
        return Err(err);
    };
    if last.ident != "MemberTable" {
        return Err(err);
    }
    let syn::PathArguments::AngleBracketed(args) = &last.arguments else {
        return Err(err);
    };
    let table_type = match args.args.iter().collect::<Vec<_>>().as_slice() {
        [syn::GenericArgument::Type(ty)] => (*ty).clone(),
        _ => return Err(err),
    };
    Ok((path, table_type))
}

pub(crate) fn parse_table(input: syn::ItemStatic) -> syn::Result<StarTable> {
    struct Lifetimes;

    impl syn::visit_mut::VisitMut for Lifetimes {
        fn visit_lifetime_mut(&mut self, i: &mut syn::Lifetime) {
            *i = syn::parse_quote! { 'v };
        }
    }

    if !matches!(input.mutability, syn::StaticMutability::None) {
        return Err(syn::Error::new(
            input.mutability.span(),
            "a table of members is not `mut`",
        ));
    }
    let (ty, mut receiver_type) = table_type(*input.ty)?;
    // What the generated functions call the type: they declare `'v`, which a `static` cannot
    // name. A lifetime that is left out is inferred there.
    syn::visit_mut::VisitMut::visit_type_mut(&mut Lifetimes, &mut receiver_type);

    let Expr::Block(block) = *input.expr else {
        return Err(syn::Error::new(
            input.expr.span(),
            "a table of members is written as a block of its functions: `= { fn .. }`",
        ));
    };
    let members = block
        .block
        .stmts
        .into_iter()
        .map(|stmt| match stmt {
            Stmt::Item(Item::Fn(f)) => parse_member(f, &receiver_type),
            s => Err(syn::Error::new(
                s.span(),
                "a table of members holds functions marked `#[starlark(method)]` or \
                 `#[starlark(attribute)]`",
            )),
        })
        .collect::<syn::Result<_>>()?;

    Ok(StarTable {
        attrs: input.attrs,
        vis: input.vis,
        name: input.ident,
        ty,
        members,
    })
}

fn is_attribute_docstring(x: &Attribute) -> syn::Result<Option<String>> {
    if x.path().is_ident("doc") {
        if let Meta::NameValue(MetaNameValue {
            value:
                Expr::Lit(ExprLit {
                    lit: syn::Lit::Str(s),
                    ..
                }),
            ..
        }) = &x.meta
        {
            let ds = s.value();
            if ds.starts_with("# ") || ds.starts_with("## ") {
                return Err(syn::Error::new(
                    x.span(),
                    "Docstrings may not contain H1 or H2 headers (`#` or `##`) as this leads to \
                    poor generated documentation. Use at least H3 (`###`) instead.",
                ));
            }

            return Ok(Some(ds));
        }
    }
    Ok(None)
}

fn parse_module_docstring(input: &ItemFn) -> syn::Result<Option<String>> {
    parse_docstring(&input.attrs)
}

/// The doc comment among `attrs`, as the documentation of a module or of a type.
pub(crate) fn parse_docstring(attrs: &[Attribute]) -> syn::Result<Option<String>> {
    let mut doc_attrs = Vec::new();
    for attr in attrs {
        if let Some(ds) = is_attribute_docstring(attr)? {
            doc_attrs.push(ds);
        }
    }
    if doc_attrs.is_empty() {
        Ok(None)
    } else {
        Ok(Some(doc_attrs.join("\n")))
    }
}

fn parse_stmt(
    stmt: Stmt,
    module_kind: ModuleKind,
    builder: Option<&syn::Ident>,
) -> syn::Result<StarStmt> {
    match stmt {
        Stmt::Item(Item::Fn(x)) => parse_fun(x, module_kind),
        Stmt::Item(Item::Const(x)) => Ok(StarStmt::Const(parse_const(x)?)),
        // A call on the builder of globals, by the name the function gives it.
        Stmt::Expr(Expr::MethodCall(mut call), Some(_))
            if module_kind == ModuleKind::Globals
                && matches!(
                    (&*call.receiver, builder),
                    (Expr::Path(receiver), Some(builder)) if receiver.path.is_ident(builder)
                ) =>
        {
            call.receiver = syn::parse_quote! { globals_builder };
            Ok(StarStmt::BuilderCall(call))
        }
        s => Err(syn::Error::new(
            s.span(),
            "Can only put constants, functions and calls on the builder of globals inside a \
             #[starlark_module]",
        )),
    }
}

fn parse_visibility(vis: &Visibility) -> syn::Result<()> {
    match vis {
        Visibility::Inherited => Ok(()),
        _ => Err(syn::Error::new(
            vis.span(),
            "Visibility modifiers are not allowed inside a `#[starlark_module]`",
        )),
    }
}

fn parse_const(x: ItemConst) -> syn::Result<StarConst> {
    parse_visibility(&x.vis)?;
    if let Some(attr) = x.attrs.iter().find(|attr| attr.path().is_ident("starlark")) {
        return Err(syn::Error::new(
            attr.span(),
            "`#[starlark(..)]` is not accepted on a `const` inside a `#[starlark_module]`",
        ));
    }

    Ok(StarConst {
        name: x.ident,
        ty: *x.ty,
        value: *x.expr,
    })
}

fn is_mut_something(x: &Type, smth: &str) -> bool {
    match x {
        Type::Reference(TypeReference {
            mutability: Some(_),
            elem: x,
            ..
        }) => is_type_name(x, smth),
        _ => false,
    }
}

pub(crate) fn is_ref_something(x: &Type, smth: &str) -> bool {
    match x {
        Type::Reference(TypeReference {
            mutability: None,
            elem: x,
            ..
        }) => is_type_name(x, smth),
        _ => false,
    }
}

// Is the type `&mut GlobalsBuilder`
fn is_mut_globals_builder(x: &Type) -> bool {
    is_mut_something(x, "GlobalsBuilder")
}

// Is the type `&mut MethodsBuilder`
fn is_mut_methods_builder(x: &Type) -> bool {
    is_mut_something(x, "MethodsBuilder")
}
