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

use crate::eval::bc::bytecode::Bc;
use crate::eval::bc::compiler::if_compiler::write_if_else;
use crate::eval::bc::compiler::if_compiler::write_if_then;
use crate::eval::bc::instr_impl::InstrCheckType;
use crate::eval::bc::instr_impl::InstrPossibleGc;
use crate::eval::bc::instr_impl::InstrReturn;
use crate::eval::bc::instr_impl::InstrReturnCheckType;
use crate::eval::bc::instr_impl::InstrReturnConst;
use crate::eval::bc::stack_ptr::BcSlotIn;
use crate::eval::bc::writer::BcWriter;
use crate::eval::compiler::expr::ExprCompiled;
use crate::eval::compiler::expr::MaybeNot;
use crate::eval::compiler::span::IrSpanned;
use crate::eval::compiler::stmt::AssignCompiledValue;
use crate::eval::compiler::stmt::StmtCompileContext;
use crate::eval::compiler::stmt::StmtCompiled;
use crate::eval::compiler::stmt::StmtsCompiled;
use crate::eval::runtime::frame_span::FrameSpan;
use crate::eval::runtime::slots::LocalSlotId;
use crate::values::FrozenHeap;
use crate::values::StringValue;
use crate::values::Value;
use crate::values::typing::type_compiled::compiled::TypeCompiled;

pub(crate) fn write_for<'f>(
    over: &IrSpanned<'f, ExprCompiled<'f>>,
    var: &IrSpanned<'f, AssignCompiledValue<'f>>,
    span: FrameSpan<'f>,
    bc: &mut BcWriter<'f>,
    body: impl FnOnce(&mut BcWriter<'f>),
) {
    write_for_with_over(over, var, span, bc, |_, _| {}, body)
}

