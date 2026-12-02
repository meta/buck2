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

use proc_macro2::Ident;
use proc_macro2::Span;
use proc_macro2::TokenStream;
use quote::quote;
use quote::quote_spanned;
use syn::FnArg;
use syn::ItemTrait;
use syn::Pat;
use syn::ReturnType;
use syn::TraitItem;
use syn::TraitItemFn;
use syn::parse::ParseStream;
use syn::parse_macro_input;
use syn::spanned::Spanned;
use syn::visit_mut::VisitMut;

/// Constant/field name for a flag whether a member is overridden.
pub(crate) fn vtable_has_field_name(name: &syn::Ident) -> syn::Ident {
    quote::format_ident!("HAS_{}", name)
}

struct Gen {
    /// The `StarlarkType` trait.
    trait_item: ItemTrait,
}

/// How a vtable entry reaches the method it stands for. Every entry is a function generic over
/// a type parameter `T`; which trait bounds it depends on the dispatch.
#[derive(Copy, Clone, PartialEq, Eq)]
enum Dispatch {
    /// A `StarlarkType` function without a receiver: `T` is the type itself.
    OnType,
    /// A `StarlarkValue` method: `T` is the representation and the method is called on it.
    OnRepresentation,
    /// A `StarlarkType` function whose first parameter is the type's `Get`: `T` is the
    /// representation, the entry makes the `Get` with `T::get_typed` and calls the function on
    /// `T::Type`.
    ViaGet,
}

/// `ty` is spelled `Self::Get`.
pub(crate) fn is_self_get(ty: &syn::Type) -> bool {
    match ty {
        syn::Type::Path(path) => {
            path.qself.is_none()
                && path.path.segments.len() == 2
                && path.path.segments[0].ident == "Self"
                && path.path.segments[1].ident == "Get"
        }
        _ => false,
    }
}

/// The parameter is the receiver of a method: `&self` of a `StarlarkValue` method, or a first
/// parameter of type `Self::Get` of a `StarlarkType` method.
fn is_receiver(param: &FnArg) -> bool {
    match param {
        FnArg::Receiver(_) => true,
        FnArg::Typed(p) => is_self_get(&p.ty),
    }
}

struct VTableEntry {
    field: syn::Field,
    init: syn::FieldValue,
    init_for_uninitialized: syn::FieldValue,
}

/// Description of vtable fn parameter.
struct VTableFnParam {
    /// Span for error reporting.
    span: Span,
    /// Name of the parameter.
    name: Ident,
    /// Type of the parameter.
    ty: syn::Type,
    /// Expression to convert function argument to method argument.
    unpack: syn::Expr,
}

impl VTableFnParam {
    fn fn_arg(&self) -> syn::FnArg {
        let name = &self.name;
        let ty = &self.ty;
        syn::parse_quote_spanned! {self.span=>
            #name: #ty
        }
    }
}

#[derive(Debug, Default)]
struct StarlarkInternalVTableAttrs {
    skip: bool,
}

impl syn::parse::Parse for StarlarkInternalVTableAttrs {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let ident = input.parse::<syn::Ident>()?;
        if ident == "skip" {
            Ok(StarlarkInternalVTableAttrs { skip: true })
        } else {
            Err(syn::Error::new(ident.span(), "unknown attribute"))
        }
    }
}

impl Gen {
    fn parse_named_field(field: TokenStream) -> syn::Result<syn::Field> {
        struct FieldParser {
            field: syn::Field,
        }

        impl syn::parse::Parse for FieldParser {
            fn parse(input: ParseStream) -> syn::Result<Self> {
                Ok(FieldParser {
                    field: syn::Field::parse_named(input)?,
                })
            }
        }

        Ok(syn::parse2::<FieldParser>(field)?.field)
    }

    fn remove_lifetime_params(ty: &syn::Type) -> syn::Type {
        struct RemoveLifetimeParams;

        impl VisitMut for RemoveLifetimeParams {
            fn visit_lifetime_mut(&mut self, i: &mut syn::Lifetime) {
                i.ident = syn::Ident::new("_", i.ident.span());
            }
        }

        let mut ty = ty.clone();
        RemoveLifetimeParams.visit_type_mut(&mut ty);
        ty
    }

