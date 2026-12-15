/*
 * Copyright 2019 The Starlark in Rust Authors.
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

//! A predicate type and its members: a type with one representation, a type with two, and an
//! upstream member. A second predicate type, with other members and some of the same, and a
//! third with the name of the first. And a recursive type over the predicate type.

use allocative::Allocative;
use derive_more::Display;
use either::Either;
use starlark_derive::NoSerialize;
use starlark_derive::StarlarkPagable;
use starlark_derive::StarlarkRepresentations;
use starlark_derive::starlark_module;
use starlark_derive::starlark_value;

use crate as starlark;
use crate::any::ProvidesStaticType;
use crate::assert::Assert;
use crate::docs::DocItem;
use crate::docs::DocMember;
use crate::environment::GlobalsBuilder;
use crate::starlark_predicate_type;
use crate::starlark_recursive_type;
use crate::starlark_simple_value;
use crate::typing::ParamSpec;
use crate::typing::Ty;
use crate::typing::TyStarlarkValue;
use crate::values::Heap;
use crate::values::StarlarkType;
use crate::values::StarlarkTypeExpr;
use crate::values::StarlarkValue;
use crate::values::Value;
use crate::values::ValueOf;
use crate::values::ValueOfAndGet;
use crate::values::ValueTyped;
use crate::values::int::IntView;
use crate::values::list::AllocList;
use crate::values::list::StarlarkList;
use crate::values::predicate::StarlarkPredicate;
use crate::values::string::StarlarkStr;
use crate::values::tuple::StarlarkTuple;
use crate::values::types::list::value::ListData;
use crate::values::typing::TypeObject;
use crate::values::typing::type_compiled::compiled::TypeCompiled;

/// What a shape is used through.
trait ShapeLike<'v> {
    fn sides(&self) -> usize;
}

starlark_predicate_type! {
    /// Something with sides.
    ///
    /// A square has four, and a string as many as it is long.
    StarlarkShape<'v>;
    name "Shape";
    get &'v dyn ShapeLike<'v>;
    upstream_member StarlarkStr;
}

starlark_recursive_type! {
    /// A shape, or a list of these.
    StarlarkShapes<'v>;
    name "Shapes";
    is Either<StarlarkList<'v, StarlarkShapes>, StarlarkShape>;
}

starlark_recursive_type! {
    /// A flag, or a tuple of these: no value is both this and `Shapes`.
    StarlarkFlags<'v>;
    name "Flags";
    is Either<bool, StarlarkTuple<'v, StarlarkFlags>>;
}

starlark_recursive_type! {
    /// An integer, or a list of these. The expression names the marker's lifetime.
    StarlarkInts<'v>;
    name "Ints";
    is Either<IntView<'v>, StarlarkList<'v, StarlarkInts>>;
}

/// What something painted is used through.
trait PaintedLike<'v> {
    fn colour(&self) -> &'static str;
}

starlark_predicate_type! {
    /// Something with a colour.
    StarlarkPainted<'v>;
    name "Painted";
    get &'v dyn PaintedLike<'v>;
}

/// What a shape of the other kind is used through.
trait OtherShapeLike<'v> {
    fn corners(&self) -> usize;
}

starlark_predicate_type! {
    /// Another type that is called `Shape` in Starlark.
    StarlarkOtherShape<'v>;
    name "Shape";
    get &'v dyn OtherShapeLike<'v>;
}

/// A member that cannot say so itself.
impl<'v> ShapeLike<'v> for StarlarkStr {
    fn sides(&self) -> usize {
        self.len()
    }
}

/// A member with one representation.
#[derive(
    Debug,
    Display,
    ProvidesStaticType,
    NoSerialize,
    Allocative,
    StarlarkPagable
)]
#[display("square")]
struct Square;
starlark_simple_value!(Square);

impl<'v> ShapeLike<'v> for Square {
    fn sides(&self) -> usize {
        4
    }
}

#[starlark_value(type = "square")]
impl<'v> StarlarkValue<'v> for Square {
    #[starlark(implements = StarlarkShape)]
    fn shape(this: &Self) -> &'v dyn ShapeLike<'v> {
        this
    }
}

/// A member with two representations: it is a member once, on the view.
#[derive(
    Debug,
    Display,
    ProvidesStaticType,
    NoSerialize,
    Allocative,
    StarlarkPagable
)]
#[display("triangle")]
struct Triangle;

#[derive(
    Debug,
    Display,
    ProvidesStaticType,
    NoSerialize,
    Allocative,
    StarlarkPagable
)]
#[display("polygon({})", _0)]
struct ManySided(usize);

impl<'v> ShapeLike<'v> for Triangle {
    fn sides(&self) -> usize {
        3
    }
}

impl<'v> ShapeLike<'v> for ManySided {
    fn sides(&self) -> usize {
        self.0
    }
}

#[derive(Debug, Clone, Copy, StarlarkRepresentations)]
enum PolygonView<'v> {
    Triangle(ValueTyped<'v, Triangle>),
    ManySided(ValueTyped<'v, ManySided>),
}

impl<'v> PaintedLike<'v> for Triangle {
    fn colour(&self) -> &'static str {
        "green"
    }
}

impl<'v> PaintedLike<'v> for ManySided {
    fn colour(&self) -> &'static str {
        "blue"
    }
}

// A member of two predicate types.
#[starlark_value(type = "polygon")]
impl<'v> StarlarkType<'v> for PolygonView<'v> {
    #[starlark(implements = StarlarkShape)]
    fn shape(this: Self) -> &'v dyn ShapeLike<'v> {
        match this {
            PolygonView::Triangle(x) => x.as_ref(),
            PolygonView::ManySided(x) => x.as_ref(),
        }
    }

    #[starlark(implements = StarlarkPainted)]
    fn painted(this: Self) -> &'v dyn PaintedLike<'v> {
        match this {
            PolygonView::Triangle(x) => x.as_ref(),
            PolygonView::ManySided(x) => x.as_ref(),
        }
    }
}

#[starlark_value]
impl<'v> StarlarkValue<'v> for Triangle {
    type Type = PolygonView<'v>;
}

#[starlark_value]
impl<'v> StarlarkValue<'v> for ManySided {
    type Type = PolygonView<'v>;
}

/// A member of the second predicate type only.
#[derive(
    Debug,
    Display,
    ProvidesStaticType,
    NoSerialize,
    Allocative,
    StarlarkPagable
)]
#[display("paint")]
struct Paint;
starlark_simple_value!(Paint);

impl<'v> PaintedLike<'v> for Paint {
    fn colour(&self) -> &'static str {
        "red"
    }
}

#[starlark_value(type = "paint")]
impl<'v> StarlarkValue<'v> for Paint {
    #[starlark(implements = StarlarkPainted)]
    fn painted(this: &Self) -> &'v dyn PaintedLike<'v> {
        this
    }
}

/// A member of the predicate type that shares the name of the first.
#[derive(
    Debug,
    Display,
    ProvidesStaticType,
    NoSerialize,
    Allocative,
    StarlarkPagable
)]
#[display("oval")]
struct Oval;
starlark_simple_value!(Oval);

impl<'v> OtherShapeLike<'v> for Oval {
    fn corners(&self) -> usize {
        0
    }
}

#[starlark_value(type = "oval")]
impl<'v> StarlarkValue<'v> for Oval {
    #[starlark(implements = StarlarkOtherShape)]
    fn other_shape(this: &Self) -> &'v dyn OtherShapeLike<'v> {
        this
    }
}

/// Not a member.
#[derive(
    Debug,
    Display,
    ProvidesStaticType,
    NoSerialize,
    Allocative,
    StarlarkPagable
)]
#[display("blot")]
struct Blot;
starlark_simple_value!(Blot);

#[starlark_value(type = "blot")]
impl<'v> StarlarkValue<'v> for Blot {}

#[starlark_module]
fn shape_globals(globals: &mut GlobalsBuilder) {
    globals.type_symbol::<StarlarkShape>();

    fn sides<'v>(shape: ValueOf<'v, StarlarkShape>) -> starlark::Result<i32> {
        Ok(shape.sides() as i32)
    }

    globals.type_symbol::<StarlarkShapes>();

    globals.type_symbol::<StarlarkFlags>();

    fn count_shapes<'v>(shapes: ValueOf<'v, StarlarkShapes>) -> starlark::Result<i32> {
        fn count<'v>(
            shapes: Either<StarlarkList<'v, StarlarkShapes>, &'v dyn ShapeLike<'v>>,
        ) -> starlark::Result<i32> {
            match shapes {
                Either::Left(list) => {
                    let mut n = 0;
                    for item in list.iter() {
                        n += count(item?.try_get()?)?;
                    }
                    Ok(n)
                }
                Either::Right(_) => Ok(1),
            }
        }
        count(shapes.try_get()?)
    }

    /// The handle is a parameter as well.
    fn sides_of_handle<'v>(shape: &'v dyn ShapeLike<'v>) -> starlark::Result<i32> {
        Ok(shape.sides() as i32)
    }

    fn square() -> starlark::Result<Square> {
        Ok(Square)
    }

    fn triangle() -> starlark::Result<Triangle> {
        Ok(Triangle)
    }

    fn polygon(sides: i32) -> starlark::Result<ManySided> {
        Ok(ManySided(sides as usize))
    }

    fn blot() -> starlark::Result<Blot> {
        Ok(Blot)
    }
}

fn sides_of<'v>(value: Value<'v>) -> Option<usize> {
    <StarlarkShape as StarlarkTypeExpr>::get(value).map(|shape| shape.sides())
}

#[test]
fn test_handle() {
    Heap::temp(|heap| {
        assert_eq!(Some(4), sides_of(heap.alloc_simple(Square).to_value()));
        assert_eq!(Some(3), sides_of(heap.alloc_simple(Triangle).to_value()));
        assert_eq!(
            Some(7),
            sides_of(heap.alloc_simple(ManySided(7)).to_value())
        );
        assert_eq!(Some(5), sides_of(heap.alloc_str("abcde").to_value()));
        assert_eq!(None, sides_of(heap.alloc_simple(Blot).to_value()));
        assert_eq!(None, sides_of(heap.alloc(1i32).to_value()));
        assert_eq!(None, sides_of(Value::new_none()));

        // The handle to a value is checked once, and read without a `Result`. It derefs to
        // the trait object.
        let square = ValueOf::<StarlarkShape>::new(heap.alloc_simple(Square).to_value()).unwrap();
        assert_eq!(4, square.get().sides());
        assert_eq!(4, square.sides());
        assert!(ValueOf::<StarlarkShape>::new(heap.alloc(1i32).to_value()).is_none());
    });
}

/// A type that is a member of several predicate types has one handle for each, whichever of
/// its representations the value is, and a type is of the predicate types it says and of no
/// other.
#[test]
fn test_handle_of_each_predicate() {
    fn colour_of<'v>(value: Value<'v>) -> Option<&'static str> {
        <StarlarkPainted as StarlarkTypeExpr>::get(value).map(|painted| painted.colour())
    }

    Heap::temp(|heap| {
        let triangle = heap.alloc_simple(Triangle).to_value();
        let many_sided = heap.alloc_simple(ManySided(7)).to_value();
        assert_eq!(Some(3), sides_of(triangle));
        assert_eq!(Some("green"), colour_of(triangle));
        assert_eq!(Some(7), sides_of(many_sided));
        assert_eq!(Some("blue"), colour_of(many_sided));

        let paint = heap.alloc_simple(Paint).to_value();
        assert_eq!(None, sides_of(paint));
        assert_eq!(Some("red"), colour_of(paint));

        let square = heap.alloc_simple(Square).to_value();
        assert_eq!(Some(4), sides_of(square));
        assert_eq!(None, colour_of(square));

        // No upstream member, so a string is not one.
        assert_eq!(None, colour_of(heap.alloc_str("abc").to_value()));
        assert_eq!(None, colour_of(heap.alloc(1i32).to_value()));
    });
}

/// A predicate type is told from another by its declaration, not by its name in Starlark.
#[test]
fn test_predicate_types_of_one_name() {
    fn corners_of<'v>(value: Value<'v>) -> Option<usize> {
        <StarlarkOtherShape as StarlarkTypeExpr>::get(value).map(|shape| shape.corners())
    }

    assert_eq!(
        StarlarkShape::PREDICATE.name(),
        StarlarkOtherShape::PREDICATE.name()
    );
    Heap::temp(|heap| {
        let oval = heap.alloc_simple(Oval).to_value();
        let square = heap.alloc_simple(Square).to_value();
        assert_eq!(Some(0), corners_of(oval));
        assert_eq!(None, sides_of(oval));
        assert_eq!(None, corners_of(square));
        assert_eq!(Some(4), sides_of(square));
        assert_eq!(None, corners_of(heap.alloc_str("abc").to_value()));
    });
}

/// The matcher of the type is the check that gives the handle.
#[test]
fn test_matcher() {
    Heap::temp(|heap| {
        let matcher = TypeCompiled::from_ty(&StarlarkShape::starlark_type_repr(), heap);
        for (value, expected) in [
            (heap.alloc_simple(Square).to_value(), true),
            (heap.alloc_simple(Triangle).to_value(), true),
            (heap.alloc_simple(ManySided(5)).to_value(), true),
            (heap.alloc_str("abc").to_value(), true),
            (heap.alloc_simple(Blot).to_value(), false),
            (heap.alloc(1i32).to_value(), false),
        ] {
            assert_eq!(expected, matcher.matches(value), "{value}");
            assert_eq!(expected, sides_of(value).is_some(), "{value}");
        }
    });
}

#[test]
fn test_ty() {
    let ty = StarlarkShape::starlark_type_repr();
    assert_eq!("Shape", ty.to_string());
    assert_eq!(1, ty.iter_union().len());
    assert_eq!(ty, StarlarkShape::starlark_type_repr());
}

/// Where a predicate type and a recursive type are printed among the alternatives of a union.
#[test]
fn test_place_in_union() {
    let union = Ty::unions(vec![
        Ty::set(Ty::int()),
        Ty::any_struct(),
        StarlarkShapes::starlark_type_repr(),
        StarlarkPainted::starlark_type_repr(),
        StarlarkShape::starlark_type_repr(),
        StarlarkFlags::starlark_type_repr(),
        Ty::function(ParamSpec::empty(), Ty::none()),
        Ty::dict(Ty::int(), Ty::string()),
        Ty::int(),
    ]);
    assert_eq!(
        union.to_string(),
        "int | dict[int, str] | def() -> None | Painted | Shape | Flags | Shapes | struct(..) \
         | set[int]"
    );
}

/// A type says once which predicate types it is a member of, whatever its representations,
/// and the typechecker knows them in the order the block has them.
#[test]
fn test_implemented_predicates() {
    assert_eq!(
        vec![StarlarkShape::PREDICATE],
        TyStarlarkValue::new::<Square>().implemented_predicates()
    );
    assert_eq!(
        vec![StarlarkShape::PREDICATE, StarlarkPainted::PREDICATE],
        TyStarlarkValue::new::<PolygonView>().implemented_predicates()
    );
    assert!(
        TyStarlarkValue::new::<Blot>()
            .implemented_predicates()
            .is_empty()
    );
    assert!(
        TyStarlarkValue::new::<StarlarkStr>()
            .implemented_predicates()
            .is_empty()
    );
}

#[test]
fn test_in_starlark() {
    let mut a = Assert::new();
    a.globals_add(shape_globals);
    a.pass(
        r#"
def by_annotation(x: Shape) -> int:
    return sides(x)

assert_eq(4, sides(square()))
assert_eq(3, sides(triangle()))
assert_eq(6, sides(polygon(6)))
assert_eq(2, sides("ab"))
assert_eq(6, sides_of_handle(polygon(6)))
assert_eq(4, by_annotation(square()))
assert_eq(6, by_annotation(polygon(6)))
assert_eq(2, by_annotation("ab"))
assert_true(isinstance(square(), Shape))
assert_true(isinstance(polygon(5), Shape))
assert_true(isinstance("", Shape))
assert_false(isinstance(blot(), Shape))
assert_false(isinstance(1, Shape))
"#,
    );
    a.fail(
        "noop(sides)(blot())",
        "Type of parameter `shape` doesn't match, expected `Shape`, actual `blot",
    );
    a.fail(
        r#"
def by_annotation(x: Shape):
    pass

noop(by_annotation)(1)
"#,
        "Value `1` of type `int` does not match the type annotation `Shape`",
    );
}

/// A dict that `dict[str, Shape]` accepted is rejected once it holds something that is no
/// shape.
#[test]
fn test_dict_of_the_type_is_checked_again_after_a_mutation() {
    let mut a = Assert::new();
    a.globals_add(shape_globals);
    let accepted = r#"
def f(d: dict[str, Shape]):
    pass
d = noop({"k" + str(i): square() for i in range(40)})
f(d)
d["s"] = "a string"
f(d)
"#;
    a.pass(accepted);
    a.fail(
        &format!("{accepted}\nd[\"k0\"] = blot()\nf(d)\n"),
        "does not match the type annotation `dict[str, Shape]` for argument `d`",
    );
}

/// The typechecker takes a nominal type that says it is a member, an upstream member, and
/// anything it does not know the type of; it does not take a nominal type that is none of
/// these.
#[test]
fn test_typechecker() {
    let mut a = Assert::new();
    a.globals_add(shape_globals);
    a.pass(
        r#"
def takes(x: Shape):
    pass

def test(x, s: str, shape: Shape):
    sides(square())
    sides(triangle())
    sides(polygon(5))
    sides(s)
    sides(x)
    sides(shape)
    takes(square())
    takes(polygon(5))
    takes(s)
    takes(shape)
"#,
    );
    a.fail(
        r#"
def test():
    sides(blot())
"#,
        "Expected type `Shape` but got `blot`",
    );
    a.fail(
        r#"
def test():
    sides(1)
"#,
        "Expected type `Shape` but got `int`",
    );
    a.fail(
        r#"
def takes(x: Shape):
    pass

def test():
    takes([square()])
"#,
        "Expected type `Shape` but got `list[square]`",
    );
}

/// Nothing is known of what a value of the type can do, so what is done with one is not
/// checked.
#[test]
fn test_operations_are_untyped() {
    let mut a = Assert::new();
    a.globals_add(shape_globals);
    a.pass(
        r#"
def test(shape: Shape):
    shape.area
    shape + 1
    shape[0]
    shape()
    for _ in shape:
        pass
"#,
    );
}

/// A value of a type that values of any nominal type may be of (a predicate type, a recursive
/// type, a callable, an iterable, `type`) may have any member and any operator, since nothing
/// is known of the type of the value: the typechecker passes every operation on one.
///
/// What it does not pass is an operator that the other side decides alone: only `+` and `*`
/// have a reflected method, so the value on the right of another operator has no say.
#[test]
fn test_operations_on_open_types() {
    let mut a = Assert::new();
    a.globals_add(shape_globals);
    for ty in [
        "Shape",
        "Shapes",
        "typing.Callable",
        "typing.Iterable",
        "type",
    ] {
        let test = |operation: &str| format!("def test(x: {ty}):\n    {operation}\n");
        a.pass(&test("x.attr"));
        a.pass(&test("x[0]"));
        a.pass(&test("x + 1"));
        a.pass(&test("1 in x"));
        a.pass(&test("-x"));
        a.pass(&test("x[1:]"));
        a.pass(&test("1 + x"));
        a.pass(&test("1 * x"));
        a.fail(&test("1 - x"), "Binary operator `-` is not available");
    }
    // `typing.Any` on the right of an operator that the left side does not have.
    a.pass("def test(x):\n    None + x\n");
    a.fail(
        "def test(x):\n    None - x\n",
        "Binary operator `-` is not available",
    );
}

/// The type object of the type is documented by the declaration.
#[test]
fn test_docs() {
    let doc = Heap::temp(|heap| {
        heap.alloc(TypeObject::<StarlarkShape>::new())
            .to_value()
            .documentation()
    });
    let DocItem::Type(doc) = doc else {
        panic!("a predicate type is documented as a type");
    };
    let docs = doc.docs.unwrap();
    assert_eq!("Something with sides.", docs.summary);
    assert_eq!(
        Some("A square has four, and a string as many as it is long."),
        docs.details.as_deref()
    );
    assert_eq!(StarlarkShape::starlark_type_repr(), doc.ty);
}

/// A signature prints the name of the type.
#[test]
fn test_signature() {
    let globals = GlobalsBuilder::new().with(shape_globals).build();
    let DocItem::Member(DocMember::Function(sides)) = globals.get("sides").unwrap().documentation()
    else {
        panic!("a function is documented as one");
    };
    assert_eq!("Shape", sides.params.pos_or_named[0].typ.to_string());
}

/// The type and its matcher are written out by the name of the type and read back as the
/// same.
#[cfg(feature = "pagable")]
#[test]
fn test_pagable_round_trip() {
    use pagable::PagableDeserialize;
    use pagable::PagableSerialize;
    use pagable::testing::TestingDeserializer;
    use pagable::testing::TestingSerializer;

    use crate::values::typing::type_compiled::alloc::TypeMatcherAlloc;
    use crate::values::typing::type_compiled::type_matcher::TypeMatcher;
    use crate::values::typing::type_compiled::type_matcher::TypeMatcherBox;
    use crate::values::typing::type_compiled::type_matcher::TypeMatcherBoxAlloc;

    let ty = StarlarkShape::starlark_type_repr();
    let mut ser = TestingSerializer::new();
    ty.pagable_serialize(&mut ser).unwrap();
    let bytes = ser.finish();
    let mut de = TestingDeserializer::new(&bytes);
    assert_eq!(ty, Ty::pagable_deserialize(&mut de).unwrap());

    let matcher = TypeMatcherBoxAlloc.ty(&ty);
    let mut ser = TestingSerializer::new();
    matcher.pagable_serialize(&mut ser).unwrap();
    let bytes = ser.finish();
    let mut de = TestingDeserializer::new(&bytes);
    let matcher = TypeMatcherBox::pagable_deserialize(&mut de).unwrap();
    Heap::temp(|heap| {
        assert!(matcher.matches(heap.alloc_simple(Square).to_value()));
        assert!(!matcher.matches(heap.alloc_simple(Blot).to_value()));
    });
}

/// A recursive type and its matcher are written out by the name of the type and read back as
/// the same.
#[cfg(feature = "pagable")]
#[test]
fn test_recursive_type_pagable_round_trip() {
    use pagable::PagableDeserialize;
    use pagable::PagableSerialize;
    use pagable::testing::TestingDeserializer;
    use pagable::testing::TestingSerializer;

    use crate::values::typing::type_compiled::alloc::TypeMatcherAlloc;
    use crate::values::typing::type_compiled::type_matcher::TypeMatcher;
    use crate::values::typing::type_compiled::type_matcher::TypeMatcherBox;
    use crate::values::typing::type_compiled::type_matcher::TypeMatcherBoxAlloc;

    let ty = StarlarkShapes::starlark_type_repr();
    let mut ser = TestingSerializer::new();
    ty.pagable_serialize(&mut ser).unwrap();
    let bytes = ser.finish();
    let mut de = TestingDeserializer::new(&bytes);
    assert_eq!(ty, Ty::pagable_deserialize(&mut de).unwrap());

    let matcher = TypeMatcherBoxAlloc.ty(&ty);
    let mut ser = TestingSerializer::new();
    matcher.pagable_serialize(&mut ser).unwrap();
    let bytes = ser.finish();
    let mut de = TestingDeserializer::new(&bytes);
    let matcher = TypeMatcherBox::pagable_deserialize(&mut de).unwrap();
    Heap::temp(|heap| {
        let squares = heap.alloc(AllocList([heap.alloc_simple(Square).to_value()]));
        assert!(matcher.matches(squares.to_value()));
        assert!(!matcher.matches(heap.alloc_simple(Blot).to_value()));
    });
}

/// A recursive type is what its expression is: here a shape, or a list of what the name stands
/// for, to any depth.
#[test]
fn test_recursive_type() {
    let ty = StarlarkShapes::starlark_type_repr();
    assert_eq!("Shapes", ty.to_string());
    assert_eq!(1, ty.iter_union().len());

    let mut a = Assert::new();
    a.globals_add(shape_globals);
    a.pass(
        r#"
assert_eq(1, count_shapes(square()))
assert_eq(1, count_shapes("ab"))
assert_eq(0, count_shapes([]))
assert_eq(2, count_shapes([square(), "ab"]))
assert_eq(4, count_shapes([square(), [triangle(), [polygon(5)]], "ab"]))
assert_true(isinstance(square(), Shapes))
assert_true(isinstance([[square()], "ab"], Shapes))
assert_false(isinstance(1, Shapes))
assert_false(isinstance([square(), 1], Shapes))
assert_false(isinstance([[blot()]], Shapes))
"#,
    );
    a.fail(
        "noop(count_shapes)([square(), [blot()]])",
        "Type of parameter `shapes` doesn't match, expected `Shapes`, actual `list",
    );
}

/// The typechecker takes for the name what it takes for the expression: a list is taken if
/// its items are, and a list of unknown items is.
#[test]
fn test_recursive_type_typechecker() {
    let mut a = Assert::new();
    a.globals_add(shape_globals);
    a.pass(
        r#"
def test(x, xs: list, shape: Shape, shapes: Shapes):
    count_shapes(square())
    count_shapes("ab")
    count_shapes([square()])
    count_shapes([[triangle()], "ab"])
    count_shapes(x)
    count_shapes([x])
    count_shapes(xs)
    count_shapes(shape)
    count_shapes([shape])
    count_shapes(shapes)
    count_shapes([shapes])
    sides(shapes)
"#,
    );
    a.fail(
        r#"
def test():
    count_shapes(1)
"#,
        "Expected type `Shapes` but got `int`",
    );
    a.fail(
        r#"
def test():
    count_shapes([1])
"#,
        "Expected type `Shapes` but got `list[int]`",
    );
    a.fail(
        r#"
def test():
    count_shapes([[blot()]])
"#,
        "Expected type `Shapes` but got `list[list[blot]]`",
    );
    a.fail(
        r#"
def test():
    count_shapes({"a": square()})
"#,
        "Expected type `Shapes` but got `dict[str, square]`",
    );
}

/// What the typechecker does not know of a recursive type: what is done with a value of it is
/// not checked, and two recursive types are taken for each other, even these two, which share
/// no value.
#[test]
fn test_recursive_type_typechecker_approximations() {
    let mut a = Assert::new();
    a.globals_add(shape_globals);
    a.pass(
        r#"
def takes(x: Shapes):
    pass

def test(shapes: Shapes, flags: Flags):
    shapes.anything
    shapes()
    for _ in shapes:
        pass
    takes(flags)

assert_false(isinstance(True, Shapes))
assert_false(isinstance((True, (False, True)), Shapes))
assert_true(isinstance((True, (False, True)), Flags))
assert_false(isinstance([], Flags))
"#,
    );
}

/// The type object of a recursive type is documented by the declaration.
#[test]
fn test_recursive_type_docs() {
    let doc = Heap::temp(|heap| {
        heap.alloc(TypeObject::<StarlarkShapes>::new())
            .to_value()
            .documentation()
    });
    let DocItem::Type(doc) = doc else {
        panic!("a recursive type is documented as a type");
    };
    assert_eq!("A shape, or a list of these.", doc.docs.unwrap().summary);
    assert_eq!(StarlarkShapes::starlark_type_repr(), doc.ty);
}

/// The expression of a recursive type may name the marker's lifetime, as a view does.
#[test]
fn test_recursive_type_expression_names_its_lifetime() {
    assert_eq!("Ints", StarlarkInts::starlark_type_repr().to_string());
    Heap::temp(|heap| {
        let ints = heap.alloc(TypeObject::<StarlarkInts>::new());
        assert_eq!("Ints", ints.to_value().to_string());
        let nested = heap.alloc(AllocList([heap.alloc(AllocList([1i32, 2]))]));
        assert!(ValueOf::<StarlarkInts>::new(nested.to_value()).is_some());
        assert!(ValueOf::<StarlarkInts>::new(heap.alloc(1i32).to_value()).is_some());
        assert!(ValueOf::<StarlarkInts>::new(heap.alloc("s").to_value()).is_none());
    });
}

/// A value of a recursive type unfolds, with its read, to the same value as one of the type's
/// expression.
#[test]
fn test_recursive_type_read_unfolds() {
    Heap::temp(|heap| {
        let ints = heap.alloc(AllocList([1i32, 2])).to_value();
        let read = ValueOfAndGet::<StarlarkInts>::new(ints).unwrap();
        let Either::Right(list) = read.unfold().split() else {
            panic!("a list is the right side");
        };
        assert!(list.handle().to_value().ptr_eq(ints));
        assert_eq!(2, list.get().len());
    });
}

/// A recursive type whose expression looks into a list is checked when it is made and again
/// when it is read: the list may have changed.
#[test]
fn test_recursive_type_is_not_stable() {
    Heap::temp(|heap| {
        let list = heap.alloc(AllocList([heap.alloc_simple(Square).to_value()]));
        let shapes = ValueOf::<StarlarkShapes>::new(list.to_value()).unwrap();
        assert!(shapes.try_get().is_ok());
        ListData::from_value_mut(list.to_value())
            .unwrap()
            .push(heap.alloc_simple(Blot).to_value(), heap);
        assert!(shapes.try_get().is_err());
    });
}
