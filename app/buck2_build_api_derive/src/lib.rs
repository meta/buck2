/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

#[allow(unused_extern_crates)] // proc_macro is very special
extern crate proc_macro;

mod provider;

/// Generates the starlark implementation for an internal provider.
///
/// Implements `StarlarkValue` and `ProviderLike` for the provider type and
/// adds a `ProviderCallable` that's used in starlark as the constructor.
///
/// The struct must have one lifetime parameter, fields that are each a `ValueOf<'v, _>`, and
/// `#[derive(Freeze)]`; its frozen form is the `'static` alias. A field that may be `None` is a
/// `ValueOf<'v, Either<NoneType, _>>`.
///
/// # Arguments
///
/// - `creator_func` (required): The name of the function to create the provider
/// - `methods = <table>` (optional): A table of members declared for the provider. If not
///   provided, attribute accessors for all fields are auto-generated.
/// - `implements = <predicate type>` (optional, repeatable): a predicate type the provider is
///   a member of, whose handle is a trait object of a trait the provider implements. Every
///   provider is a member of `Provider` without saying so.
///
/// # Behavior
///
/// In starlark, a provider instance will have starlark-accessible attributes for
/// each of its fields by default. Field attribute accessors are auto-generated unless
/// you provide a `methods` table (see Arguments section).
///
/// A provider is equal to a provider of its type whose fields are equal, and hashes if its
/// fields do, as a provider of a `provider(..)` does.
///
/// In Rust, the provider is read from a provider collection with
/// `collection.builtin_provider::<Foo>()`.
///
/// To run validation at freeze time, put `#[freeze(validator = my_validate)]`
/// on the struct; that is an option of the `Freeze` derive, not of this
/// attribute.
///
/// # Examples
///
/// ## Auto-generate attribute accessors (default)
///
/// ```ignore
/// #[internal_provider(my_provider_creator)]
/// #[derive(Clone, Debug, Trace, Freeze, ProvidesStaticType, Allocative, StarlarkPagable)]
/// struct MyProvider<'v> {
///     field1: StringValue<'v>,
/// }
/// ```
///
/// In Starlark: `provider.field1` (attribute access auto-generated)
///
/// ## Use custom methods
///
/// `methods = SOME_TABLE` replaces the generated attribute lookup with a
/// `#[starlark_methods]` table declared for the provider, which must then define the
/// attributes itself:
///
/// ```ignore
/// #[starlark_methods]
/// static MY_PROVIDER_METHODS: MemberTable<MyProvider> = { .. };
///
/// #[internal_provider(my_provider_creator, methods = MY_PROVIDER_METHODS)]
/// ```
///
///
/// In Starlark: `provider.field1` (custom attribute) and `provider.my_method("hello world")` (custom method)
#[proc_macro_attribute]
pub fn internal_provider(
    attr: proc_macro::TokenStream,
    input: proc_macro::TokenStream,
) -> proc_macro::TokenStream {
    let input = syn::parse_macro_input!(input);
    let attr = syn::parse_macro_input!(attr);
    match provider::define_provider(attr, input) {
        Ok(tokens) => tokens,
        Err(e) => e.to_compile_error().into(),
    }
}