    /// Parse `StarlarkValue` method parameter into vtable `fn` parameters and unpack exprs.
    fn vtable_entry_param(&self, span: Span, param: &FnArg) -> syn::Result<Vec<VTableFnParam>> {
        if let FnArg::Receiver(_) = param {
            // A method of the representation is called on the payload. The `Value` comes along
            // for its lifetime, which the result of such a method may borrow for.
            return Ok(vec![
                VTableFnParam {
                    span,
                    name: syn::parse_quote_spanned! {span=>
                        this_ptr
                    },
                    ty: syn::parse_quote_spanned! {span=>
                        StarlarkValueRawPtr
                    },
                    unpack: syn::parse_quote_spanned! {span=>
                        &*this_ptr.value_ptr::<T>()
                    },
                },
                VTableFnParam {
                    span,
                    name: syn::parse_quote_spanned! {span=>
                        this
                    },
                    ty: syn::parse_quote_spanned! {span=>
                        Value<'v>
                    },
                    unpack: syn::parse_quote_spanned! {span=>
                        ValueTyped::<T>::new_unchecked(std::mem::transmute::<Value<'_>, Value<'_>>(this))
                    },
                },
            ]);
        }
        if is_receiver(param) {
            // The type's `Get` is made from the `Value`. Lifetimes are erased like every other
            // parameter's.
            return Ok(vec![VTableFnParam {
                span,
                name: syn::parse_quote_spanned! {span=>
                    this
                },
                ty: syn::parse_quote_spanned! {span=>
                    Value<'v>
                },
                unpack: syn::parse_quote_spanned! {span=>
                    ValueTyped::<T>::new_unchecked(std::mem::transmute::<Value<'_>, Value<'_>>(this))
                },
            }]);
        }
        match param {
            FnArg::Receiver(_) => unreachable!("handled above"),
            FnArg::Typed(p) => {
                let name: &Ident = match &*p.pat {
                    Pat::Ident(p) => &p.ident,
                    p => return Err(syn::Error::new(p.span(), "parameter must be identifier")),
                };
                let ty_without_lifetime = Self::remove_lifetime_params(&p.ty);
                Ok(vec![VTableFnParam {
                    span,
                    name: name.clone(),
                    ty: (*p.ty).clone(),
                    unpack: syn::parse_quote_spanned! {span=>
                        // We do `transmute` to get rid of lifetimes, see below.
                        // We specify type parameters explicitly
                        // to fail at compile time if there's a bug in derive.
                        std::mem::transmute::<#ty_without_lifetime, #ty_without_lifetime>(#name)
                    },
                }])
            }
        }
    }

    fn vtable_entry(&self, method: &TraitItemFn, dispatch: Dispatch) -> syn::Result<VTableEntry> {
        let fn_name = &method.sig.ident;
        let fn_ret_type = &method.sig.output;

        let params: Vec<VTableFnParam> = method
            .sig
            .inputs
            .iter()
            .map(|param| self.vtable_entry_param(method.sig.span(), param))
            .collect::<syn::Result<Vec<_>>>()?
            .into_iter()
            .flatten()
            .collect();

        let field_init_param_pairs: Vec<syn::FnArg> = params.iter().map(|p| p.fn_arg()).collect();
        let ret = match &method.sig.output {
            ReturnType::Default => quote! {},
            ReturnType::Type(_, ty) => {
                quote_spanned! {method.sig.span()=>
                    -> #ty
                }
            }
        };
        let field_fn_param_types: Vec<&syn::Type> = params.iter().map(|p| &p.ty).collect();
        let field = Self::parse_named_field(quote_spanned! {method.sig.span()=>
            pub(crate) #fn_name: for<'a, 'v> fn(
                #(#field_fn_param_types),*
            ) #ret
        })?;

