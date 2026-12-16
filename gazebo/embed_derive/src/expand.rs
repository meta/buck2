/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! Expansion of `#[embed]`.
//!
//! The input struct is rewritten into a dynamically sized struct: its sized fields,
//! then a `u32` end offset per dynamic field, then a `[MaybeUninit<u8>]` tail holding the dynamic
//! fields' data. Alongside it go a builder struct, the `Embed`/`SelfDescribing`/`Emplace`/`Drop`
//! impls, accessors for the dynamic fields, `From<Builder>` for `Box` and `Arc`, and the impls
//! for whichever traits `#[embed(derive(..))]` asked for.

use std::collections::HashSet;

use proc_macro2::Ident;
use proc_macro2::Span;
use proc_macro2::TokenStream;
use proc_macro2::TokenTree;
use quote::ToTokens;
use quote::format_ident;
use quote::quote;
use quote::quote_spanned;
use syn::Attribute;
use syn::Error;
use syn::Expr;
use syn::Fields;
use syn::GenericParam;
use syn::Generics;
use syn::ItemStruct;
use syn::Meta;
use syn::Path;
use syn::Result;
use syn::Token;
use syn::Type;
use syn::Visibility;
use syn::WhereClause;
use syn::parse::Parser;
use syn::parse_quote;
use syn::parse2;
use syn::punctuated::Punctuated;
use syn::spanned::Spanned;

pub(crate) fn expand(attr: TokenStream, item: TokenStream) -> Result<TokenStream> {
    let derives = parse_options(attr)?;
    let input: ItemStruct = parse2(item)?;
    let model = Model::new(input, derives)?;
    Ok(model.generate())
}

/// The arguments of `#[embed(..)]`: `derive(Trait, ..)` for the traits the macro implements
/// itself; any other name is a derive macro that reads `#[derive_fields]` (see
/// [`Model::gen_struct`]).
fn parse_options(attr: TokenStream) -> Result<Derives> {
    let mut derives = Derives::default();
    let metas = Punctuated::<Meta, Token![,]>::parse_terminated.parse2(attr)?;
    for meta in metas {
        let Meta::List(list) = &meta else {
            return Err(Error::new_spanned(
                &meta,
                "unknown `#[embed]` option; the options are `derive(..)`",
            ));
        };
        if !list.path.is_ident("derive") {
            return Err(Error::new_spanned(
                &list.path,
                "unknown `#[embed]` option; the options are `derive(..)`",
            ));
        }
        let paths = Punctuated::<Path, Token![,]>::parse_terminated.parse2(list.tokens.clone())?;
        for path in paths {
            let name = path.segments.last().map(|s| s.ident.to_string());
            match name.as_deref() {
                Some("Debug") => derives.debug = true,
                Some("Clone") => derives.clone = true,
                Some("PartialEq") => derives.partial_eq = true,
                Some("Eq") => derives.eq = true,
                Some("Hash") => derives.hash = true,
                Some("Allocative") => derives.allocative = true,
                Some("Pagable") => derives.pagable = true,
                _ => derives.external.push(path),
            }
        }
    }
    Ok(derives)
}

struct Field {
    /// Attributes other than `#[embed]`.
    attrs: Vec<Attribute>,
    vis: Visibility,
    ident: Ident,
    ty: Type,
    /// The builder's type parameter for the field: none of the other fields' parameters, the
    /// builder's own name, or any identifier in the struct's definition.
    builder_param: Ident,
    /// Whether the field lives in the tail. Set by `#[embed]` on the field, or by the type being
    /// syntactically unsized.
    dynamic: bool,
    /// `#[pagable(discard = "expr")]`: the field is not paged out, and is `expr` when paged
    /// back in. Sized fields only.
    discard: Option<Expr>,
}

/// Parses `#[pagable(discard = "expr")]`, the one `#[pagable]` option a field takes.
fn parse_discard(attr: &Attribute) -> Result<Expr> {
    const USAGE: &str = "`#[pagable]` on an `#[embed]` field takes `discard = \"expr\"`";
    let Meta::List(list) = &attr.meta else {
        return Err(Error::new_spanned(attr, USAGE));
    };
    let nv: syn::MetaNameValue =
        parse2(list.tokens.clone()).map_err(|_| Error::new_spanned(attr, USAGE))?;
    if !nv.path.is_ident("discard") {
        return Err(Error::new_spanned(&nv.path, USAGE));
    }
    let Expr::Lit(syn::ExprLit {
        lit: syn::Lit::Str(lit),
        ..
    }) = &nv.value
    else {
        return Err(Error::new_spanned(&nv.value, USAGE));
    };
    lit.parse()
}

/// Which traits `#[embed(derive(..))]` asked for.
#[derive(Default)]
struct Derives {
    debug: bool,
    clone: bool,
    partial_eq: bool,
    eq: bool,
    hash: bool,
    allocative: bool,
    pagable: bool,
    /// Derive macros the macro does not implement itself, applied to the generated struct.
    external: Vec<Path>,
}

struct Model {
    /// Attributes other than `#[derive]`.
    attrs: Vec<Attribute>,
    vis: Visibility,
    ident: Ident,
    generics: Generics,
    fields: Vec<Field>,
    derives: Derives,
    /// The struct is `#[repr(C)]`: its sized fields stay in the order written.
    repr_c: bool,
}

