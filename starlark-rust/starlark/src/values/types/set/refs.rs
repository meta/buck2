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

use std::cell::Ref;
use std::cell::RefMut;

use dupe::Dupe;
use either::Either;

use super::value::SetData;
use crate::values::Value;

/// A set, borrowed: it cannot be changed while this is alive. What is public borrows a set
/// inside [`StarlarkSet`](crate::values::set::StarlarkSet)'s methods and iterators.
pub(crate) struct SetRef<'v> {
    pub(crate) aref: Either<Ref<'v, SetData<'v>>, &'v SetData<'v>>,
}

impl<'v> Clone for SetRef<'v> {
    fn clone(&self) -> Self {
        match &self.aref {
            Either::Left(x) => SetRef {
                aref: Either::Left(Ref::clone(x)),
            },
            Either::Right(x) => SetRef {
                aref: Either::Right(*x),
            },
        }
    }
}

impl<'v> SetRef<'v> {
    /// Iterate through the values in the set.
    pub(crate) fn iter<'a>(&'a self) -> impl ExactSizeIterator<Item = Value<'v>> + 'a {
        self.aref.iter()
    }
}

impl<'v> Dupe for SetRef<'v> {}

/// A set, borrowed to change it: reading the set while this is alive panics, so the crate
/// holds it across nothing that could.
pub(crate) struct SetMut<'v> {
    pub(crate) aref: RefMut<'v, SetData<'v>>,
}
