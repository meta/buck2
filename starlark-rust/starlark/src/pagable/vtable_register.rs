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

/// Marker trait of a type that can be allocated in a frozen heap, in the bound of
/// `AValueSimpleBound`. `#[starlark_value]` implements it for a type that is not generic over
/// a Rust type.
///
/// # Safety
///
/// None to uphold: the frozen vtable of a type registers itself.
pub unsafe trait VtableRegistered {}

/// Expands to nothing: the frozen vtable of a type registers itself.
#[macro_export]
macro_rules! register_simple_vtable_entry {
    ($type:ty) => {};
}

/// Implements [`VtableRegistered`] for a frozen value type and registers its typing vtable,
/// for a type whose `#[starlark_value]` block does neither: one that is generic over a
/// Rust type.
///
/// # Example
///
/// ```ignore
/// register_avalue_simple_frozen!(FrozenDict);
/// ```
#[macro_export]
macro_rules! register_avalue_simple_frozen {
    ($type:ty) => {
        // SAFETY: The frozen vtable of a type registers itself.
        unsafe impl $crate::__derive_refs::VtableRegistered for $type {}

        $crate::register_ty_starlark_value!($type);
    };
}
