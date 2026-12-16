/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use proc_macro2::TokenStream;
use quote::quote;
use syn::Data;
use syn::DeriveInput;
use syn::Error;
use syn::token::Paren;

/// `unsafe impl Transparent for T { type Inner = <the one field's type>; }`, once `T` is seen to
/// be a `#[repr(transparent)]` struct of one field.
pub(crate) fn derive(input: DeriveInput) -> syn::Result<TokenStream> {
    let mut transparent = false;
    for attr in input.attrs.iter().filter(|a| a.path().is_ident("repr")) {
        attr.parse_nested_meta(|meta| {
            transparent |= meta.path.is_ident("transparent");
            if meta.input.peek(Paren) {
                let content;
                syn::parenthesized!(content in meta.input);
                content.parse::<TokenStream>()?;
            }
            Ok(())
        })?;
    }
    if !transparent {
        return Err(Error::new_spanned(
            &input.ident,
            "`Transparent` can only be derived for a `#[repr(transparent)]` type",
        ));
    }
    let Data::Struct(data) = &input.data else {
        return Err(Error::new_spanned(
            &input.ident,
            "`Transparent` can only be derived for a struct",
        ));
    };
    let mut fields = data.fields.iter();
    let (Some(field), None) = (fields.next(), fields.next()) else {
        return Err(Error::new_spanned(
            &data.fields,
            "`Transparent` can only be derived for a struct of exactly one field",
        ));
    };

    let name = &input.ident;
    let inner = &field.ty;
    let (impl_generics, ty_generics, where_clause) = input.generics.split_for_impl();
    Ok(quote! {
        // SAFETY: `#[repr(transparent)]` over its one field.
        #[automatically_derived]
        unsafe impl #impl_generics ::embed::Transparent for #name #ty_generics #where_clause {
            type Inner = #inner;
        }
    })
}