        let field_init_args: Vec<&syn::Expr> = params.iter().map(|p| &p.unpack).collect();
        let (bound, call): (TokenStream, syn::Expr) = match dispatch {
            Dispatch::OnType => (
                quote! { StarlarkType<'v2> },
                syn::parse_quote_spanned! {method.sig.span()=>
                    T::#fn_name(#(#field_init_args),*)
                },
            ),
            Dispatch::OnRepresentation => {
                let [payload, _value, args @ ..] = field_init_args.as_slice() else {
                    unreachable!("a method with a receiver has a receiver");
                };
                (
                    quote! { StarlarkValue<'v2> },
                    syn::parse_quote_spanned! {method.sig.span()=>
                        T::#fn_name(#payload, #(#args),*)
                    },
                )
            }
            Dispatch::ViaGet => {
                let [value, args @ ..] = field_init_args.as_slice() else {
                    unreachable!("a method with a receiver has a receiver");
                };
                // `repr` and `str` of a type that writes neither are the `Display` of the
                // representation, which the entry names statically. The trait's default has
                // only the `Get` and reaches that `Display` through the value's vtable, which
                // measured 18 more instructions on `"%s-%s" % (1, "x")`.
                let call: syn::Expr = if fn_name == "collect_repr" || fn_name == "collect_str" {
                    let str_first = (fn_name == "collect_str").then(|| {
                        quote_spanned! {method.sig.span()=>
                            if <T::Type as StarlarkType<'v2>>::HAS_collect_str {
                                <T::Type as StarlarkType<'v2>>::collect_str(T::get_typed(#value), #(#args),*)
                            } else
                        }
                    });
                    syn::parse_quote_spanned! {method.sig.span()=>
                        #str_first if <T::Type as StarlarkType<'v2>>::HAS_collect_repr {
                            <T::Type as StarlarkType<'v2>>::collect_repr(T::get_typed(#value), #(#args),*)
                        } else {
                            let payload: &T = #value.as_ref();
                            std::fmt::Write::write_fmt(#(#args),*, format_args!("{}", payload)).unwrap()
                        }
                    }
                } else {
                    syn::parse_quote_spanned! {method.sig.span()=>
                        <T::Type as StarlarkType<'v2>>::#fn_name(T::get_typed(#value), #(#args),*)
                    }
                };
                (quote! { StarlarkValue<'v2> }, call)
            }
        };
        let init = syn::parse_quote_spanned! {method.sig.span()=>
            #fn_name: {
                // It is important to put vtable entry into named function
                // instead of anonymous callback so function name is meaningful in profiler output.
                fn #fn_name<'a, 'v, 'v2, T: #bound>(#(#field_init_param_pairs),*) #fn_ret_type {
                    unsafe {
                        // The problem is that it is concrete `'v` in
                        // ```
                        // struct StarlarkValueVTableGet<'v, T: StarlarkValue<'v>
                        // ```
                        // but we must generate vtable entry `for<'v>`.
                        //
                        // If Rust supported something like:
                        // ```
                        // struct StarlarkValueVTableGet<for<'v> T<'v>: StarlarkValue<'v>>
                        // ```
                        // it would be possible. But it doesn't. Hence all the transmutes.
                        std::mem::transmute(#call)
                    }
                }
                #fn_name::<T>
            }
        };
        let field_params_names: Vec<&Ident> = params.iter().map(|p| &p.name).collect();
        let init_for_uninitialized = syn::parse_quote_spanned! {method.sig.span()=>
            #fn_name: |#(#field_params_names),*| {
                panic!("accessing a frozen value that has not been deserialized yet")
            }
        };
        Ok(VTableEntry {
            field,
            init,
            init_for_uninitialized,
        })
    }

    fn process_item_attrs(
        &self,
        attrs: &[syn::Attribute],
    ) -> syn::Result<(StarlarkInternalVTableAttrs, Vec<syn::Attribute>)> {
        let mut new_attrs = Vec::new();
        let mut item_attrs: Option<StarlarkInternalVTableAttrs> = None;
        for attr in attrs {
            if attr.path().is_ident("starlark_internal_vtable") {
                if item_attrs.is_some() {
                    return Err(syn::Error::new(attr.span(), "duplicate attribute"));
                }
                item_attrs = Some(attr.parse_args()?);
            } else {
                new_attrs.push(attr.clone());
            }
        }
        Ok((item_attrs.unwrap_or_default(), new_attrs))
    }

