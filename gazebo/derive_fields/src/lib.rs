/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! The `#[derive_fields(..)]` attribute: the fields a derive should implement a trait over,
//! when the struct's own fields are not them.
//!
//! A macro that lays a struct out itself (`embed`, say) leaves the struct with fields that are
//! the layout, not the value: offset tables, byte tails. A derive on such a struct would
//! implement its trait over those. This attribute tells the derive the value's fields instead:
//!
//! ```ignore
//! #[derive(StrongHash)]
//! #[derive_fields(mode: u32, name(): str, sizes(): [u64])]
//! ```
//!
//! lists the fields in order; `name: Type` is an ordinary field, `name(): Type` one reached by
//! calling the method `name()` on the value. A derive that supports the attribute declares it as
//! a helper (`attributes(derive_fields)`), reads it with [`from_attrs`], and when it is present
//! implements the trait over that list; if it bounds field types, it bounds the listed fields'
//! rather than the struct's. A derive that does not support it fails to compile on the unknown
//! attribute, unless another derive in the same list declares it; then it is the layout's own
//! field types that reject the derive, since they implement nothing.
//!
//! In practice the attribute is written by `embed`'s `#[embed]` macro, which emits it with
//! [`attribute`] for every derive it does not implement itself, right after those derives; a
//! hand-written one is for a struct laid out by hand.
//!
//! Every listed field reaches the derive as a reference, so unsized fields (`str`, `[T]`) list
//! like any other. The planned third form, `name: Type = path`, names a getter
//! `fn(&Self) -> &Type` for a field reached neither as `.name` nor as `name()`; it is added
//! when a user appears.

#![deny(missing_docs)]

use proc_macro2::TokenStream;
use quote::ToTokens;
use quote::quote;
use syn::Attribute;
use syn::Ident;
use syn::Token;
use syn::Type;
use syn::parse::Parse;
use syn::parse::ParseStream;
use syn::punctuated::Punctuated;
use syn::token::Paren;

/// The attribute's name.
pub const ATTRIBUTE: &str = "derive_fields";

/// One listed field.
pub struct Field {
    /// The field's name, which is also the accessor's when there is one.
    pub name: Ident,
    /// Whether the field is reached by calling `name()` rather than as `.name`.
    pub accessor: bool,
    /// The field's type.
    pub ty: Type,
}

impl Field {
    /// A reference to the field of the value `this`: `&this.name`, or `this.name()`.
    pub fn access(&self, this: &TokenStream) -> TokenStream {
        let name = &self.name;
        if self.accessor {
            quote!(#this.#name())
        } else {
            quote!(&#this.#name)
        }
    }
}

impl Parse for Field {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let name = input.parse()?;
        let accessor = if input.peek(Paren) {
            let content;
            syn::parenthesized!(content in input);
            if !content.is_empty() {
                return Err(content.error("an accessor takes no arguments"));
            }
            true
        } else {
            false
        };
        input.parse::<Token![:]>()?;
        let ty = input.parse()?;
        Ok(Field { name, accessor, ty })
    }
}

impl ToTokens for Field {
    fn to_tokens(&self, tokens: &mut TokenStream) {
        let Field { name, accessor, ty } = self;
        if *accessor {
            tokens.extend(quote!(#name(): #ty));
        } else {
            tokens.extend(quote!(#name: #ty));
        }
    }
}

/// The listed fields, in order.
pub struct Fields(pub Vec<Field>);

impl Parse for Fields {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        Ok(Fields(
            Punctuated::<Field, Token![,]>::parse_terminated(input)?
                .into_iter()
                .collect(),
        ))
    }
}

/// The attribute among `attrs`, parsed, if there is one.
pub fn from_attrs(attrs: &[Attribute]) -> syn::Result<Option<Fields>> {
    attrs
        .iter()
        .find(|attr| attr.path().is_ident(ATTRIBUTE))
        .map(|attr| attr.parse_args())
        .transpose()
}

/// The attribute, for a macro to put on the struct it lays out.
pub fn attribute<'a>(fields: impl IntoIterator<Item = &'a Field>) -> TokenStream {
    let attribute = Ident::new(ATTRIBUTE, proc_macro2::Span::call_site());
    let fields = fields.into_iter();
    quote!(#[#attribute(#(#fields),*)])
}

#[cfg(test)]
mod tests {
    use quote::quote;

    use super::*;

    #[test]
    fn round_trips() {
        let fields = Fields(vec![
            Field {
                name: Ident::new("mode", proc_macro2::Span::call_site()),
                accessor: false,
                ty: syn::parse_quote!(u32),
            },
            Field {
                name: Ident::new("name", proc_macro2::Span::call_site()),
                accessor: true,
                ty: syn::parse_quote!(str),
            },
        ]);
        let attr = attribute(&fields.0);
        assert_eq!(
            attr.to_string(),
            quote!(#[derive_fields(mode: u32, name(): str)]).to_string()
        );

        let item: syn::ItemStruct = syn::parse2(quote!(#attr struct S;)).unwrap();
        let parsed = from_attrs(&item.attrs)
            .unwrap()
            .expect("the attribute is there");
        let accesses: Vec<String> = parsed
            .0
            .iter()
            .map(|f| f.access(&quote!(self)).to_string())
            .collect();
        assert_eq!(
            accesses,
            [
                quote!(&self.mode).to_string(),
                quote!(self.name()).to_string()
            ]
        );
    }

    #[test]
    fn absent_and_malformed() {
        let item: syn::ItemStruct = syn::parse2(quote!(
            #[other]
            struct S;
        ))
        .unwrap();
        assert!(from_attrs(&item.attrs).unwrap().is_none());

        let item: syn::ItemStruct = syn::parse2(quote!(
            #[derive_fields(name(x): str)]
            struct S;
        ))
        .unwrap();
        assert!(from_attrs(&item.attrs).is_err());
    }
}
