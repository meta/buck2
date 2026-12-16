/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::marker::PhantomData;

use derivative::Derivative;

use crate::api::invalidation_tracking::InvalidationSources;
use crate::api::key::Key;
use crate::core::graph::revision::Revision;
use crate::key::DiceKey;
use crate::value::MaybeValidDiceValue;

#[derive(Derivative)]
#[derivative(Debug)]
pub struct OpaqueValue<'d, K: Key> {
    pub(crate) derive_from_key: DiceKey,
    #[derivative(Debug = "ignore")]
    pub(crate) derive_from: &'d MaybeValidDiceValue,
    /// The [`Revision`] of `derive_from`'s value, `None` iff the value is transient.
    /// Recorded on the dep edge when this `OpaqueValue` is folded into the caller's deps.
    pub(crate) revision: Option<Revision>,
    pub(crate) invalidation_sources: InvalidationSources,
    ty: PhantomData<K>,
}

impl<'d, K> OpaqueValue<'d, K>
where
    K: Key,
{
    pub(crate) fn new(
        derive_from_key: DiceKey,
        derive_from: &'d MaybeValidDiceValue,
        revision: Option<Revision>,
        invalidation_sources: InvalidationSources,
    ) -> Self {
        Self {
            derive_from_key,
            derive_from,
            revision,
            invalidation_sources,
            ty: Default::default(),
        }
    }
}