/// A `for` loop. `before_loop` writes what runs once `over` is evaluated, in the slot it is
/// given, and before the iteration starts.
pub(crate) fn write_for_with_over<'f>(
    over: &IrSpanned<'f, ExprCompiled<'f>>,
    var: &IrSpanned<'f, AssignCompiledValue<'f>>,
    span: FrameSpan<'f>,
    bc: &mut BcWriter<'f>,
    before_loop: impl FnOnce(BcSlotIn, &mut BcWriter<'f>),
    body: impl FnOnce(&mut BcWriter<'f>),
) {
    let definitely_assigned = bc.save_definitely_assigned();

    over.write_bc_cb(bc, |over, bc| {
        before_loop(over, bc);
        if let Some(var) = var.as_local_non_captured() {
            // Typical case: `for x in ...: ...`,
            // compile loop assignment directly to a local variable.
            bc.write_for(over, var.to_bc_slot().to_out(), span, |bc| {
                bc.mark_definitely_assigned(var);
                body(bc);
            })
        } else if let AssignCompiledValue::Tuple(targets) = &var.node
            && let [first, second] = targets.as_slice()
        {
            let first_local = first.as_local_non_captured();
            let second_local = second
                .as_local_non_captured()
                .filter(|local| first_local.is_some() || !first.may_touch_local(*local));
            let temps = first_local.is_none() as u32 + second_local.is_none() as u32;
            bc.alloc_slots(temps, |slots, bc| {
                let mut temp = slots.iter();
                let mut slot = |local: Option<LocalSlotId>| match local {
                    Some(local) => local.to_bc_slot(),
                    None => temp.next().unwrap(),
                };
                let first_slot = slot(first_local);
                let second_slot = slot(second_local);
                bc.write_for_pair(
                    over,
                    [first_slot.to_out(), second_slot.to_out()],
                    var.span,
                    span,
                    |bc| {
                        if first_local.is_none() {
                            first.write_bc(first_slot.to_in(), bc);
                        }
                        if second_local.is_none() {
                            second.write_bc(second_slot.to_in(), bc);
                        }
                        var.mark_definitely_assigned_after(bc);
                        body(bc);
                    },
                )
            })
        } else {
            // General case, e. g. `for (x, y[0]) in ...: ...`,
            // compile loop assignment to a temporary variable,
            // and reassign it in the loop body.
            bc.alloc_slot(|var_slot, bc| {
                bc.write_for(over, var_slot.to_out(), span, |bc| {
                    var.write_bc(var_slot.to_in(), bc);
                    var.mark_definitely_assigned_after(bc);
                    body(bc);
                })
            })
        }
    });

    bc.restore_definitely_assigned(definitely_assigned);
}

impl<'f> StmtsCompiled<'f> {
    pub(crate) fn write_bc(&self, compiler: &StmtCompileContext<'f>, bc: &mut BcWriter<'f>) {
        for stmt in self.stmts() {
            stmt.write_bc(compiler, bc);
        }
    }
}

impl<'f> StmtCompiled<'f> {
    /// Mark local variables are definitely assigned after this statement executed.
    pub(crate) fn mark_definitely_assigned_after(&self, bc: &mut BcWriter<'f>) {
        match self {
            StmtCompiled::PossibleGc => {}
            StmtCompiled::Return(e) => {
                // `e` is definitely assigned after `return` statement,
                // but no code is executed after `return`, so marking would be useless.
                let _ = e;
            }
            StmtCompiled::Expr(e) => e.mark_definitely_assigned_after(bc),
            StmtCompiled::Assign(lhs, ty, rhs) => {
                lhs.mark_definitely_assigned_after(bc);
                rhs.mark_definitely_assigned_after(bc);
                // We might have evaluate types turned off
                let _ = ty;
            }
            StmtCompiled::AssignModify(lhs, _op, rhs) => {
                rhs.mark_definitely_assigned_after(bc);
                lhs.mark_definitely_assigned_after(bc);
            }
            StmtCompiled::If(cond_t_f) => {
                let (cond, t, f) = &**cond_t_f;
                cond.mark_definitely_assigned_after(bc);
                // We could merge `t` and `f` definitely assigned, e. g.
                // ```
                // if cond:
                //   x = 1
                // else:
                //   x = 2
                // ```
                // we could mark `x` as definitely assigned.
                let _ = (t, f);
            }
            StmtCompiled::For(var_over_body) => {
                let (_var, over, _body) = &**var_over_body;
                over.mark_definitely_assigned_after(bc);
            }
            StmtCompiled::Break => {}
            StmtCompiled::Continue => {}
        }
    }

    /// If statement is `return x`, return `x`.
    pub(crate) fn as_return(&self) -> Option<&IrSpanned<'f, ExprCompiled<'f>>> {
        match self {
            StmtCompiled::Return(e) => Some(e),
            _ => None,
        }
    }
}

impl<'f> IrSpanned<'f, StmtCompiled<'f>> {
    fn write_bc(&self, compiler: &StmtCompileContext<'f>, bc: &mut BcWriter<'f>) {
        bc.mark_before_stmt(self.span);
        self.write_bc_inner(compiler, bc);
        self.mark_definitely_assigned_after(bc);
    }

    fn write_if_then(
        compiler: &StmtCompileContext<'f>,
        bc: &mut BcWriter<'f>,
        c: &IrSpanned<'f, ExprCompiled<'f>>,
        maybe_not: MaybeNot,
        t: &dyn Fn(&StmtCompileContext<'f>, &mut BcWriter<'f>),
    ) {
        write_if_then(
            c,
            maybe_not,
            |bc| {
                t(compiler, bc);
            },
            bc,
        );
    }

    fn write_if_else(
        c: &IrSpanned<'f, ExprCompiled<'f>>,
        t: &StmtsCompiled<'f>,
        f: &StmtsCompiled<'f>,
        compiler: &StmtCompileContext<'f>,
        bc: &mut BcWriter<'f>,
    ) {
        assert!(!t.is_empty() || !f.is_empty());
        if f.is_empty() {
            Self::write_if_then(compiler, bc, c, MaybeNot::Id, &|compiler, bc| {
                t.write_bc(compiler, bc)
            });
        } else if t.is_empty() {
            Self::write_if_then(compiler, bc, c, MaybeNot::Not, &|compiler, bc| {
                f.write_bc(compiler, bc)
            });
        } else {
            write_if_else(
                c,
                |bc| t.write_bc(compiler, bc),
                |bc| f.write_bc(compiler, bc),
                bc,
            );
        }
    }

    fn write_return(
        span: FrameSpan<'f>,
        expr: &IrSpanned<'f, ExprCompiled<'f>>,
        compiler: &StmtCompileContext<'f>,
        bc: &mut BcWriter<'f>,
    ) {
        bc.write_iter_stop(span);
        if let Some(return_type) = compiler.return_type {
            expr.write_bc_cb(bc, |slot, bc| {
                bc.write_instr::<InstrReturnCheckType>(span, (slot, return_type));
            });
        } else if let Some(value) = expr.as_value() {
            bc.write_instr::<InstrReturnConst>(span, value);
        } else {
            expr.write_bc_cb(bc, |slot, bc| {
                bc.write_instr::<InstrReturn>(span, slot);
            });
        }
    }

    fn write_bc_inner(&self, compiler: &StmtCompileContext<'f>, bc: &mut BcWriter<'f>) {
        let span = self.span;
        match &self.node {
            StmtCompiled::PossibleGc => bc.write_instr::<InstrPossibleGc>(span, ()),
            StmtCompiled::Return(expr) => Self::write_return(span, expr, compiler, bc),
            StmtCompiled::Expr(expr) => {
                expr.write_bc_for_effect(bc);
            }
            StmtCompiled::Assign(lhs, ty, rhs) => {
                fn check_type<'f>(
                    ty: &Option<IrSpanned<'f, TypeCompiled<'f>>>,
                    slot_expr: BcSlotIn,
                    bc: &mut BcWriter<'f>,
                ) {
                    if let Some(ty) = ty {
                        bc.write_instr::<InstrCheckType>(ty.span, (slot_expr, ty.node))
                    }
                }

                if let Some(local) = lhs.as_local_non_captured() {
                    // Write expression directly to local slot.
                    rhs.write_bc(local.to_bc_slot().to_out(), bc);
                    check_type(ty, local.to_bc_slot().to_in(), bc);
                } else if let (
                    None,
                    AssignCompiledValue::Tuple(targets),
                    ExprCompiled::Tuple(values),
                ) = (ty, &lhs.node, &rhs.node)
                    && targets.len() == values.len()
                    && let Some((last_target, earlier_targets)) = targets.split_last()
                    && let Some((last_value, earlier_values)) = values.split_last()
                {
                    let last_local = last_target
                        .as_local_non_captured()
                        .filter(|local| !earlier_targets.iter().any(|t| t.may_touch_local(*local)));
                    let through_slots = match last_local {
                        Some(_) => earlier_values,
                        None => values.as_slice(),
                    };
                    bc.alloc_slots_for_exprs(
                        through_slots,
                        |slot, value, bc| value.write_bc(slot.to_out(), bc),
                        |slots, bc| {
                            if let Some(local) = last_local {
                                last_value.write_bc(local.to_bc_slot().to_out(), bc);
                            }
                            for (target, slot) in targets.iter().zip(slots.iter()) {
                                target.write_bc(slot, bc);
                            }
                        },
                    );
                } else {
                    rhs.write_bc_cb(bc, |slot, bc| {
                        check_type(ty, slot, bc);
                        lhs.write_bc(slot, bc);
                    });
                }
            }
            StmtCompiled::AssignModify(lhs, op, rhs) => {
                lhs.write_bc(span, *op, rhs, bc);
            }
            StmtCompiled::If(c_t_f) => {
                let (c, t, f) = &**c_t_f;
                Self::write_if_else(c, t, f, compiler, bc);
            }
            StmtCompiled::For(assign_over_body) => {
                let (assign, over, body) = &**assign_over_body;
                write_for(over, assign, span, bc, |bc| body.write_bc(compiler, bc));
            }
            StmtCompiled::Break => {
                bc.write_break(span);
            }
            StmtCompiled::Continue => {
                bc.write_continue(span);
            }
        }
    }
}

impl<'f> StmtsCompiled<'f> {
    pub(crate) fn as_bc(
        &self,
        compiler: &StmtCompileContext<'f>,
        local_names: &[StringValue<'f>],
        param_count: u32,
        heap: FrozenHeap<'f>,
    ) -> Bc<'f> {
        let mut bc = BcWriter::new(local_names, param_count, heap);
        self.write_bc(compiler, &mut bc);

        // Small optimization: if the last statement is return,
        // we do not need to write another return.
        if !matches!(self.last().map(|s| &s.node), Some(StmtCompiled::Return(..))) {
            let span = self.last().map(|s| s.span.end_span()).unwrap_or_default();
            if let Some(return_type) = compiler.return_type {
                bc.alloc_slot(|slot, bc| {
                    bc.write_const(span, Value::new_none(), slot.to_out());
                    bc.write_instr::<InstrReturnCheckType>(span, (slot.to_in(), return_type));
                });
            } else {
                bc.write_instr::<InstrReturnConst>(span, Value::new_none());
            }
        }

        bc.finish()
    }
}
