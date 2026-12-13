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

use std::fmt;
use std::fmt::Display;
use std::num::NonZeroI32;

use allocative::Allocative;
use dupe::Dupe;
use starlark_derive::NoSerialize;
use starlark_derive::StarlarkPagable;
use starlark_derive::starlark_value;

use crate as starlark;
use crate::any::ProvidesStaticType;
use crate::starlark_simple_value;
use crate::values::Absent;
use crate::values::Heap;
use crate::values::StarlarkValue;
use crate::values::Value;
use crate::values::ValueError;
use crate::values::ValueOf;
use crate::values::index::convert_index;
use crate::values::index::convert_slice_indices;
use crate::values::none::NoneOr;

/// Representation of `range()` type.
#[derive(
    Clone,
    Copy,
    Dupe,
    Debug,
    ProvidesStaticType,
    NoSerialize,
    Allocative,
    StarlarkPagable
)]
pub struct Range {
    start: i32,
    stop: i32,
    step: NonZeroI32,
}

impl Display for Range {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.step.get() != 1 {
            write!(f, "range({}, {}, {})", self.start, self.stop, self.step)
        } else if self.start != 0 {
            write!(f, "range({}, {})", self.start, self.stop)
        } else {
            write!(f, "range({})", self.stop)
        }
    }
}

starlark_simple_value!(Range);

impl Range {
    /// The result of calling `type()` on a range.
    pub const TYPE: &'static str = "range";

    /// Create a new [`Range`].
    pub fn new(start: i32, stop: i32, step: NonZeroI32) -> Range {
        Range { start, stop, step }
    }

    fn equals_range(&self, other: &Range) -> crate::Result<bool> {
        let self_length = self.len()?;
        let other_length = other.len()?;
        if self_length == 0 || other_length == 0 {
            return Ok(self_length == other_length);
        }
        if self.start != other.start {
            return Ok(false);
        }
        if self_length == 1 || other_length == 1 {
            return Ok(self_length == other_length);
        }
        debug_assert!(self_length > 1);
        debug_assert!(other_length > 1);
        if self.step.get() == other.step.get() {
            return Ok(self_length == other_length);
        } else {
            return Ok(false);
        }
    }

    fn is_non_empty(&self) -> bool {
        (self.start < self.stop && self.step.get() > 0)
            || (self.start > self.stop && self.step.get() < 0)
    }

    fn len(&self) -> crate::Result<i32> {
        if self.start == self.stop {
            return Ok(0);
        }

        // If step is into opposite direction of stop, then length is zero.
        if (self.stop >= self.start) != (self.step.get() > 0) {
            return Ok(0);
        }

        // Compute the distance and step magnitude in `i64`. The endpoints span up to
        // the full `i32` range, so a `wrapping_sub` in `i32` would wrap and then
        // sign-extend to a bogus `u64`.
        let (dist, step) = if self.step.get() >= 0 {
            (
                (self.stop as i64 - self.start as i64) as u64,
                self.step.get() as u64,
            )
        } else {
            (
                (self.start as i64 - self.stop as i64) as u64,
                (self.step.get() as i64).unsigned_abs(),
            )
        };
        let i = ((dist - 1) / step + 1) as i32;
        if i >= 0 {
            Ok(i)
        } else {
            Err(ValueError::IntegerOverflow.into())
        }
    }

    fn rem_range_at_iter(&self, index: usize) -> Option<Range> {
        let index = i64::try_from(index).ok()?;

        let start =
            (self.start as i64).saturating_add(index.saturating_mul(self.step.get() as i64));

        Some(Range {
            start: i32::try_from(start).ok()?,
            stop: self.stop,
            step: self.step,
        })
    }
}

