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

//! Compile comprehensions.

use std::cell::Cell;

use crate::eval::bc::compiler::expr::write_n_exprs;
use crate::eval::bc::compiler::if_compiler::write_if_then;
use crate::eval::bc::compiler::stmt::write_for;
use crate::eval::bc::compiler::stmt::write_for_with_over;
use crate::eval::bc::instr_impl::InstrComprDictInsert;
use crate::eval::bc::instr_impl::InstrComprDictInsertSized;
use crate::eval::bc::instr_impl::InstrComprListAppend;
use crate::eval::bc::instr_impl::InstrDictNew;
use crate::eval::bc::instr_impl::InstrDictNewSized;
use crate::eval::bc::instr_impl::InstrListNew;
use crate::eval::bc::instr_impl::InstrListNewSized;
use crate::eval::bc::stack_ptr::BcSlotOut;
use crate::eval::bc::writer::BcWriter;
use crate::eval::compiler::compr::ClauseCompiled;
use crate::eval::compiler::compr::ComprCompiled;
use crate::eval::compiler::expr::MaybeNot;
use crate::eval::runtime::frame_span::FrameSpan;

impl<'f> ClauseCompiled<'f> {
    fn write_bc(
        &self,
        bc: &mut BcWriter<'f>,
        rem: &[ClauseCompiled<'f>],
        term: impl FnOnce(&mut BcWriter<'f>),
    ) {
        write_for(&self.over, &self.var, self.over.span, bc, |bc| {
            for c in &self.ifs {
                write_if_then(c, MaybeNot::Not, |bc| bc.write_continue(c.span), bc);
            }

            match rem.split_last() {
                Some((first, rem)) => {
                    first.write_bc(bc, rem, term);
                }
                None => {
                    term(bc);
                }
            }
        })
    }
}

impl<'f> ComprCompiled<'f> {
    /// After evaluation of comprehension like `[(x, z) for x in y for z in w]`,
    /// we can mark `y` as definitely assigned.
    pub(crate) fn mark_definitely_assigned_after(&self, bc: &mut BcWriter<'f>) {
        let clauses = self.clauses();
        // We know that first loop argument is executed, and we don't know anything else.
        clauses
            .split_last()
            .0
            .over
            .mark_definitely_assigned_after(bc);
    }

    pub(crate) fn write_bc(&self, span: FrameSpan<'f>, target: BcSlotOut, bc: &mut BcWriter<'f>) {
        bc.alloc_slot(|temp, bc| {
            match self {
                ComprCompiled::List(expr, clauses) => {
                    let append = |bc: &mut BcWriter<'f>| {
                        expr.write_bc_cb(bc, |expr_slot, bc| {
                            bc.write_instr::<InstrComprListAppend>(
                                expr.span,
                                (temp.to_in(), expr_slot),
                            )
                        });
                    };
                    let (first, rem) = clauses.split_last();
                    if rem.is_empty() && first.ifs.is_empty() {
                        // One item per item iterated over.
                        write_for_with_over(
                            &first.over,
                            &first.var,
                            first.over.span,
                            bc,
                            |over, bc| {
                                bc.write_instr::<InstrListNewSized>(span, (over, temp.to_out()))
                            },
                            append,
                        );
                    } else {
                        bc.write_instr::<InstrListNew>(span, temp.to_out());
                        first.write_bc(bc, rem, append);
                    }
                }
                ComprCompiled::Dict(k_v, clauses) => {
                    let (k, v) = &**k_v;
                    let insert = |bc: &mut BcWriter<'f>| {
                        write_n_exprs([k, v], bc, |[k_slot, v_slot], bc| {
                            bc.write_instr::<InstrComprDictInsert>(
                                k.span,
                                (temp.to_in(), k_slot, v_slot),
                            );
                        });
                    };
                    let (first, rem) = clauses.split_last();
                    if rem.is_empty() && first.ifs.is_empty() {
                        // One entry at most per item iterated over.
                        write_for_with_over(
                            &first.over,
                            &first.var,
                            first.over.span,
                            bc,
                            |over, bc| {
                                bc.write_instr::<InstrDictNewSized>(span, (over, temp.to_out()))
                            },
                            insert,
                        );
                    } else if rem.is_empty() {
                        // An `if` can skip items: the first entry makes the room.
                        let over_slot = Cell::new(None);
                        write_for_with_over(
                            &first.over,
                            &first.var,
                            first.over.span,
                            bc,
                            |over, bc| {
                                over_slot.set(Some(over));
                                bc.write_instr::<InstrDictNew>(span, temp.to_out())
                            },
                            |bc| {
                                for c in &first.ifs {
                                    write_if_then(
                                        c,
                                        MaybeNot::Not,
                                        |bc| bc.write_continue(c.span),
                                        bc,
                                    );
                                }
                                let over = over_slot.get().unwrap();
                                write_n_exprs([k, v], bc, |[k_slot, v_slot], bc| {
                                    bc.write_instr::<InstrComprDictInsertSized>(
                                        k.span,
                                        (temp.to_in(), over, k_slot, v_slot),
                                    );
                                });
                            },
                        );
                    } else {
                        bc.write_instr::<InstrDictNew>(span, temp.to_out());
                        first.write_bc(bc, rem, insert);
                    }
                }
            };
            bc.write_mov(span, temp.to_in(), target);
        });
    }
}
