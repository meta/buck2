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

//! A proc-macro for writing functions in Rust that can be called from Starlark.

#[allow(unused_extern_crates)] // proc_macro is very special
extern crate proc_macro;

use proc_macro::TokenStream;

mod any_lifetime;
mod bc;
mod constructor;
mod enumeration;
mod freeze;
mod members;
mod membership;
mod module;
mod pagable_brand;
mod record;
mod representations;
mod serde;
mod starlark_pagable;
mod starlark_pagable_panic;
mod starlark_pagable_unsupported;
mod starlark_pagable_via_pagable;
mod starlark_value;
mod trace;
mod typed_behaviour;
mod union_input;
mod unpack_value;
mod util;
mod v_lifetime;
mod visit_span;
mod vtable;

/// Write the global functions of a Starlark environment concisely in Rust syntax.
///
/// For example:
///
/// ```ignore
/// #[starlark_module]
/// fn global(builder: &mut GlobalsBuilder) {
///     fn cc_binary(name: &str, srcs: Vec<&str>) -> String {
///         Ok(format!("{:?} {:?}", name, srcs))
///     }
/// }
/// ```
///
/// Parameters operate as named parameters of a given type. Each parameter will be unpacked with `UnpackValue`,
/// and is required unless it says a default. A single argument of type `Arguments` is the exception: all
/// arguments are passed together with minimal interpretation.
///
/// There are a number of attributes that can be add to each parameter by writing attributes before the
/// parameter name:
///
/// * `#[starlark(default = "a default")]` - the default of the parameter: leaving the argument out is passing this value.
///   It is a Starlark value that exists without a heap, written as any `starlark::values::ParamDefault`:
///   `true`, `3`, `NoneType`, a string literal, `EmptyList`, or a static value. It has to be of the
///   parameter's type, or the function does not compile.
/// * `#[starlark(default = Absent)]` on a parameter of type `Option<T>` - leaving the argument out is passing
///   nothing: the parameter is `None`, and an argument, `None` included, is `Some`. It is the last choice for an
///   optional parameter, after a real default and after `default = NoneType` on a `NoneOr<T>`:
///   `starlark::values::Absent` says when it is the right one.
/// * `#[starlark(require = pos)]` - require the parameter to be passed by position, not named.
/// * `#[starlark(require = named)]` - require the parameter to be passed by name, not by position.
/// * `#[starlark(args)]` - treat the argument as `*args` in Starlark, receiving all additional positional arguments as a tuple.
/// * `#[starlark(kwargs)]` - treat the argument as `**kwargs` in Starlark, receiving all additional named arguments as a dictionary.
/// * `#[starlark(doc_hidden)]` - omit the parameter from generated documentation while still accepting it.
///   Only allowed on named-only parameters.
///
/// There are a number of attributes that can be applied to the entire function by writing attributes
/// before the `fn` of the function:
///
/// * `#[starlark(attribute_type = "foo")]` - if the function has `.type` applied, return this string. Usually used on
///   constructor functions so that `ctor.type` can be used in Starlark code.
/// * `#[starlark(speculative_exec_safe)]` - the function
///   is considered safe to execute speculatively: the function should have
///   no global side effects, should not panic, and should finish in reasonable time.
///   The evaluator may invoke such functions early to generate more efficient code.
///
/// Multiple attributes can be specified either separately `#[starlark(require = named)] #[starlark(default = "")]` or
/// separated with a comman `#[starlark(require = named, default = "")]`.
///
/// A `const NAME: T = value;` item defines the global `NAME` as `value` allocated through
/// `AllocFrozenValue`.
///
/// There are two special arguments, distinguished by their type, which provides access to interpreter state:
///
/// * `heap: Heap<'v>` gives access to the Starlark heap, for allocating things.
/// * `eval: &mut Evaluator<'v, '_, '_>` gives access to the Starlark evaluator, which can be used to look at interpreter state.
///
/// If a desired function name is also a Rust keyword, use the `r#` prefix, e.g. `r#type`.
///
/// The methods and attributes of a type are functions of the same form. They are written in
/// the type's `#[starlark_value]` block, or in a table of their own:
/// [`#[starlark_methods]`](macro@starlark_methods).
#[proc_macro_attribute]
pub fn starlark_module(attr: TokenStream, input: TokenStream) -> TokenStream {
    module::starlark_module(attr, input)
}

