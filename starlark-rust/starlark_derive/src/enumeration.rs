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

use quote::format_ident;
use quote::quote;
use quote::quote_spanned;

pub(crate) fn derive_enum(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    let input = syn::parse_macro_input!(input as syn::DeriveInput);
    match derive_enum_impl(input) {
        Ok(tokens) => tokens.into(),
        Err(err) => err.to_compile_error().into(),
    }
}

/// The name of a variant in snake case: `PreOrder` is `pre_order`.
fn snake_case(name: &str) -> String {
    let mut snake = String::new();
    let mut after_lower = false;
    for c in name.chars() {
        if c.is_uppercase() && after_lower {
            snake.push('_');
        }
        after_lower = c.is_lowercase() || c.is_ascii_digit();
        snake.extend(c.to_lowercase());
    }
    snake
}

/// The element that a variant is: what `#[enumeration(value = "..")]` says, or the variant's
/// name in snake case.
fn element(variant: &syn::Variant) -> syn::Result<String> {
    if !matches!(variant.fields, syn::Fields::Unit) {
        return Err(syn::Error::new_spanned(
            &variant.fields,
            "a variant of an enum that is declared for Starlark holds nothing: its value is a string",
        ));
    }
    let mut element = None;
    for attr in &variant.attrs {
        if !attr.path().is_ident("enumeration") {
            continue;
        }
        attr.parse_nested_meta(|meta| {
            if !meta.path.is_ident("value") {
                return Err(meta.error("expected `value = \"..\"`"));
            }
            if element.is_some() {
                return Err(meta.error("a variant is one element"));
            }
            element = Some(meta.value()?.parse::<syn::LitStr>()?.value());
            Ok(())
        })?;
    }
    Ok(element.unwrap_or_else(|| snake_case(&variant.ident.to_string())))
}

/// `starlark::values::enumeration::DeclaredEnum` and what goes with it: the type expression,
/// the conversion, the variants as values, and the static heap that holds the enum type.
fn derive_enum_impl(input: syn::DeriveInput) -> syn::Result<proc_macro2::TokenStream> {
    let span = input.ident.span();
    let name = &input.ident;

    let syn::Data::Enum(data) = &input.data else {
        return Err(syn::Error::new(span, "`#[derive(Enum)]` is for an enum"));
    };
    if !input.generics.params.is_empty() || input.generics.where_clause.is_some() {
        return Err(syn::Error::new_spanned(
            &input.generics,
            "an enum that is declared for Starlark has no parameters: its type is built once",
        ));
    }

    let variants: Vec<&syn::Ident> = data.variants.iter().map(|v| &v.ident).collect();
    let elements: Vec<String> = data
        .variants
        .iter()
        .map(element)
        .collect::<syn::Result<_>>()?;
    for (i, element) in elements.iter().enumerate() {
        if elements[..i].contains(element) {
            return Err(syn::Error::new_spanned(
                &data.variants[i],
                format!("the element `{element}` is another variant's too"),
            ));
        }
    }
    let indices: Vec<usize> = (0..variants.len()).collect();

    let name_str = name.to_string();
    // A static heap is known by its name, which is the path of its `static`.
    let type_static = format_ident!("{}_ENUM_TYPE", name_str.to_uppercase());

    let declared = quote! { starlark::values::enumeration::declared };

    Ok(quote_spanned! { span =>
        const _: () = {
            starlark::globals_static!(
                #type_static = #declared::set_type::<#name>
            );

            impl #declared::DeclaredEnum for #name {
                const TYPE: #declared::DeclaredEnumType = #declared::DeclaredEnumType {
                    name: #name_str,
                    identity: std::concat!(std::module_path!(), "::", #name_str),
                    elements: &[ #(#elements,)* ],
                };

                fn type_static() -> &'static starlark::environment::GlobalsStatic {
                    &#type_static
                }

                #[inline]
                fn index(&self) -> usize {
                    match *self {
                        #( #name::#variants => #indices, )*
                    }
                }

                #[inline]
                fn from_index(index: usize) -> std::option::Option<Self> {
                    match index {
                        #( #indices => std::option::Option::Some(#name::#variants), )*
                        _ => std::option::Option::None,
                    }
                }
            }

            impl<'v> starlark::values::type_expr::StarlarkTypeExpr<'v> for #name {
                type Get = Self;

                fn starlark_type_repr() -> starlark::typing::Ty {
                    #declared::ty::<Self>()
                }

                #[inline]
                fn get(value: starlark::values::Value<'v>) -> std::option::Option<Self> {
                    #declared::get::<Self>(value)
                }
            }

            impl<'v> starlark::values::type_expr::StarlarkTypeExprStable<'v> for #name {}

            impl<'v> starlark::values::type_expr::Keyed<'v> for #name {
                type Key = Self;
            }

            impl<'v> starlark::values::UnpackValue<'v> for #name {
                type Type = Self;
                type Error = std::convert::Infallible;

                #[inline]
                fn unpack(
                    _value: starlark::values::ValueOf<'v, Self>,
                    get: Self,
                ) -> std::result::Result<Self, std::convert::Infallible> {
                    std::result::Result::Ok(get)
                }
            }

            impl<'v> starlark::values::AllocValue<'v> for #name {
                type Type = Self;

                #[inline]
                fn alloc_value(
                    self,
                    _heap: starlark::values::Heap<'v>,
                ) -> starlark::values::ValueOf<'v, Self> {
                    #declared::value(&self)
                }
            }

            impl<'v> starlark::values::AllocFrozenValue<'v> for #name {
                type Type = Self;

                #[inline]
                fn alloc_frozen_value(
                    self,
                    _heap: starlark::values::FrozenHeap<'v>,
                ) -> starlark::values::ValueOf<'v, Self> {
                    #declared::value(&self)
                }
            }

            impl starlark::values::ParamDefault for #name {
                type Type<'v> = Self;

                fn param_default(self) -> starlark::values::Value<'static> {
                    #declared::value(&self).to_value()
                }
            }
        };
    })
}
