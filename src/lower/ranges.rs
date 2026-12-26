//! `linspace` and `arange`: a list of evenly spaced `f64`s.
//!
//! Each value is `start + i * step`, not the one before it plus the step:
//! adding up rounded steps gave `arange(0.0, 1.0, 0.1)` eleven values.

use super::{operands, LowerError, Lowerer, RtParam};
use crate::ir::instr::{BinOp, IrInstr};
use crate::ir::types::{DType, IrType};
use crate::ir::value::ValueId;
use crate::parser::ast::AstExpr;
use crate::parser::lexer::Span;

const F64: IrType = IrType::Scalar(DType::F64);
const I64: IrType = IrType::Scalar(DType::I64);
const BOOL: IrType = IrType::Scalar(DType::Bool);

impl Lowerer<'_> {
    /// `linspace(start, end, n)`: `n` values from `start` to `end`, both
    /// included. One value is `start`.
    pub(super) fn lower_ml_linspace(
        &mut self,
        args: &[AstExpr],
        span: Span,
    ) -> Result<(ValueId, IrType), LowerError> {
        let [start, end, n] = args else {
            return Err(super::builtin_arity_error(
                "linspace(start, end, n) expects 3 arguments",
                args.len(),
                span,
            ));
        };
        let start = self.f64_argument("linspace", start)?;
        let end = self.f64_argument("linspace", end)?;
        let (count, count_ty) = self.lower_expr(n)?;
        operands::judge("linspace", &count_ty, RtParam::I64, n.span())?;

        let one = self.int(1);
        let gaps = self.op(BinOp::Sub, count, one, I64);
        // One value has no gap, and none has less.
        let gaps = self.op(BinOp::Max, gaps, one, I64);
        let gaps = self.int_to_f64(gaps);
        let length = self.op(BinOp::Sub, end, start, F64);
        let step = self.op(BinOp::Div, length, gaps, F64);
        let list = self.spaced(start, step, |lowerer, i, _| {
            lowerer.op(BinOp::CmpLt, i, count, BOOL)
        });

        // The last value is `end` itself, not what the steps round to.
        let several = self.op(BinOp::CmpGt, count, one, BOOL);
        let last = self.builder.create_block(Some("linspace_last"));
        let done = self.builder.create_block(Some("linspace_done"));
        self.branch(several, last, done);
        self.builder.set_current_block(last);
        let index = self.op(BinOp::Sub, count, one, I64);
        self.builder.push_instr(
            IrInstr::ListSet {
                list,
                index,
                value: end,
            },
            None,
        );
        self.jump(done, vec![]);
        self.builder.set_current_block(done);
        Ok((list, IrType::List(Box::new(F64))))
    }

    /// `arange(start, end, step)`: the values from `start` that lie before
    /// `end`, in the direction of `step`. A step of 0 would never get there.
    pub(super) fn lower_ml_arange(
        &mut self,
        args: &[AstExpr],
        span: Span,
    ) -> Result<(ValueId, IrType), LowerError> {
        let [start, end, step] = args else {
            return Err(super::builtin_arity_error(
                "arange(start, end, step) expects 3 arguments",
                args.len(),
                span,
            ));
        };
        let start = self.f64_argument("arange", start)?;
        let end = self.f64_argument("arange", end)?;
        let step = self.f64_argument("arange", step)?;

        let zero = self.float(0.0);
        let still = self.op(BinOp::CmpEq, step, zero, BOOL);
        let stop = self.builder.create_block(Some("arange_still"));
        let moves = self.builder.create_block(Some("arange_moves"));
        self.branch(still, stop, moves);
        self.builder.set_current_block(stop);
        let msg = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::ConstStr {
                result: msg,
                value: "`arange` needs a step other than 0".into(),
            },
            Some(IrType::Str),
        );
        self.builder.push_instr(
            IrInstr::Panic {
                msg,
                span_byte: Some(span.start.0),
            },
            None,
        );

        // Counting down is counting up on the other side of zero.
        self.builder.set_current_block(moves);
        let up = self.builder.create_block(Some("arange_up"));
        let down = self.builder.create_block(Some("arange_down"));
        let count = self.builder.create_block(Some("arange_count"));
        let side = self.builder.add_block_param(count, Some("side"), F64);
        let falls = self.op(BinOp::CmpLt, step, zero, BOOL);
        self.branch(falls, down, up);
        for (block, sign) in [(up, 1.0), (down, -1.0)] {
            self.builder.set_current_block(block);
            let sign = self.float(sign);
            self.jump(count, vec![sign]);
        }
        self.builder.set_current_block(count);
        let limit = self.op(BinOp::Mul, end, side, F64);
        let list = self.spaced(start, step, |lowerer, _, value| {
            let at = lowerer.op(BinOp::Mul, value, side, F64);
            lowerer.op(BinOp::CmpLt, at, limit, BOOL)
        });
        Ok((list, IrType::List(Box::new(F64))))
    }

    /// The list of `start + i * step` for i from 0 on, while `more(i, value)`.
    fn spaced(
        &mut self,
        start: ValueId,
        step: ValueId,
        more: impl FnOnce(&mut Self, ValueId, ValueId) -> ValueId,
    ) -> ValueId {
        let list = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::ListNew {
                result: list,
                elem_ty: F64,
            },
            Some(IrType::List(Box::new(F64))),
        );
        let head = self.builder.create_block(Some("spaced_next"));
        let body = self.builder.create_block(Some("spaced_push"));
        let done = self.builder.create_block(Some("spaced_done"));
        let i = self.builder.add_block_param(head, Some("i"), I64);
        let zero = self.int(0);
        self.jump(head, vec![zero]);

        self.builder.set_current_block(head);
        let steps = self.int_to_f64(i);
        let offset = self.op(BinOp::Mul, steps, step, F64);
        let value = self.op(BinOp::Add, start, offset, F64);
        let goes_on = more(self, i, value);
        self.branch(goes_on, body, done);

        self.builder.set_current_block(body);
        self.builder
            .push_instr(IrInstr::ListPush { list, value }, None);
        let one = self.int(1);
        let next = self.op(BinOp::Add, i, one, I64);
        self.jump(head, vec![next]);

        self.builder.set_current_block(done);
        list
    }

    fn f64_argument(&mut self, builtin: &str, arg: &AstExpr) -> Result<ValueId, LowerError> {
        let (value, ty) = self.lower_expr(arg)?;
        operands::judge(builtin, &ty, RtParam::Num, arg.span())?;
        Ok(if ty == F64 {
            value
        } else {
            self.cast_to_f64(value, ty)
        })
    }

    fn int_to_f64(&mut self, value: ValueId) -> ValueId {
        self.cast_to_f64(value, I64)
    }

    fn cast_to_f64(&mut self, operand: ValueId, from_ty: IrType) -> ValueId {
        let result = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::Cast {
                result,
                operand,
                from_ty,
                to_ty: F64,
            },
            Some(F64),
        );
        result
    }

    fn op(&mut self, op: BinOp, lhs: ValueId, rhs: ValueId, ty: IrType) -> ValueId {
        let result = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::BinOp {
                result,
                op,
                lhs,
                rhs,
                ty: ty.clone(),
            },
            Some(ty),
        );
        result
    }

    fn int(&mut self, value: i64) -> ValueId {
        let result = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::ConstInt {
                result,
                value,
                ty: I64,
            },
            Some(I64),
        );
        result
    }

    fn float(&mut self, value: f64) -> ValueId {
        let result = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::ConstFloat {
                result,
                value,
                ty: F64,
            },
            Some(F64),
        );
        result
    }
}
