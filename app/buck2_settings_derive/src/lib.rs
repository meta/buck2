/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! The `#[buck_settings_section]` attribute. See `buck2_settings` for what a
//! section is and how to declare one.

use proc_macro::TokenStream;
use proc_macro2::Span;
use quote::quote;
use syn::Attribute;
use syn::Expr;
use syn::ExprLit;
use syn::Fields;
use syn::GenericArgument;
use syn::Ident;
use syn::ItemStruct;
use syn::Lit;
use syn::LitInt;
use syn::LitStr;
use syn::Meta;
use syn::PathArguments;
use syn::Token;
use syn::Type;
use syn::parse::Parse;
use syn::parse::ParseStream;
use syn::parse::Parser;
use syn::spanned::Spanned;

/// Declares a section of Buck settings.
///
/// ```ignore
/// /// What the section controls.
/// #[buck_settings_section(name = "hydration", version = 3, scope = daemon)]
/// pub struct Hydration {
///     /// What the setting does.
///     #[setting(
///         internal_default = false,
///         oss_default = false,
///         overridable_in(CommandLine, HomeLocalSettings, RepoLocalSettings)
///     )]
///     defer_field_reads: Option<bool>,
/// }
/// ```
///
/// Every field is an `Option<T>` holding what the settings layers set, `None`
/// when no layer did. A list is an `Option<Vec<T>>`, written as a TOML array;
/// a higher layer replaces the whole list. Each field carries one
/// `#[setting(...)]` with:
///
/// - `overridable_in(...)`, required: which override sources may set the
///   key, from `CommandLine`, `HomeLocalSettings`, and `RepoLocalSettings`.
///   The repository file and rollouts always may. `overridable_in()` makes the
///   key an enforcement control nothing local can change.
/// - `internal_default = <expr>` and `oss_default = <expr>`: the values when
///   no layer set the key, for internal and OSS builds respectively. Fill
///   them out separately: the two builds migrate differently, so an internal
///   default that preserves existing behavior during a migration usually
///   differs from the OSS default, which typically flips to the new behavior
///   at once. A key with both defaults gets an accessor returning `T`; a key
///   missing either gets one returning `Option<T>`, for keys whose unset
///   value means "fall back to buckconfig".
/// - `internal_e2e_test_default = <expr>` and `oss_e2e_test_default = <expr>`, both
///   optional: the values when no layer or buckconfig fallback set the key
///   and the command runs with `$BUCK2_TEST_E2E_DEFAULTS`, for internal and
///   OSS builds respectively. A key without the flavor for this build keeps
///   its usual default under the variable.
/// - `buckconfig_fallback = "section.property"`: the buckconfig key read,
///   before the defaults apply, when no layer set the key, for keys whose
///   values still live in buckconfigs. Add one only when migrating a
///   buckconfig key that already exists in use. A new setting that
///   never lived in a buckconfig should not get a fallback. The accessor
///   then takes a
///   `&mut dyn BuckconfigSource` and returns a `Result`, so every call site
///   says which config the fallback is read from, and dropping the fallback
///   later breaks exactly those call sites. `oss_buckconfig_fallback` is the
///   same for a fallback only open source builds still read. `T` must
///   implement `FromStr`; for a list its elements must, and the buckconfig
///   value is split on commas, buckconfig having no lists of its own.
/// - `accessor = <name>`: the accessor's name when the field's name is taken
///   by a hand-written one.
///
/// The struct and every key need a doc comment, written for someone setting
/// the key: `buck2 docs settings` publishes them as the settings reference,
/// and `buck2 audit settings --detailed` prints them.
///
/// The struct gets the serde and `Allocative` derives, an accessor per key,
/// and an implementation of `SettingsSection` whose metadata carries the doc
/// comments, types, defaults, fallbacks, and policies. `version` selects the
/// rollout stanza: a binary applies the newest stanza at or below its
/// version, so a bump without a stanza of its own keeps the previous stanza
/// applying. Bump it when a stanza must only reach binaries from the bump on,
/// such as one using a key older binaries lack; a key whose meaning changes is
/// renamed instead, since older stanzas keep driving it.
#[proc_macro_attribute]
pub fn buck_settings_section(attr: TokenStream, item: TokenStream) -> TokenStream {
    match expand(attr.into(), item.into()) {
        Ok(tokens) => tokens.into(),
        Err(error) => error.to_compile_error().into(),
    }
}