/// A table of the methods and attributes of a type, written apart from the type's block:
///
/// ```ignore
/// #[starlark_methods]
/// pub(crate) static FOO_METHODS: MemberTable<Foo> = {
///     /// The name.
///     #[starlark(attribute)]
///     fn name<'v>(this: &'v Foo) -> starlark::Result<&'v str> {
///         Ok(this.name.as_str())
///     }
///
///     /// The name, `n` times.
///     #[starlark(method)]
///     fn repeat(this: &Foo, #[starlark(default = 2)] n: u32) -> starlark::Result<String> {
///         Ok(this.name.repeat(n as usize))
///     }
/// };
///
/// #[starlark_value(type = "foo", methods = FOO_METHODS)]
/// impl<'v> StarlarkValue<'v> for Foo {}
/// ```
///
/// Each function is marked `#[starlark(method)]` or `#[starlark(attribute)]`. Its first
/// parameter is the receiver, named `this`, of a Rust type that converts from the table's
/// type `T`: `&T`, `ValueTyped<'v, T>`, `ValueOf<'v, T>`, a view. An attribute has no other
/// parameter but an optional `Heap<'v>`, and is not marked `speculative_exec_safe`: it is not
/// read at compile time. The other parameters of a method, their attributes, the function's
/// attributes and the doc comment are as for a function of
/// [`#[starlark_module]`](macro@starlark_module).
///
/// The members interoperate with `dir()`, `getattr()` and `hasattr()`. If a desired name is
/// also a Rust keyword, use the `r#` prefix: a method `r#enum` is called as `object.enum()`.
#[proc_macro_attribute]
pub fn starlark_methods(attr: TokenStream, input: TokenStream) -> TokenStream {
    module::starlark_methods(attr, input)
}

/// Stubs for Starlark bytecode interpreter.
#[proc_macro_attribute]
pub fn starlark_internal_bc(
    attr: proc_macro::TokenStream,
    input: proc_macro::TokenStream,
) -> proc_macro::TokenStream {
    bc::starlark_internal_bc(attr, input)
}

#[proc_macro_attribute]
pub fn starlark_internal_vtable(
    attr: proc_macro::TokenStream,
    input: proc_macro::TokenStream,
) -> proc_macro::TokenStream {
    vtable::starlark_internal_vtable(attr, input)
}

#[proc_macro_derive(VisitSpanMut)]
pub fn derive_visit_span_mut(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    visit_span::derive_visit_span_mut(input)
}

/// Derive the `Trace` trait.
#[proc_macro_derive(Trace, attributes(trace))]
pub fn derive_trace(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    trace::derive_trace(input)
}

/// Derive the `Freeze` trait: the brand is the type's lifetime parameter (a type without
/// one implements the trait at every brand, named `'v` in the impl), `Frozen<'fv>` is the type
/// with the lifetime parameter replaced by `'fv`, and `freeze` freezes each field. A type with
/// several lifetime parameters implements the trait by hand.
///
/// Options, as `#[freeze(..)]`:
/// - `identity` on a field: keep the field as it is, for a type that holds no values and
///   implements neither `Freeze` nor needs to.
/// - `validator = f` on the type: call `f(&frozen)` after freezing and fail the freeze with its
///   error.
/// - `bounds = "..."` on the type: extra `where` predicates for the impl; the brand is in scope
///   under its name.
///
/// A type that is only ever allocated into a frozen heap needs no `Freeze` impl: hold it through
/// a `FrozenValueTyped`, which re-types under freeze on its own.
#[proc_macro_derive(Freeze, attributes(freeze))]
pub fn derive_freeze(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    freeze::derive_freeze(input)
}

/// Derive the `NoSerialize` trait for serde.
#[proc_macro_derive(NoSerialize)]
pub fn derive_no_serialize(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    serde::derive_no_serialize(input)
}

/// Derives `UnpackValue` for an enum whose variants each hold one conversion: the conversion
/// from the union of the types that the variants convert from.
///
/// ```ignore
/// #[derive(UnpackValue)]
/// enum StrOrStrs<'v> {
///     Str(&'v str),
///     Strs(ValueOf<'v, StarlarkList<'v, StarlarkStr>>),
/// }
/// ```
///
/// is a parameter of type `str | list[str]`. A value goes to the first variant, in the order
/// written, whose type it is of, and that variant's conversion makes of it what the variant
/// holds. A variant can hold another such enum.
///
/// No two variants may be chosen by the same nominal type, so `list[A]` and `list[B]` are one
/// variant, `list[A | B]`: see `starlark::values::type_expr::Keyed`.
/// At most one variant may be of a type that values of any nominal type may be of, such as a
/// predicate type or `typing.Any`, and it is the last: see
/// `starlark::values::type_expr::OpenArm`.
///
/// The enum is not itself a type. Where a type is written, as in a `ValueOf` or as the item
/// type of a list, the union is `TypeOf<'v, StrOrStrs<'v>>`, and a handle of it is read as
/// the enum with `ValueOf::read` or `ValueOf::convert`.
///
/// A struct with one unnamed field derives the conversion of that field.
#[proc_macro_derive(UnpackValue)]
pub fn derive_unpack_value(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    unpack_value::derive_unpack_value(input)
}