impl Model {
    fn new(input: ItemStruct, derives: Derives) -> Result<Self> {
        let mut taken = HashSet::new();
        collect_idents(input.to_token_stream(), &mut taken);
        taken.insert(format!("{}Builder", input.ident));

        let Fields::Named(named) = input.fields else {
            return Err(Error::new_spanned(
                &input.ident,
                "`#[embed]` requires a struct with named fields",
            ));
        };

        let mut attrs = Vec::new();
        let mut repr_c = false;
        for attr in input.attrs {
            if attr.path().is_ident("derive") {
                return Err(Error::new_spanned(
                    &attr,
                    "`#[embed]` structs do not take `#[derive]`: a derive would see the raw bytes \
                     of the dynamic fields. Ask for `Debug`, `Clone`, `PartialEq`, `Eq`, `Hash`, \
                     `Allocative` or `Pagable` with `#[embed(derive(..))]`, and implement anything else by \
                     hand with the generated accessors",
                ));
            } else if attr.path().is_ident("repr") {
                if !attr.parse_args::<Ident>().is_ok_and(|repr| repr == "C") {
                    return Err(Error::new_spanned(
                        &attr,
                        "`#[embed]` structs have a layout of their own; the only `repr` they take \
                         is `#[repr(C)]`, which keeps the sized fields in the order written",
                    ));
                }
                repr_c = true;
                attrs.push(attr);
            } else {
                attrs.push(attr);
            }
        }

        let mut fields = Vec::new();
        for field in named.named {
            let ident = field.ident.expect("named field");
            let builder_param = unique_builder_param(&ident, &mut taken);
            let mut dynamic = is_syntactically_unsized(&field.ty);
            let mut discard = None;
            let mut attrs = Vec::new();
            for attr in field.attrs {
                if attr.path().is_ident("pagable") {
                    if !derives.pagable {
                        return Err(Error::new_spanned(
                            &attr,
                            "`#[pagable(..)]` needs `#[embed(derive(Pagable))]`",
                        ));
                    }
                    if discard.is_some() {
                        return Err(Error::new_spanned(&attr, "`discard` was set twice"));
                    }
                    discard = Some(parse_discard(&attr)?);
                } else if attr.path().is_ident("embed") {
                    match &attr.meta {
                        Meta::Path(_) => dynamic = true,
                        _ => {
                            return Err(Error::new_spanned(
                                &attr,
                                "`#[embed]` on a field takes no arguments",
                            ));
                        }
                    }
                } else {
                    attrs.push(attr);
                }
            }
            if dynamic && discard.is_some() {
                return Err(Error::new_spanned(
                    &field.ty,
                    "`discard` is for sized fields; a dynamic field is always paged",
                ));
            }
            fields.push(Field {
                attrs,
                vis: field.vis,
                ident,
                ty: field.ty,
                builder_param,
                dynamic,
                discard,
            });
        }

        Ok(Model {
            attrs,
            vis: input.vis,
            ident: input.ident,
            generics: input.generics,
            fields,
            derives,
            repr_c,
        })
    }

    fn static_fields(&self) -> impl Iterator<Item = &Field> {
        self.fields.iter().filter(|f| !f.dynamic)
    }

    fn dynamic_fields(&self) -> impl Iterator<Item = &Field> {
        self.fields.iter().filter(|f| f.dynamic)
    }

    fn builder_ident(&self) -> Ident {
        format_ident!("{}Builder", self.ident)
    }

    /// The builder's type parameter for a field.
    fn builder_param(&self, field: &Field) -> Ident {
        field.builder_param.clone()
    }

