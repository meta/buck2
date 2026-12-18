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

/// Marks this crate as buck's allocator shim for `check_global_allocator.py`,
/// since rustc reports any crate that defines `__rust_alloc` as declaring a
/// `#[global_allocator]`.
pub const BUCK2_ALLOCATOR_SHIM: () = ();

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

/// The allocator entry points the fallbacks forward to. Every module that links
/// this crate carries a weak copy, and the dynamic loader binds them all to the
/// first one, the executable's in a Rust program, where it names the program's
/// allocator even when a `#[global_allocator]` defines it with hidden visibility.
#[repr(C)]
pub struct AllocatorTable {
    alloc: unsafe fn(usize, usize) -> *mut u8,
    dealloc: unsafe fn(*mut u8, usize, usize),
    realloc: unsafe fn(*mut u8, usize, usize, usize) -> *mut u8,
    alloc_zeroed: unsafe fn(usize, usize) -> *mut u8,
}

#[rustc_std_internal_symbol]
#[linkage = "weak"]
pub static BUCK2_WEAK_ALLOCATOR_TABLE: AllocatorTable = AllocatorTable {
    alloc: __rust_alloc,
    dealloc: __rust_dealloc,
    realloc: __rust_realloc,
    alloc_zeroed: __rust_alloc_zeroed,
};

#[rustc_std_internal_symbol]
#[linkage = "weak"]
pub unsafe fn __rust_alloc(size: usize, align: usize) -> *mut u8 {
    let program = BUCK2_WEAK_ALLOCATOR_TABLE.alloc;
    if program as *const () != __rust_alloc as *const () {
        return unsafe { program(size, align) };
    }
    unsafe { __rdl_alloc(size, align) }
}

#[rustc_std_internal_symbol]
#[linkage = "weak"]
pub unsafe fn __rust_alloc_zeroed(size: usize, align: usize) -> *mut u8 {
    let program = BUCK2_WEAK_ALLOCATOR_TABLE.alloc_zeroed;
    if program as *const () != __rust_alloc_zeroed as *const () {
        return unsafe { program(size, align) };
    }
    unsafe { __rdl_alloc_zeroed(size, align) }
}

#[rustc_std_internal_symbol]
#[linkage = "weak"]
pub unsafe fn __rust_dealloc(ptr: *mut u8, size: usize, align: usize) {
    let program = BUCK2_WEAK_ALLOCATOR_TABLE.dealloc;
    if program as *const () != __rust_dealloc as *const () {
        return unsafe { program(ptr, size, align) };
    }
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
    let program = BUCK2_WEAK_ALLOCATOR_TABLE.realloc;
    if program as *const () != __rust_realloc as *const () {
        return unsafe { program(ptr, old_size, align, new_size) };
    }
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