#[starlark_value(type = Range::TYPE)]
impl<'v> StarlarkValue<'v> for Range {
    /// [range](
    /// https://github.com/bazelbuild/starlark/blob/master/spec.md#range
    /// ): return a range of integers
    ///
    /// `range` returns a tuple of integers defined by the specified interval
    /// and stride.
    ///
    /// ```python
    /// range(stop)                             # equivalent to range(0, stop)
    /// range(start, stop)                      # equivalent to range(start, stop, 1)
    /// range(start, stop, step)
    /// ```
    ///
    /// `range` requires between one and three integer arguments.
    /// With one argument, `range(stop)` returns the ascending sequence of
    /// non-negative integers less than `stop`.
    /// With two arguments, `range(start, stop)` returns only integers not less
    /// than `start`.
    ///
    /// With three arguments, `range(start, stop, step)` returns integers
    /// formed by successively adding `step` to `start` until the value meets or
    /// passes `stop`. A call to `range` fails if the value of `step` is
    /// zero.
    ///
    /// ```
    /// # starlark::assert::all_true(r#"
    /// list(range(10))                         == [0, 1, 2, 3, 4, 5, 6, 7, 8, 9]
    /// list(range(3, 10))                      == [3, 4, 5, 6, 7, 8, 9]
    /// list(range(3, 10, 2))                   == [3, 5, 7, 9]
    /// list(range(10, 3, -2))                  == [10, 8, 6, 4]
    /// # "#);
    /// ```
    #[starlark(constructor, speculative_exec_safe)]
    fn range(
        #[starlark(require = pos)] a1: i32,
        #[starlark(require = pos, default = Absent)] a2: Option<i32>,
        #[starlark(require = pos, default = 1)] step: i32,
        heap: Heap<'v>,
    ) -> anyhow::Result<ValueOf<'v, Range>> {
        let start = match a2 {
            None => 0,
            Some(_) => a1,
        };
        let stop = a2.unwrap_or(a1);
        let step = match NonZeroI32::new(step) {
            Some(step) => step,
            None => {
                return Err(anyhow::anyhow!(
                    "Third argument of range (step) cannot be zero"
                ));
            }
        };
        Ok(ValueOf::alloc(heap, Range::new(start, stop, step)))
    }

    fn to_bool(this: &Self) -> bool {
        this.is_non_empty()
    }

    fn length(this: &Self) -> crate::Result<i32> {
        this.len()
    }

    fn at(this: &Self, index: i32) -> crate::Result<i32> {
        let index = convert_index(index, this.len()?)?;
        // The element itself fits in `i32`, but `step * index` can leave the range
        // on the way there, so compute in `i64` like `slice` and the iterator do.
        let element = this.start as i64 + this.step.get() as i64 * index as i64;
        i32::try_from(element).map_err(|_| ValueError::IntegerOverflow.into())
    }

    fn equals(this: &Self, other: &Self) -> crate::Result<bool> {
        this.equals_range(other)
    }

    fn slice(
        this: &Self,
        start: NoneOr<i32>,
        stop: NoneOr<i32>,
        stride: NoneOr<i32>,
    ) -> crate::Result<Range> {
        let (start, stop, step) = convert_slice_indices(
            this.len()?,
            start.into_option(),
            stop.into_option(),
            stride.into_option(),
        )?;
        // The stop index is one past the last element, so the raw endpoint can leave `i32`
        // although every element of the result is an element of `self`: compute in `i64` and
        // build an equal range that fits.
        let self_step = i64::from(this.step.get());
        let first = i64::from(this.start) + i64::from(start) * self_step;
        let end = i64::from(this.start) + i64::from(stop) * self_step;
        let step = i64::from(step) * self_step;
        let len = if step > 0 {
            if end > first {
                (end - first - 1) / step + 1
            } else {
                0
            }
        } else if first > end {
            (first - end - 1) / (-step) + 1
        } else {
            0
        };
        let range = if len == 0 {
            Range::new(0, 0, NonZeroI32::new(1).unwrap())
        } else {
            let last = first + (len - 1) * step;
            let first = i32::try_from(first).map_err(|_| ValueError::IntegerOverflow)?;
            let last = i32::try_from(last).map_err(|_| ValueError::IntegerOverflow)?;
            if len == 1 {
                if last < i32::MAX {
                    Range::new(last, last + 1, NonZeroI32::new(1).unwrap())
                } else {
                    Range::new(last, last - 1, NonZeroI32::new(-1).unwrap())
                }
            } else {
                let step = i32::try_from(step).map_err(|_| ValueError::IntegerOverflow)?;
                // `last` is an element of `self` and `self.stop` lies beyond it, so this fits.
                let stop = last
                    .checked_add(step.signum())
                    .ok_or(ValueError::IntegerOverflow)?;
                Range::new(first, stop, NonZeroI32::new(step).unwrap())
            }
        };
        Ok(range)
    }

    unsafe fn iterate(this: ValueOf<'v, Self>, _heap: Heap<'v>) -> crate::Result<Value<'v>> {
        Ok(this.to_value())
    }

    unsafe fn iter_next(this: &Self, index: usize, heap: Heap<'v>) -> Option<Value<'v>> {
        // `index` is below the length, which fits `i32`, on every call that yields; anything
        // larger is past the end. That bound keeps the `i64` product below from overflowing.
        let index = u32::try_from(index).ok()? as i64;
        let step = this.step.get() as i64;
        let item = this.start as i64 + index * step;
        let stop = this.stop as i64;
        if (step > 0 && item < stop) || (step < 0 && item > stop) {
            Some(heap.alloc(item as i32).to_value())
        } else {
            None
        }
    }

    unsafe fn iter_size_hint(this: &Self, index: usize) -> (usize, Option<usize>) {
        let Some(rem_range) = this.rem_range_at_iter(index) else {
            return (0, Some(0));
        };
        match rem_range.len() {
            Ok(length) => (length as usize, Some(length as usize)),
            Err(_) => (0, None),
        }
    }

    unsafe fn iter_stop(_this: &Self) {}

    fn is_in(this: &Self, other: Value) -> crate::Result<bool> {
        let other = match other.unpack_num().and_then(|n| n.as_int()) {
            Some(other) => other,
            None => {
                // Consider `"a" in range(3)`
                //
                // Should we error or return false?
                // Go Starlark errors. Python returns false.
                // Discussion at https://github.com/bazelbuild/starlark/issues/175
                return Ok(false);
            }
        };
        if !this.is_non_empty() {
            return Ok(false);
        }
        if this.start == other {
            return Ok(true);
        }
        if this.step.get() > 0 {
            if other < this.start || other >= this.stop {
                return Ok(false);
            }
            Ok(((other as i64 - this.start as i64) as u64).is_multiple_of(this.step.get() as u64))
        } else {
            if other > this.start || other <= this.stop {
                return Ok(false);
            }
            Ok(((this.start as i64 - other as i64) as u64)
                .is_multiple_of((this.step.get() as i64).unsigned_abs()))
        }
    }
}

