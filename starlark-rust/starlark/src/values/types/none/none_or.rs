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

use allocative::Allocative;
use dupe::Dupe;
use either::Either;

use crate as starlark;
use crate::any::ProvidesStaticType;
use crate::values::AllocFrozenValue;
use crate::values::AllocValue;
use crate::values::FrozenHeap;
use crate::values::Heap;
use crate::values::UnpackValue;
use crate::values::ValueOf;
use crate::values::none::NoneType;
use crate::values::type_expr::StarlarkTypeExpr;

/// The conversion from a value of `None | T`, and the allocation of one: a Rust [`Option`]
/// whose `None` is Starlark's.
///
/// It is not itself a type. Where a type is written, as in a
/// [`ValueOf`] or as the item type of a container, `None | T` is `Either<NoneType, T>`.
#[derive(
    Debug,
    Eq,
    PartialEq,
    Copy,
    Clone,
    Dupe,
    Allocative,
    ProvidesStaticType
)]
pub enum NoneOr<T> {
    /// Starlark `None`.
    None,
    /// Not `None`.
    Other(T),
}

impl<T> NoneOr<T> {
    /// Convert the [`NoneOr`] to a real Rust [`Option`].
    #[inline]
    pub fn into_option(self) -> Option<T> {
        match self {
            Self::None => None,
            Self::Other(x) => Some(x),
        }
    }

    /// Convert a Rust [`Option`] to a [`NoneOr`].
    #[inline]
    pub fn from_option(option: Option<T>) -> Self {
        match option {
            None => NoneOr::None,
            Some(x) => NoneOr::Other(x),
        }
    }

    /// Is the value a [`NoneOr::None`].
    pub fn is_none(&self) -> bool {
        matches!(self, NoneOr::None)
    }
}

impl<'v, T: UnpackValue<'v>> UnpackValue<'v> for NoneOr<T> {
    type Type = Either<NoneType, T::Type>;
    type Error = T::Error;

    #[inline]
    fn unpack(
        value: ValueOf<'v, Self::Type>,
        get: <Self::Type as StarlarkTypeExpr<'v>>::Get,
    ) -> Result<Self, Self::Error> {
        match get {
            Either::Left(_) => Ok(NoneOr::None),
            Either::Right(get) => {
                T::unpack(ValueOf::new_unchecked(value.to_value()), get).map(NoneOr::Other)
            }
        }
    }
}

impl<'v, T: AllocValue<'v>> AllocValue<'v> for NoneOr<T> {
    type Type = Either<NoneType, T::Type>;

    fn alloc_value(self, heap: Heap<'v>) -> ValueOf<'v, Self::Type> {
        match self {
            NoneOr::None => ValueOf::left(NoneType.alloc_value(heap)),
            NoneOr::Other(x) => ValueOf::right(x.alloc_value(heap)),
        }
    }
}

impl<'fv, T: AllocFrozenValue<'fv>> AllocFrozenValue<'fv> for NoneOr<T> {
    type Type = Either<NoneType, T::Type>;

    fn alloc_frozen_value(self, heap: FrozenHeap<'fv>) -> ValueOf<'fv, Self::Type> {
        match self {
            NoneOr::None => ValueOf::left(NoneType.alloc_frozen_value(heap)),
            NoneOr::Other(x) => ValueOf::right(x.alloc_frozen_value(heap)),
        }
    }
}