/// Declares an enum in Rust: on an enum of unit variants, the enum type with one element for
/// each variant, which a Starlark program cannot tell from one made by `enum(..)`. The element
/// of a variant is its name in snake case, or what `#[enumeration(value = "..")]` says.
///
/// See `starlark::values::enumeration::DeclaredEnum`.
#[proc_macro_derive(Enum, attributes(enumeration))]
pub fn derive_enum(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    enumeration::derive_enum(input)
}

/// Declares a record in Rust: on a struct whose fields are `ValueOf<'v, T>` handles, the
/// record type with those fields, which a Starlark program cannot tell from one made by
/// `record(..)`. `#[record(default = ..)]` on a field gives it a default.
///
/// See `starlark::values::record::DeclaredRecord`.
#[proc_macro_derive(Record, attributes(record))]
pub fn derive_record(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    record::derive_record(input)
}

/// Derive the glue of a Starlark type's view over its representations: an enum with one
/// `ValueTyped<'v, Rep>` variant per representation. Generates `ProvidesStaticType`, `Display`,
/// `From` of each variant's `ValueTyped` (which `#[starlark_value]` builds a representation's
/// `get_typed` on), the view's `get` (the representations tried in order), `From` of the view
/// for its handle, and `UnpackValue` of the view as itself. The first variant's representation
/// is the canonical one, whose type id is the type's.
#[proc_macro_derive(StarlarkRepresentations)]
pub fn derive_starlark_representations(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    representations::derive_starlark_representations(input)
}

/// Generate missing elements of `StarlarkValue` trait when this attribute
/// is applied to an impl block of `StarlarkValue`.
///
/// `#[starlark_value(type = "name", ...)]` accepts these after the required `type`:
/// - `alloc = simple | complex | complex_and_frozen | frozen | by_hand`: how the
///   representation is allocated, which writes its `AllocRepresentation` and
///   `AllocFrozenRepresentation` impls:
///   - `simple`: a `'static` representation, on either heap. A type without lifetime
///     parameters is `simple` when it says nothing.
///   - `complex`: an unfrozen type whose frozen form is another type; on the unfrozen heap
///     only. A type with lifetime parameters is `complex` when it says nothing, and one
///     without them that is the unfrozen half of such a pair says so.
///   - `complex_and_frozen`: `T<'v>` is its own frozen form, freezing to `T<'static>`:
///     `complex` on the unfrozen heap and `frozen` on the frozen heap.
///   - `frozen`: a frozen form; on the frozen heap only.
///   - `by_hand`: nothing is written, for a representation that is built from a recipe
///     rather than by value.
///
///   A block that is generic over a Rust type gets nothing when it says nothing; with
///   `alloc`, the impls are written for the block's parameters with their bounds, and not
///   with its `where` clause.
/// - `no_freeze`: the type is never frozen. It need not be `StarlarkPagable`, and is
///   allocated with `alloc_complex_no_freeze`. Not together with `alloc`.
/// - `type_expr = by_hand`: do not write the type's `StarlarkTypeExpr`,
///   `StarlarkTypeExprStable` and `Keyed` impls, nor the `HasTypeSymbol` of a type with a
///   constructor. For a type that writes them
///   itself because its Rust type is generic and only one instantiation is the `StarlarkType`:
///   `StarlarkList<'v, T>` is `list[T]` for every `T` and the type `list` at `T = Value<'v>`.
///
/// - `methods = TABLE`: a [`#[starlark_methods]`](macro@starlark_methods) table of members of
///   the type that are declared apart from the block.
///
/// A function of the block that is marked `#[starlark(method)]` or `#[starlark(attribute)]`
/// is a method or an attribute of the type, and not a function of the trait, whatever its
/// name. It is written as in a `#[starlark_methods]` table, with `Self` for the type and the
/// block's `'v`: its `this` is `&Self`, `Self::Get`, `ValueOf<'v, Self>` or another conversion
/// from the type. A block that is generic over a type has no such functions, since their
/// table is a `static`. The doc comment of the block is the type's documentation.
///
/// `equals`, `compare`, `write_hash`, `at`, `is_in`, `length` and the operators (`add`, `mul`,
/// `minus` and the rest) may be written in the block with a typed signature, in which case
/// the trait's method is derived from the one written, and its typing too where the
/// typechecker has one. The typed forms are documented on those methods of `StarlarkType`,
/// with `add` for the operators.
#[proc_macro_attribute]
pub fn starlark_value(
    attr: proc_macro::TokenStream,
    input: proc_macro::TokenStream,
) -> proc_macro::TokenStream {
    starlark_value::derive_starlark_value(attr, input)
}

