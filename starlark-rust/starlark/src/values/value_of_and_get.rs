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

//! `ValueOfAndGet`: a handle together with what its type read the value as.

use std::fmt;
use std::fmt::Debug;
use std::fmt::Formatter;

use crate::values::StarlarkType;
use crate::values::StarlarkValue;
use crate::values::Value;
use crate::values::ValueOf;
use crate::values::ValueTyped;
use crate::values::type_expr::StarlarkTypeExpr;
use crate::values::type_expr::StarlarkTypeExprStable;

/// A value of the type `T` together with what `T` read it as: the handle to the value, and the
/// [`Get`](StarlarkTypeExpr::Get) that [`T::get`](StarlarkTypeExpr::get) gave for that same
/// value.
///
/// It is what a conversion converts from:
/// [`UnpackValue::unpack`](crate::values::UnpackValue::unpack).
///
/// The two are of one value, whoever made the `ValueOfAndGet`. One is made by testing a value
/// ([`new`](Self::new)), by reading a handle again ([`of_handle`](Self::of_handle),
/// [`try_of_handle`](Self::try_of_handle)), from a typed representation
/// ([`from_representation`](Self::from_representation)), or out of another: the side of a union
/// ([`split`](ValueOfAndGet::split)) and the items of a Rust tuple
/// ([`items`](ValueOfAndGet::items)) are `ValueOfAndGet`s of their types. Nothing takes a handle
/// and a read from two places.
pub struct ValueOfAndGet<'v, T: StarlarkTypeExpr<'v>> {
    handle: ValueOf<'v, T>,
    get: T::Get,
}

impl<'v, T: StarlarkTypeExpr<'v>> ValueOfAndGet<'v, T> {
    /// `value` read as a `T`, if it is one.
    #[inline(always)] // A step of a conversion: see `unpack_then`.
    pub fn new(value: Value<'v>) -> Option<Self> {
        let get = T::get(value);
        #[cfg(debug_assertions)]
        crate::values::unpack::check_matches_agreement::<T>(value, get.is_some());
        get.map(|get| ValueOfAndGet {
            handle: ValueOf::new_unchecked(value),
            get,
        })
    }

    /// `value` with `get`, which the caller knows to be what `T::get` gives for `value`. So
    /// `value` is a `T`, as for [`ValueOf::new_unchecked`].
    #[inline(always)]
    pub(crate) fn new_unchecked(value: Value<'v>, get: T::Get) -> Self {
        ValueOfAndGet {
            handle: ValueOf::new_unchecked(value),
            get,
        }
    }

    /// The value of `handle` read again, for a `T` whose check cannot be invalidated
    /// ([`StarlarkTypeExprStable`]).
    #[inline]
    pub fn of_handle(handle: ValueOf<'v, T>) -> Self
    where
        T: StarlarkTypeExprStable<'v>,
    {
        ValueOfAndGet {
            handle,
            get: handle.get(),
        }
    }

    /// The value of `handle` read again, which fails as [`ValueOf::try_get`] does.
    #[inline]
    pub fn try_of_handle(handle: ValueOf<'v, T>) -> crate::Result<Self> {
        Ok(ValueOfAndGet {
            handle,
            get: handle.try_get()?,
        })
    }

    /// The handle to the value.
    #[inline(always)]
    pub fn handle(&self) -> ValueOf<'v, T> {
        self.handle
    }

    /// What `T` read the value as.
    #[inline(always)]
    pub fn get(self) -> T::Get {
        self.get
    }
}

impl<'v, T: StarlarkType<'v>> ValueOfAndGet<'v, T> {
    /// A typed value of a representation of `T`, with what `T` reads a value of that
    /// representation as. Nothing is tested.
    #[inline(always)]
    pub fn from_representation<R>(value: ValueTyped<'v, R>) -> Self
    where
        R: StarlarkValue<'v, Type = T>,
    {
        ValueOfAndGet {
            handle: ValueOf::from_representation(value),
            // What `T::get` gives for this value: that is what `get_typed` is.
            get: R::get_typed(value),
        }
    }
}

/// A typed value of a type with one representation is what the type reads its value as.
impl<'v, T: StarlarkValue<'v, Type = T> + StarlarkType<'v>> From<ValueTyped<'v, T>>
    for ValueOfAndGet<'v, T>
{
    #[inline(always)]
    fn from(value: ValueTyped<'v, T>) -> Self {
        Self::from_representation(value)
    }
}

impl<'v, T: StarlarkTypeExpr<'v, Get: Clone>> Clone for ValueOfAndGet<'v, T> {
    #[inline]
    fn clone(&self) -> Self {
        ValueOfAndGet {
            handle: self.handle,
            get: self.get.clone(),
        }
    }
}

impl<'v, T: StarlarkTypeExpr<'v, Get: Copy>> Copy for ValueOfAndGet<'v, T> {}

impl<'v, T: StarlarkTypeExpr<'v>> Debug for ValueOfAndGet<'v, T> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_tuple("ValueOfAndGet")
            .field(&self.handle.to_value())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use either::Either;

    use crate::values::Heap;
    use crate::values::ValueOfAndGet;
    use crate::values::int::IntView;
    use crate::values::string::StarlarkStr;

    /// The side of a union and the items of a tuple are those values, each with its read.
    #[test]
    fn test_parts() {
        Heap::temp(|heap| {
            let one = heap.alloc(1i32).to_value();
            let x = heap.alloc("x").to_value();
            let tuple = heap.alloc((one, x)).to_value();

            let read =
                ValueOfAndGet::<(Either<StarlarkStr, IntView>, StarlarkStr)>::new(tuple).unwrap();
            assert!(read.handle().to_value().ptr_eq(tuple));
            let (first, second) = read.items();
            assert!(second.handle().to_value().ptr_eq(x));
            assert_eq!("x", second.get().as_str());
            let Either::Right(int) = first.split() else {
                panic!("an int is the right side");
            };
            assert!(int.handle().to_value().ptr_eq(one));
            assert_eq!(1, int.get().to_integer::<i32>().unwrap());

            assert!(ValueOfAndGet::<(StarlarkStr, StarlarkStr)>::new(tuple).is_none());
        });
    }
}
