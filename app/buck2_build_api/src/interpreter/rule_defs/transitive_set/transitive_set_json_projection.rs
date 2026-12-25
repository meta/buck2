/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::fmt;
use std::fmt::Display;
use std::iter;

use allocative::Allocative;
use buck2_error::BuckErrorOptionContext;
use buck2_hash::BuckMutSet;
use display_container::display_pair;
use display_container::fmt_container;
use display_container::iter_display_chain;
use starlark::any::ProvidesStaticType;
use starlark::values::Freeze;
use starlark::values::Heap;
use starlark::values::NoSerialize;
use starlark::values::StarlarkPagable;
use starlark::values::StarlarkValue;
use starlark::values::StringValue;
use starlark::values::Trace;
use starlark::values::Value;
use starlark::values::ValueTyped;
use starlark::values::starlark_value;

use crate::artifact_groups::TransitiveSetProjectionKey;
use crate::artifact_groups::TransitiveSetProjectionWrapper;
use crate::interpreter::rule_defs::transitive_set::TransitiveSet;
use crate::interpreter::rule_defs::transitive_set::traversal::TransitiveSetOrdering;
use crate::interpreter::rule_defs::transitive_set::traversal::TransitiveSetProjectionTraversal;

/// TransitiveSetJsonProjection is the starlark value returned from the starlark method `transitive_set.project_as_json()`
///
/// The projected values are all stored on the TransitiveSet itself and this value will reference back to that. The main
/// point of this object is to provide a distinct value that the write_json implementation understands so that the value
/// can be passed to that.
#[derive(
    Debug,
    Clone,
    Trace,
    Freeze,
    ProvidesStaticType,
    Allocative,
    StarlarkPagable
)]
#[derive(NoSerialize)] // TODO we should probably have a serialization for transitive set
#[repr(C)]
pub struct TransitiveSetJsonProjection<'v> {
    pub(super) transitive_set: ValueTyped<'v, TransitiveSet<'v>>,

    /// The index of the projection. Once transitive sets are defined, their projections never
    /// change, so we can afford to just store the index here.
    pub projection: usize,

    /// The ordering to use when traversing the projection.
    #[freeze(identity)]
    pub ordering: TransitiveSetOrdering,
}

impl<'v> Display for TransitiveSetJsonProjection<'v> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let projection_name = self.projection_name().unwrap_or("<invalid projection>");
        fmt_container(
            f,
            "TransitiveSetProjection(",
            ")",
            iter_display_chain(
                iter::once(projection_name),
                iter::once(display_pair("TransitiveSet", "=", &self.transitive_set)),
            ),
        )
    }
}

impl<'v> TransitiveSetJsonProjection<'v> {
    fn projection_name(&self) -> buck2_error::Result<&'v str> {
        self.transitive_set
            .as_ref()
            .projection_name(self.projection)
    }

    /// The exact node and projection index, independent of traversal order.
    pub fn mapped_projection_key(&self) -> TransitiveSetProjectionKey {
        self.transitive_set
            .as_ref()
            .get_projection_key(self.projection)
    }

    pub(crate) fn to_projection_key_wrapper(
        &self,
    ) -> buck2_error::Result<TransitiveSetProjectionWrapper> {
        let set = self.transitive_set.as_ref();

        Ok(TransitiveSetProjectionWrapper::new(
            self.mapped_projection_key(),
            set.projection_path_resolution_may_require_artifact_value
                .get(self.projection)?,
            set.projection_is_eligible_for_dedupe.get(self.projection)?,
        ))
    }
}

impl<'v> TransitiveSetJsonProjection<'v> {
    /// Every node's projected value. Consumes the whole set.
    pub fn collect_values(&self) -> buck2_error::Result<Vec<Value<'v>>> {
        let set = self.transitive_set.as_ref();
        set.collect_projection_values(self.ordering, self.projection)
    }

    /// Visits the union of the roots' projected node values, without regard to traversal order.
    /// A node reached from several roots is visited once for each distinct projection index.
    pub fn visit_unique_values(
        roots: &[ValueTyped<'v, Self>],
        mut visit: impl FnMut(Value<'v>) -> buck2_error::Result<()>,
    ) -> buck2_error::Result<()> {
        let mut seen = BuckMutSet::default();
        let mut stack = Vec::new();
        for root in roots {
            let root = root.as_ref();
            let projection = root.projection;
            let set = root.transitive_set.as_ref();
            if !seen.insert((set.key(), projection)) {
                continue;
            }
            set.prefetch_children()?;
            stack.push(set);
            while let Some(set) = stack.pop() {
                if let Some(value) = set.get_projection_value(projection)? {
                    visit(value)?;
                }
                for &child in set.children.read()?.iter().rev() {
                    let child = TransitiveSet::from_value(child)
                        .internal_error("Invalid transitive-set child")?;
                    if seen.insert((child.key(), projection)) {
                        stack.push(child);
                    }
                }
            }
        }
        Ok(())
    }
}

starlark_complex_value!(pub TransitiveSetJsonProjection);

#[starlark_value(type = "TransitiveSetJsonProjection")]
impl<'v> StarlarkValue<'v> for TransitiveSetJsonProjection<'v> {
    #[starlark(method)]
    fn traverse(
        this: ValueTyped<'v, TransitiveSetJsonProjection<'v>>,
        heap: Heap<'v>,
    ) -> starlark::Result<Value<'v>> {
        Ok(heap
            .alloc(TransitiveSetProjectionTraversal {
                transitive_set: this.transitive_set,
                projection: this.projection,
                ordering: this.ordering,
            })
            .to_value())
    }

    #[starlark(attribute)]
    fn projection_name(
        this: ValueTyped<'v, TransitiveSetJsonProjection<'v>>,
        heap: Heap<'v>,
    ) -> starlark::Result<StringValue<'v>> {
        Ok(heap.alloc(this.projection_name()?))
    }

    #[starlark(attribute)]
    fn transitive_set(
        this: ValueTyped<'v, TransitiveSetJsonProjection<'v>>,
    ) -> starlark::Result<ValueTyped<'v, TransitiveSet<'v>>> {
        Ok(this.transitive_set)
    }
}
