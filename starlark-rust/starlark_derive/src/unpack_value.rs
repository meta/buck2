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

use syn::spanned::Spanned;

use crate::union_input::UnionInput;
use crate::v_lifetime::find_v_lifetime;

pub(crate) fn derive_unpack_value(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    let input = syn::parse_macro_input!(input as syn::DeriveInput);
    match derive_unpack_value_impl(input) {
        Ok(tokens) => tokens.into(),
        Err(err) => err.to_compile_error().into(),
    }
}

/// A conversion from the union of the types its variants convert from: `UnpackValue` with
/// `Type` the union, and nothing else. The enum is what a value of the union is used as, and is
/// not itself a type.
fn derive_unpack_value_impl(input: syn::DeriveInput) -> syn::Result<proc_macro2::TokenStream> {
    let span = input.ident.span();

    let input = UnionInput::parse(input, "UnpackValue")?;

    let ident = &input.ident;
    let lifetime = find_v_lifetime(&input.generics)?;

    let (_impl_generics, type_generics, where_clause) = input.generics.split_for_impl();

    let mut generics = input.generics.clone();
    if lifetime.is_none() {
        generics
            .params
            .push(syn::parse_quote_spanned! { span => 'v });
    }

    let (impl_generics, _type_generics, _where_clause) = generics.split_for_impl();

    // `Either<A, Either<B, C>>` of what `part` gives for each variant.
    fn nest(parts: &[syn::Type], empty: syn::Type) -> syn::Type {
        match parts.split_first() {
            None => empty,
            Some((first, [])) => first.clone(),
            Some((first, rest)) => {
                let rest = nest(rest, empty);
                syn::parse_quote! { either::Either<#first, #rest> }
            }
        }
    }
    let types: Vec<syn::Type> = input
        .enum_variants
        .iter()
        .map(|(_, t)| {
            syn::parse_quote_spanned! { t.span() => <#t as starlark::values::UnpackValue<'v>>::Type }
        })
        .collect();
    let errors: Vec<syn::Type> = input
        .enum_variants
        .iter()
        .map(|(_, t)| {
            syn::parse_quote_spanned! { t.span() => <#t as starlark::values::UnpackValue<'v>>::Error }
        })
        .collect();
    let union_type = nest(
        &types,
        syn::parse_quote! { starlark::values::typing::StarlarkNever },
    );
    let error_type = nest(&errors, syn::parse_quote! { std::convert::Infallible });

    // The enum converts as the `Either`s of its variants' conversions do, nested as the union
    // is, and names what they give: variant `i` of `n` is `Right` `i` times and then `Left`, the
    // last without the `Left`.
    let n = input.enum_variants.len();
    let conversions: Vec<syn::Type> = input.enum_variants.iter().map(|(_, t)| t.clone()).collect();
    let arms: Vec<proc_macro2::TokenStream> = input
        .enum_variants
        .iter()
        .enumerate()
        .map(|(i, (name, t))| {
            let variant = match name {
                Some(variant) => quote::quote! { #ident::#variant },
                None => quote::quote! { #ident },
            };
            let mut converted = if i + 1 == n {
                quote::quote! { x }
            } else {
                quote::quote! { either::Either::Left(x) }
            };
            for _ in 0..i {
                converted = quote::quote! { either::Either::Right(#converted) };
            }
            quote::quote_spanned! { t.span() =>
                std::result::Result::Ok(#converted) => std::result::Result::Ok(#variant(x)),
            }
        })
        .collect();
    let body = if n == 0 {
        quote::quote! { let _ = value; match get {} }
    } else {
        let conversion = nest(&conversions, syn::parse_quote! { std::convert::Infallible });
        quote::quote! {
            match <#conversion as starlark::values::UnpackValue<'v>>::unpack(value, get) {
                #(#arms)*
                std::result::Result::Err(e) => std::result::Result::Err(e),
            }
        }
    };

    Ok(quote::quote_spanned! { span =>
        // No two arms of the union have one key, and at most one arm is open, the last:
        // `starlark::values::type_expr::DistinctArms` and `OpenArmLast`.
        const _: () = {
            #[allow(dead_code)]
            fn arms_have_distinct_keys #impl_generics () #where_clause {
                starlark::values::type_expr::union_arms_have_distinct_keys::<
                    <#ident #type_generics as starlark::values::UnpackValue<'v>>::Type,
                    _,
                >();
                starlark::values::type_expr::union_has_its_open_arm_last::<
                    <#ident #type_generics as starlark::values::UnpackValue<'v>>::Type,
                    _,
                >();
            }
        };

        impl #impl_generics starlark::values::UnpackValue<'v> for #ident #type_generics #where_clause {
            type Type = #union_type;
            type Error = #error_type;

            // The error of a variant that always converts has no values, and the arm that
            // passes it on is then unreachable.
            #[allow(unreachable_code)]
            #[inline(always)]
            fn unpack(
                value: starlark::values::ValueOf<'v, Self::Type>,
                get: <Self::Type as starlark::values::StarlarkTypeExpr<'v>>::Get,
            ) -> std::result::Result<Self, Self::Error> {
                #body
            }
        }
    })
}
