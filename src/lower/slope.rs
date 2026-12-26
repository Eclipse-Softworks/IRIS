//! `grad_of(f, x)`: the slope of `f` at `x`, worked out from its values near
//! `x`.
//!
//! The slope over a step has an error that shrinks with the square of the
//! step. Two steps, one half as long, let that part be taken out (Richardson
//! 1911), which gives about 12 digits for a smooth function of an `f64`. One
//! step gave 6.

use super::{operands, LowerError, Lowerer, RtParam};
use crate::diagnostics::Diagnostic;
use crate::ir::instr::{BinOp, IrInstr, ScalarUnaryOp};
use crate::ir::types::{DType, IrType};
use crate::ir::value::ValueId;
use crate::parser::ast::AstExpr;

impl Lowerer<'_> {
    pub(super) fn lower_grad_of(
        &mut self,
        function: &AstExpr,
        at: &AstExpr,
    ) -> Result<(ValueId, IrType), LowerError> {
        let (closure, closure_ty) = self.lower_expr(function)?;
        let (x, x_ty) = self.lower_expr(at)?;
        operands::judge("grad_of", &closure_ty, RtParam::Function, function.span())?;
        operands::judge("grad_of", &x_ty, RtParam::Num, at.span())?;
        let float = |ty: &IrType| matches!(ty, IrType::Scalar(DType::F64 | DType::F32));
        let (param, ret) = match &closure_ty {
            IrType::Fn { params, ret } if params.len() == 1 && float(&params[0]) && float(ret) => {
                (params[0].clone(), (**ret).clone())
            }
            _ => {
                let at = function.span();
                let found = super::hints::type_name(&closure_ty);
                let diag = Diagnostic::error(format!(
                    "`grad_of` takes a function from a float to a float, but this one is `{found}`"
                ))
                .with_primary_span(at.start.0, at.end.0, None);
                return Err(LowerError::rich("E0110", diag));
            }
        };
        let x = self.as_type(x, &x_ty, &param);
        // A power of two, so that `x + step` is exact for most `x`. The one for
        // an `f32` is larger, as its values have fewer digits.
        let step = match param {
            IrType::Scalar(DType::F32) => 1.0 / 64.0,
            _ => 1.0 / 1024.0,
        };
        let size = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::UnaryOp {
                result: size,
                op: ScalarUnaryOp::Abs,
                operand: x,
                ty: param.clone(),
            },
            Some(param.clone()),
        );
        let one = self.float_of(1.0, &param);
        let size = self.arithmetic(BinOp::Max, size, one, &param);
        let mut slopes = [step, step / 2.0].map(|step| {
            let step = self.float_of(step, &param);
            let step = self.arithmetic(BinOp::Mul, size, step, &param);
            let above = self.arithmetic(BinOp::Add, x, step, &param);
            let below = self.arithmetic(BinOp::Sub, x, step, &param);
            let width = self.arithmetic(BinOp::Sub, above, below, &param);
            let width = self.as_type(width, &param, &ret);
            let [above, below] = [above, below].map(|x| self.value_at(closure, x, &ret));
            let rise = self.arithmetic(BinOp::Sub, above, below, &ret);
            self.arithmetic(BinOp::Div, rise, width, &ret)
        });
        let [coarse, fine] = &mut slopes;
        let change = self.arithmetic(BinOp::Sub, *fine, *coarse, &ret);
        let three = self.float_of(3.0, &ret);
        let rest = self.arithmetic(BinOp::Div, change, three, &ret);
        Ok((self.arithmetic(BinOp::Add, *fine, rest, &ret), ret))
    }

    fn value_at(&mut self, closure: ValueId, x: ValueId, ret: &IrType) -> ValueId {
        let result = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::CallClosure {
                result: Some(result),
                closure,
                args: vec![x],
                result_ty: ret.clone(),
                pass_env: true,
            },
            Some(ret.clone()),
        );
        result
    }

    fn float_of(&mut self, value: f64, ty: &IrType) -> ValueId {
        let result = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::ConstFloat {
                result,
                value,
                ty: ty.clone(),
            },
            Some(ty.clone()),
        );
        result
    }

    fn arithmetic(&mut self, op: BinOp, lhs: ValueId, rhs: ValueId, ty: &IrType) -> ValueId {
        let result = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::BinOp {
                result,
                op,
                lhs,
                rhs,
                ty: ty.clone(),
            },
            Some(ty.clone()),
        );
        result
    }

    fn as_type(&mut self, value: ValueId, from: &IrType, to: &IrType) -> ValueId {
        if from == to {
            return value;
        }
        let result = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::Cast {
                result,
                operand: value,
                from_ty: from.clone(),
                to_ty: to.clone(),
            },
            Some(to.clone()),
        );
        result
    }
}
