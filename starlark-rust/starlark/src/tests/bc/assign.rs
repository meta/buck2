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

use crate::tests::bc::golden::bc_golden_test;

#[test]
fn test_assign_unpack_locals() {
    bc_golden_test(
        "assign_unpack_locals",
        "def test(x):\n  a, b = x\n  return a + b",
    );
}

#[test]
fn test_assign_unpack_nested_last() {
    bc_golden_test(
        "assign_unpack_nested_last",
        "def test(x):\n  a, (b, c) = x\n  return a + b + c",
    );
}

#[test]
fn test_assign_unpack_nested_first() {
    bc_golden_test(
        "assign_unpack_nested_first",
        "def test(x):\n  (a, b), c = x\n  return a + b + c",
    );
}

#[test]
fn test_assign_unpack_index_last() {
    bc_golden_test(
        "assign_unpack_index_last",
        "def test(x, y):\n  a, y[0] = x\n  return a",
    );
}

#[test]
fn test_assign_unpack_index_first() {
    bc_golden_test(
        "assign_unpack_index_first",
        "def test(x, y, a):\n  y[a], a = x\n  return a",
    );
}

#[test]
fn test_assign_unpack_same_local_twice() {
    bc_golden_test(
        "assign_unpack_same_local_twice",
        "def test(x):\n  (a, b), a = x\n  return a + b",
    );
}

#[test]
fn test_assign_tuple_literal_swap() {
    bc_golden_test(
        "assign_tuple_literal_swap",
        "def test(a, b):\n  a, b = b, a\n  return a",
    );
}

#[test]
fn test_assign_tuple_literal_calls() {
    bc_golden_test(
        "assign_tuple_literal_calls",
        "def test(x):\n  a, b = noop(x), noop(x)\n  return a + b",
    );
}

#[test]
fn test_assign_tuple_literal_index_target() {
    bc_golden_test(
        "assign_tuple_literal_index_target",
        "def test(x, y, b):\n  y[b], b = x, x\n  return b",
    );
}

#[test]
fn test_assign_tuple_literal_same_local_twice() {
    bc_golden_test(
        "assign_tuple_literal_same_local_twice",
        "def test(x, y):\n  a, a = x, y\n  return a",
    );
}

#[test]
fn test_assign_tuple_literal_length_mismatch() {
    bc_golden_test(
        "assign_tuple_literal_length_mismatch",
        "def test(x, y):\n  a, b = x, y, x\n  return a",
    );
}