/// Derive the `ProvidesStaticType` trait. Requires the type has no type arguments, no constant arguments,
/// and at most one lifetime argument.
#[proc_macro_derive(ProvidesStaticType)]
pub fn derive_provides_static_type(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    any_lifetime::derive_provides_static_type(input)
}

/// Derive both `StarlarkSerialize` and `StarlarkDeserialize` traits.
///
/// By default, each field is serialized/deserialized via the starlark context.
/// Fields annotated with `#[starlark_pagable(pagable)]` use the pagable bridge instead.
///
/// `StarlarkDeserialize` is implemented at the type's brand: its one lifetime parameter, or a
/// fresh `'fv` (every brand) for a type without lifetime parameters. A type with several
/// lifetime parameters implements the trait by hand.
#[proc_macro_derive(StarlarkPagable, attributes(starlark_pagable))]
pub fn derive_starlark_pagable(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    starlark_pagable::derive_starlark_pagable(input)
}

/// Derive panicking `StarlarkSerialize` and `StarlarkDeserialize` impls.
///
/// Use on types that must satisfy a `StarlarkSerialize + StarlarkDeserialize` bound but are
/// never actually round-tripped.
/// Any call to the generated methods triggers `unimplemented!()`.
///
/// The brand of the `StarlarkDeserialize` impl is chosen as for `StarlarkPagable`.
#[proc_macro_derive(StarlarkPagablePanic, attributes(starlark_pagable))]
pub fn derive_starlark_pagable_panic(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    starlark_pagable_panic::derive_starlark_pagable_panic(input)
}

/// Derive `StarlarkSerialize` and `StarlarkDeserialize` impls that fail with an error naming
/// the type.
///
/// Use on types that must satisfy a `StarlarkSerialize + StarlarkDeserialize` bound but cannot
/// be paged. Unlike `StarlarkPagablePanic`, reaching one during page-out fails that page-out
/// and leaves the heap resident, rather than aborting the process.
///
/// The brand of the `StarlarkDeserialize` impl is chosen as for `StarlarkPagable`.
#[proc_macro_derive(StarlarkPagableUnsupported, attributes(starlark_pagable))]
pub fn derive_starlark_pagable_unsupported(
    input: proc_macro::TokenStream,
) -> proc_macro::TokenStream {
    starlark_pagable_unsupported::derive_starlark_pagable_unsupported(input)
}

/// Derive `StarlarkSerialize` / `StarlarkDeserialize` impls that bridge to the
/// type's `pagable::PagableSerialize` / `pagable::PagableDeserialize` impls.
///
/// Use on types that are `pagable::Pagable` and don't reference Starlark values.
/// The type must already implement `PagableSerialize` and `PagableDeserialize`
/// (typically via `#[derive(pagable::Pagable)]`).
///
/// The brand of the `StarlarkDeserialize` impl is chosen as for `StarlarkPagable`.
#[proc_macro_derive(StarlarkPagableViaPagable, attributes(starlark_pagable))]
pub fn derive_starlark_pagable_via_pagable(
    input: proc_macro::TokenStream,
) -> proc_macro::TokenStream {
    starlark_pagable_via_pagable::derive_starlark_pagable_via_pagable(input)
}

/// Derive the `StarlarkSerialize` trait.
///
/// By default, each field is serialized via `StarlarkSerialize::starlark_serialize`.
/// Fields annotated with `#[starlark_pagable(pagable)]` use
/// `PagableSerialize::pagable_serialize(ctx.pagable())` instead.
#[proc_macro_derive(StarlarkSerialize, attributes(starlark_pagable))]
pub fn derive_starlark_serialize(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    starlark_pagable::derive_starlark_serialize(input)
}

/// Derive the `StarlarkDeserialize` trait.
///
/// By default, each field is deserialized via `StarlarkDeserialize::starlark_deserialize`.
/// Fields annotated with `#[starlark_pagable(pagable)]` use
/// `PagableDeserialize::pagable_deserialize(ctx.pagable())` instead.
///
/// The brand of the impl is chosen as for `StarlarkPagable`.
#[proc_macro_derive(StarlarkDeserialize, attributes(starlark_pagable))]
pub fn derive_starlark_deserialize(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    starlark_pagable::derive_starlark_deserialize(input)
}
