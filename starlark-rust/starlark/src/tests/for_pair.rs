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
use crate::assert::Assert;

#[test]
fn test_for_pair_sources() {
    assert::is_true(
        r#"
def f(xs):
    r = []
    for a, b in xs:
        r.append((a, b))
    return r

def g():
    d = {"a": 1, "b": 2}
    return (
        f([(1, 2), (3, 4)]) == [(1, 2), (3, 4)] and
        f([[1, 2], [3, 4]]) == [(1, 2), (3, 4)] and
        f(((1, 2), [3, 4], {5: 0, 6: 0})) == [(1, 2), (3, 4), (5, 6)] and
        f(d.items()) == [("a", 1), ("b", 2)] and
        f(zip([1, 2], [3, 4])) == [(1, 3), (2, 4)] and
        f(enumerate(["x"])) == [(0, "x")] and
        f([]) == []
    )
g()
"#,
    );
}

#[test]
fn test_for_pair_frozen_sources() {
    let mut a = Assert::new();
    a.module("lib.star", "L = [(1, 2), [3, 4]]\nT = ((5, 6),)");
    a.is_true(
        r#"
load("lib.star", "L", "T")
def f(xs):
    r = []
    for a, b in xs:
        r.append((a, b))
    return r
f(L) == [(1, 2), (3, 4)] and f(T) == [(5, 6)]
"#,
    );
}

#[test]
fn test_for_pair_targets() {
    assert::is_true(
        r#"
def f():
    y = [0, 0, 0]
    b = 0
    for y[b], b in [(7, 1), (8, 2)]:
        pass
    return (y, b)
f() == ([7, 8, 0], 2)
"#,
    );
    assert::is_true(
        r#"
def f():
    y = [0, 0, 0]
    for b, y[b] in [(1, 7), (2, 8)]:
        pass
    return y
f() == [0, 7, 8]
"#,
    );
    assert::is_true(
        r#"
def f():
    for a, a in [(1, 2)]:
        pass
    return a
f() == 2
"#,
    );
    assert::is_true(
        r#"
def f():
    fs = []
    for a, b in [(1, 2), (3, 4)]:
        fs.append(lambda: a + b)
    return [f() for f in fs]
f() == [7, 7]
"#,
    );
    assert::is_true(
        r#"
def f():
    r = []
    for k, (a, b) in [("x", (1, 2)), ("y", [3, 4])]:
        r.append((k, a, b))
    return r
f() == [("x", 1, 2), ("y", 3, 4)]
"#,
    );
    assert::is_true(
        r#"
r = []
for a, b in [(1, 2), (3, 4)]:
    r.append(a + b)
r == [3, 7] and a == 3 and b == 4
"#,
    );
}

#[test]
fn test_for_pair_comprehension() {
    assert::is_true(
        r#"
def f():
    xs = [(1, 2), (3, 4)]
    return (
        [k + v for k, v in xs] == [3, 7] and
        [k for k, v in xs if v == 4] == [3] and
        {v: k for k, v in xs} == {2: 1, 4: 3} and
        [a + b + k for k, v in xs for a, b in [(v, v)]] == [5, 11]
    )
f()
"#,
    );
}

#[test]
fn test_for_pair_control_flow() {
    assert::is_true(
        r#"
def first(xs):
    for a, b in xs:
        return (a, b)
    return None

def f():
    xs = [(1, 2), (3, 4), (5, 6)]
    seen = []
    for a, b in xs:
        if a == 1:
            continue
        seen.append((a, b))
        if a == 3:
            break
    xs.append((7, 8))
    r = first(xs)
    xs.append((9, 10))
    for a, b in xs:
        for a2, b2 in xs:
            pass
    xs.append((11, 12))
    return seen == [(3, 4)] and r == (1, 2) and len(xs) == 6 and first([]) == None
f()
"#,
    );
}

#[test]
fn test_for_pair_errors() {
    assert::fail(
        "def f():\n    xs = [(1, 2)]\n    for a, b in xs:\n        xs.append((3, 4))\nf()",
        "mutates an iterable",
    );
    assert::fail(
        "def f(xs):\n    for a, b in xs:\n        pass\nf([(1, 2), [1]])",
        "Unpacked 1 values but expected 2",
    );
    assert::fail(
        "def f(xs):\n    for a, b in xs:\n        pass\nf([1])",
        "len()",
    );
    assert::fail(
        "def f(xs):\n    for a, b in xs:\n        pass\nf(1)",
        "Operation `(iter)` not supported on type `int`",
    );
    let e = assert::fail(
        "def f(xs):\n    for a, b in xs:\n        pass\nf([(1, 2, 3)])",
        "Unpacked 3 values but expected 2",
    );
    assert_eq!("a, b", e.span().unwrap().as_ref().source_span());
    let e = assert::fail(
        "def f(xs):\n    for a, b in xs:\n        pass\nf([(1, 2), (1, 2, 3)])",
        "Unpacked 3 values but expected 2",
    );
    assert_eq!("a, b", e.span().unwrap().as_ref().source_span());
}
