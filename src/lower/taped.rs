//! `tape`, `backward` and `grad`: where reverse-mode differentiation starts,
//! runs and is read. `src/pass/tape.rs` finds what is computed in between.

use std::collections::HashSet;

use super::errors::builtin_arity_error;
use super::{hints, LowerError, Lowerer};
use crate::diagnostics::Diagnostic;
use crate::ir::instr::IrInstr;
use crate::ir::types::{DType, IrType};
use crate::ir::value::ValueId;
use crate::parser::ast::AstExpr;
use crate::parser::lexer::Span;
use crate::pass::tape::LEAF;

type Lowered = Result<(ValueId, IrType), LowerError>;

impl<'m> Lowerer<'m> {
    /// The one argument of `tape` and `backward`, a number.
    fn number_argument(&mut self, name: &str, does: &str, args: &[AstExpr], span: Span) -> Lowered {
        let [arg] = args else {
            return Err(builtin_arity_error(
                &format!("{name}() requires exactly 1 argument"),
                args.len(),
                span,
            ));
        };
        let (value, ty) = self.lower_expr(arg)?;
        if matches!(ty, IrType::Scalar(d) if d != DType::Bool) {
            return Ok((value, ty));
        }
        let given = hints::type_name(&ty);
        let mut diag = Diagnostic::error(format!("{does}, but this is `{given}`"))
            .with_primary_span(span.start.0, span.end.0, None);
        if matches!(ty, IrType::Tensor { .. }) {
            diag = diag.with_help("for tensors, use `tensor_ad_parameter` of `std.tensor`");
        }
        Err(LowerError::rich("E0110", diag))
    }

    /// `tape(x)`: a number of its own, equal to `x`. The number `x` stays as
    /// it was: marked itself, it counted wherever else it was used, so
    /// `tape(n) * n` gave the gradient of `n * n` (#263).
    pub(super) fn lower_tape(&mut self, args: &[AstExpr], span: Span) -> Lowered {
        let (operand, ty) = self.number_argument("tape", "`tape` records numbers", args, span)?;
        let result = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::Cast {
                result,
                operand,
                from_ty: ty.clone(),
                to_ty: ty.clone(),
            },
            Some(ty.clone()),
        );
        let node = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::TapeRecord {
                result: node,
                value: result,
                op: LEAF.to_owned(),
                parents: vec![],
            },
            Some(IrType::TapeRef),
        );
        Ok((result, ty))
    }

    /// `backward(loss)`.
    pub(super) fn lower_backward(&mut self, args: &[AstExpr], span: Span) -> Lowered {
        let needs = "`backward` needs a number (the loss)";
        let (loss, _) = self.number_argument("backward", needs, args, span)?;
        let result = self.builder.fresh_value();
        self.builder
            .note_value_full_span(result, span.start.0, span.end.0);
        self.builder.push_instr(
            IrInstr::Backward { result, loss },
            Some(IrType::Scalar(DType::Bool)),
        );
        Ok(self.emit_unit_value())
    }

    /// `grad(x)`: the gradient of a number computed from `tape(..)`, or of a
    /// parameter in a function that has called `backward`. Else a dual number
    /// for forward mode, with tangent 1.
    pub(super) fn lower_grad(&mut self, args: &[AstExpr], span: Span) -> Lowered {
        let [arg] = args else {
            return Err(builtin_arity_error(
                "grad() requires exactly 1 argument",
                args.len(),
                span,
            ));
        };
        let (value, ty) = self.lower_expr(arg)?;
        let f64_ty = IrType::Scalar(DType::F64);
        if self.is_from_tape(value) {
            let result = self.builder.fresh_value();
            self.builder
                .note_value_full_span(result, span.start.0, span.end.0);
            self.builder.push_instr(
                IrInstr::TapeGrad {
                    result,
                    tape_node: value,
                },
                Some(f64_ty.clone()),
            );
            return Ok((result, f64_ty));
        }
        let tangent = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::ConstFloat {
                result: tangent,
                value: 1.0,
                ty: f64_ty.clone(),
            },
            Some(f64_ty),
        );
        let result = self.builder.fresh_value();
        let ty = IrType::Grad(Box::new(ty));
        self.builder.push_instr(
            IrInstr::MakeGrad {
                result,
                value,
                tangent,
                ty: ty.clone(),
            },
            Some(ty.clone()),
        );
        Ok((result, ty))
    }

    /// Whether a `tape(..)` went into `value`, as far as the function has been
    /// lowered. After a `backward` a parameter counts: `def step(w: f64) -> f64
    /// { backward(w * w); grad(w) }` is for taped numbers.
    fn is_from_tape(&self, value: ValueId) -> bool {
        let func = self.builder.func();
        let instrs = || func.blocks().iter().flat_map(|b| &b.instrs);
        let after_pass = instrs().any(|i| matches!(i, IrInstr::Backward { .. }));
        let mut seen = HashSet::new();
        let mut todo = vec![value];
        while let Some(value) = todo.pop() {
            if !seen.insert(value) {
                continue;
            }
            for instr in instrs() {
                match instr {
                    IrInstr::TapeRecord { value: leaf, .. } if *leaf == value => return true,
                    // A gradient is a plain number.
                    IrInstr::TapeGrad { result, .. } if *result == value => {}
                    IrInstr::CellStore { cell, value: held } if *cell == value => todo.push(*held),
                    i if i.result() == Some(value) => todo.extend(i.operands()),
                    _ => {}
                }
            }
            for (b, block) in func.blocks().iter().enumerate() {
                let Some(at) = block.params.iter().position(|p| p.id == value) else {
                    continue;
                };
                if b == 0 && after_pass {
                    return true;
                }
                let brought = instrs().flat_map(|i| match i {
                    IrInstr::Br { target, args } => vec![(target, args)],
                    IrInstr::CondBr {
                        then_block,
                        then_args,
                        else_block,
                        else_args,
                        ..
                    } => vec![(then_block, then_args), (else_block, else_args)],
                    _ => vec![],
                });
                let brought = brought.filter(|(to, _)| **to == block.id);
                todo.extend(brought.filter_map(|(_, args)| args.get(at)));
            }
        }
        false
    }
}