struct SectionArgs {
    name: LitStr,
    version: LitInt,
    scope: Ident,
}

fn parse_section_args(attr: proc_macro2::TokenStream) -> syn::Result<SectionArgs> {
    let parser = |input: ParseStream| -> syn::Result<SectionArgs> {
        let mut name = None;
        let mut version = None;
        let mut scope = None;
        while !input.is_empty() {
            let key: Ident = input.parse()?;
            input.parse::<Token![=]>()?;
            match key.to_string().as_str() {
                "name" => name = Some(input.parse::<LitStr>()?),
                "version" => version = Some(input.parse::<LitInt>()?),
                "scope" => {
                    let value: Ident = input.parse()?;
                    if value != "daemon" && value != "invocation" && value != "dice" {
                        return Err(syn::Error::new(
                            value.span(),
                            "expected `daemon`, `invocation` or `dice`",
                        ));
                    }
                    scope = Some(value);
                }
                _ => {
                    return Err(syn::Error::new(
                        key.span(),
                        "expected `name`, `version` or `scope`",
                    ));
                }
            }
            if !input.is_empty() {
                input.parse::<Token![,]>()?;
            }
        }
        let missing = |what: &str| {
            syn::Error::new(
                Span::call_site(),
                format!("`#[buck_settings_section]` needs `{what} = ...`"),
            )
        };
        Ok(SectionArgs {
            name: name.ok_or_else(|| missing("name"))?,
            version: version.ok_or_else(|| missing("version"))?,
            scope: scope.ok_or_else(|| missing("scope"))?,
        })
    };
    parser.parse2(attr)
}

#[derive(Default)]
struct SettingArgs {
    internal_default: Option<Expr>,
    oss_default: Option<Expr>,
    internal_e2e_test_default: Option<Expr>,
    oss_e2e_test_default: Option<Expr>,
    overridable_in: Option<Vec<Ident>>,
    accessor: Option<Ident>,
    /// `section.property`, and whether only open source builds read it.
    buckconfig_fallback: Option<(LitStr, bool)>,
}

