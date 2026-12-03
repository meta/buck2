/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! When building with `advanced_unstable_linking`, buck drives the linking process,
//! leaving rustc only ever responsible for building rlibs. Thus, we must fill in the
//! following symbols, which rustc would have generated if it were responsible for the
//! final binary/cdylib/staticlib link.

#![feature(linkage)]
#![feature(rustc_attrs)]
#![no_std]

unsafe extern "C" {
    #[rustc_std_internal_symbol]
    fn __rdl_alloc(size: usize, align: usize) -> *mut u8;

    #[rustc_std_internal_symbol]
    fn __rdl_alloc_zeroed(size: usize, align: usize) -> *mut u8;

    #[rustc_std_internal_symbol]
    fn __rdl_dealloc(ptr: *mut u8, size: usize, align: usize);

    #[rustc_std_internal_symbol]
    fn __rdl_realloc(ptr: *mut u8, old_size: usize, align: usize, new_size: usize) -> *mut u8;
}

#[rustc_std_internal_symbol]
#[linkage = "weak"]
pub unsafe fn __rust_alloc(size: usize, align: usize) -> *mut u8 {
    unsafe { __rdl_alloc(size, align) }
}

#[rustc_std_internal_symbol]
#[linkage = "weak"]
pub unsafe fn __rust_alloc_zeroed(size: usize, align: usize) -> *mut u8 {
    unsafe { __rdl_alloc_zeroed(size, align) }
}

#[rustc_std_internal_symbol]
#[linkage = "weak"]
pub unsafe fn __rust_dealloc(ptr: *mut u8, size: usize, align: usize) {
    unsafe { __rdl_dealloc(ptr, size, align) }
}

#[rustc_std_internal_symbol]
#[linkage = "weak"]
pub unsafe fn __rust_realloc(
    ptr: *mut u8,
    old_size: usize,
    align: usize,
    new_size: usize,
) -> *mut u8 {
    unsafe { __rdl_realloc(ptr, old_size, align, new_size) }
}

#[rustc_std_internal_symbol]
#[linkage = "weak"]
pub unsafe fn __rust_no_alloc_shim_is_unstable_v2() {}

// Only needed for older rustc's <=1.93.0
// https://github.com/rust-lang/rust/pull/147725
#[rustc_std_internal_symbol]
#[linkage = "weak"]
pub unsafe fn __rust_alloc_error_handler_should_panic_v2() -> u8 {
    0
}