    /// The builder struct's generics: one type parameter per field, and none of the struct's own.
    /// (A struct generic that only dynamic fields mention would be unused in the builder, where
    /// those fields have the parameter's type; the builder's `Emplace` impl is what ties the
    /// two sets of generics together.) The parameters default to the fields' conventional
    /// builders when those can be named without the struct's generics.
    fn builder_def_generics(&self) -> Generics {
        let with_defaults = self.generics.params.is_empty();
        let mut generics = Generics::default();
        for field in &self.fields {
            let param = self.builder_param(field);
            let ty = &field.ty;
            let param: GenericParam = if with_defaults {
                parse_quote!(#param = <#ty as ::embed::Embed>::Builder)
            } else {
                parse_quote!(#param)
            };
            generics.params.push(param);
        }
        generics
    }

    /// The generics of an impl on the builder: the struct's, then the builder's parameters, each
    /// bounded by `Emplace` of its field's type.
    fn builder_impl_generics(&self) -> Generics {
        let mut generics = self.generics.clone();
        for field in &self.fields {
            let param = self.builder_param(field);
            let ty = &field.ty;
            generics
                .params
                .push(parse_quote!(#param: ::embed::Emplace<#ty>));
        }
        generics
    }

    /// The idents of the struct's own generic parameters (and lifetimes), for deciding whether a
    /// field type needs a bound in a generated impl.
    fn generic_names(&self) -> Vec<String> {
        self.generics
            .params
            .iter()
            .map(|p| match p {
                GenericParam::Type(t) => t.ident.to_string(),
                GenericParam::Const(c) => c.ident.to_string(),
                GenericParam::Lifetime(l) => l.lifetime.ident.to_string(),
            })
            .collect()
    }

    /// The struct's where clause, plus `ty: bound` for every field type that mentions a generic
    /// parameter. Concrete field types get no bound: a bound on them is useless (it is either
    /// true or the impl body fails) and rustc warns about it.
    fn where_with_field_bounds(&self, bound: TokenStream) -> WhereClause {
        let names = self.generic_names();
        let mut clause = self
            .generics
            .where_clause
            .clone()
            .unwrap_or_else(|| parse_quote!(where));
        for field in &self.fields {
            if mentions_any(&field.ty.to_token_stream(), &names) {
                let ty = &field.ty;
                clause.predicates.push(parse_quote!(#ty: #bound));
            }
        }
        clause
    }

    fn generate(&self) -> TokenStream {
        let mut out = TokenStream::new();
        out.extend(self.gen_struct());
        out.extend(self.gen_builder());
        out.extend(self.gen_embed_impls());
        out.extend(self.gen_accessors());
        out.extend(self.gen_drop());
        out.extend(self.gen_emplace());
        out.extend(self.gen_from());
        out.extend(self.gen_into());
        out.extend(self.gen_derives());
        out
    }

    fn gen_struct(&self) -> TokenStream {
        let Model {
            attrs,
            vis,
            ident,
            generics,
            ..
        } = self;
        let where_clause = &generics.where_clause;
        let static_tys = self.static_fields().map(|f| &f.ty);
        let dyn_tys: Vec<_> = self.dynamic_fields().map(|f| &f.ty).collect();
        let statics = self.static_fields().map(|f| {
            let Field {
                attrs,
                vis,
                ident,
                ty,
                ..
            } = f;
            quote!(#(#attrs)* #vis #ident: #ty)
        });
        let n = dyn_tys.len();
        // Spanned to the field type, so that a forgotten `#[embed]` is reported there.
        let sized_checks = self.static_fields().map(|f| {
            let ty = &f.ty;
            quote_spanned!(ty.span()=> __embed_sized::<#ty>();)
        });
        let (impl_generics, _, _) = generics.split_for_impl();
        // A derive the macro does not implement itself goes on the struct as an ordinary derive,
        // told the value's fields by `#[derive_fields]`: the struct's own fields are the
        // layout, not the value. A derive that does not know the attribute fails on it.
        let external = &self.derives.external;
        let external_derives = (!external.is_empty()).then(|| {
            let fields: Vec<derive_fields::Field> = self
                .fields
                .iter()
                .map(|f| derive_fields::Field {
                    name: f.ident.clone(),
                    accessor: f.dynamic,
                    ty: f.ty.clone(),
                })
                .collect();
            let attribute = derive_fields::attribute(&fields);
            quote! {
                #[derive(#(#external),*)]
                #attribute
            }
        });
        let statics: Vec<_> = statics.collect();
        let static_tys: Vec<_> = static_tys.collect();
        let head = quote! {
            #(#attrs)*
            #external_derives
        };
        let fields = quote! {
            __embed_align: (::embed::AlignOf<u32>, #(::embed::AlignOf<#static_tys>,)* #(<#dyn_tys as ::embed::Embed>::Align,)*),
            __embed_marker: (#(::core::marker::PhantomData<#dyn_tys>,)*),
            #(#statics,)*
            __embed_ends: [u32; #n],
        };
        // Without a `repr`, the compiler lays out the sized fields and the tail's offset is asked
        // of the tail itself (`offset_of_slice`). `#[repr(C)]`, among `attrs`, puts the tail
        // right after `__embed_ends`, the last sized field.
        quote! {
            #head
            #vis struct #ident #generics #where_clause {
                #fields
                __embed_tail: [::core::mem::MaybeUninit<u8>],
            }

            const _: () = {
                fn __embed_sized<T: ?Sized + ::embed::__private::StaticField>() {}
                #[allow(dead_code)]
                fn __embed_check #impl_generics () #where_clause {
                    #(#sized_checks)*
                }
            };
        }
    }

    fn gen_builder(&self) -> TokenStream {
        let vis = &self.vis;
        let ident = &self.ident;
        let builder = self.builder_ident();
        let generics = self.builder_def_generics();
        let fields = self.fields.iter().map(|f| {
            let docs = f.attrs.iter().filter(|a| a.path().is_ident("doc"));
            let Field { vis, ident, .. } = f;
            let param = self.builder_param(f);
            quote!(#(#docs)* #vis #ident: #param)
        });
        let doc = format!(
            "Builder for [`{ident}`]: the same fields, each holding anything that can be emplaced \
             as it: a sized field's value, and for a dynamic field any `embed::Emplace` builder \
             for its type (`Vec<T>` for a `[T]`, say). Allocate the value with `into_box`, \
             `into_arc`, `into_thin_arc` or `into_thin_box`, or pass the builder to any `embed` \
             allocation function."
        );
        quote! {
            #[doc = #doc]
            #vis struct #builder #generics {
                #(#fields,)*
            }
        }
    }

    fn gen_embed_impls(&self) -> TokenStream {
        let ident = &self.ident;
        let (impl_generics, ty_generics, where_clause) = self.generics.split_for_impl();
        let builder = self.builder_ident();
        let static_tys = self.static_fields().map(|f| &f.ty);
        let dyn_tys = self.dynamic_fields().map(|f| &f.ty);
        let all_tys = self.fields.iter().map(|f| &f.ty);
        let n = self.dynamic_fields().count();
        let last_end = if n == 0 {
            quote!(<Self>::__EMBED_TAIL_OFFSET)
        } else {
            let i = n - 1;
            quote!(unsafe {
                ptr.add(<Self>::__EMBED_ENDS_OFFSET).cast::<u32>().add(#i).read() as usize
            })
        };
        quote! {
            #[automatically_derived]
            unsafe impl #impl_generics ::embed::Embed for #ident #ty_generics #where_clause {
                type Align = (::embed::AlignOf<u32>, #(::embed::AlignOf<#static_tys>,)* #(<#dyn_tys as ::embed::Embed>::Align,)*);
                type Builder = #builder<#(<#all_tys as ::embed::Embed>::Builder,)*>;

                // The vtable with paging hooks, if this impl's bounds show the struct to be
                // `ThinArcPagable`.
                const THIN_ARC_VTABLE: &'static ::embed::__private::ThinArcVTable = {
                    #[allow(unused_imports)]
                    use ::embed::__private::PlainThinArcVTable as _;
                    ::embed::__private::ThinArcVTableOf::<Self>::VTABLE
                };

                #[inline]
                unsafe fn ptr_from_raw(ptr: *const u8, size: usize) -> *const Self {
                    ::core::ptr::slice_from_raw_parts(ptr, size - <Self>::__EMBED_TAIL_OFFSET) as *const Self
                }
            }

            #[automatically_derived]
            unsafe impl #impl_generics ::embed::SelfDescribing for #ident #ty_generics #where_clause {
                #[inline]
                unsafe fn size_at(ptr: *const u8) -> usize {
                    let end = #last_end;
                    ::embed::__private::round_up(end, <Self as ::embed::Embed>::ALIGN)
                }
            }
        }
    }

    /// The expression for where dynamic field `i`'s data starts, reading the previous field's
    /// end from `#this` (an expression of type `&Self`).
    fn start_expr(&self, i: usize, ty: &Type, this: &TokenStream) -> TokenStream {
        let prev = if i == 0 {
            quote!(<Self>::__EMBED_TAIL_OFFSET)
        } else {
            let j = i - 1;
            quote!(#this.__embed_ends[#j] as usize)
        };
        quote!(::embed::__private::round_up(#prev, <#ty as ::embed::Embed>::ALIGN))
    }

    fn gen_accessors(&self) -> TokenStream {
        let ident = &self.ident;
        let (impl_generics, ty_generics, where_clause) = self.generics.split_for_impl();
        // FIXME(jtbraun): Once `offset_of_slice` is stable, `offset_of!` of the tail works in
        // every crate and the `repr(C)` branch can go.
        let tail_offset = if self.repr_c {
            let n = self.dynamic_fields().count();
            quote! {
                ::core::mem::offset_of!(#ident #ty_generics, __embed_ends)
                    + ::core::mem::size_of::<[u32; #n]>()
            }
        } else {
            quote!(::core::mem::offset_of!(#ident #ty_generics, __embed_tail))
        };
        let accessors = self.dynamic_fields().enumerate().map(|(i, f)| {
            let Field {
                attrs,
                vis,
                ident,
                ty,
                ..
            } = f;
            let docs = attrs.iter().filter(|a| a.path().is_ident("doc"));
            let ident_mut = format_ident!("{}_mut", ident);
            let start = self.start_expr(i, ty, &quote!(self));
            let doc_mut =
                format!("Mutable access to the `{ident}` field. Its length cannot change.");
            quote! {
                #(#docs)*
                #[inline]
                #vis fn #ident(&self) -> &#ty {
                    let start = #start;
                    let end = self.__embed_ends[#i] as usize;
                    // SAFETY: the field was emplaced at `[start, end)` of this value.
                    unsafe {
                        &*<#ty as ::embed::Embed>::ptr_from_raw(
                            (self as *const Self as *const u8).add(start),
                            end - start,
                        )
                    }
                }

                #[doc = #doc_mut]
                #[inline]
                #vis fn #ident_mut(&mut self) -> &mut #ty {
                    let start = #start;
                    let end = self.__embed_ends[#i] as usize;
                    // SAFETY: as above; `&mut self` makes the access exclusive.
                    unsafe {
                        &mut *(<#ty as ::embed::Embed>::ptr_from_raw(
                            (self as *mut Self as *mut u8).add(start),
                            end - start,
                        ) as *mut #ty)
                    }
                }
            }
        });
        quote! {
            #[automatically_derived]
            impl #impl_generics #ident #ty_generics #where_clause {
                const __EMBED_TAIL_OFFSET: usize = #tail_offset;
                const __EMBED_ENDS_OFFSET: usize = ::core::mem::offset_of!(#ident #ty_generics, __embed_ends);

                #(#accessors)*
            }
        }
    }

    fn gen_drop(&self) -> TokenStream {
        let ident = &self.ident;
        let (impl_generics, ty_generics, where_clause) = self.generics.split_for_impl();
        let drops = self.dynamic_fields().map(|f| {
            let ident_mut = format_ident!("{}_mut", f.ident);
            let ty = &f.ty;
            quote!(::core::ptr::drop_in_place(self.#ident_mut() as *mut #ty);)
        });
        quote! {
            #[automatically_derived]
            impl #impl_generics ::core::ops::Drop for #ident #ty_generics #where_clause {
                fn drop(&mut self) {
                    // SAFETY: each dynamic field is an initialized value this struct owns,
                    // dropped exactly once; the sized fields are dropped by the compiler after
                    // this.
                    unsafe { #(#drops)* }
                }
            }
        }
    }

    /// The body of an `emplace` for this struct, given an expression producing a builder for each
    /// sized field (its value, typically) and for each dynamic field.
    fn emplace_body(
        &self,
        static_builders: impl Iterator<Item = TokenStream>,
        dyn_builders: impl Iterator<Item = TokenStream>,
    ) -> TokenStream {
        let ident = &self.ident;
        let (_, ty_generics, _) = self.generics.split_for_impl();
        // After each field is written a guard is armed that drops it again if a later field's
        // builder panics; all guards are defused once the value is complete.
        let static_guards: Vec<Ident> = (0..self.static_fields().count())
            .map(|i| format_ident!("__embed_guard_s{}", i))
            .collect();
        let dyn_guards: Vec<Ident> = (0..self.dynamic_fields().count())
            .map(|i| format_ident!("__embed_guard_d{}", i))
            .collect();
        let statics = self
            .static_fields()
            .zip(static_builders)
            .zip(&static_guards)
            .map(|((f, builder), guard)| {
                let Field { ident: f, ty, .. } = f;
                quote! {
                    ::embed::Emplace::<#ty>::emplace(
                        #builder,
                        dst.add(::core::mem::offset_of!(#ident #ty_generics, #f)),
                    );
                    let #guard = ::embed::__private::Guard::new(move || unsafe {
                        ::core::ptr::drop_in_place(
                            dst.add(::core::mem::offset_of!(#ident #ty_generics, #f)).cast::<#ty>(),
                        )
                    });
                }
            });
        let dyns = self
            .dynamic_fields()
            .zip(dyn_builders)
            .zip(&dyn_guards)
            .enumerate()
            .map(|(i, ((f, b), guard))| {
                let ty = &f.ty;
                quote! {
                    let start = ::embed::__private::round_up(end, <#ty as ::embed::Embed>::ALIGN);
                    end = start + ::embed::Emplace::<#ty>::emplace(#b, dst.add(start));
                    ends[#i] = end as u32;
                    let #guard = ::embed::__private::Guard::new(move || unsafe {
                        ::core::ptr::drop_in_place(
                            <#ty as ::embed::Embed>::ptr_from_raw(dst.add(start), end - start) as *mut #ty,
                        )
                    });
                }
            });
        let n = self.dynamic_fields().count();
        quote! {
            #[allow(unused_mut, unused_variables)]
            unsafe {
                #(#statics)*
                let mut ends = [0u32; #n];
                let mut end: usize = <#ident #ty_generics>::__EMBED_TAIL_OFFSET;
                #(#dyns)*
                dst.add(<#ident #ty_generics>::__EMBED_ENDS_OFFSET).cast::<[u32; #n]>().write(ends);
                #(#static_guards.defuse();)*
                #(#dyn_guards.defuse();)*
                ::embed::__private::round_up(end, <#ident #ty_generics as ::embed::Embed>::ALIGN)
            }
        }
    }

    fn gen_emplace(&self) -> TokenStream {
        let ident = &self.ident;
        let (_, ty_generics, _) = self.generics.split_for_impl();
        let builder = self.builder_ident();
        let impl_gen = self.builder_impl_generics();
        let def_gen = self.builder_def_generics();
        let (impl_generics, _, where_clause) = impl_gen.split_for_impl();
        let (_, builder_ty_generics, _) = def_gen.split_for_impl();
        let static_idents: Vec<_> = self.static_fields().map(|f| &f.ident).collect();
        let dyn_idents: Vec<_> = self.dynamic_fields().map(|f| &f.ident).collect();
        let dyn_tys = self.dynamic_fields().map(|f| &f.ty);
        let body = self.emplace_body(
            static_idents.iter().map(|f| quote!(#f)),
            dyn_idents.iter().map(|f| quote!(#f)),
        );
        quote! {
            #[automatically_derived]
            unsafe impl #impl_generics ::embed::Emplace<#ident #ty_generics> for #builder #builder_ty_generics #where_clause {
                fn size(&self) -> usize {
                    let mut end: usize = <#ident #ty_generics>::__EMBED_TAIL_OFFSET;
                    #(
                        end = ::embed::__private::next_end(
                            end,
                            <#dyn_tys as ::embed::Embed>::ALIGN,
                            ::embed::Emplace::<#dyn_tys>::size(&self.#dyn_idents),
                        );
                    )*
                    ::embed::__private::total_size(end, <#ident #ty_generics as ::embed::Embed>::ALIGN)
                }

                unsafe fn emplace(self, dst: *mut u8) -> usize {
                    let Self { #(#static_idents,)* #(#dyn_idents,)* } = self;
                    #body
                }
            }
        }
    }

    fn gen_from(&self) -> TokenStream {
        let ident = &self.ident;
        let (_, ty_generics, _) = self.generics.split_for_impl();
        let builder = self.builder_ident();
        let impl_gen = self.builder_impl_generics();
        let def_gen = self.builder_def_generics();
        let (impl_generics, _, where_clause) = impl_gen.split_for_impl();
        let (_, builder_ty_generics, _) = def_gen.split_for_impl();
        quote! {
            #[automatically_derived]
            impl #impl_generics ::core::convert::From<#builder #builder_ty_generics> for ::std::boxed::Box<#ident #ty_generics> #where_clause {
                fn from(builder: #builder #builder_ty_generics) -> Self {
                    ::embed::alloc_box(builder)
                }
            }

            #[automatically_derived]
            impl #impl_generics ::core::convert::From<#builder #builder_ty_generics> for ::std::sync::Arc<#ident #ty_generics> #where_clause {
                fn from(builder: #builder #builder_ty_generics) -> Self {
                    ::embed::alloc_arc(builder)
                }
            }

            #[automatically_derived]
            impl #impl_generics ::core::convert::From<#builder #builder_ty_generics> for ::embed::ThinArc<#ident #ty_generics> #where_clause {
                fn from(builder: #builder #builder_ty_generics) -> Self {
                    ::embed::alloc_thin_arc(builder)
                }
            }

            #[automatically_derived]
            impl #impl_generics ::core::convert::From<#builder #builder_ty_generics> for ::embed::ThinBox<#ident #ty_generics> #where_clause {
                fn from(builder: #builder #builder_ty_generics) -> Self {
                    ::embed::alloc_thin_box(builder)
                }
            }
        }
    }

    /// `builder.into_box()` and its siblings: the value, allocated behind each handle.
    fn gen_into(&self) -> TokenStream {
        let ident = &self.ident;
        let (struct_generics, ty_generics, where_clause) = self.generics.split_for_impl();
        let builder = self.builder_ident();
        let def_gen = self.builder_def_generics();
        let (builder_generics, builder_ty_generics, _) = def_gen.split_for_impl();
        let mut where_clause = where_clause.cloned().unwrap_or_else(|| parse_quote!(where));
        where_clause
            .predicates
            .push(parse_quote!(Self: ::embed::Emplace<#ident #ty_generics>));
        let methods = [
            (
                "into_box",
                "a `Box`",
                quote!(::std::boxed::Box),
                quote!(alloc_box),
            ),
            (
                "into_arc",
                "an `Arc`",
                quote!(::std::sync::Arc),
                quote!(alloc_arc),
            ),
            (
                "into_thin_arc",
                "a `ThinArc`",
                quote!(::embed::ThinArc),
                quote!(alloc_thin_arc),
            ),
            (
                "into_thin_box",
                "a `ThinBox`",
                quote!(::embed::ThinBox),
                quote!(alloc_thin_box),
            ),
        ]
        .map(|(name, handle_doc, handle, alloc)| {
            let name = format_ident!("{}", name);
            let doc = format!("Allocates the [`{ident}`] this builds, behind {handle_doc}.");
            // The struct's own generics are the method's: the builder's type does not name them.
            quote! {
                #[doc = #doc]
                pub fn #name #struct_generics (self) -> #handle<#ident #ty_generics> #where_clause {
                    ::embed::#alloc(self)
                }
            }
        });
        quote! {
            #[automatically_derived]
            impl #builder_generics #builder #builder_ty_generics {
                #(#methods)*
            }
        }
    }

    /// Each field in declaration order, as an expression evaluating to a reference to it, given
    /// an expression `this` of type `&Self`.
    fn field_refs(&self, this: TokenStream) -> Vec<TokenStream> {
        self.fields
            .iter()
            .map(|f| {
                let ident = &f.ident;
                if f.dynamic {
                    quote!(#this.#ident())
                } else {
                    quote!(&#this.#ident)
                }
            })
            .collect()
    }

    fn gen_derives(&self) -> TokenStream {
        let ident = &self.ident;
        let (impl_generics, ty_generics, _) = self.generics.split_for_impl();
        let mut out = TokenStream::new();

        let field_refs = |this: TokenStream| self.field_refs(this);
        let names: Vec<String> = self.fields.iter().map(|f| f.ident.to_string()).collect();

        if self.derives.debug {
            let where_clause = self.where_with_field_bounds(quote!(::core::fmt::Debug));
            let refs = field_refs(quote!(self));
            let name = ident.to_string();
            out.extend(quote! {
                #[automatically_derived]
                impl #impl_generics ::core::fmt::Debug for #ident #ty_generics #where_clause {
                    fn fmt(&self, f: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {
                        f.debug_struct(#name)
                            #(.field(#names, &#refs))*
                            .finish()
                    }
                }
            });
        }

        if self.derives.partial_eq {
            let where_clause = self.where_with_field_bounds(quote!(::core::cmp::PartialEq));
            let lhs = field_refs(quote!(self));
            let rhs = field_refs(quote!(other));
            out.extend(quote! {
                #[automatically_derived]
                impl #impl_generics ::core::cmp::PartialEq for #ident #ty_generics #where_clause {
                    fn eq(&self, other: &Self) -> bool {
                        true #(&& #lhs == #rhs)*
                    }
                }
            });
        }

        if self.derives.eq {
            let where_clause = self.where_with_field_bounds(quote!(::core::cmp::Eq));
            out.extend(quote! {
                #[automatically_derived]
                impl #impl_generics ::core::cmp::Eq for #ident #ty_generics #where_clause {}
            });
        }

        if self.derives.hash {
            let where_clause = self.where_with_field_bounds(quote!(::core::hash::Hash));
            let refs = field_refs(quote!(self));
            out.extend(quote! {
                #[automatically_derived]
                impl #impl_generics ::core::hash::Hash for #ident #ty_generics #where_clause {
                    fn hash<__H: ::core::hash::Hasher>(&self, state: &mut __H) {
                        #(::core::hash::Hash::hash(#refs, state);)*
                    }
                }
            });
        }

        if self.derives.allocative {
            let where_clause = &self.generics.where_clause;
            out.extend(quote! {
                #[automatically_derived]
                impl #impl_generics ::embed::__private::allocative::Allocative for #ident #ty_generics #where_clause {
                    fn visit<'__a, '__b: '__a>(&self, visitor: &'__a mut ::embed::__private::allocative::Visitor<'__b>) {
                        visitor.enter_self(self).exit();
                    }
                }
            });
        }

        if self.derives.clone {
            out.extend(self.gen_clone());
        }

        if self.derives.pagable {
            out.extend(self.gen_pagable());
        }

        out
    }

    /// `PagableSerialize` field by field, deserialization into the builder
    /// (`embed::pagable::PagableEmbedDeserialize`), and `PagableBoxDeserialize` on top of it so
    /// that `Box<Foo>` and `Arc<Foo>` deserialize.
    fn gen_pagable(&self) -> TokenStream {
        let ident = &self.ident;
        let builder = self.builder_ident();
        let (impl_generics, ty_generics, _) = self.generics.split_for_impl();
        let names = self.generic_names();
        let paged = |f: &&Field| f.discard.is_none();
        let mut ser_where = self
            .generics
            .where_clause
            .clone()
            .unwrap_or_else(|| parse_quote!(where));
        for f in self.fields.iter().filter(paged) {
            let ty = &f.ty;
            if mentions_any(&ty.to_token_stream(), &names) {
                ser_where
                    .predicates
                    .push(parse_quote!(#ty: ::pagable::PagableSerialize));
            }
        }
        let refs: Vec<_> = self
            .fields
            .iter()
            .zip(self.field_refs(quote!(self)))
            .filter(|(f, _)| f.discard.is_none())
            .map(|(_, r)| r)
            .collect();

        let de = syn::Lifetime::new("'__de", Span::call_site());
        let mut generics = self.generics.clone();
        generics.params.insert(0, parse_quote!(#de));
        let mut de_where = generics
            .where_clause
            .take()
            .unwrap_or_else(|| parse_quote!(where));
        for f in self.fields.iter().filter(paged) {
            let ty = &f.ty;
            if !mentions_any(&ty.to_token_stream(), &names) {
                continue;
            }
            if f.dynamic {
                de_where
                    .predicates
                    .push(parse_quote!(#ty: ::embed::pagable::PagableEmbedDeserialize<#de>));
            } else {
                de_where
                    .predicates
                    .push(parse_quote!(#ty: ::pagable::PagableDeserialize<#de>));
            }
        }
        let (de_impl_generics, _, _) = generics.split_for_impl();
        let deserialized = self.fields.iter().map(|f| {
            let ty = &f.ty;
            if f.dynamic {
                quote!(<#ty as ::embed::pagable::PagableEmbedDeserialize<#de>>::Deserialized)
            } else {
                quote!(#ty)
            }
        });
        let reads = self.fields.iter().map(|f| {
            let Field { ident, ty, .. } = f;
            if let Some(discard) = &f.discard {
                quote! {
                    let #ident: #ty = #discard;
                }
            } else if f.dynamic {
                quote! {
                    let #ident = <#ty as ::embed::pagable::PagableEmbedDeserialize<#de>>::pagable_deserialize_builder(deserializer)?;
                }
            } else {
                quote! {
                    let #ident = <#ty as ::pagable::PagableDeserialize<#de>>::pagable_deserialize(deserializer)?;
                }
            }
        });
        let all_idents = self.fields.iter().map(|f| &f.ident);

        quote! {
            #[automatically_derived]
            impl #impl_generics ::pagable::PagableSerialize for #ident #ty_generics #ser_where {
                fn pagable_serialize(
                    &self,
                    serializer: &mut dyn ::pagable::PagableSerializer,
                ) -> ::pagable::Result<()> {
                    #(::pagable::PagableSerialize::pagable_serialize(#refs, serializer)?;)*
                    Ok(())
                }
            }

            #[automatically_derived]
            impl #de_impl_generics ::embed::pagable::PagableEmbedDeserialize<#de> for #ident #ty_generics #de_where {
                type Deserialized = #builder<#(#deserialized,)*>;

                fn pagable_deserialize_builder<__D: ::pagable::PagableDeserializer<#de> + ?Sized>(
                    deserializer: &mut __D,
                ) -> ::pagable::Result<Self::Deserialized> {
                    #(#reads)*
                    Ok(#builder { #(#all_idents,)* })
                }
            }

            #[automatically_derived]
            impl #de_impl_generics ::pagable::PagableBoxDeserialize<#de> for #ident #ty_generics #de_where {
                fn deserialize_box<__D: ::pagable::PagableDeserializer<#de> + ?Sized>(
                    deserializer: &mut __D,
                ) -> ::pagable::Result<::std::boxed::Box<Self>> {
                    Ok(::embed::alloc_box(
                        <Self as ::embed::pagable::PagableEmbedDeserialize<#de>>::pagable_deserialize_builder(deserializer)?,
                    ))
                }

                fn deserialize_arc_payload<__D: ::pagable::PagableDeserializer<#de> + ?Sized>(
                    deserializer: &mut __D,
                ) -> ::pagable::Result<::std::sync::Arc<Self>> {
                    Ok(::embed::alloc_arc(
                        <Self as ::embed::pagable::PagableEmbedDeserialize<#de>>::pagable_deserialize_builder(deserializer)?,
                    ))
                }
            }
        }
    }

    /// `&Foo` as a builder for `Foo` (a field-by-field copy into the new allocation), and
    /// `Clone` for `Box<Foo>` on top of it.
    fn gen_clone(&self) -> TokenStream {
        let ident = &self.ident;
        let (_, ty_generics, _) = self.generics.split_for_impl();
        let lt = syn::Lifetime::new("'__embed", Span::call_site());
        let mut generics = self.generics.clone();
        generics.params.insert(0, parse_quote!(#lt));
        let names = self.generic_names();
        let mut where_clause = generics
            .where_clause
            .take()
            .unwrap_or_else(|| parse_quote!(where));
        for f in &self.fields {
            let ty = &f.ty;
            if f.dynamic {
                where_clause
                    .predicates
                    .push(parse_quote!(&#lt #ty: ::embed::Emplace<#ty>));
            } else if mentions_any(&ty.to_token_stream(), &names) {
                where_clause
                    .predicates
                    .push(parse_quote!(#ty: ::core::clone::Clone));
            }
        }
        let (impl_generics, _, _) = generics.split_for_impl();
        let body = self.emplace_body(
            self.static_fields().map(|f| {
                let f = &f.ident;
                quote!(::core::clone::Clone::clone(&self.#f))
            }),
            self.dynamic_fields().map(|f| {
                let f = &f.ident;
                quote!(self.#f())
            }),
        );
        let (box_impl_generics, _, _) = self.generics.split_for_impl();
        let box_where = {
            let mut w = self
                .generics
                .where_clause
                .clone()
                .unwrap_or_else(|| parse_quote!(where));
            w.predicates
                .push(parse_quote!(for<'__a> &'__a #ident #ty_generics: ::embed::Emplace<#ident #ty_generics>));
            w
        };
        quote! {
            #[automatically_derived]
            unsafe impl #impl_generics ::embed::Emplace<#ident #ty_generics> for &#lt #ident #ty_generics #where_clause {
                fn size(&self) -> usize {
                    ::core::mem::size_of_val(*self)
                }

                unsafe fn emplace(self, dst: *mut u8) -> usize {
                    #body
                }
            }

            #[automatically_derived]
            impl #box_impl_generics ::core::clone::Clone for ::std::boxed::Box<#ident #ty_generics> #box_where {
                fn clone(&self) -> Self {
                    ::embed::alloc_box::<#ident #ty_generics>(&**self)
                }
            }
        }
    }
}

/// Whether a type is unsized on its face: a slice, `str`, a trait object, or one of this crate's
/// own unsized types named directly. Anything else that is unsized needs `#[embed]` on the field.
fn is_syntactically_unsized(ty: &Type) -> bool {
    match ty {
        Type::Slice(_) | Type::TraitObject(_) => true,
        Type::Path(p) => {
            p.qself.is_none()
                && p.path.segments.last().is_some_and(|s| {
                    let name = s.ident.to_string();
                    name == "str"
                        || name == "DynSlice"
                        || name == "Slice2"
                        || name == "InsertionMap"
                        || name == "SortedMap"
                })
        }
        Type::Paren(p) => is_syntactically_unsized(&p.elem),
        Type::Group(g) => is_syntactically_unsized(&g.elem),
        _ => false,
    }
}

/// Whether any identifier or lifetime in the tokens is one of `names`.
fn mentions_any(tokens: &TokenStream, names: &[String]) -> bool {
    tokens.clone().into_iter().any(|tt| match tt {
        TokenTree::Ident(i) => names.iter().any(|n| i == n),
        TokenTree::Group(g) => mentions_any(&g.stream(), names),
        _ => false,
    })
}

/// Adds every identifier in the tokens to `idents`.
fn collect_idents(tokens: TokenStream, idents: &mut HashSet<String>) {
    for tt in tokens {
        match tt {
            TokenTree::Ident(i) => {
                idents.insert(i.to_string());
            }
            TokenTree::Group(g) => collect_idents(g.stream(), idents),
            _ => {}
        }
    }
}

/// The field's name in camel case plus `Builder`, with `_` appended until it is not in `taken`,
/// which it then joins.
fn unique_builder_param(field: &Ident, taken: &mut HashSet<String>) -> Ident {
    let camel: String = field
        .to_string()
        .trim_start_matches("r#")
        .split('_')
        .filter(|s| !s.is_empty())
        .map(|s| {
            let mut c = s.chars();
            let first = c
                .next()
                .expect("should have a first character: empty segments are filtered out")
                .to_ascii_uppercase();
            first.to_string() + c.as_str()
        })
        .collect();
    let mut name = format!("{camel}Builder");
    while !taken.insert(name.clone()) {
        name.push('_');
    }
    Ident::new(&name, Span::call_site())
}
