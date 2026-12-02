/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! Providers are the data returned from a rule, and are the only way that information from this
//! rule is available to rules that depend on it. Every rule must return at least the `DefaultInfo`
//! provider, but most will also return either `RunInfo` (because they are executable) or some
//! custom provider (because they are incorporated into something that is ultimately executable).
//!
//! Internal providers (those defined and used by buck itself) can be defined easily using the
//! #[internal_provider(creator_func)] macro. This will generate all the code needed for that
//! provider to be used in starlark and to be treated as a provider in the various rust utilities
//! we have for providers.
//!
//! For an internal provider like:
//! ```skip
//! #[internal_provider(create_my_prov)]
//! #[derive(Clone, Debug, Trace, Freeze, ProvidesStaticType, Allocative, StarlarkPagable)]
//! pub struct MyProvider<'v> {
//!    field1: StringValue<'v>,
//!    field2: ValueOf<'v, StarlarkList<'v, StarlarkStr>>,
//! }
//!
//! #[starlark_module]
//! fn create_my_prov(globals: &mut GlobalsBuilder) {
//!    fn NameDoesntMatter<'v>(
//!        // It's not enforced that the args here match the fields, but it's generally the user expectation that they do.
//!        field1: StringValue<'v>,
//!        field2: ValueOf<'v, StarlarkList<'v, StarlarkStr>>,
//!    ) -> starlark::Result<MyProvider<'v>> {
//!       // Can do some arg validation or computation here, just need to construct the provider.
//!       Ok(MyProvider {
//!            field1,
//!            field2
//!        })
//!    }
//! }
//! ```
//!
//! See the `internal_provider` attribute for the shape the struct must have.
//!
//! This will generate a "ProviderCallable" starlark type named (in starlark) `MyProvider` that acts like
//! the instance returned by a `provider()` call in starlark (so can be used to construct instances of the
//! provider or used in places like `attrs.dep(required_providers=[MyProvider]))`.
//!
//! For provider instances, in starlark all of their fields will be accessible by the field name.
//!
//! In rust, a StarlarkValue can be converted to the provider like normal with `MyProvider::from_value()`.
//! Often internally we'd have the analysis result (`ProviderCollection`) and want to get the
//! provider out of it: `collection.builtin_provider::<MyProvider>()`.

use std::fmt::Debug;
use std::hash::Hash;
use std::sync::Arc;

use buck2_core::provider::id::ProviderId;
use buck2_interpreter::late_binding_ty::ProviderReprLate;
use starlark::any::IsStaticType;
use starlark::collections::StarlarkHasher;
use starlark::starlark_predicate_type;
use starlark::typing::Ty;
use starlark::values::StarlarkTypeExpr;
use starlark::values::StarlarkValue;
use starlark::values::Value;
use starlark::values::ValueOf;

use crate::interpreter::rule_defs::provider::builtin::default_info::DefaultInfo;
use crate::interpreter::rule_defs::provider::builtin::default_info::DefaultInfoCallable;
use crate::interpreter::rule_defs::provider::collection::ProviderCollection;

pub mod builtin;
pub mod callable;
pub mod collection;
pub mod dependency;
pub mod doc;
pub mod execution_platform;
pub mod registration;
pub mod test_provider;
pub mod ty;
pub(crate) mod user;

/// Implemented by providers (builtin or user defined).
pub trait ProviderLike<'v>: Debug {
    /// The ID. Guaranteed to be set on the `ProviderCallable` before constructing this object
    fn id(&self) -> &Arc<ProviderId>;
    /// Returns a list of all the keys and values.
    // TODO(cjhopman): I'd rather return an iterator. I couldn't get that to work, though.
    fn items(&self) -> Vec<(&str, Value<'v>)>;
}

/// Hashes a provider, builtin or user defined: its type, then the name and the value of each
/// field. An error if a field holds a value that does not hash.
pub fn write_provider_hash<'a, 'v>(
    id: &ProviderId,
    items: impl IntoIterator<Item = (&'a str, Value<'v>)>,
    hasher: &mut StarlarkHasher,
) -> starlark::Result<()> {
    id.hash(hasher);
    for (name, value) in items {
        name.hash(hasher);
        value.write_hash(hasher)?;
    }
    Ok(())
}

/// A field of a builtin provider: a `ValueOf<'v, T>`, whose Starlark type is `T`.
/// `#[internal_provider]` reads each field through this.
#[diagnostic::on_unimplemented(
    message = "a field of a builtin provider is a `ValueOf<'v, T>`, and `{Self}` is not",
    label = "not a `ValueOf<'v, T>`",
    note = "a field that may be `None` is a `ValueOf<'v, Either<NoneType, T>>`"
)]
pub trait BuiltinProviderField<'v> {
    /// The field's type.
    fn ty() -> Ty;

    /// The field's value.
    fn value(&self) -> Value<'v>;
}

impl<'v, T: StarlarkTypeExpr<'v>> BuiltinProviderField<'v> for ValueOf<'v, T> {
    fn ty() -> Ty {
        T::starlark_type_repr()
    }

    fn value(&self) -> Value<'v> {
        self.to_value()
    }
}

/// Implemented by the frozen form of builtin providers.
///
/// `Self` is the brand-erased frozen type; `Self::Reinfect` recovers the branded form.
pub trait FrozenBuiltinProviderLike:
    ProviderLike<'static> + StarlarkValue<'static> + IsStaticType + Send + Sync
{
    fn builtin_provider_id() -> &'static Arc<ProviderId>;
}

pub(crate) fn init_provider_ty() {
    ProviderReprLate::init(StarlarkProvider::starlark_type_repr(), |value| {
        StarlarkProvider::matches(value)
    })
}

starlark_predicate_type! {
    /// A provider: what a rule returns to say something about its target to the rules that
    /// depend on it.
    ///
    /// Every provider is one: `DefaultInfo(..)` and the other builtin ones, and `FooInfo(..)`
    /// for a `FooInfo = provider(..)` of a `.bzl` file. `DefaultInfo` and `FooInfo` themselves
    /// are not providers but the types of providers: calling one makes a provider of that type.
    pub StarlarkProvider<'v>;
    name "Provider";
    get &'v dyn ProviderLike<'v>;
}