fn parse_setting_args(attrs: &[Attribute], field: &Ident) -> syn::Result<SettingArgs> {
    let mut args = SettingArgs::default();
    let mut found = false;
    for attr in attrs {
        if !attr.path().is_ident("setting") {
            continue;
        }
        if found {
            return Err(syn::Error::new(
                attr.span(),
                "one `#[setting(...)]` per key",
            ));
        }
        found = true;
        attr.parse_args_with(|input: ParseStream| {
            while !input.is_empty() {
                let key: Ident = input.parse()?;
                let option = key.to_string();
                match option.as_str() {
                    "buckconfig_fallback" | "oss_buckconfig_fallback" => {
                        input.parse::<Token![=]>()?;
                        let fallback: LitStr = input.parse()?;
                        if !fallback.value().contains('.') {
                            return Err(syn::Error::new(
                                fallback.span(),
                                "expected a buckconfig key as `section.property`",
                            ));
                        }
                        if args.buckconfig_fallback.is_some() {
                            return Err(syn::Error::new(
                                fallback.span(),
                                "one buckconfig fallback per key",
                            ));
                        }
                        args.buckconfig_fallback =
                            Some((fallback, option == "oss_buckconfig_fallback"));
                    }
                    "internal_default" => {
                        input.parse::<Token![=]>()?;
                        args.internal_default = Some(input.parse()?);
                    }
                    "oss_default" => {
                        input.parse::<Token![=]>()?;
                        args.oss_default = Some(input.parse()?);
                    }
                    "internal_e2e_test_default" => {
                        input.parse::<Token![=]>()?;
                        args.internal_e2e_test_default = Some(input.parse()?);
                    }
                    "oss_e2e_test_default" => {
                        input.parse::<Token![=]>()?;
                        args.oss_e2e_test_default = Some(input.parse()?);
                    }
                    "overridable_in" => {
                        let content;
                        syn::parenthesized!(content in input);
                        let sources = content.parse_terminated(Ident::parse, Token![,])?;
                        for source in &sources {
                            if source != "CommandLine"
                                && source != "HomeLocalSettings"
                                && source != "RepoLocalSettings"
                            {
                                return Err(syn::Error::new(
                                    source.span(),
                                    "expected `CommandLine`, `HomeLocalSettings`, or `RepoLocalSettings`",
                                ));
                            }
                        }
                        args.overridable_in = Some(sources.into_iter().collect());
                    }
                    "accessor" => {
                        input.parse::<Token![=]>()?;
                        args.accessor = Some(input.parse()?);
                    }
                    other => {
                        return Err(syn::Error::new(
                            key.span(),
                            format!(
                                "unknown setting option `{other}`; expected \
                                `internal_default`, `oss_default`, `internal_e2e_test_default`, \
                                `oss_e2e_test_default`, `overridable_in`, \
                                `buckconfig_fallback`, `oss_buckconfig_fallback` or `accessor`"
                            ),
                        ));
                    }
                }
                if !input.is_empty() {
                    input.parse::<Token![,]>()?;
                }
            }
            Ok(())
        })?;
    }
    if !found {
        return Err(syn::Error::new(
            field.span(),
            "every key needs `#[setting(overridable_in(...))]`",
        ));
    }
    if args.overridable_in.is_none() {
        return Err(syn::Error::new(
            field.span(),
            "`overridable_in(...)` is required; `overridable_in()` means no local override may \
            change the key",
        ));
    }
    Ok(args)
}

/// The text of the doc comments among `attrs`.
fn docs(attrs: &[Attribute]) -> String {
    let mut lines = Vec::new();
    for attr in attrs {
        if !attr.path().is_ident("doc") {
            continue;
        }
        if let Meta::NameValue(meta) = &attr.meta
            && let Expr::Lit(ExprLit {
                lit: Lit::Str(text),
                ..
            }) = &meta.value
        {
            lines.push(text.value().trim().to_owned());
        }
    }
    lines.join("\n")
}

fn option_inner(ty: &Type) -> Option<&Type> {
    single_type_argument(ty, "Option")
}

fn vec_inner(ty: &Type) -> Option<&Type> {
    single_type_argument(ty, "Vec")
}

/// `T` of a type written as `wrapper<T>`.
fn single_type_argument<'a>(ty: &'a Type, wrapper: &str) -> Option<&'a Type> {
    let Type::Path(path) = ty else {
        return None;
    };
    let segment = path.path.segments.last()?;
    if segment.ident != wrapper {
        return None;
    }
    let PathArguments::AngleBracketed(arguments) = &segment.arguments else {
        return None;
    };
    if arguments.args.len() != 1 {
        return None;
    }
    match arguments.args.first()? {
        GenericArgument::Type(inner) => Some(inner),
        _ => None,
    }
}