    fn process_starlark_value_vtable_fn(
        &self,
        m: &mut syn::TraitItemFn,
    ) -> syn::Result<Option<VTableEntry>> {
        let (item_attrs, new_attrs) = self.process_item_attrs(&m.attrs)?;
        m.attrs = new_attrs;
        if item_attrs.skip {
            return Ok(None);
        }

        let dispatch = match m.sig.inputs.first() {
            Some(param) if is_receiver(param) => Dispatch::ViaGet,
            _ => Dispatch::OnType,
        };
        Ok(Some(self.vtable_entry(m, dispatch)?))
    }

    fn gen_starlark_value_vtable(&self) -> syn::Result<TokenStream> {
        // Entries with a receiver dispatch on a value. The rest, and the `HAS_*` flags, describe
        // the type; they are what the typechecker reads, and they get a struct of their own.
        let mut value_fields: Vec<syn::Field> = Vec::new();
        let mut value_inits: Vec<syn::FieldValue> = Vec::new();
        let mut value_uninits: Vec<syn::FieldValue> = Vec::new();
        let mut ty_fields: Vec<syn::Field> = Vec::new();
        let mut ty_inits: Vec<syn::FieldValue> = Vec::new();
        let mut ty_uninits: Vec<syn::FieldValue> = Vec::new();
        let mut trait_item = self.trait_item.clone();
        let mut extra_items: Vec<syn::TraitItem> = Vec::new();
        for item in &mut trait_item.items {
            match item {
                TraitItem::Fn(m) => {
                    let has_receiver = m.sig.inputs.first().is_some_and(is_receiver);
                    if let Some(entry) = self.process_starlark_value_vtable_fn(m)? {
                        let VTableEntry {
                            field,
                            init,
                            init_for_uninitialized,
                        } = entry;
                        let (fields, inits, uninits) = if has_receiver {
                            (&mut value_fields, &mut value_inits, &mut value_uninits)
                        } else {
                            (&mut ty_fields, &mut ty_inits, &mut ty_uninits)
                        };
                        fields.push(field);
                        inits.push(init);
                        uninits.push(init_for_uninitialized);
                    }

                    // Generate `HAS_foo: bool` vtable entry for each `foo` function.
                    // It is initialized with `true` if an implementation overrides the member.
                    // This is used for example, to check if trait has `invoke` member,
                    // and if it has, type is considered implementing `typing.Callable`.
                    let has_name = vtable_has_field_name(&m.sig.ident);
                    extra_items.push(syn::parse_quote_spanned! { m.sig.span() =>
                        #[doc(hidden)]
                        const #has_name: bool = false;
                    });

                    ty_fields.push(Self::parse_named_field(quote_spanned! { m.sig.span()=>
                        pub(crate) #has_name: bool
                    })?);
                    ty_inits.push(syn::parse_quote_spanned! { m.sig.span() =>
                        #has_name: T::#has_name
                    });
                    ty_uninits.push(syn::parse_quote_spanned! { m.sig.span() =>
                        #has_name: false
                    });
                }
                TraitItem::Type(_) => {}
                TraitItem::Const(_) => {}
                item => {
                    return Err(syn::Error::new_spanned(item, "unexpected item"));
                }
            }
        }
        trait_item.items.extend(extra_items);

        // The type's table of methods and attributes. It is data, not an entry to call: a
        // lookup reads the pointer and probes the table.
        ty_fields.push(Self::parse_named_field(quote! {
            pub(crate) members: Option<crate::environment::ErasedMemberTableRef>
        })?);
        ty_inits.push(syn::parse_quote! {
            members: match T::MEMBERS {
                Some(members) => Some(members.erased()),
                None => None,
            }
        });
        ty_uninits.push(syn::parse_quote! { members: None });

        // The `StarlarkValue` methods with vtable entries all the same; `StarlarkValue` says why
        // each is not a `StarlarkType` method.
        let representation_methods: [TraitItemFn; 2] = [
            syn::parse_quote! {
                fn type_matches_value(&self, value: Value<'v>, private: Private) -> bool;
            },
            syn::parse_quote! {
                fn as_type_compiled_dyn(
                    &'v self,
                    private: Private,
                ) -> Option<&'v dyn TypeCompiledDyn>;
            },
        ];
        for method in &representation_methods {
            let VTableEntry {
                field,
                init,
                init_for_uninitialized,
            } = self.vtable_entry(method, Dispatch::OnRepresentation)?;
            value_fields.push(field);
            value_inits.push(init);
            value_uninits.push(init_for_uninitialized);
        }

        // The memberships of the type in predicate types, for this representation. They are
        // data, not an entry to call: `predicate_handle` reads them.
        value_fields.push(Self::parse_named_field(quote! {
            pub(crate) memberships: &'static [Membership<AnyRepresentation>]
        })?);
        value_inits.push(syn::parse_quote! {
            memberships: Membership::in_vtable(<T::Type as Memberships<'v, T>>::MEMBERSHIPS)
        });
        value_uninits.push(syn::parse_quote! {
            memberships: &[]
        });

        Ok(quote_spanned! {
            self.trait_item.span() =>

            #trait_item

            /// The entries of a `StarlarkType` that describe the type rather than a value: the
            /// `HAS_*` capability flags and the functions without a receiver. The typechecker
            /// reads these and nothing else.
            #[allow(non_upper_case_globals, non_snake_case, dead_code)]
            pub(crate) struct StarlarkTypeVTable {
                #(#ty_fields),*
            }

            #[allow(clippy::all)]
            #[allow(unused_variables)]
            impl StarlarkTypeVTable {
                pub(crate) const UNINITIALIZED_SENTINEL: StarlarkTypeVTable = StarlarkTypeVTable {
                    #(#ty_uninits),*
                };
            }

            pub(crate) struct StarlarkTypeVTableGet<'v, T: StarlarkType<'v>>(std::marker::PhantomData<&'v T>);

            #[allow(clippy::all)]
            #[allow(unused_variables)]
            impl<'v, T: StarlarkType<'v>> StarlarkTypeVTableGet<'v, T> {
                pub(crate) const VTABLE: StarlarkTypeVTable = StarlarkTypeVTable {
                    #(#ty_inits),*
                };
            }

            /// The vtable of a representation: its type's entries in `ty`, and one entry per
            /// method with a receiver, each a shim that builds the receiver from the
            /// representation and calls the type's method.
            #[allow(non_upper_case_globals, non_snake_case, dead_code)]
            pub(crate) struct StarlarkValueVTable {
                pub(crate) ty: StarlarkTypeVTable,
                #(#value_fields),*
            }

            #[allow(clippy::all)]
            #[allow(unused_variables)]
            impl StarlarkValueVTable {
                pub(crate) const UNINITIALIZED_SENTINEL: StarlarkValueVTable = StarlarkValueVTable {
                    ty: StarlarkTypeVTable::UNINITIALIZED_SENTINEL,
                    #(#value_uninits),*
                };
            }

            pub(crate) struct StarlarkValueVTableGet<'v, T: StarlarkValue<'v>>(std::marker::PhantomData<&'v T>);

            #[allow(clippy::all)]
            #[allow(unused_variables)]
            impl<'v, T: StarlarkValue<'v>> StarlarkValueVTableGet<'v, T> {
                pub(crate) const VTABLE: StarlarkValueVTable = StarlarkValueVTable {
                    ty: StarlarkTypeVTableGet::<'v, T::Type>::VTABLE,
                    #(#value_inits),*
                };
            }
        })
    }
}

/// Generates the `StarlarkValueVTable` and friends from the `StarlarkType` trait.
pub(crate) fn starlark_internal_vtable(
    _attr: proc_macro::TokenStream,
    input: proc_macro::TokenStream,
) -> proc_macro::TokenStream {
    let trait_item = parse_macro_input!(input as ItemTrait);

    let r#gen = Gen { trait_item };
    let generated = match r#gen.gen_starlark_value_vtable() {
        Ok(generated) => generated,
        Err(error) => {
            return error.to_compile_error().into();
        }
    };

    proc_macro::TokenStream::from(quote! {
        #generated
    })
}
