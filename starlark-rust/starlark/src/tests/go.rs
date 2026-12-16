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

//! Run Go implementation tests.

use itertools::Itertools;

use crate::assert;
use crate::assert::Assert;

#[test]
fn test_go() {
    macro_rules! test_case {
        ($name:expr) => {
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/testcases/eval/go/",
                $name,
            ))
        };
    }

    fn ignore_bad_lines(x: &str, bad: &[&str]) -> String {
        x.lines()
            .filter(|x| !bad.iter().any(|b| x.contains(b)))
            .join("\n")
    }

    // The data for these tests was taken from
    // https://github.com/google/starlark-go/blob/e81fc95f7bd5bb1495fe69f27c1a99fcc77caa48/starlark/testdata/

    let mut assert = Assert::new();
    // TODO(nga): fix and enable.
    assert.disable_static_typechecking();
    assert.conformance_except(
        test_case!("assign.star"),
        &[
            // `hasfields()` is an empty struct here, and the fields of a struct cannot be set
            "hasfields()",
        ],
    );
    // Skip benchmark.star, for benchmarking not testing
    assert.conformance(test_case!("bool.star"));
    assert.conformance(&ignore_bad_lines(
        test_case!("builtin.star"),
        &[
            "[] not in {123: \"\"}", // We disagree, see test_not_in_unhashable
            // A set has more methods than `union`
            "dir(myset)",
            // A method prints as its name
            "str(getattr(myset, \"union\"))",
            // `hasfields()` is an empty struct here, and the fields of a struct cannot be set
            "hf.",
            "asserts.true(hasattr(hf, \"x\"))",
            "asserts.eq(getattr(hf, \"x\"), ",
            "(setfield,",
            // test_in_range
            "True in range(3)",
            "\"one\" in range(10)",
        ],
    ));
    assert.conformance(test_case!("control.star"));
    assert.conformance(&ignore_bad_lines(
        test_case!("dict.star"),
        &[
            // `freeze` does nothing here
            "cannot insert into frozen hash table",
            "cannot clear frozen hash table",
            // We do not take an unparenthesized tuple as the index of an assignment
            "x9a",
        ],
    ));
    assert.conformance(&ignore_bad_lines(
        test_case!("set.star"),
        &[
            // `freeze` does nothing here
            "cannot insert into frozen hash table",
            "cannot clear frozen hash table",
            "discard: cannot delete from frozen hash table",
        ],
    ));

    assert.conformance(test_case!("float.star"));
    assert.conformance(&ignore_bad_lines(
        test_case!("function.star"),
        &[
            "frozen list", // `freeze` does nothing here
            // `hasfields()` is an empty struct here, and the fields of a struct cannot be set
            "hf",
        ],
    ));
    // Skip int.star, a lot of bit mask stuff, floats and int's outside our range
    // Skip list.star, our strings disagree about whether they are lists of codepoints or lists of 1-char strings
    assert.conformance(&ignore_bad_lines(
        test_case!("misc.star"),
        &[
            "'<built-in function freeze>'", // Different display of functions
            // A value is equal to itself without being looked into
            "lambda: cyclic == cyclic",
            "cyclic5 == cyclic5",
        ],
    ));
    // Skip module.star, we don't support modules
    // Skip paths.star, a path support library, not tests
    // Skip recursion.star, we don't support `while` loops, which is what this mostly tests
    // Skip string.star, our String's are fundamentally different
    assert.conformance(&ignore_bad_lines(
        test_case!("tuple.star"),
        &[
            "1000000 * 1000000", // Some tests check that you can't create too large tuples, but that's not principled, so we allow it
                                 // But it takes approximately forever, so doing it is a bad idea.
        ],
    ));
}

#[test]
fn test_in_range() {
    // Go Starlark considers this a type error (I think that is a mistake)
    assert::all_true(
        r#"
not (True in range(3))
not ("one" in range(10))
"#,
    );
}
