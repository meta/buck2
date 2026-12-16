/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use buck2_interpreter::types::provider::callable::ProviderCallableLike;
use starlark::typing::Ty;
use starlark::typing::TyCallable;
use starlark::typing::TyStarlarkValue;
use starlark::typing::TyUser;
use starlark::typing::TyUserParams;
use starlark::values::StarlarkValue;
use starlark::values::typing::TypeInstanceId;

/// Type of the provider type that is called `name`, builtin or user. The typechecker tells it
/// from the type of another provider type by `type_instance_id`.
pub(crate) fn ty_provider_callable<'v, C: StarlarkValue<'v> + ProviderCallableLike>(
    name: &str,
    type_instance_id: TypeInstanceId,
    creator_func: TyCallable,
) -> buck2_error::Result<Ty> {
    Ok(Ty::user(TyUser::new(
        format!("type[{name}]"),
        TyStarlarkValue::new::<C::Type>(),
        type_instance_id,
        TyUserParams {
            callable: Some(creator_func),
            ..TyUserParams::default()
        },
    )?))
}