fn expand(
    attr: proc_macro2::TokenStream,
    item: proc_macro2::TokenStream,
) -> syn::Result<proc_macro2::TokenStream> {
    let SectionArgs {
        name: section_name,
        version,
        scope,
    } = parse_section_args(attr)?;
    let mut item: ItemStruct = syn::parse2(item)?;
    let Fields::Named(fields) = &mut item.fields else {
        return Err(syn::Error::new(
            item.span(),
            "a settings section is a struct with named fields",
        ));
    };
    let section_doc = docs(&item.attrs);
    if section_doc.trim().is_empty() {
        return Err(syn::Error::new(
            item.ident.span(),
            "a settings section needs a doc comment: it is the section's entry in the settings \
            reference (`buck2 docs settings`) and in `buck2 audit settings --detailed`",
        ));
    }
    let struct_name = item.ident.clone();
    let scope = Ident::new(
        if scope == "daemon" {
            "Daemon"
        } else if scope == "invocation" {
            "Invocation"
        } else {
            "Dice"
        },
        scope.span(),
    );

    let mut accessors = Vec::new();
    let mut metadata = Vec::new();
    let mut values = Vec::new();
    for field in fields.named.iter_mut() {
        let name = field.ident.clone().expect("named fields");
        let inner = option_inner(&field.ty)
            .ok_or_else(|| {
                syn::Error::new(
                    field.ty.span(),
                    "a key is declared as `Option<T>`; `None` is what no layer set",
                )
            })?
            .clone();
        // As written in the declaration; token streams print with spaces
        // around punctuation.
        let type_name = quote!(#inner).to_string().replace(' ', "");
        let setting = parse_setting_args(&field.attrs, &name)?;
        field.attrs.retain(|attr| !attr.path().is_ident("setting"));
        let doc_attrs: Vec<Attribute> = field
            .attrs
            .iter()
            .filter(|attr| attr.path().is_ident("doc"))
            .cloned()
            .collect();
        let doc = docs(&field.attrs);
        if doc.trim().is_empty() {
            return Err(syn::Error::new(
                name.span(),
                "a setting needs a doc comment: it is the key's entry in the settings reference \
                (`buck2 docs settings`) and in `buck2 audit settings --detailed`",
            ));
        }
        let name_str = name.to_string();
        let accessor = setting.accessor.clone().unwrap_or_else(|| name.clone());
        let sources = setting.overridable_in.expect("checked when parsing");

        let as_option = |expr: &Option<Expr>| match expr {
            Some(expr) => quote!(::core::option::Option::Some(#expr)),
            None => quote!(::core::option::Option::None),
        };
        let as_thunk = |expr: &Option<Expr>| match expr {
            Some(expr) => quote!(|| {
                let value: #inner = #expr;
                ::core::option::Option::Some(
                    ::serde_json::to_value(value).expect("setting defaults serialize as JSON"),
                )
            }),
            None => quote!(|| ::core::option::Option::None),
        };
        let internal_thunk = as_thunk(&setting.internal_default);
        let oss_thunk = as_thunk(&setting.oss_default);
        let e2e_thunk = as_thunk(&setting.internal_e2e_test_default);
        let oss_e2e_thunk = as_thunk(&setting.oss_e2e_test_default);
        // `value` is the `Option<T>` after the layers and the fallback. Under
        // `$BUCK2_TEST_E2E_DEFAULTS`, a declared e2e flavor takes the place of
        // the usual default; the fallback still wins over both.
        let e2e_internal = as_option(&setting.internal_e2e_test_default);
        let e2e_oss = as_option(&setting.oss_e2e_test_default);
        let (returns, finish) = match (&setting.internal_default, &setting.oss_default) {
            (Some(internal), Some(oss)) => (
                quote!(#inner),
                quote! {
                    match value {
                        ::core::option::Option::Some(value) => value,
                        ::core::option::Option::None => {
                            if cfg!(fbcode_build) {
                                if ::buck2_settings::e2e_test_defaults_enabled() {
                                    #e2e_internal.unwrap_or(#internal)
                                } else {
                                    #internal
                                }
                            } else if ::buck2_settings::e2e_test_defaults_enabled() {
                                #e2e_oss.unwrap_or(#oss)
                            } else {
                                #oss
                            }
                        }
                    }
                },
            ),
            (internal, oss) => {
                let internal = as_option(internal);
                let oss = as_option(oss);
                (
                    quote!(::core::option::Option<#inner>),
                    quote! {
                        value.or_else(|| if ::buck2_settings::e2e_test_defaults_enabled() {
                            if cfg!(fbcode_build) {
                                #e2e_internal
                            } else {
                                #e2e_oss
                            }
                        } else {
                            ::core::option::Option::None
                        }).or_else(|| if cfg!(fbcode_build) { #internal } else { #oss })
                    },
                )
            }
        };
        let fallback = setting.buckconfig_fallback.as_ref().map(|(key, oss_only)| {
            let key = key.value();
            let (section, property) = key.split_once('.').expect("checked when parsing");
            (
                key.clone(),
                section.to_owned(),
                property.to_owned(),
                *oss_only,
            )
        });
        let fallback_metadata = match &fallback {
            Some((key, _, _, oss_only)) => quote!(::core::option::Option::Some(
                ::buck2_settings::metadata::BuckconfigFallback { key: #key, oss_only: #oss_only }
            )),
            None => quote!(::core::option::Option::None),
        };
        match &fallback {
            None => {
                accessors.push(quote! {
                    #(#doc_attrs)*
                    pub fn #accessor(&self) -> #returns {
                        let value = ::core::clone::Clone::clone(&self.#name);
                        #finish
                    }
                });
                values.push(quote! {
                    ::buck2_settings::metadata::SettingValue {
                        name: #name_str,
                        set: ::serde_json::to_value(&self.#name)
                            .expect("settings serialize as JSON"),
                        resolved: ::serde_json::to_value(&self.#accessor())
                            .expect("settings serialize as JSON"),
                        from_buckconfig: false,
                    }
                });
            }
            Some((_, section, property, oss_only)) => {
                // Internal builds never read an OSS-only fallback.
                let read_fallback = match vec_inner(&inner) {
                    Some(element) => quote! {
                        ::buck2_settings::buckconfig::read_fallback_list::<#element>
                    },
                    None => quote!(::buck2_settings::buckconfig::read_fallback::<#inner>),
                };
                let read = quote! {
                    if #oss_only && cfg!(fbcode_build) {
                        ::core::option::Option::None
                    } else {
                        #read_fallback(buckconfig, #section, #property)?
                    }
                };
                accessors.push(quote! {
                    #(#doc_attrs)*
                    pub fn #accessor(
                        &self,
                        buckconfig: &mut dyn ::buck2_settings::buckconfig::BuckconfigSource,
                    ) -> ::buck2_error::Result<#returns> {
                        let value = match ::core::clone::Clone::clone(&self.#name) {
                            ::core::option::Option::Some(value) => ::core::option::Option::Some(value),
                            ::core::option::Option::None => #read,
                        };
                        ::core::result::Result::Ok(#finish)
                    }
                });
                values.push(quote! {
                    {
                        let from_buckconfig = self.#name.is_none()
                            && !(#oss_only && cfg!(fbcode_build))
                            && buckconfig.get(#section, #property)?.is_some();
                        ::buck2_settings::metadata::SettingValue {
                            name: #name_str,
                            set: ::serde_json::to_value(&self.#name)
                                .expect("settings serialize as JSON"),
                            resolved: ::serde_json::to_value(&self.#accessor(buckconfig)?)
                                .expect("settings serialize as JSON"),
                            from_buckconfig,
                        }
                    }
                });
            }
        }
        metadata.push(quote! {
            ::buck2_settings::metadata::SettingKeyMetadata {
                name: #name_str,
                doc: #doc,
                type_name: #type_name,
                overridable_in: &[#(::buck2_settings::metadata::OverrideSource::#sources),*],
                internal_default: #internal_thunk,
                oss_default: #oss_thunk,
                internal_e2e_test_default: #e2e_thunk,
                oss_e2e_test_default: #oss_e2e_thunk,
                buckconfig_fallback: #fallback_metadata,
            }
        });
    }

    let dice_projection = if scope == "Dice" {
        dice_projection(&struct_name, &section_name.value())
    } else {
        quote!()
    };

    Ok(quote! {
        #[derive(
            Clone,
            Debug,
            Default,
            PartialEq,
            Eq,
            ::serde::Serialize,
            ::serde::Deserialize,
            ::allocative::Allocative
        )]
        #[serde(default, deny_unknown_fields)]
        #item

        impl #struct_name {
            #(#accessors)*
        }

        impl ::buck2_settings::metadata::SettingsSection for #struct_name {
            const METADATA: ::buck2_settings::metadata::SectionMetadata =
                ::buck2_settings::metadata::SectionMetadata {
                    section_name: #section_name,
                    section_version: #version,
                    scope: ::buck2_settings::metadata::SectionScope::#scope,
                    doc: #section_doc,
                    settings: &[#(#metadata),*],
                };

            #[allow(unused_variables)]
            fn values(
                &self,
                buckconfig: &mut dyn ::buck2_settings::buckconfig::BuckconfigSource,
            ) -> ::buck2_error::Result<::std::vec::Vec<::buck2_settings::metadata::SettingValue>> {
                ::core::result::Result::Ok(::std::vec![#(#values),*])
            }
        }

        #dice_projection
    })
}

/// For a `dice` section: the DICE projection that hands out this section of
/// the injected per-invocation settings, so a computation depends on this
/// section alone, and the trait that lets `DiceComputations::dice_settings`
/// find it.
fn dice_projection(struct_name: &Ident, section_name: &str) -> proc_macro2::TokenStream {
    let key_name = Ident::new(&format!("{struct_name}DiceKey"), struct_name.span());
    let display = format!("settings section `{section_name}`");
    quote! {
        #[derive(
            Clone,
            Debug,
            PartialEq,
            Eq,
            Hash,
            ::derive_more::Display,
            ::allocative::Allocative,
            ::pagable::Pagable
        )]
        #[display(#display)]
        #[::pagable::pagable_typetag(::dice::DiceProjectionDyn)]
        pub struct #key_name;

        impl ::dice::ProjectionKey for #key_name {
            type DeriveFromKey = ::buck2_settings::dice::DiceBuckSettingsKey;
            type Value = ::buck2_settings::Section<#struct_name>;

            fn compute(
                &self,
                settings: &::buck2_settings::DiceBuckSettings,
                _ctx: &::dice::DiceProjectionComputations,
            ) -> Self::Value {
                ::dupe::Dupe::dupe(
                    <::buck2_settings::DiceBuckSettings as ::buck2_settings::dice::HasDiceSection<
                        #struct_name,
                    >>::section(settings),
                )
            }

            fn equality_behavior() -> ::dice::EqualityBehavior<Self::Value> {
                ::dice::EqualityBehavior::Compare(|x, y| x == y)
            }

            fn value_serialize() -> impl ::dice::ValueSerialize<Value = Self::Value> {
                ::dice::NoValueSerialize::<Self::Value>::new()
            }
        }

        impl ::buck2_settings::dice::DiceSettingsSection for #struct_name {
            type Key = #key_name;

            fn key() -> Self::Key {
                #key_name
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rejection(item: proc_macro2::TokenStream) -> String {
        expand(
            quote!(name = "probe", version = 0, scope = invocation),
            item,
        )
        .expect_err("the declaration should be rejected")
        .to_string()
    }

    #[test]
    fn test_doc_comments_are_required() {
        let section = rejection(quote! {
            pub struct Probe {
                /// A key.
                #[setting(internal_default = false, oss_default = false, overridable_in())]
                flag: Option<bool>,
            }
        });
        assert!(
            section.contains("a settings section needs a doc comment"),
            "{section}"
        );
        let key = rejection(quote! {
            /// A section.
            pub struct Probe {
                #[setting(internal_default = false, oss_default = false, overridable_in())]
                flag: Option<bool>,
            }
        });
        assert!(key.contains("a setting needs a doc comment"), "{key}");
        let blank = rejection(quote! {
            /// A section.
            pub struct Probe {
                ///
                ///
                #[setting(internal_default = false, oss_default = false, overridable_in())]
                flag: Option<bool>,
            }
        });
        assert!(blank.contains("a setting needs a doc comment"), "{blank}");
    }
}
