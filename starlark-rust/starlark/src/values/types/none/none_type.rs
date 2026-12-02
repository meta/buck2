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

use std::convert::Infallible;
use std::hash::Hasher;

use allocative::Allocative;
use derive_more::Display;
use dupe::Dupe;
use serde::Serialize;
use serde::Serializer;
use starlark_derive::StarlarkPagable;
use starlark_derive::starlark_value;

use crate as starlark;
use crate::any::ProvidesStaticType;
use crate::collections::StarlarkHashValue;
use crate::collections::StarlarkHasher;
use crate::private::Private;
use crate::static_starlark_value;
use crate::typing::Ty;
use crate::values::AllocFrozenValue;
use crate::values::AllocValue;
use crate::values::FrozenHeap;
use crate::values::Heap;
use crate::values::StarlarkValue;
use crate::values::UnpackValue;
use crate::values::Value;
use crate::values::ValueOf;
use crate::values::ValueTyped;

/// Define the None type, use [`NoneType`] in Rust.
#[derive(
    Debug,
    Clone,
    Dupe,
    ProvidesStaticType,
    Display,
    Allocative,
    StarlarkPagable
)]
#[display("None")]
pub struct NoneType;

impl NoneType {
    /// The result of `type(None)`.
    pub const TYPE: &'static str = "NoneType";
}

// Define the NoneType type
// `alloc = by_hand`: there is one `None`, `VALUE_NONE`, and no other is allocated.
#[starlark_value(type = NoneType::TYPE, alloc = by_hand)]
impl<'v> StarlarkValue<'v> for NoneType {
    type Get = ValueTyped<'v, NoneType>;

    // A value is tested by comparing it with the one `None`, as `Value::is_none` does,
    // without reading it.
    #[inline(always)]
    fn get(value: Value<'v>) -> Option<Self::Get> {
        value.is_none().then(|| VALUE_NONE.at())
    }

    fn get_typed(this: ValueTyped<'v, Self>) -> ValueTyped<'v, NoneType> {
        this
    }

    fn is_special(_: Private) -> bool
    where
        Self: Sized,
    {
        true
    }

    fn to_bool(_this: &Self) -> bool {
        false
    }
    fn write_hash(_this: &Self, hasher: &mut StarlarkHasher) {
        // just took the result of hash(None) in macos python 2.7.10 interpreter.
        hasher.write_u64(9_223_380_832_852_120_682);
    }

    fn get_hash(_this: &Self, _private: Private) -> crate::Result<StarlarkHashValue> {
        // Just a random number.
        Ok(StarlarkHashValue::new_unchecked(0xf9c2263d))
    }

    fn get_type_starlark_repr() -> Ty {
        Ty::none()
    }

    fn eval_type(_this: &Self) -> Option<Ty> {
        Some(Ty::none())
    }
}

impl<'v> ValueOf<'v, NoneType> {
    /// `None`, which is a static.
    #[inline]
    pub(crate) fn new_none() -> Self {
        ValueOf::from_representation(VALUE_NONE.at())
    }
}

impl<'v> AllocValue<'v> for NoneType {
    type Type = NoneType;

    #[inline]
    fn alloc_value(self, _heap: Heap<'v>) -> ValueOf<'v, Self::Type> {
        ValueOf::new_none()
    }
}

impl Serialize for NoneType {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_none()
    }
}

static_starlark_value!(pub(crate) VALUE_NONE: NoneType = NoneType);

impl<'fv> AllocFrozenValue<'fv> for NoneType {
    type Type = NoneType;

    #[inline]
    fn alloc_frozen_value(self, _heap: FrozenHeap<'fv>) -> ValueOf<'fv, Self::Type> {
        ValueOf::new_none()
    }
}

impl<'v> UnpackValue<'v> for NoneType {
    type Type = NoneType;
    type Error = Infallible;

    #[inline]
    fn unpack(
        _value: ValueOf<'v, NoneType>,
        _get: ValueTyped<'v, NoneType>,
    ) -> Result<Self, Infallible> {
        Ok(NoneType)
    }
}
