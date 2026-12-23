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

//! Test dict and list comprehension.

use crate::assert;
use crate::environment::Globals;
use crate::environment::Module;
use crate::eval::Evaluator;
use crate::syntax::AstModule;
use crate::syntax::Dialect;
use crate::values::dict::DictRef;
use crate::values::types::list::value::ListData;

// comprehensions should work whether they are at the root, or under a def
// but these are actually quite different locations semantically, so test both
fn check_comp(lines: &[&str]) {
    // TODO(nga): typechecker is wrong here.
    assert::is_true_skip_typecheck(&lines.join("\n"));
    let (last, init) = lines.split_last().unwrap();
    assert::is_true_skip_typecheck(&format!(
        "def f():\n  {}\n  return {}\nf()",
        init.join("\n  "),
        last
    ));
}

#[test]
fn test_spec() {
    // From the Starlark spec
    check_comp(&["[x*x for x in [0,1,2,3,4]] == [0, 1, 4, 9, 16]"]);
    check_comp(&["[x*x for x in [0,1,2,3,4] if x%2 == 0] == [0, 4, 16]"]);
    check_comp(&[
        "[(x, y) for x in [0,1,2,3,4] if x%2 == 0 for y in [0,1,2,3,4] if y > x] == [(0, 1), (0, 2), (0, 3), (0, 4), (2, 3), (2, 4)]",
    ]);
    check_comp(&[r#"[x*y+z for (x, y), z in [((2, 3), 5), (("o", 2), "!")]] == [11, 'oo!']"#]);
    assert::fail("[x*x for x in 1, 2, 3]", "Parse error");
    check_comp(&["x = 1", "_ = [x for x in [2]]", "x == 1"]);
}

#[test]
fn test_scopes() {
    // In the (unnatural) examples below, the scope of the variables x, y, and z
    // is the entire comprehension block, except the operand of the first loop ([], [1] or w),
    // which is resolved in the enclosing environment. The second loop may thus refer
    // to variables defined by the third (z), even though such references would fail
    // if actually executed.
    check_comp(&["[1//0 for x in [] for y in z for z in ()] == []"]);
    assert::fail_skip_typecheck(
        "[1//0 for x in [1] for y in z for z in ()]",
        "Local variable `z` referenced before assignment",
    );
    assert::fail_skip_typecheck("[() for x in w for w in [1]]", "Variable `w` not found");
}

#[test]
fn test_dict() {
    // Dict comprehensions
    check_comp(&["{x: 1 for x in [0,1,2]} == {0: 1, 1: 1, 2: 1}"]);
}

/// One `for` and no `if`: the dict is made with room for what is iterated over.
#[test]
fn test_dict_one_for() {
    check_comp(&["{x: x * x for x in [1, 2, 3]} == {1: 1, 2: 4, 3: 9}"]);
    check_comp(&["{x: x * x for x in (1, 2, 3)} == {1: 1, 2: 4, 3: 9}"]);
    check_comp(&[
        "d = {'a': 1, 'b': 2}",
        "{k: d[k] + 1 for k in d} == {'a': 2, 'b': 3}",
    ]);
    check_comp(&["{k: v + 1 for k, v in {'a': 1, 'b': 2}.items()} == {'a': 2, 'b': 3}"]);
    check_comp(&["{x: x * 2 for x in set([1, 2, 3])} == {1: 2, 2: 4, 3: 6}"]);
    check_comp(&["{x: -x for x in range(4)} == {0: 0, 1: -1, 2: -2, 3: -3}"]);
    check_comp(&["{x: 1 for x in range(10, 0, -3)} == {10: 1, 7: 1, 4: 1, 1: 1}"]);
    // The iterable is a variable, so that the comprehension is not compiled away.
    check_comp(&["xs = []", "{x: 1 for x in xs} == {}"]);
    check_comp(&["xs = ()", "{x: 1 for x in xs} == {}"]);
    check_comp(&["xs = {}", "{x: 1 for x in xs} == {}"]);
    check_comp(&["n = 0", "{x: 1 for x in range(n)} == {}"]);
    // An iterable that does not say how many items it yields.
    check_comp(&["{c: 1 for c in 'abc'.elems()} == {'a': 1, 'b': 1, 'c': 1}"]);
    check_comp(&["{c: 1 for c in ''.elems()} == {}"]);
    // More entries than a dict holds without an index.
    check_comp(&[
        "d = {}",
        "for x in range(100): d[x] = x + 1",
        "{x: x + 1 for x in range(100)} == d",
    ]);
}

#[test]
fn test_dict_one_for_order_and_duplicate_keys() {
    check_comp(&["list({x: 1 for x in [3, 1, 2]}.keys()) == [3, 1, 2]"]);
    // A repeated key keeps its first position and takes the last value.
    check_comp(&[
        "list({k: v for k, v in [('a', 1), ('b', 2), ('a', 3)]}.items()) == [('a', 3), ('b', 2)]",
    ]);
    check_comp(&["{x % 3: x for x in range(100)} == {0: 99, 1: 97, 2: 98}"]);
    check_comp(&["len({1: x for x in range(100)}) == 1"]);
}

#[test]
fn test_dict_one_for_grows_afterwards() {
    check_comp(&[
        "d = {x: 1 for x in [1, 2]}",
        "d[3] = 1",
        "d[4] = 1",
        "d.pop(1)",
        "d == {2: 1, 3: 1, 4: 1}",
    ]);
}

#[test]
fn test_dict_one_for_errors() {
    assert::fail("{[x]: 1 for x in [1, 2]}", "not hashable");
    assert::fail_skip_typecheck("{x: 1 for x in 3}", "not supported on type `int`");
    // A string has a length but is not iterable.
    assert::fail("{x: 1 for x in 'abc'}", "not supported on type `string`");
    assert::fail(
        "xs = [1, 2]\n{x: xs.append(x) for x in xs}",
        "mutates an iterable",
    );
    assert::fail("{x: 1 // 0 for x in range(3)}", "divi");
}

#[test]
fn test_dict_several_clauses_or_if() {
    check_comp(&["{x: y for x in [1, 2] for y in [3, 4]} == {1: 4, 2: 4}"]);
    check_comp(&["{(x, y): 1 for x in [1, 2] for y in [3]} == {(1, 3): 1, (2, 3): 1}"]);
    check_comp(&["{x: 1 for x in [1, 2, 3, 4] if x % 2 == 0} == {2: 1, 4: 1}"]);
    check_comp(&["{x: 1 for x in [1, 2, 3, 4] if x > 1 if x < 4} == {2: 1, 3: 1}"]);
    check_comp(&["{x: 1 for x in [1, 2] if True} == {1: 1, 2: 1}"]);
}

/// The room of the dict a comprehension over `over` makes.
fn dict_compr_room(over: &str) -> usize {
    dict_compr_room_with_key(over, "x")
}

fn dict_compr_room_with_key(over: &str, key: &str) -> usize {
    Module::with_temp_heap(|module| {
        let mut eval = Evaluator::new(&module);
        let program = format!("xs = {over}\n{{{key}: 1 for x in xs}}");
        let ast = AstModule::parse("a.star", program, &Dialect::AllOptionsInternal).unwrap();
        let dict = eval
            .eval_module(ast, &Globals::extended_internal())
            .unwrap();
        DictRef::from_value(dict).unwrap().content.capacity()
    })
}

#[test]
fn test_dict_one_for_room() {
    assert_eq!(3, dict_compr_room("[1, 2, 3]"));
    assert_eq!(5, dict_compr_room("(1, 2, 3, 4, 5)"));
    assert_eq!(2, dict_compr_room("{1: 2, 3: 4}"));
    assert_eq!(3, dict_compr_room("set([1, 2, 3])"));
    assert_eq!(100, dict_compr_room("range(100)"));
    // Repeated keys leave room unused.
    assert_eq!(3, dict_compr_room("[1, 1, 1]"));
    // Nothing to iterate over: no storage.
    assert_eq!(0, dict_compr_room("[]"));
    assert_eq!(0, dict_compr_room("range(0)"));
    // An enum type says how many values it has.
    assert_eq!(3, dict_compr_room("enum('a', 'b', 'c')"));
    // No count to go by: the dict grows as it is filled.
    assert_eq!(0, dict_compr_room("''.elems()"));
    assert_eq!(4, dict_compr_room("'abc'.elems()"));
    assert_eq!(8, dict_compr_room("'abcde'.elems()"));
}

/// The room of the dict `compr` makes, a comprehension over `xs`, which is `over`.
fn dict_compr_room_of(over: &str, compr: &str) -> usize {
    Module::with_temp_heap(|module| {
        let mut eval = Evaluator::new(&module);
        let program = format!("xs = {over}\n{compr}");
        let ast = AstModule::parse("a.star", program, &Dialect::AllOptionsInternal).unwrap();
        let dict = eval
            .eval_module(ast, &Globals::extended_internal())
            .unwrap();
        DictRef::from_value(dict).unwrap().content.capacity()
    })
}

#[test]
fn test_dict_one_for_if_room() {
    // The first item that passes makes room for every item.
    assert_eq!(
        3,
        dict_compr_room_of("[1, 2, 3]", "{x: 1 for x in xs if x > 1}")
    );
    assert_eq!(
        5,
        dict_compr_room_of("range(5)", "{x: 1 for x in xs if x == 4}")
    );
    // No item passes: no storage.
    assert_eq!(
        0,
        dict_compr_room_of("[1, 2, 3]", "{x: 1 for x in xs if x > 3}")
    );
    // Many items: the room the first entry makes is limited, and the dict grows from there.
    assert_eq!(
        16,
        dict_compr_room_of("range(100)", "{x: 1 for x in xs if x < 10}")
    );
    assert_eq!(
        32,
        dict_compr_room_of("range(100)", "{x: 1 for x in xs if x < 20}")
    );
    // No length to go by: the dict grows as it is filled.
    assert_eq!(
        4,
        dict_compr_room_of("'abc'.elems()", "{x: 1 for x in xs if x}")
    );
}

#[test]
fn test_dict_one_for_if_loop_variable_is_iterable() {
    check_comp(&[
        "x = [[1, 2], [], [3]]",
        "{len(x): 1 for x in x if x} == {2: 1, 1: 1}",
    ]);
}

#[test]
fn test_dict_one_for_large_range_grows_on_demand() {
    assert_eq!(1024, dict_compr_room_with_key("range(1024)", "1"));
    // With one distinct key, the map needs only its first allocation.
    assert_eq!(4, dict_compr_room_with_key("range(1025)", "1"));
}

/// The room of the list a comprehension over `xs` makes, which is `over`.
fn list_compr_room_of(over: &str, compr: &str) -> usize {
    Module::with_temp_heap(|module| {
        let mut eval = Evaluator::new(&module);
        let program = format!("xs = {over}\n{compr}");
        let ast = AstModule::parse("a.star", program, &Dialect::AllOptionsInternal).unwrap();
        let list = eval
            .eval_module(ast, &Globals::extended_internal())
            .unwrap();
        ListData::from_value_mut(list).unwrap().capacity()
    })
}

/// One `for` and no `if`: the list is made with room for what is iterated over.
#[test]
fn test_list_one_for() {
    check_comp(&["xs = [1, 2, 3]", "[x * x for x in xs] == [1, 4, 9]"]);
    check_comp(&["xs = []", "[x for x in xs] == []"]);
    check_comp(&["[c for c in 'abc'.elems()] == ['a', 'b', 'c']"]);
    check_comp(&[
        "xs = [x for x in range(5)]",
        "xs.append(5)",
        "xs == [0, 1, 2, 3, 4, 5]",
    ]);
    assert::fail(
        "xs = [1, 2]\n[xs.append(x) for x in xs]",
        "mutates an iterable",
    );

    for (room, over) in [
        (3, "[1, 2, 3]"),
        (5, "(1, 2, 3, 4, 5)"),
        (2, "{1: 2, 3: 4}"),
        (3, "set([1, 2, 3])"),
        (100, "range(100)"),
        (0, "[]"),
        // No count to go by: the list grows as it is filled.
        (4, "'abc'.elems()"),
        // A long range gets no room up front.
        (1024, "range(1024)"),
        (2048, "range(1025)"),
    ] {
        assert_eq!(room, list_compr_room_of(over, "[x for x in xs]"), "{over}");
    }
    // With an `if` or a second `for` the list grows as it is filled.
    assert_eq!(4, list_compr_room_of("[1, 2, 3]", "[x for x in xs if x]"));
    assert_eq!(
        4,
        list_compr_room_of("[[1], [2], [3]]", "[x for y in xs for x in y]")
    );
}

#[test]
fn test_nested() {
    // Nested comprehensions
    check_comp(&["[[y for y in x] for x in [[1],[2,3]]] == [[1],[2,3]]"]);
    check_comp(&["[[x for x in x] for x in [[1],[2,3]]] == [[1],[2,3]]"]);
    check_comp(&["[x for x in [[1],[2,3]] for x in x if x >= 2] == [2,3]"]);
    check_comp(&[
        "items = {8: [1,2], 9: [3,4,6]}",
        "[[x for x in items[x] if x%2==0] for x in items] == [[2],[4,6]]",
    ]);
}

#[test]
fn test_sequential() {
    // Sequential comprehensions
    check_comp(&[
        "x = [x*x for x in [0,1,2,3,4]]",
        "[x*x for x in x] == [0, 1, 16, 81, 256]",
    ]);
}

#[test]
fn test_if_only() {
    // If only comprehensions are parse errors
    assert::fail("[1 if 0 == 0] == [0]", "Parse error");
}

#[test]
fn test_same_var_twice_in_assignment() {
    check_comp(&["[x for (x, x) in [(1, 2), (3, 4)]] == [2, 4]"]);
}

#[test]
fn test_same_var_in_two_fors() {
    check_comp(&["[x for x in [[1, 2], [3]] for x in x] == [1, 2, 3]"]);
}

#[test]
fn test_comprehension_blocks() {
    assert::fail_skip_typecheck(
        r#"
x = [1, 2]
res = [x for _ in [3] for x in x]
assert_eq(res, [1,2])
"#,
        "variable `x` referenced before assignment",
    );
}