/// For tests
impl PartialEq for Range {
    fn eq(&self, other: &Range) -> bool {
        self.equals_range(other).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroI32;

    use crate::assert;
    use crate::values::Heap;
    use crate::values::Value;
    use crate::values::range::Range;
    use crate::values::types::int::inline_int::InlineInt;

    fn range(start: i32, stop: i32, range: i32) -> Range {
        Range {
            start,
            stop,
            step: NonZeroI32::new(range).unwrap(),
        }
    }

    fn range_start_stop(start: i32, stop: i32) -> Range {
        range(start, stop, 1)
    }

    fn range_stop(stop: i32) -> Range {
        range_start_stop(0, stop)
    }

    #[test]
    fn length_stop() {
        assert_eq!(Some(0), range_stop(0).len().ok());
        assert_eq!(Some(17), range_stop(17).len().ok());
    }

    #[test]
    fn length_start_stop() {
        assert_eq!(Some(20), range_start_stop(10, 30).len().ok());
        assert_eq!(Some(0), range_start_stop(10, -30).len().ok());
        assert_eq!(Some(i32::MAX), range_start_stop(0, i32::MAX).len().ok());
        assert!(range_start_stop(-1, i32::MAX).len().is_err());
    }

    #[test]
    fn length_start_stop_step() {
        assert_eq!(Some(5), range(0, 10, 2).len().ok());
        assert_eq!(Some(5), range(0, 9, 2).len().ok());
        assert_eq!(Some(0), range(0, 10, -2).len().ok());
        assert_eq!(Some(5), range(10, 0, -2).len().ok());
        assert_eq!(Some(5), range(9, 0, -2).len().ok());
        assert_eq!(Some(1), range(4, 14, 10).len().ok());
    }

    /// A slice of a range near the `i32` limits is an equal range that fits.
    #[test]
    fn test_slice_near_i32_limits() {
        assert::is_true("range(0, 2147483647, 2)[:] == range(0, 2147483647, 2)");
        assert::eq("len(range(0, 2147483647, 2)[1:])", "1073741823");
        assert::is_true("range(-2147483648, -2147483647)[::-1] == range(-2147483648, -2147483647)");
        assert::eq("len(range(5, 5, 2)[::2147483647])", "0");
        assert::eq("list(range(10)[2:8:3])", "[2, 5]");
        assert::eq("list(range(10)[::-3])", "[9, 6, 3, 0]");
        assert::eq("list(range(2147483646, 2147483647)[:])", "[2147483646]");
        assert::eq("list(range(3, 10, 3)[1:2])", "[6]");
    }

    /// Indexing an element whose `step * index` product leaves `i32`, even though the
    /// element itself is in range.
    #[test]
    fn test_at_near_i32_limits() {
        assert::eq(
            "range(-2000000000, 2000000000, 1000000)[3999]",
            "1999000000",
        );
        assert::eq("range(-2147483648, 2147483647, 3)[1000000000]", "852516352");
        assert::eq(
            "range(2000000000, -2000000000, -1000000)[3999]",
            "-1999000000",
        );
    }

    #[test]
    fn eq() {
        assert_eq!(range_stop(0), range(2, 1, 3));
    }

    #[test]
    fn test_range_exhaustive() {
        // The range implementation is fairly hairy. Lots of corner cases etc.
        // Especially around equality, length.
        // Therefore, generate ranges exhaustively over a very small range
        // and test lots of properties about them.
        let mut ranges = Vec::with_capacity(294);
        for start in -3..4 {
            for stop in -3..4 {
                for step in -3..3 {
                    let step = if step >= 0 { step + 1 } else { step };
                    ranges.push(range(start, stop, step))
                }
            }
        }
        assert_eq!(ranges.len(), 294); // Assert we don't accidentally take too long

        Heap::temp(|heap| {
            for x in &ranges {
                let x = heap.alloc_simple(*x);
                let full: Vec<Value> = x.iterate(heap).unwrap().collect();
                assert_eq!(x.length().unwrap(), full.len() as i32);
                for (i, v) in full.iter().enumerate() {
                    assert_eq!(x.at(heap.alloc(i).to_value(), heap).unwrap(), *v);
                }
            }

            // Takes 294^2 steps - but completes instantly
            for x in &ranges {
                for y in &ranges {
                    let x = heap.alloc_simple(*x);
                    let y = heap.alloc_simple(*y);
                    assert_eq!(
                        x == y,
                        Iterator::eq(x.iterate(heap).unwrap(), y.iterate(heap).unwrap())
                    )
                }
            }
        });
    }

    #[test]
    fn test_max_len() {
        assert::eq(
            &InlineInt::MAX.to_string(),
            &format!("len(range({}))", InlineInt::MAX),
        );
        assert::eq(
            &InlineInt::MAX.to_string(),
            &format!("len(range({}, -1))", InlineInt::MIN),
        );
    }

    #[test]
    fn test_length_spanning_full_i32_range() {
        // `stop - start` exceeds `i32::MAX` here, so the distance must be computed in
        // a wider type. The resulting length still fits in `i32`.
        assert_eq!(Some(4294968), range(i32::MIN, i32::MAX, 1000).len().ok());
        assert_eq!(Some(613566757), range(i32::MIN, i32::MAX, 7).len().ok());
        assert_eq!(Some(4294968), range(i32::MAX, i32::MIN, -1000).len().ok());
    }

    #[test]
    fn test_in_spanning_full_i32_range() {
        // `5 == -2147483648 + 7 * 306783379`, so it is a member.
        assert::is_true("5 in range(-2147483648, 2147483647, 7)");
        assert::is_true("6 not in range(-2147483648, 2147483647, 7)");
    }
}
