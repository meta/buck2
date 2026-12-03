/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::collections::BTreeMap;
use std::ffi::CStr;
use std::ffi::c_char;

pub fn greeting(name: &str) -> String {
    let mut counts = BTreeMap::new();
    for c in name.chars() {
        *counts.entry(c).or_insert(0) += 1;
    }
    format!(
        "Hello, {name}! The answer is {}. Letters: {counts:?}",
        answer::answer!()
    )
}

/// # Safety
///
/// `name` must point to a NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn greeting_len(name: *const c_char) -> usize {
    let name = unsafe { CStr::from_ptr(name) }.to_string_lossy();
    let greeting = greeting(&name);
    println!("{greeting}");
    greeting.len()
}

#[cfg(test)]
mod tests {
    #[test]
    fn greets() {
        assert!(super::greeting("buck").starts_with("Hello, buck!"));
    }

    #[test]
    fn unwinds() {
        assert!(std::panic::catch_unwind(|| panic!("caught")).is_err());
    }
}
