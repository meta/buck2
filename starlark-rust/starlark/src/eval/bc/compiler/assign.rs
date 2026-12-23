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

//! Compile assignment lhs.

use crate::collections::symbol::symbol::Symbol;
use crate::eval::bc::compiler::expr::write_n_exprs;
use crate::eval::bc::instr_impl::InstrSetArrayIndex;
use crate::eval::bc::instr_impl::InstrSetObjectField;
use crate::eval::bc::instr_impl::InstrStoreModuleAndExport;
use crate::eval::bc::instr_impl::InstrUnpack;
use crate::eval::bc::stack_ptr::BcSlotIn;
use crate::eval::bc::stack_ptr::BcSlotOut;
use crate::eval::bc::writer::BcWriter;
use crate::eval::compiler::span::IrSpanned;
use crate::eval::compiler::stmt::AssignCompiledValue;
use crate::eval::runtime::slots::LocalSlotId;

impl<'f> AssignCompiledValue<'f> {
    /// After evaluation of `(x, y[z]) = ...`, variables `x`, `y` and `z` as definitely assigned.
    pub(crate) fn mark_definitely_assigned_after(&self, bc: &mut BcWriter<'f>) {
        match self {
            AssignCompiledValue::Dot(object, field) => {
                object.mark_definitely_assigned_after(bc);
                let _ = field;
            }
            AssignCompiledValue::Module(..) => {}
            AssignCompiledValue::Index(array, index) => {
                array.mark_definitely_assigned_after(bc);
                index.mark_definitely_assigned_after(bc);
            }
            AssignCompiledValue::LocalCaptured(_slot) => {}
            AssignCompiledValue::Local(slot) => {
                bc.mark_definitely_assigned(*slot);
            }
            AssignCompiledValue::Tuple(xs) => {
                for x in xs {
                    x.mark_definitely_assigned_after(bc);
                }
            }
        }
    }
}

impl<'f> AssignCompiledValue<'f> {
    pub(crate) fn may_touch_local(&self, local: LocalSlotId) -> bool {
        match self {
            AssignCompiledValue::Dot(..) | AssignCompiledValue::Index(..) => true,
            AssignCompiledValue::Tuple(xs) => xs.iter().any(|x| x.may_touch_local(local)),
            AssignCompiledValue::Local(slot) => *slot == local,
            AssignCompiledValue::LocalCaptured(..) | AssignCompiledValue::Module(..) => false,
        }
    }
}

impl<'f> IrSpanned<'f, AssignCompiledValue<'f>> {
    pub(crate) fn write_bc(&self, value: BcSlotIn, bc: &mut BcWriter<'f>) {
        let span = self.span;
        match self.node {
            AssignCompiledValue::Dot(ref object, ref field) => {
                object.write_bc_cb(bc, |object, bc| {
                    let symbol = Symbol::new(field.as_str());
                    bc.write_instr::<InstrSetObjectField>(span, (value, object, symbol));
                });
            }
            AssignCompiledValue::Index(ref array, ref index) => {
                write_n_exprs([array, index], bc, |[array, index], bc| {
                    bc.write_instr::<InstrSetArrayIndex>(span, (value, array, index));
                });
            }
            AssignCompiledValue::Tuple(ref xs) => {
                let mut direct: Vec<Option<LocalSlotId>> = Vec::with_capacity(xs.len());
                for (i, x) in xs.iter().enumerate() {
                    let local = x.as_local_non_captured().filter(|local| {
                        xs[..i]
                            .iter()
                            .zip(&direct)
                            .all(|(earlier, d)| d.is_some() || !earlier.may_touch_local(*local))
                    });
                    direct.push(local);
                }
                let temps = direct.iter().filter(|d| d.is_none()).count() as u32;
                bc.alloc_slots(temps, |slots, bc| {
                    let mut temp = slots.iter();
                    let args: Vec<BcSlotOut> = direct
                        .iter()
                        .map(|d| match d {
                            Some(local) => local.to_bc_slot().to_out(),
                            None => temp.next().unwrap().to_out(),
                        })
                        .collect();
                    let args = bc.heap.alloc_any_array_value(&args);
                    bc.write_instr::<InstrUnpack>(span, (value, args));

                    let mut temp = slots.iter();
                    for (x, d) in xs.iter().zip(&direct) {
                        if d.is_none() {
                            x.write_bc(temp.next().unwrap().to_in(), bc);
                        }
                    }
                });
            }
            AssignCompiledValue::Local(slot) => {
                bc.write_mov(span, value, slot.to_bc_slot().to_out());
            }
            AssignCompiledValue::LocalCaptured(slot) => {
                bc.write_store_local_captured(span, value, slot);
            }
            AssignCompiledValue::Module(slot, ref name) => {
                bc.write_instr::<InstrStoreModuleAndExport>(span, (value, slot, name.clone()));
            }
        }
    }
}
