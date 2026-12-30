//! Control-flow loop lowering (`while`, `for` ranges, `par for`, `foreach`, `loop`, `break`, `continue`).

use crate::error::LowerError;
use crate::ir::block::BlockId;
use crate::ir::instr::{BinOp, IrInstr};
use crate::ir::module::IrFunctionBuilder;
use crate::ir::types::{DType, IrType};
use crate::ir::value::ValueId;
use crate::parser::lexer::Span;

use super::control::Code;
use super::{find_captured_mutation_thir, hints, LoopFrame, Lowerer, MutBorrows};

fn i64_ty() -> IrType {
    IrType::Scalar(DType::I64)
}

/// What a `for` loop counts: `value` in this pass, and what each pass adds,
/// or 1.
#[derive(Clone)]
pub(super) struct Counter {
    pub(super) name: String,
    pub(super) value: ValueId,
    pub(super) ty: IrType,
    pub(super) step: Option<ValueId>,
}

impl<'m> Lowerer<'m> {
    fn find_loop_frame(
        &self,
        op: &str,
        label: &Option<String>,
        span: Span,
    ) -> Result<super::LoopFrame, LowerError> {
        if let Some(target_label) = label {
            self.loop_stack
                .iter()
                .rev()
                .find(|frame| frame.label.as_ref() == Some(target_label))
                .cloned()
                .ok_or_else(|| {
                    LowerError::rich(
                        "E0123",
                        crate::diagnostics::Diagnostic::error(format!(
                            "`{op} {target_label}`: no enclosing loop has that label"
                        ))
                        .with_primary_span(
                            (span).start.0,
                            (span).end.0,
                            None,
                        ),
                    )
                })
        } else {
            self.loop_stack.last().cloned().ok_or_else(|| {
                LowerError::rich(
                    "E0123",
                    crate::diagnostics::Diagnostic::error(format!("`{op}` outside a loop"))
                        .with_primary_span((span).start.0, (span).end.0, None),
                )
            })
        }
    }

    /// Jumps to the header or the end of the loop `frame` with its variables
    /// as they are now, `counter` first in a `for` loop.
    fn loop_args(
        &mut self,
        frame: &LoopFrame,
        counter: Option<ValueId>,
    ) -> Result<Vec<ValueId>, LowerError> {
        let mut args: Vec<ValueId> = counter.into_iter().collect();
        for name in &frame.vars {
            args.push(self.variable_at(name, frame.hidden_depth).ok_or_else(|| {
                LowerError::rich(
                    "E0900",
                    crate::diagnostics::Diagnostic::error(format!(
                        "internal compiler error: loop variable `{name}` was not tracked"
                    )),
                )
            })?);
        }
        Ok(args)
    }

