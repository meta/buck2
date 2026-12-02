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

use allocative::Allocative;
use either::Either;
use starlark_derive::NoSerialize;
use starlark_derive::StarlarkPagable;
use starlark_derive::starlark_methods;
use starlark_derive::starlark_module;
use starlark_derive::starlark_value;

use crate as starlark;
use crate::any::ProvidesStaticType;
use crate::assert::Assert;
use crate::environment::LateMemberTable;
use crate::environment::MemberTable;
use crate::environment::MethodsBuilder;
use crate::eval::Arguments;
use crate::eval::Evaluator;
use crate::values::StarlarkValue;
use crate::values::UnpackValue;
use crate::values::Value;
use crate::values::ValueOf;
use crate::values::ValueTyped;

#[derive(
    Debug,
    derive_more::Display,
    ProvidesStaticType,
    NoSerialize,
    Allocative,
    StarlarkPagable
)]
#[display("{:?}", self)]
struct Applaud {
    value: i32,
}

#[starlark_module]
fn methods(builder: &mut MethodsBuilder) {
    fn test_method(#[starlark(this)] receiver: Value, this: i32) -> anyhow::Result<i32> {
        let applauld = receiver.downcast_ref::<Applaud>().unwrap();
        Ok(applauld.value + this)
    }

    #[starlark(attribute)]
    fn callable<'v>(this: Value<'v>) -> anyhow::Result<Value<'v>> {
        Ok(this)
    }

    #[starlark(attribute)]
    fn value(this: Value) -> anyhow::Result<i32> {
        Ok(this.downcast_ref::<Applaud>().unwrap().value)
    }
}

#[starlark_value(type = "applaud", methods = methods)]
impl<'v> StarlarkValue<'v> for Applaud {
    fn invoke(
        _this: &Self,
        args: &Arguments<'v, '_>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> crate::Result<Value<'v>> {
        Ok(eval.heap().alloc(args.len()?).to_value())
    }
}

#[test]
fn test_receiver_can_be_named_anything() {
    let mut a = Assert::new();
    a.globals_add(|g| g.set("x", Applaud { value: 10 }));
    a.eq("13", "x.test_method(this=3)");
    a.eq("10", "x.value");
    a.eq("2", "x.callable(1, named=2)");
    a.fail("x.value(1)", "Operation `call()` not supported");
}

#[derive(
    Debug,
    derive_more::Display,
    ProvidesStaticType,
    NoSerialize,
    Allocative,
    StarlarkPagable
)]
#[display("{:?}", self)]
struct TwoModules;

#[starlark_module]
fn first_methods(builder: &mut MethodsBuilder) {
    #[starlark(attribute)]
    fn one(this: Value) -> anyhow::Result<i32> {
        let _ = this;
        Ok(1)
    }

    fn a_method_with_a_name_of_more_than_sixteen_bytes(this: Value) -> anyhow::Result<i32> {
        let _ = this;
        Ok(16)
    }
}

#[starlark_module]
fn second_methods(builder: &mut MethodsBuilder) {
    fn two(this: Value, #[starlark(default = 2)] x: i32) -> anyhow::Result<i32> {
        let _ = this;
        Ok(x)
    }
}

#[starlark_value(type = "two_modules", methods = [first_methods, second_methods])]
impl<'v> StarlarkValue<'v> for TwoModules {}

#[test]
fn test_a_type_has_the_members_of_two_modules() {
    let mut a = Assert::new();
    a.globals_add(|g| g.set("x", TwoModules));
    a.eq("1", "x.one");
    a.eq("2", "x.two()");
    a.eq("5", "x.two(x = 5)");
    a.eq("16", "x.a_method_with_a_name_of_more_than_sixteen_bytes()");
    a.eq("2", "getattr(x, 'two')()");
    a.eq(
        "['a_method_with_a_name_of_more_than_sixteen_bytes', 'one', 'two']",
        "dir(x)",
    );
    a.is_true("hasattr(x, 'one') and not hasattr(x, 'three')");
    // A name that is not a member, of a length that one is.
    a.fail("x.six", "no attribute `six`");
    a.fail(
        "x.a_method_with_a_name_of_more_than_sixteen_bytez()",
        "no attribute",
    );
}

