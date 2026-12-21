/*
 * Copyright 2018 The Starlark in Rust Authors.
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

//! The bytecode interpreter is fastest when every instruction's handler ends with its own
//! jump to the next handler. Whether the compiler emits that form, or one jump shared by all
//! handlers, depends on its tail-duplication limits and on the size of the loop; the shared
//! form costs every instruction a few machine instructions and predicts worse.
//!
//! This reads the test's own executable and counts the indirect jumps in the loop. It checks
//! optimized x86-64 Linux builds without link-time optimization only: with it, the flag that
//! asks for this form does not reach code generation.

#![cfg(fbcode_build)]

use object::Object;
use object::ObjectSection;
use object::ObjectSymbol;

/// Fewer indirect jumps than this in the loop means the handlers share one.
const MIN_INDIRECT_JUMPS: usize = 40;

/// Counts `jmp *disp32(, %reg, 8)`, the jump through a table of handler addresses.
fn count_table_jumps(code: &[u8]) -> usize {
    code.windows(3)
        .filter(|w| w[0] == 0xff && w[1] == 0x24 && w[2] & 0xc7 == 0xc5)
        .count()
}

#[test]
fn interpreter_loop_dispatch_is_per_handler() {
    if cfg!(debug_assertions)
        || option_env!("STARLARK_LTO_BUILD").is_some()
        || !cfg!(all(target_arch = "x86_64", target_os = "linux"))
    {
        return;
    }

    // Keeps the interpreter in the executable.
    starlark::assert::is_true("[x for x in range(3)] == [0, 1, 2]");

    let exe = std::fs::read(std::env::current_exe().unwrap()).unwrap();
    let file = object::File::parse(&*exe).unwrap();
    let mut checked = 0;
    for symbol in file.symbols() {
        let name = symbol.name().unwrap_or("");
        if !name.contains("8bytecode9run_block") || !name.contains("EvalCallbacksDisabled") {
            continue;
        }
        let Some(index) = symbol.section_index() else {
            continue;
        };
        let section = file.section_by_index(index).unwrap();
        let code = section
            .data_range(symbol.address(), symbol.size())
            .unwrap()
            .unwrap();
        let jumps = count_table_jumps(code);
        assert!(
            jumps >= MIN_INDIRECT_JUMPS,
            "the interpreter loop `{name}` ({} bytes) has {jumps} indirect jumps: its handlers \
             share one dispatch jump instead of each ending with their own",
            code.len(),
        );
        checked += 1;
    }
    assert!(
        checked > 0,
        "did not find the interpreter loop in this executable's symbols"
    );
}