    /// The counter of the next pass.
    fn next_count(&mut self, counter: &Counter) -> ValueId {
        let step = counter.step.unwrap_or_else(|| {
            let one = self.builder.fresh_value();
            self.builder.push_instr(
                IrInstr::ConstInt {
                    result: one,
                    value: 1,
                    ty: counter.ty.clone(),
                },
                Some(counter.ty.clone()),
            );
            one
        });
        let next = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::BinOp {
                result: next,
                op: BinOp::Add,
                lhs: counter.value,
                rhs: step,
                ty: counter.ty.clone(),
            },
            Some(counter.ty.clone()),
        );
        next
    }

    /// Lowers a loop in SSA block-parameter form. The outer variables that it
    /// assigns (`rebound`) are parameters of its header and of the block after
    /// it, and so is `counter`, which starts at its `value`. `cond` decides in
    /// the header whether `body` runs again; without one, the loop ends only
    /// at a `break`.
    fn lower_loop_of(
        &mut self,
        kind: &str,
        label: &Option<String>,
        rebound: &[String],
        counter: Option<Counter>,
        cond: impl FnOnce(&mut Self, Option<ValueId>) -> Result<Option<ValueId>, LowerError>,
        body: impl FnOnce(&mut Self, Option<ValueId>) -> Result<(), LowerError>,
    ) -> Result<(), LowerError> {
        let outer_names = self.scope_names();
        let outer_cells = self.cell_vars.clone();
        let header_bb = self.builder.create_block(Some(&format!("{kind}_header")));

        let mut vars: Vec<(String, IrType)> = Vec::new();
        let mut start: Vec<ValueId> = Vec::new();
        let mut params: Vec<(String, IrType)> = Vec::new();
        if let Some(counter) = &counter {
            start.push(counter.value);
            params.push((counter.name.clone(), counter.ty.clone()));
        }
        for name in rebound {
            if self.cell_vars.contains_key(name) || vars.iter().any(|(n, _)| n == name) {
                continue;
            }
            if let Some((val, ty)) = self.scope.get(name).cloned() {
                start.push(val);
                params.push((name.clone(), ty.clone()));
                vars.push((name.clone(), ty));
            }
        }
        let first_var = start.len() - vars.len();
        let in_loop = self.add_loop_params(header_bb, &params);

        self.jump(header_bb, start);
        self.builder.set_current_block(header_bb);
        self.set_loop_vars(&vars, &in_loop[first_var..]);

        let count = counter.as_ref().map(|_| in_loop[0]);
        // The condition may assign, too: the body, or what follows the loop,
        // goes on with the variables as it leaves them.
        let cond = cond(self, count)?;
        // Made after the blocks of the condition, whose values they use.
        let body_bb = self.builder.create_block(Some(&format!("{kind}_body")));
        let merge_bb = self.builder.create_block(Some(&format!("{kind}_merge")));
        let after = self.add_loop_params(merge_bb, &params);
        let frame = LoopFrame {
            header_bb,
            merge_bb,
            vars: vars.iter().map(|(name, _)| name.clone()).collect(),
            counter: counter.map(|c| Counter {
                value: in_loop[0],
                ..c
            }),
            label: label.clone(),
            drop_depth: self.drop_stack.len(),
            hidden_depth: self.hidden.len(),
        };
        match cond {
            Some(cond) => {
                let else_args = self.loop_args(&frame, count)?;
                self.builder.push_instr(
                    IrInstr::CondBr {
                        cond,
                        then_block: body_bb,
                        then_args: vec![],
                        else_block: merge_bb,
                        else_args,
                    },
                    None,
                );
            }
            None => self.jump(body_bb, vec![]),
        }

        self.builder.set_current_block(body_bb);
        self.loop_stack.push(frame.clone());
        self.in_scope(|_| None, |this| body(this, count))?;
        self.loop_stack.pop();
        if !self.builder.is_current_block_terminated() {
            let next = frame.counter.as_ref().map(|c| self.next_count(c));
            let args = self.loop_args(&frame, next)?;
            self.jump(header_bb, args);
        }

        self.builder.set_current_block(merge_bb);
        self.cell_vars = outer_cells;
        self.set_loop_vars(&vars, &after[first_var..]);
        // A `val` declared in the body is local to it (#27).
        self.drop_body_locals(&outer_names);
        Ok(())
    }

    fn add_loop_params(&mut self, to: BlockId, params: &[(String, IrType)]) -> Vec<ValueId> {
        params
            .iter()
            .map(|(name, ty)| self.builder.add_block_param(to, Some(name), ty.clone()))
            .collect()
    }

    /// The variables of a loop are now the block parameters `params`.
    fn set_loop_vars(&mut self, vars: &[(String, IrType)], params: &[ValueId]) {
        for ((name, ty), param) in vars.iter().zip(params) {
            if let Some(&slot) = self.scope_slots.get(name) {
                self.builder.map_value_slot_if_unset(*param, slot);
            }
            self.scope.insert(name.clone(), (*param, ty.clone()));
        }
    }

    pub(super) fn lower_while(
        &mut self,
        cond: Code,
        body: Code,
        label: &Option<String>,
    ) -> Result<(), LowerError> {
        let mut assigned = body.assigns();
        assigned.extend(cond.assigns());
        self.lower_loop_of(
            "while",
            label,
            &assigned,
            None,
            |this, _| this.lower_value(cond).map(|(val, _)| Some(val)),
            |this, _| this.lower_code(body, false).map(|_| ()),
        )
    }

    /// Lowers a `loop { body }` (infinite loop). `break` exits to merge_bb.
    pub(super) fn lower_loop(
        &mut self,
        body: Code,
        label: &Option<String>,
    ) -> Result<(), LowerError> {
        self.lower_loop_of(
            "loop",
            label,
            &body.assigns(),
            None,
            |_, _| Ok(None),
            |this, _| this.lower_code(body, false).map(|_| ()),
        )
    }

    /// `for var in start..end step s`: `start`, `end` and `s` are evaluated
    /// once, before the loop.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn lower_for_range(
        &mut self,
        var: &str,
        start: Code,
        end: Code,
        body: Code,
        inclusive: bool,
        step: Option<Code>,
        label: &Option<String>,
        span: Span,
    ) -> Result<(), LowerError> {
        let (start, ty) = self.lower_value(start)?;
        let (end, _) = self.lower_value(end)?;
        let step = step.map(|s| self.lower_value(s)).transpose()?;
        // Defensive: the loop variable must be an integer scalar.  A non-integer
        // type here usually means the start expression was something unexpected
        // (e.g. a bare side-effecting call before the loop that the parser
        // attached to start).  Fail clearly rather than propagating a bad type
        // through all the block params.
        if !matches!(
            ty,
            IrType::Scalar(
                DType::I64
                    | DType::I32
                    | DType::U64
                    | DType::U32
                    | DType::USize
                    | DType::I8
                    | DType::U8
            )
        ) {
            return Err(LowerError::TypeMismatch {
                expected: "integer scalar (for-loop range variable)".to_string(),
                found: hints::type_name(&ty),
                span,
            });
        }
        let counter = Counter {
            name: var.to_string(),
            value: start,
            ty: ty.clone(),
            step: step.map(|(step, _)| step),
        };
        self.lower_loop_of(
            "for",
            label,
            &body.assigns(),
            Some(counter),
            |this, count| {
                let op = if inclusive {
                    BinOp::CmpLe
                } else {
                    BinOp::CmpLt
                };
                Ok(count.map(|count| this.compare(op, count, end, IrType::Scalar(DType::Bool))))
            },
            |this, count| {
                if let Some(count) = count {
                    this.lending(MutBorrows::of(body), |this| this.bind_copy(var, count, ty));
                }
                this.lower_code(body, false).map(|_| ())
            },
        )
    }

    fn compare(&mut self, op: BinOp, lhs: ValueId, rhs: ValueId, ty: IrType) -> ValueId {
        let result = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::BinOp {
                result,
                op,
                lhs,
                rhs,
                ty,
            },
            Some(IrType::Scalar(DType::Bool)),
        );
        result
    }

    /// The end of the function that runs one pass of a `par for`.
    pub(super) fn end_worker_body(&mut self) -> Result<(), LowerError> {
        if self.builder.is_current_block_terminated() {
            return Ok(());
        }
        self.leave_function(&[])?;
        if self.builder.is_current_block_terminated() {
            return Ok(());
        }
        let done = self.int_const(0);
        self.builder
            .push_instr(IrInstr::Return { values: vec![done] }, None);
        Ok(())
    }

    pub(super) fn lower_thir_par_for(
        &mut self,
        var: &str,
        start: &crate::thir::ThirExpr,
        end: &crate::thir::ThirExpr,
        body: &crate::thir::ThirBlock,
        inclusive: bool,
        span: Span,
    ) -> Result<(), LowerError> {
        let counter = self.lambda_counter.get();
        self.lambda_counter.set(counter + 1);
        let fn_name = format!("__par_body_{}", counter);
        super::note_lambda_owner(&fn_name, self.builder.func_name());

        let capture_names: Vec<String> = self
            .scope
            .keys()
            .filter(|name| name.as_str() != var)
            .cloned()
            .collect();
        let mut captures: Vec<(String, ValueId, IrType)> = capture_names
            .into_iter()
            .filter_map(|name| self.load_scope_var(&name).map(|(vid, ty)| (name, vid, ty)))
            .collect();
        captures.sort_by(|a, b| a.0.cmp(&b.0));

        {
            let captured_names: std::collections::HashSet<&str> =
                captures.iter().map(|(n, _, _)| n.as_str()).collect();
            let mut offender: Option<(String, String)> = None;
            find_captured_mutation_thir(body, &captured_names, &mut offender);
            if let Some((coll, op)) = offender {
                return Err(LowerError::Rejected {
                    detail: format!(
                        "`par for` body mutates the captured collection `{}` via `{}`.\nIterations run concurrently, so the result depends on thread scheduling.\nUse `atomic` for a shared counter, or build a per-iteration value and combine after the loop.",
                        coll, op
                    ),
                    span,
                });
            }
        }

        let mut params = vec![crate::ir::function::Param {
            name: var.to_string(),
            ty: IrType::Scalar(DType::I64),
        }];
        for (name, _, ty) in &captures {
            params.push(crate::ir::function::Param {
                name: name.clone(),
                ty: ty.clone(),
            });
        }

        let temp_builder = IrFunctionBuilder::new(&fn_name, params, IrType::Scalar(DType::I64));
        let mut body_lowerer = self.new_sub_lowerer(temp_builder, Code::ThirBlock(body));
        let entry = body_lowerer.builder.create_block(Some("entry"));
        body_lowerer.builder.set_current_block(entry);
        let var_val =
            body_lowerer
                .builder
                .add_block_param(entry, Some(var), IrType::Scalar(DType::I64));
        body_lowerer.bind_copy(var, var_val, IrType::Scalar(DType::I64));
        for (name, _, ty) in &captures {
            let inner_val = body_lowerer
                .builder
                .add_block_param(entry, Some(name), ty.clone());
            body_lowerer.bind_copy(name, inner_val, ty.clone());
            if self.worker_needs_exclusive_owner(ty) {
                body_lowerer.record_shared_binding(name, inner_val);
            }
        }
        body_lowerer.lower_code(Code::ThirBlock(body), false)?;
        body_lowerer.end_worker_body()?;
        body_lowerer.builder.seal_unterminated_blocks();
        let mut ir_func = body_lowerer.builder.build();
        Self::prepare_worker_captures(&mut ir_func, &mut captures, 1, span)?;
        self.lifted_fns.borrow_mut().push(ir_func);

        let (start_val, _) = self.lower_thir_expr_req(start)?;
        let (end_val, _) = self.lower_thir_expr_req(end)?;
        let var_id = self.builder.fresh_value();
        let capture_vals: Vec<ValueId> = captures.iter().map(|(_, v, _)| *v).collect();
        self.builder.set_span_byte(span.start.0);
        self.builder.push_instr(
            IrInstr::ParFor {
                var: var_id,
                start: start_val,
                end: end_val,
                inclusive,
                body_fn: fn_name,
                args: capture_vals,
            },
            None,
        );
        Ok(())
    }

    /// A fixed array that is iterated, or matched by `[a, ..rest]`, becomes a
    /// list that looks at its elements; any other value is returned unchanged.
    pub(super) fn array_as_list(&mut self, val: ValueId, ty: IrType) -> (ValueId, IrType) {
        match &ty {
            IrType::Array { elem, len } => {
                let elem_ty = (**elem).clone();
                let made = self.copy_array_to_list(val, &elem_ty, *len, &elem_ty, false);
                self.builder.place_meta_mut().looks.insert(made.0, val);
                made
            }
            _ => (val, ty),
        }
    }

    /// `for var in iter { body }` counts through the elements of a list, or
    /// the bytes of a `str`. A list without a name is held until the loop is
    /// over.
    pub(super) fn lower_foreach(
        &mut self,
        var: &str,
        iter: Code,
        body: Code,
        label: &Option<String>,
        span: Span,
    ) -> Result<(), LowerError> {
        let listed = iter.span();
        let (iter, iter_ty) = self.lower_value(iter)?;
        // `for x in [a, b]` and a `[T; N]` value: iterate a list copy of
        // the elements (#192).
        let (iter, iter_ty) = self.array_as_list(iter, iter_ty);

        // A scalar is not iterable at all, and treating it as one gave a
        // `list_len` that cannot succeed at run time.
        if matches!(iter_ty, IrType::Scalar(_)) {
            return Err(LowerError::rich(
                "E0124",
                crate::diagnostics::Diagnostic::error(format!(
                    "`for` cannot iterate `{}`: it needs a list, a range or a str",
                    hints::type_name(&iter_ty)
                ))
                .with_primary_span(span.start.0, span.end.0, None),
            ));
        }
        // `for b in s` over a `str` iterates its bytes. This used to fall
        // through to the list path, so the loop called `list_len` on a string
        // and died at runtime with "list_len: not a list" -- accepted by the
        // compiler, broken at execution. See known-issues #63.
        let elem_ty = match &iter_ty {
            IrType::List(inner) => Some((**inner).clone()),
            IrType::Str => None,
            _ => return Err(self.undetermined(span, "the type of this `for`'s loop variable")),
        };

        self.in_scope(
            |_| None,
            |this| {
                this.hold_temporary(iter, &iter_ty);
                // Where an element is that may not be copied.
                let (start, end) = (listed.start.0, listed.end.0);
                this.builder.note_value_full_span(iter, start, end);
                let len = this.builder.fresh_value();
                let instr = match &elem_ty {
                    Some(_) => IrInstr::ListLen {
                        result: len,
                        list: iter,
                    },
                    None => IrInstr::StrLen {
                        result: len,
                        operand: iter,
                    },
                };
                this.builder.push_instr(instr, Some(i64_ty()));
                let first = this.int_const(0);
                this.lower_loop_of(
                    "foreach",
                    label,
                    &body.assigns(),
                    Some(Counter {
                        name: format!("__{var}_index"),
                        value: first,
                        ty: i64_ty(),
                        step: None,
                    }),
                    |this, count| {
                        Ok(count.map(|count| this.compare(BinOp::CmpLt, count, len, i64_ty())))
                    },
                    |this, count| {
                        if let Some(index) = count {
                            let elem = this.builder.fresh_value();
                            let (instr, ty) = match elem_ty {
                                Some(ty) => (
                                    IrInstr::ListGet {
                                        result: elem,
                                        list: iter,
                                        index,
                                        elem_ty: ty.clone(),
                                    },
                                    ty,
                                ),
                                None => (
                                    IrInstr::StrIndex {
                                        result: elem,
                                        string: iter,
                                        index,
                                    },
                                    i64_ty(),
                                ),
                            };
                            this.builder.push_instr(instr, Some(ty.clone()));
                            this.builder.note_pass(var, elem);
                            // For a debugger, which showed only the index.
                            this.builder.name_value(elem, var);
                            this.lending(MutBorrows::of(body), |this| {
                                this.bind_copy(var, elem, ty)
                            });
                        }
                        this.lower_code(body, false).map(|_| ())
                    },
                )
            },
        )
    }

    /// Forgets the names that a loop body introduced (#27): only those of
    /// `outer`, the names in scope before it, go on.
    pub(super) fn drop_body_locals(&mut self, outer: &std::collections::HashSet<String>) {
        let introduced: Vec<String> = self
            .scope
            .keys()
            .filter(|n| !outer.contains(*n))
            .cloned()
            .collect();
        for n in introduced {
            self.scope.remove(&n);
            self.scope_slots.remove(&n);
        }
        self.cell_vars.retain(|n, _| outer.contains(n));
    }

    /// Snapshot the names currently in scope, for `drop_body_locals`.
    pub(super) fn scope_names(&self) -> std::collections::HashSet<String> {
        self.scope.keys().cloned().collect()
    }

    /// Lowers `break [label]` — jumps to the merge block of the (optionally labeled) loop.
    pub(super) fn lower_break(
        &mut self,
        label: &Option<String>,
        span: Span,
    ) -> Result<(), LowerError> {
        let frame = self.find_loop_frame("break", label, span)?;
        self.leave_scopes(frame.drop_depth, &[])?;
        if self.builder.is_current_block_terminated() {
            return Ok(());
        }
        let args = self.loop_args(&frame, frame.counter.as_ref().map(|c| c.value))?;
        self.jump(frame.merge_bb, args);
        Ok(())
    }

    /// Lowers `continue [label]` — jumps to the continue target of the (optionally labeled)
    /// loop. It must advance the counter, as the back edge does; without it a
    /// `for` loop re-ran the same element forever (#187).
    pub(super) fn lower_continue(
        &mut self,
        label: &Option<String>,
        span: Span,
    ) -> Result<(), LowerError> {
        let frame = self.find_loop_frame("continue", label, span)?;
        self.leave_scopes(frame.drop_depth, &[])?;
        if self.builder.is_current_block_terminated() {
            return Ok(());
        }
        let next = frame.counter.as_ref().map(|c| self.next_count(c));
        let args = self.loop_args(&frame, next)?;
        self.jump(frame.header_bb, args);
        Ok(())
    }
}
