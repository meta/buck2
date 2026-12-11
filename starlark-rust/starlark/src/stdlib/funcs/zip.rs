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

use starlark_derive::starlark_module;

use crate as starlark;
use crate::environment::GlobalsBuilder;
use crate::typing::function::TyCallRule;
use crate::values::Heap;
use crate::values::Value;
use crate::values::ValueOf;
use crate::values::list::AllocList;
use crate::values::tuple::StarlarkTuple;
use crate::values::typing::StarlarkIter;

#[starlark_module]
pub(crate) fn register_zip(globals: &mut GlobalsBuilder) {
    /// [zip](
    /// https://github.com/bazelbuild/starlark/blob/master/spec.md#zip
    /// ): zip several iterables together
    ///
    /// `zip()` returns a new list of n-tuples formed from corresponding
    /// elements of each of the n iterable sequences provided as arguments to
    /// `zip`.  That is, the first tuple contains the first element of each of
    /// the sequences, the second element contains the second element of each
    /// of the sequences, and so on.  The result list is only as long as the
    /// shortest of the input sequences.
    ///
    /// ```
    /// # starlark::assert::all_true(r#"
    /// zip()                           == []
    /// zip(range(5))                   == [(0,), (1,), (2,), (3,), (4,)]
    /// zip(range(5), "abc".elems())    == [(0, "a"), (1, "b"), (2, "c")]
    /// # "#);
    /// ```
    #[starlark(speculative_exec_safe, call_rule = TyCallRule::Zip)]
    fn zip<'v>(
        #[starlark(args)] args: ValueOf<'v, StarlarkTuple<'v, StarlarkIter<Value<'v>>>>,
        heap: Heap<'v>,
    ) -> starlark::Result<AllocList<Vec<Value<'v>>>> {
        // The rows are collected before any of them is allocated: appending one argument at a
        // time to a tuple on the heap copies the tuple once per argument, so the bytes a call
        // takes grow with the square of the number of arguments.
        let mut rows: Vec<Vec<Value<'v>>> = Vec::new();
        let mut first = true;
        for arg in args.iter() {
            let mut idx = 0;
            for e in arg?.iterate(heap)? {
                if first {
                    rows.push(vec![e]);
                    idx += 1;
                } else if idx < rows.len() {
                    rows[idx].push(e);
                    idx += 1;
                }
            }
            rows.truncate(idx);
            first = false;
        }
        Ok(AllocList(
            rows.into_iter()
                .map(|row| heap.alloc_tuple(&row).to_value())
                .collect(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use starlark_derive::starlark_module;

    use crate as starlark;
    use crate::assert::Assert;
    use crate::environment::GlobalsBuilder;
    use crate::values::Heap;

    #[test]
    fn test_zip_bytes_are_linear_in_the_number_of_arguments() {
        #[starlark_module]
        fn helpers(builder: &mut GlobalsBuilder) {
            fn peak_usage(heap: Heap<'_>) -> anyhow::Result<i32> {
                Ok(heap.peak_allocated_bytes() as i32)
            }
        }

        let mut a = Assert::new();
        a.globals_add(helpers);
        // Eight times the arguments over the same number of rows is eight times the items, so
        // well under sixteen times the bytes. Building each row by appending to a tuple takes
        // about forty times as many, because each row is copied once per argument. The peak is
        // what is read, so that a collection between the two reads does not hide the copies.
        a.is_true(
            r#"
def check():
    few = [range(64)] * 8
    many = [range(64)] * 64
    before_few = peak_usage()
    rows_few = zip(*few)
    few_bytes = peak_usage() - before_few
    before_many = peak_usage()
    rows_many = zip(*many)
    many_bytes = peak_usage() - before_many
    if len(rows_few) != 64 or len(rows_few[0]) != 8:
        fail("rows_few is " + repr(rows_few))
    if len(rows_many) != 64 or len(rows_many[0]) != 64:
        fail("rows_many is " + repr(rows_many))
    return many_bytes < 16 * few_bytes
check()
"#,
        );
    }
}
