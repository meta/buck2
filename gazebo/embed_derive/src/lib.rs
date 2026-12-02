/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! The `#[embed]` attribute macro. Documented in the `embed` crate, which re-exports it.

mod expand;

use proc_macro::TokenStream;

/// Lays a struct out as a single dynamically sized allocation. See the `embed` crate.
#[proc_macro_attribute]
pub fn embed(attr: TokenStream, item: TokenStream) -> TokenStream {
    expand::expand(attr.into(), item.into())
        .unwrap_or_else(|e| e.to_compile_error())
        .into()
}
