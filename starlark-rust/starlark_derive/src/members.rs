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

//! The methods and attributes of a type, written in its `#[starlark_value]` block:
//!
//! ```ignore
//! /// The name of the target.
//! #[starlark(attribute)]
//! fn name(this: &Self) -> starlark::Result<&'v str> { .. }
//!
//! /// The label of a subtarget.
//! #[starlark(method)]
//! fn with_sub_target(this: &Self, name: &str, heap: Heap<'v>) -> starlark::Result<..> { .. }
//! ```
//!
//! They are not members of `StarlarkType`. The block hands them, with `Self` named, to
//! `#[starlark_methods]` as a table of members that is declared for the type.

use proc_macro2::TokenStream;
use proc_macro2::TokenTree;
use quote::format_ident;
use quote::quote;

use crate::constructor::attr_items;
use crate::constructor::name_self;

/// Whether `f` is marked `#[starlark(marker)]`.
fn is_marked(f: &syn::ImplItemFn, markers: &[&str]) -> bool {
    f.attrs.iter().any(|attr| {
        attr.path().is_ident("starlark")
            && attr_items(attr).into_iter().any(|item| {
                matches!(
                    item.into_iter().next(),
                    Some(TokenTree::Ident(i)) if markers.iter().any(|m| i == m)
                )
            })
    })
}

/// The function is a method, an attribute or the constructor of the type: declared in the
/// block, and not a function of the trait whatever it is called.
pub(crate) fn is_declared_in_block(f: &syn::ImplItemFn) -> bool {
    is_marked(f, &["method", "attribute", "constructor"])
}

/// Takes the functions marked `#[starlark(method)]` or `#[starlark(attribute)]` out of the
/// items of a block.
pub(crate) fn take_members(items: &mut Vec<syn::ImplItem>) -> Vec<syn::ImplItemFn> {
    let mut members = Vec::new();
    let mut kept = Vec::new();
    for item in items.drain(..) {
        match item {
            syn::ImplItem::Fn(f) if is_marked(&f, &["method", "attribute"]) => members.push(f),
            item => kept.push(item),
        }
    }
    *items = kept;
    members
}

/// The table that holds the `members` of the type `self_ty`, and its name. `static_ty` is the
/// type at `'static`, which the table is declared for.
pub(crate) fn members_table(
    members: &[syn::ImplItemFn],
    self_ty: &syn::Type,
    static_ty: &syn::Type,
    lt: &syn::Lifetime,
) -> syn::Result<(TokenStream, syn::Ident)> {
    let syn::Type::Path(path) = self_ty else {
        return Err(syn::Error::new_spanned(
            self_ty,
            "methods written in a block need a type that is named by a path",
        ));
    };
    let ident = &path
        .path
        .segments
        .last()
        .expect("a path has a segment")
        .ident;
    let table = format_ident!("__STARLARK_MEMBERS_OF_{}", ident.to_string().to_uppercase());
    let functions = members.iter().map(|f| {
        let attrs = &f.attrs;
        let name = &f.sig.ident;
        let inputs = &f.sig.inputs;
        let output = &f.sig.output;
        let block = &f.block;
        // The function names the block's lifetime; outside the block it declares it.
        let mut generics = f.sig.generics.clone();
        if !generics.lifetimes().any(|l| l.lifetime == *lt) {
            generics.params.insert(0, syn::parse_quote! { #lt });
        }
        let where_clause = &generics.where_clause;
        name_self(
            quote! {
                #( #attrs )*
                fn #name #generics (#inputs) #output #where_clause #block
            },
            self_ty,
            lt,
        )
    });
    Ok((
        quote! {
            #[starlark::starlark_methods]
            static #table: starlark::environment::MemberTable<#static_ty> = {
                #( #functions )*
            };
        },
        table,
    ))
}
