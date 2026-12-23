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

use crate::assert;

#[test]
fn test_unpack_sources() {
    assert::is_true(
        r#"
def f(x):
    a, b = x
    return [a, b]
(
    f((1, 2)) == [1, 2] and
    f([1, 2]) == [1, 2] and
    f({"k": 1, "l": 2}) == ["k", "l"] and
    f(range(2)) == [0, 1]
)
"#,
    );
}

#[test]
fn test_unpack_frozen_sources() {
    assert::is_true(
        r#"
T = (1, 2)
L = [3, 4]
def f():
    a, b = T
    c, d = L
    return [a, b, c, d]
f() == [1, 2, 3, 4]
"#,
    );
}

#[test]
fn test_unpack_nested() {
    assert::is_true(
        r#"
def f(x):
    a, (b, (c, d)), e = x
    return [a, b, c, d, e]
f((1, [2, (3, 4)], 5)) == [1, 2, 3, 4, 5]
"#,
    );
}

#[test]
fn test_unpack_one() {
    assert::is_true(
        r#"
def f(x, y):
    [a] = x
    (b,) = y
    return [a, b]
f([1], (2,)) == [1, 2] and f((3,), [4]) == [3, 4]
"#,
    );
}

#[test]
fn test_unpack_wrong_length() {
    assert::fail(
        "def f(x):\n    a, b = x\nf((1, 2, 3))",
        "Unpacked 3 values but expected 2",
    );
    assert::fail(
        "def f(x):\n    a, b = x\nf([1])",
        "Unpacked 1 values but expected 2",
    );
    assert::fail(
        "def f(x):\n    a, b = x\nf({1: 1, 2: 2, 3: 3})",
        "Unpacked 3 values but expected 2",
    );
    assert::fail("def f(x):\n    a, b = x\nf(1)", "len()");
}

#[test]
fn test_unpack_assignment_order() {
    assert::is_true(
        r#"
def f(x):
    y = [0, 0]
    a = 0
    y[a], a = x
    return [y, a]
f((7, 1)) == [[7, 0], 1]
"#,
    );
    assert::is_true(
        r#"
def f(x):
    y = [0, 0]
    a = 0
    a, y[a] = x
    return [y, a]
f((1, 7)) == [[0, 7], 1]
"#,
    );
    assert::is_true(
        r#"
def f(x):
    (a, b), a = x
    return [a, b]
f(((1, 2), 3)) == [3, 2]
"#,
    );
    assert::is_true(
        r#"
def f(x):
    a, (a, b) = x
    return [a, b]
f((1, (2, 3))) == [2, 3]
"#,
    );
}

#[test]
fn test_for_unpack() {
    assert::is_true(
        r#"
def f(xs):
    r = []
    for a, (b, c) in xs:
        r.append([a, b, c])
    return r
f([(1, (2, 3)), [4, [5, 6]]]) == [[1, 2, 3], [4, 5, 6]]
"#,
    );
    assert::fail(
        "def f(xs):\n    for a, b in xs:\n        pass\nf([(1, 2), (1, 2, 3)])",
        "Unpacked 3 values but expected 2",
    );
}

#[test]
fn test_assign_tuple_literal() {
    assert::is_true(
        r#"
def f(a, b):
    a, b = b, a
    return [a, b]
f(1, 2) == [2, 1]
"#,
    );
    assert::is_true(
        r#"
def f(a, b, c):
    a, b, c = b, c, a
    return [a, b, c]
f(1, 2, 3) == [2, 3, 1]
"#,
    );
    assert::is_true(
        r#"
def f(a, b):
    a, b = a + b, a - b
    return [a, b]
f(5, 3) == [8, 2]
"#,
    );
    assert::is_true(
        r#"
def f(x, y):
    a, a = x, y
    return a
f(1, 2) == 2
"#,
    );
    assert::is_true(
        r#"
def f(b):
    y = [0, 0]
    y[b], b = 7, 1
    return [y, b]
f(0) == [[7, 0], 1]
"#,
    );
    assert::is_true(
        r#"
def f(b):
    y = [0, 0]
    b, y[b] = 1, 7
    return [y, b]
f(0) == [[0, 7], 1]
"#,
    );
    assert::is_true(
        r#"
def f(x):
    (a, b), c = (x, x + 1), x + 2
    return [a, b, c]
f(1) == [1, 2, 3]
"#,
    );
    assert::fail(
        "def f(x):\n    a, b = x, x, x\nf(1)",
        "Unpacked 3 values but expected 2",
    );
}
