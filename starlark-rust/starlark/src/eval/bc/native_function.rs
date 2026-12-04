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
use starlark_syntax::internal_error;

use crate::eval::Arguments;
use crate::eval::Evaluator;
use crate::pagable::StarlarkDeserialize;
use crate::pagable::StarlarkDeserializeContext;
use crate::pagable::StarlarkSerialize;
use crate::pagable::StarlarkSerializeContext;
use crate::pagable::starlark_deserialize_context::deserialize_for_inspection;
use crate::values::Value;
use crate::values::function::NativeFunc;
use crate::values::function::NativeFunction;
use crate::values::types::type_object::CallableTypeObject;

/// What a call of a constant runs, if that is native code: a native function, or a type object
/// that is called as its type's constructor. Optimized for bytecode execution, and at the brand
/// of the bytecode.
#[derive(Copy, Clone, Dupe, Allocative)]
pub(crate) struct BcNativeFunction<'v> {
    /// The value that is called.
    fun: Value<'v>,
    /// Copy function here from `fun` to avoid extra dereference when calling.
    #[allocative(skip)]
    imp: &'v NativeFunc<'v>,
}

// Only the value is on the wire; `imp` is recomputed from `fun` on
// deserialize via `BcNativeFunction::new`.
impl<'v> StarlarkSerialize for BcNativeFunction<'v> {
    fn starlark_serialize(&self, ctx: &mut dyn StarlarkSerializeContext) -> crate::Result<()> {
        self.fun.starlark_serialize(ctx)
    }
}

impl<'v> StarlarkDeserialize<'v> for BcNativeFunction<'v> {
    fn starlark_deserialize(
        ctx: &mut dyn StarlarkDeserializeContext<'_, 'v>,
    ) -> crate::Result<Self> {
        let fun: Value<'v> = deserialize_for_inspection(ctx)?;
        BcNativeFunction::new(fun).ok_or_else(|| {
            internal_error!(
                "The callee of a native call was paged out, and `{}` is read back",
                fun.get_type()
            )
        })
    }
}

impl<'v> BcNativeFunction<'v> {
    /// `fun` as native code to call; `None` if calling it runs none.
    pub(crate) fn new(fun: Value<'v>) -> Option<BcNativeFunction<'v>> {
        let imp = if let Some(function) = fun.downcast_ref::<NativeFunction>() {
            &function.function
        } else if let Some(object) = fun.downcast_ref::<CallableTypeObject>() {
            object.constructor()
        } else {
            return None;
        };
        Some(BcNativeFunction { fun, imp })
    }

    #[inline]
    pub(crate) fn to_value(&self) -> Value<'v> {
        self.fun
    }

    #[inline]
    pub(crate) fn invoke(
        &self,
        args: &Arguments<'v, '_>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> crate::Result<Value<'v>> {
        self.imp.invoke(eval, args)
    }
}