#[derive(
    Debug,
    derive_more::Display,
    ProvidesStaticType,
    NoSerialize,
    Allocative,
    StarlarkPagable
)]
#[display("{:?}", self)]
struct Counter {
    count: i32,
}

/// A counter that is not negative: a conversion from the type that can fail.
struct NotNegative<'v>(&'v Counter);

impl<'v> UnpackValue<'v> for NotNegative<'v> {
    type Type = Counter;
    type Error = crate::Error;

    fn unpack(_value: ValueOf<'v, Counter>, get: ValueTyped<'v, Counter>) -> crate::Result<Self> {
        if get.as_ref().count < 0 {
            return Err(crate::Error::new_other(anyhow::anyhow!(
                "the counter is negative"
            )));
        }
        Ok(NotNegative(get.as_ref()))
    }
}

#[starlark_methods]
static COUNTER_METHODS: MemberTable<Counter> = {
    #[starlark(attribute)]
    fn count(this: &Counter) -> anyhow::Result<i32> {
        Ok(this.count)
    }

    #[starlark(method)]
    fn plus(this: &Counter, #[starlark(default = 1)] n: i32) -> anyhow::Result<i32> {
        Ok(this.count + n)
    }

    #[starlark(method)]
    fn itself<'v>(this: ValueTyped<'v, Counter>) -> anyhow::Result<ValueTyped<'v, Counter>> {
        Ok(this)
    }

    #[starlark(method)]
    fn halved(this: NotNegative, by: i32) -> anyhow::Result<i32> {
        Ok(this.0.count / by)
    }
};

// A `where Self: ProvidesStaticType<'v>`, which the type has anyway, does not get in the way of
// naming a table.
#[starlark_value(type = "counter", methods = COUNTER_METHODS)]
impl<'v> StarlarkValue<'v> for Counter where Self: ProvidesStaticType<'v> {}

#[test]
fn test_a_type_names_a_table_that_is_declared_for_it() {
    let mut a = Assert::new();
    a.globals_add(|g| {
        g.set("x", Counter { count: 10 });
        g.set("negative", Counter { count: -1 });
    });
    a.eq("10", "x.count");
    a.eq("11", "x.plus()");
    a.eq("13", "x.plus(n = 3)");
    a.eq("12", "getattr(x, 'plus')(2)");
    a.eq("15", "f = x.plus\nf(5)");
    a.eq("10", "x.itself().count");
    a.eq("5", "x.halved(2)");
    a.eq("['count', 'halved', 'itself', 'plus']", "dir(x)");
    a.fail("x.plus('a')", "Type of parameter `n` doesn't match");
    // A receiver that does not convert is the method's error.
    a.fail("negative.halved(2)", "the counter is negative");
}

#[derive(
    Debug,
    derive_more::Display,
    ProvidesStaticType,
    NoSerialize,
    Allocative,
    StarlarkPagable
)]
#[display("{:?}", self)]
struct LateModules;

static LATE_MODULES_MEMBERS: LateMemberTable<LateModules, 8> = LateMemberTable::new();

#[starlark_value(type = "late_modules", methods = LATE_MODULES_MEMBERS)]
impl<'v> StarlarkValue<'v> for LateModules {}

#[starlark_methods]
static LATE_FIRST: MemberTable<LateModules> = {
    #[starlark(attribute)]
    fn one(this: &LateModules) -> anyhow::Result<i32> {
        let _ = this;
        Ok(1)
    }

    #[starlark(method)]
    fn a_method_with_a_name_of_more_than_sixteen_bytes(this: &LateModules) -> anyhow::Result<i32> {
        let _ = this;
        Ok(16)
    }
};

#[starlark_methods]
static LATE_SECOND: MemberTable<LateModules> = {
    #[starlark(method)]
    fn two(this: &LateModules, #[starlark(default = 2)] x: i32) -> anyhow::Result<i32> {
        let _ = this;
        Ok(x)
    }
};

