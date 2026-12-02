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
use syn::spanned::Spanned;

use crate::module::render::fun::render_default;
use crate::v_lifetime::find_v_lifetime;

pub(crate) fn derive_record(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    let input = syn::parse_macro_input!(input as syn::DeriveInput);
    match derive_record_impl(input) {
        Ok(tokens) => tokens.into(),
        Err(err) => err.to_compile_error().into(),
    }
}

/// A field of the struct.
struct RecordField {
    name: syn::Ident,
    ty: syn::Type,
    /// What `#[record(default = ..)]` was given.
    default: Option<syn::Expr>,
}

fn parse_field(field: &syn::Field) -> syn::Result<RecordField> {
    let mut default = None;
    for attr in &field.attrs {
        if !attr.path().is_ident("record") {
            continue;
        }
        attr.parse_nested_meta(|meta| {
            if !meta.path.is_ident("default") {
                return Err(meta.error("expected `default = ..`"));
            }
            if default.is_some() {
                return Err(meta.error("a field has one default"));
            }
            default = Some(meta.value()?.parse::<syn::Expr>()?);
            Ok(())
        })?;
    }
    Ok(RecordField {
        name: field.ident.clone().expect("a named field"),
        ty: field.ty.clone(),
        default,
    })
}

/// `starlark::values::record::DeclaredRecord` and what goes with it: the type expression, the
/// conversion and the allocation, and the static heap that holds the record type.
fn derive_record_impl(input: syn::DeriveInput) -> syn::Result<proc_macro2::TokenStream> {
    let span = input.ident.span();
    let name = &input.ident;

    let fields = match &input.data {
        syn::Data::Struct(syn::DataStruct {
            fields: syn::Fields::Named(fields),
            ..
        }) => fields,
        _ => {
            return Err(syn::Error::new(
                span,
                "`#[derive(Record)]` is for a struct with named fields",
            ));
        }
    };
    let fields: Vec<RecordField> = fields
        .named
        .iter()
        .map(parse_field)
        .collect::<syn::Result<_>>()?;

    if input.generics.type_params().next().is_some()
        || input.generics.const_params().next().is_some()
        || input.generics.where_clause.is_some()
    {
        return Err(syn::Error::new_spanned(
            &input.generics,
            "a record that is declared in Rust has the lifetime parameter `'v` and no other: \
            its type is built once",
        ));
    }
    if find_v_lifetime(&input.generics)?.is_none() {
        return Err(syn::Error::new(
            span,
            "a record that is declared in Rust has the lifetime parameter `'v`",
        ));
    }

    let name_str = name.to_string();
    // A static heap is known by its name, which is the path of its `static`.
    let type_static = format_ident!("{}_RECORD_TYPE", name_str.to_uppercase());

    let declared = quote! { starlark::values::record::declared };

    let field_table = fields.iter().map(|field| {
        let RecordField { name, ty, default } = field;
        let name_str = name.to_string();
        let default = match default {
            None => quote! { std::option::Option::None },
            Some(default) => {
                let rendered = render_default(default);
                quote_spanned! { default.span() =>
                    std::option::Option::Some(|| #declared::field_default::<#ty, _, _>(#rendered))
                }
            }
        };
        quote_spanned! { ty.span() =>
            #declared::DeclaredField {
                name: #name_str,
                default: #default,
            }
        }
    });

    let field_rules = fields.iter().map(|field| {
        let ty = &field.ty;
        quote_spanned! { ty.span() =>
            #declared::field_type_follows_union_rules::<#ty, _, _>();
        }
    });

    // The fields as `DeclaredRecord::Fields`: `(a, (b, ()))`, of what `part` gives for each.
    fn nest<T: quote::ToTokens>(
        parts: impl DoubleEndedIterator<Item = T>,
    ) -> proc_macro2::TokenStream {
        parts.rfold(quote! { () }, |rest, part| quote! { (#part, #rest) })
    }
    let fields_type = nest(fields.iter().map(|field| &field.ty));
    let fields_of_self = nest(fields.iter().map(|field| {
        let name = &field.name;
        quote! { self.#name }
    }));
    let fields_pattern = nest(fields.iter().map(|field| &field.name));
    let field_names: Vec<&syn::Ident> = fields.iter().map(|field| &field.name).collect();

    Ok(quote_spanned! { span =>
        const _: () = {
            starlark::globals_static!(
                #type_static = #declared::set_type::<#name<'static>>
            );

            impl<'v> #declared::DeclaredRecord<'v> for #name<'v> {
                const TYPE: #declared::DeclaredRecordType = #declared::DeclaredRecordType {
                    name: #name_str,
                    identity: std::concat!(std::module_path!(), "::", #name_str),
                    fields: &[ #(#field_table,)* ],
                };

                fn type_static() -> &'static starlark::environment::GlobalsStatic {
                    &#type_static
                }

                type Fields = #fields_type;

                #[inline]
                fn into_fields(self) -> Self::Fields {
                    #fields_of_self
                }

                #[inline]
                fn from_fields(fields: Self::Fields) -> Self {
                    let #fields_pattern = fields;
                    #name { #(#field_names,)* }
                }
            }

            #[allow(dead_code)]
            fn field_types_follow_union_rules<'v>() {
                #(#field_rules)*
            }

            impl<'v> starlark::values::type_expr::StarlarkTypeExpr<'v> for #name<'v> {
                type Get = Self;

                fn starlark_type_repr() -> starlark::typing::Ty {
                    #declared::ty::<Self>()
                }

                #[inline]
                fn get(value: starlark::values::Value<'v>) -> std::option::Option<Self> {
                    #declared::get::<Self>(value)
                }
            }

            impl<'v> starlark::values::UnpackValue<'v> for #name<'v> {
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

            impl<'v> starlark::values::type_expr::StarlarkTypeExprStable<'v> for #name<'v> {}

            impl<'v> starlark::values::type_expr::Keyed<'v> for #name<'v> {
                type Key = Self;
            }

            impl<'v> starlark::values::AllocValue<'v> for #name<'v> {
                type Type = Self;

                fn alloc_value(
                    self,
                    heap: starlark::values::Heap<'v>,
                ) -> starlark::values::ValueOf<'v, Self> {
                    #declared::alloc(self, heap)
                }
            }

            impl<'v> starlark::values::AllocFrozenValue<'v> for #name<'v> {
                type Type = Self;

                fn alloc_frozen_value(
                    self,
                    heap: starlark::values::FrozenHeap<'v>,
                ) -> starlark::values::ValueOf<'v, Self> {
                    #declared::alloc_frozen(self, heap)
                }
            }
        };
    })
}
