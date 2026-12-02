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

pub(crate) mod fun;

use proc_macro2::TokenStream;
use quote::format_ident;
use quote::quote;

use crate::module::render::fun::render_fun;
use crate::module::simple_param::SimpleParam;
use crate::module::typ::SpecialParam;
use crate::module::typ::StarAttr;
use crate::module::typ::StarConst;
use crate::module::typ::StarGenerics;
use crate::module::typ::StarModule;
use crate::module::typ::StarStmt;
use crate::module::typ::StarTable;
use crate::module::util::ident_string;

pub(crate) fn render(x: StarModule) -> syn::Result<TokenStream> {
    render_impl(x)
}

/// The module as a plain function that declares its functions to a `NativeConstructorSink`,
/// with no static behind it: what `#[starlark(constructor)]` of a `#[starlark_value]` block
/// becomes.
pub(crate) fn render_constructor(x: StarModule) -> syn::Result<TokenStream> {
    let StarModule {
        mut input,
        docstring: _,
        stmts,
        generics,
    } = x;
    let stmts: Vec<_> = stmts
        .into_iter()
        .map(|s| render_stmt(s, &generics))
        .collect::<syn::Result<_>>()?;
    input.sig.inputs = syn::parse_quote! {
        globals_builder: &mut starlark::__derive_refs::NativeConstructorSink
    };
    input.block = syn::parse_quote! {
        {
            #( #stmts; )*
        }
    };
    Ok(quote! { #input })
}

fn render_impl(x: StarModule) -> syn::Result<TokenStream> {
    let StarModule {
        mut input,
        docstring,
        stmts,
        generics,
    } = x;
    let stmts: Vec<_> = stmts
        .into_iter()
        .map(|s| render_stmt(s, &generics))
        .collect::<syn::Result<_>>()?;
    let set_docstring = docstring.map(|ds| quote!(globals_builder.set_docstring(#ds);));

    let inner_fn = syn::ItemFn {
        attrs: Default::default(),
        vis: syn::Visibility::Inherited,
        modifiers: syn::FnModifiers::default(),
        sig: syn::Signature {
            ident: syn::Ident::new("build", input.sig.ident.span()),
            ..input.sig.clone()
        },
        block: syn::parse_quote! {
            {
                #set_docstring
                #( #stmts; )*
                // Mute warning if stmts is empty.
                let _ = globals_builder;
            }
        },
    };
    let fn_name = &input.sig.ident;
    let statics_name = format_ident!("{}_STATICS", fn_name.to_string().to_uppercase());
    input.block = syn::parse_quote! {
        {
            #statics_name.populate(globals_builder);
        }
    };

    Ok(quote! {
        starlark::globals_static!(#statics_name = {
            #inner_fn
            build
        });

        #input
    })
}

/// The number of slots of the table of `members` members: a power of two that leaves the table
/// at most half full, and emptier for a large table, so that the compiler finds a multiplier
/// in a few dozen tries whatever the size.
fn member_table_slots(members: usize) -> usize {
    (2 * members)
        .max(members * members / 8)
        .max(2)
        .next_power_of_two()
}

/// A table of members is a `static`, as it is written. What the macro adds is the number of
/// slots, which is part of the table's type.
pub(crate) fn render_table(x: StarTable) -> syn::Result<TokenStream> {
    let StarTable {
        attrs,
        vis,
        name,
        mut ty,
        members,
    } = x;
    let generics = StarGenerics::new(syn::Generics::default());
    let members: Vec<syn::Expr> = members
        .into_iter()
        .map(|s| render_stmt(s, &generics))
        .collect::<syn::Result<_>>()?;
    let slots = member_table_slots(members.len());
    // `MemberTable<T>` becomes `MemberTable<T, [Member; slots]>`.
    if let Some(syn::PathSegment {
        arguments: syn::PathArguments::AngleBracketed(args),
        ..
    }) = ty.path.segments.last_mut()
    {
        args.args
            .push(syn::parse_quote! { [starlark::environment::Member; #slots] });
    }

    Ok(quote! {
        #( #attrs )*
        #vis static #name: #ty = starlark::environment::MemberTable::new([ #( #members ),* ]);
    })
}

fn render_stmt(x: StarStmt, generics: &StarGenerics) -> syn::Result<syn::Expr> {
    match x {
        StarStmt::Const(x) => Ok(render_const(x)),
        StarStmt::Attr(x) => Ok(render_attr(x, generics)),
        StarStmt::Fun(x) => render_fun(x),
        StarStmt::BuilderCall(x) => Ok(syn::Expr::MethodCall(x)),
    }
}

fn render_const(x: StarConst) -> syn::Expr {
    let StarConst { name, ty, value } = x;
    let name_str = ident_string(&name);
    syn::parse_quote! {
        globals_builder.set::<#ty>(#name_str, #value)
    }
}

/// A block with the attribute's items in it, whose value is the `Member`.
fn render_attr(x: StarAttr, generics: &StarGenerics) -> syn::Expr {
    let StarAttr {
        name,
        this,
        heap,
        attrs,
        return_type,
        body,
        docstring,
    } = x;
    let name_str = ident_string(&name);
    let name_inner = syn::Ident::new(&format!("{name_str}__inner"), name.span());
    let docstring: syn::Expr = match docstring {
        Some(d) => render_some(syn::parse_quote! { #d }),
        None => render_none(),
    };

    let generic_decls = generics.decls();
    let where_clause = generics.where_clause();
    let turbofish = generics.turbofish();

    let let_heap = if let Some(SpecialParam {
        param: SimpleParam { ident, ty, .. },
    }) = heap
    {
        Some(quote! { let #ident: #ty = __heap; })
    } else {
        None
    };

    let this_value: syn::Ident = syn::parse_quote! { s_this_value };
    let this_return_type: &syn::Type = &this.param.ty;

    let unpack = this.render_prepare(&this.param.ident, &this_value);

    let inner: syn::ItemFn = syn::parse_quote! {
        #( #attrs )*
        #[allow(non_snake_case)] // Starlark doesn't have this convention
        #[allow(unused_variables)]
        fn #name_inner #generic_decls(
            this: #this_return_type,
            __heap: starlark::values::Heap<'v>,
        ) -> #return_type
        #where_clause
        {
            #let_heap
            #body
        }
    };

    let outer: syn::ItemFn = syn::parse_quote! {
        #[allow(non_snake_case)]
        fn #name #generic_decls(
            #this_value: starlark::values::Value<'v>,
            heap: starlark::values::Heap<'v>,
        ) -> starlark::Result<starlark::values::Value<'v>>
        #where_clause
        {
            #unpack
            Ok(heap.alloc(#name_inner #turbofish(this, heap)?).to_value())
        }
    };

    syn::parse_quote! {
        {
            #inner
            #outer

            static __STARLARK_MEMBER: starlark::environment::NativeAttribute =
                starlark::environment::NativeAttribute::new(
                    #docstring,
                    || starlark::values::type_expr::type_repr_from_attr_impl(#name_inner #turbofish),
                    #name #turbofish,
                );
            starlark::environment::Member::attribute(#name_str, &__STARLARK_MEMBER)
        }
    }
}

pub(crate) fn render_none() -> syn::Expr {
    syn::parse_quote! { std::option::Option::None }
}

pub(crate) fn render_some(expr: syn::Expr) -> syn::Expr {
    syn::parse_quote! { std::option::Option::Some(#expr) }
}