#[test]
fn test_a_type_has_the_members_of_tables_added_when_the_program_starts() {
    static ADD: std::sync::Once = std::sync::Once::new();
    ADD.call_once(|| {
        // SAFETY: Only this test uses the type, and it has not used it yet.
        unsafe {
            LATE_MODULES_MEMBERS.extend(&LATE_FIRST);
            LATE_MODULES_MEMBERS.extend(&LATE_SECOND);
        }
    });
    let mut a = Assert::new();
    a.globals_add(|g| g.set("x", LateModules));
    a.eq("1", "x.one");
    a.eq("5", "x.two(x = 5)");
    a.eq("16", "x.a_method_with_a_name_of_more_than_sixteen_bytes()");
    a.eq(
        "['a_method_with_a_name_of_more_than_sixteen_bytes', 'one', 'two']",
        "dir(x)",
    );
    a.fail("x.six", "no attribute `six`");
}

#[derive(
    Debug,
    derive_more::Display,
    ProvidesStaticType,
    NoSerialize,
    Allocative,
    StarlarkPagable
)]
#[display("{:?}", self)]
struct Shelf {
    books: i32,
}

#[derive(
    Debug,
    derive_more::Display,
    ProvidesStaticType,
    NoSerialize,
    Allocative,
    StarlarkPagable
)]
#[display("{:?}", self)]
struct Crate {
    books: i32,
}

/// What a shelf and a crate both have.
#[starlark_methods]
static HOLDS_BOOKS: MemberTable<Either<Shelf, Crate>> = {
    #[starlark(attribute)]
    fn books(this: Either<&Shelf, &Crate>) -> anyhow::Result<i32> {
        Ok(match this {
            Either::Left(shelf) => shelf.books,
            Either::Right(a_crate) => a_crate.books,
        })
    }
};

/// A shelf of books.
#[starlark_value(type = "shelf", methods = HOLDS_BOOKS)]
impl<'v> StarlarkValue<'v> for Shelf
where
    Self: ProvidesStaticType<'v>,
{
    fn length(this: &Self) -> crate::Result<i32> {
        Ok(this.books)
    }

    /// An attribute that is named like the operator above.
    #[starlark(attribute)]
    fn length(this: &Self) -> anyhow::Result<String> {
        Ok(format!("{} books", this.books))
    }

    /// A method that is named like the function of the type that reads a value.
    #[starlark(method)]
    fn get(this: &Self, #[starlark(default = 0)] more: i32) -> anyhow::Result<i32> {
        Ok(this.books + more)
    }

    #[starlark(method)]
    fn itself(this: ValueTyped<'v, Self>) -> anyhow::Result<ValueTyped<'v, Self>> {
        Ok(this)
    }
}

#[starlark_value(type = "crate", methods = HOLDS_BOOKS)]
impl<'v> StarlarkValue<'v> for Crate {}

#[test]
fn test_methods_and_attributes_are_written_in_the_block() {
    let mut a = Assert::new();
    a.globals_add(|g| {
        g.set("shelf", Shelf { books: 3 });
        g.set("box", Crate { books: 5 });
    });
    // An operator and an attribute of one name are two things.
    a.eq("3", "len(shelf)");
    a.eq("'3 books'", "shelf.length");
    a.eq("3", "shelf.get()");
    a.eq("5", "shelf.get(more = 2)");
    a.eq("3", "len(shelf.itself())");
    // The members of the table it names, and its own.
    a.eq("3", "shelf.books");
    a.eq("['books', 'get', 'itself', 'length']", "dir(shelf)");
    // The other type has the shared table and nothing else.
    a.eq("5", "box.books");
    a.eq("['books']", "dir(box)");
    a.fail("box.get()", "no attribute `get`");

    let shelf = crate::docs::DocType::from_starlark_value::<Shelf>();
    assert_eq!(
        shelf.docs.unwrap().summary,
        "A shelf of books.",
        "the block's doc comment is the type's documentation, and the table's is not",
    );
    assert_eq!(
        shelf.members.keys().collect::<Vec<_>>(),
        ["books", "get", "itself", "length"]
    );
}
