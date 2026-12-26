//! Expressions that choose what to run: `if`, `?`, `try`/`catch`, `??`, `&&`
//! and `||`, and how the ways through them meet again. Both walks (AST and
//! THIR) lower them here.

use std::collections::HashMap;

use super::hints;
use super::rebound::{collect_rebound_vars_in_expr, collect_rebound_vars_in_thir_expr, MutBorrows};
use super::types::is_unit_type;
use super::{
    assignable, find_rebound_vars, find_rebound_vars_thir_block, LowerError, Lowerer, TryBody,
    Variables,
};
use crate::ir::block::BlockId;
use crate::ir::function::PlaceSlot;
use crate::ir::instr::{BinOp, IrInstr};
use crate::ir::types::{DType, IrType};
use crate::ir::value::ValueId;
use crate::parser::ast::{AstBlock, AstExpr};
use crate::parser::lexer::Span;
use crate::thir::{ThirBlock, ThirExpr};

pub(super) type Lowered = Result<(ValueId, IrType), LowerError>;

/// A part of the program to lower, from either tree.
#[derive(Clone, Copy)]
pub(super) enum Code<'a> {
    Ast(&'a AstExpr),
    AstBlock(&'a AstBlock),
    Thir(&'a ThirExpr),
    ThirBlock(&'a ThirBlock),
}

impl<'a> Code<'a> {
    /// The variables it may assign.
    pub(super) fn assigns(self) -> Vec<String> {
        let mut names = Vec::new();
        match self {
            Code::Ast(e) => collect_rebound_vars_in_expr(e, &mut names),
            Code::AstBlock(b) => names = find_rebound_vars(b),
            Code::Thir(e) => {
                let _ = collect_rebound_vars_in_thir_expr(e, &mut names);
            }
            Code::ThirBlock(b) => names = find_rebound_vars_thir_block(b),
        }
        names.sort();
        names.dedup();
        names
    }

    /// Whether its value is a `&` borrow.
    pub(super) fn is_borrow(self) -> bool {
        match self {
            Code::Ast(e) => Lowerer::expr_is_shared_borrow_ast(e),
            Code::AstBlock(b) => Lowerer::block_tail_is_shared_borrow_ast(b),
            Code::Thir(e) => Lowerer::expr_is_shared_borrow_thir(e),
            Code::ThirBlock(b) => Lowerer::block_tail_is_shared_borrow_thir(b),
        }
    }

    /// The variable that the place it names belongs to.
    pub(super) fn place_root(self) -> Option<&'a str> {
        match self {
            Code::Ast(e) => Lowerer::ast_place_root_name(e),
            Code::Thir(e) => Lowerer::thir_place_root_name(e),
            Code::AstBlock(_) | Code::ThirBlock(_) => None,
        }
    }

    /// Whether it runs for its effect where nothing takes its value.
    fn runs_for_effect(self) -> bool {
        use super::generics::{block_runs_for_effect, runs_for_effect};
        use super::thir_bridge::{thir_block_to_ast, thir_to_ast};
        match self {
            Code::Ast(e) => runs_for_effect(e),
            Code::AstBlock(b) => block_runs_for_effect(b),
            Code::Thir(e) => runs_for_effect(&thir_to_ast(e)),
            Code::ThirBlock(b) => block_runs_for_effect(&thir_block_to_ast(b)),
        }
    }

    pub(super) fn span(self) -> Span {
        match self {
            Code::Ast(e) => e.span(),
            Code::AstBlock(b) => b.span,
            Code::Thir(e) => e.span,
            Code::ThirBlock(b) => b.span,
        }
    }
}

/// The type an expression should give: that of the variable, field or
/// parameter it is for, or of the function that returns it.
pub(super) struct Wanted {
    ty: IrType,
    /// Whether an expression is being lowered for it: another one is then a
    /// part of that one.
    claimed: bool,
}

/// One arm of a `select`, from either tree.
pub(super) struct SelectArm<'a> {
    pub(super) binding: &'a str,
    pub(super) channel: Code<'a>,
    pub(super) body: Code<'a>,
}

/// What the names in scope mean.
#[derive(Clone)]
pub(super) struct Names {
    pub(super) vars: Variables,
    slots: HashMap<String, PlaceSlot>,
    cells: Variables,
}

/// One of the ways to a place where several meet: the block it ends with, the
/// value it brings, and the variables as it leaves them.
pub(super) struct Way {
    end: BlockId,
    value: Option<(ValueId, IrType)>,
    vars: Variables,
    borrows: bool,
}

fn bool_ty() -> IrType {
    IrType::Scalar(DType::Bool)
}

pub(super) fn i64_ty() -> IrType {
    IrType::Scalar(DType::I64)
}

fn kept(value: &Option<(ValueId, IrType)>) -> Option<ValueId> {
    value.as_ref().map(|(val, _)| *val)
}

impl<'m> Lowerer<'m> {
    /// Lowers `code`; a block without a last expression has no value.
    pub(super) fn lower_code(
        &mut self,
        code: Code,
        keep_ref: bool,
    ) -> Result<Option<(ValueId, IrType)>, LowerError> {
        match code {
            Code::Ast(e) if keep_ref => self.lower_expr_keep_ref(e).map(Some),
            Code::Ast(e) => self.lower_expr(e).map(Some),
            Code::AstBlock(b) => self.lower_block_with_keep_ref(b, keep_ref),
            Code::Thir(e) if keep_ref => self.lower_thir_expr_keep_ref_req(e).map(Some),
            Code::Thir(e) => self.lower_thir_expr_req(e).map(Some),
            Code::ThirBlock(b) => self.lower_thir_block_opt_with_keep_ref(b, keep_ref),
        }
    }

    /// Runs `lower`, where the next expression should give a `ty`.
    pub(super) fn wanting<R>(
        &mut self,
        ty: Option<&IrType>,
        lower: impl FnOnce(&mut Self) -> R,
    ) -> R {
        let wanted = ty.map(|ty| Wanted {
            ty: ty.clone(),
            claimed: false,
        });
        let outer = std::mem::replace(&mut self.wanted, wanted);
        let result = lower(self);
        self.wanted = outer;
        result
    }

    /// The type the expression being lowered should give, where the program
    /// says so.
    pub(super) fn wanted(&self) -> Option<&IrType> {
        self.wanted.as_ref().map(|wanted| &wanted.ty)
    }

    /// As `wanted`, for an expression whose value is that of a part of it:
    /// what follows is lowered without a wanted type, unless given one.
    pub(super) fn take_wanted(&mut self) -> Option<IrType> {
        self.wanted.take().map(|wanted| wanted.ty)
    }

    /// What each way through the expression at `span` should give: what is
    /// wanted of the expression, or else the trait object that the checker
    /// found to hold all of them.
    pub(super) fn wanted_of_ways(&mut self, span: Span) -> Option<IrType> {
        self.take_wanted().or_else(|| {
            self.typeck_type(span)
                .filter(|ty| matches!(ty, IrType::TraitObject { .. }))
        })
    }

    /// Runs `lower` for one expression. The wanted type is that of the first
    /// one lowered: it says nothing of the parts of it. `pick(if c { 1 }
    /// else { 2 })` for a `dyn` value was refused, since the `if` took it,
    /// and `some(none)` for an `option<option<str>>` made a wrong value.
    pub(super) fn as_expression<R>(&mut self, lower: impl FnOnce(&mut Self) -> R) -> R {
        match &mut self.wanted {
            Some(wanted) if !wanted.claimed => {
                wanted.claimed = true;
                lower(self)
            }
            Some(_) => self.wanting(None, lower),
            None => lower(self),
        }
    }

    /// Goes on with the expression being lowered, found in the other tree.
    pub(super) fn same_expression<R>(&mut self, lower: impl FnOnce(&mut Self) -> R) -> R {
        if let Some(wanted) = &mut self.wanted {
            wanted.claimed = false;
        }
        lower(self)
    }

    /// The value of `code` made into a `wanted`, where a value of another
    /// type can become one: a record a trait object, an array a list.
    pub(super) fn give(
        &mut self,
        value: Option<(ValueId, IrType)>,
        wanted: Option<&IrType>,
        span: Span,
    ) -> Result<Option<(ValueId, IrType)>, LowerError> {
        let (Some(wanted), Some((val, ty))) = (wanted, value.clone()) else {
            return Ok(value);
        };
        // A way that has left gives a 0 for the value it has not. One that
        // never runs (`if true { a } else { b }`) gives a value like any.
        let stands_in = self.has_left() && matches!(ty, IrType::Scalar(_));
        if self.builder.is_current_block_terminated() || stands_in {
            return Ok(value);
        }
        let (val, ty) = self.coerce_branch_mut_ref(val, ty, wanted, span);
        self.coerce_to_trait_object(val, ty, wanted, span).map(Some)
    }

    pub(super) fn lower_value(&mut self, code: Code) -> Lowered {
        match self.lower_code(code, false)? {
            Some(value) => Ok(value),
            None => Ok((self.int_const(0), i64_ty())),
        }
    }

    pub(super) fn int_const(&mut self, value: i64) -> ValueId {
        let result = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::ConstInt {
                result,
                value,
                ty: i64_ty(),
            },
            Some(i64_ty()),
        );
        result
    }

    pub(super) fn branch(&mut self, cond: ValueId, yes: BlockId, no: BlockId) {
        self.builder.push_instr(
            IrInstr::CondBr {
                cond,
                then_block: yes,
                then_args: vec![],
                else_block: no,
                else_args: vec![],
            },
            None,
        );
    }

    pub(super) fn jump(&mut self, target: BlockId, args: Vec<ValueId>) {
        self.builder.push_instr(IrInstr::Br { target, args }, None);
    }

    pub(super) fn names(&self) -> Names {
        Names {
            vars: self.scope.clone(),
            slots: self.scope_slots.clone(),
            cells: self.cell_vars.clone(),
        }
    }

    pub(super) fn set_names(&mut self, names: &Names) {
        self.scope = names.vars.clone();
        self.scope_slots = names.slots.clone();
        self.cell_vars = names.cells.clone();
    }

    /// The way that ends here with `value`, unless the program does not get
    /// here. Its variables are those the names stood for when `hidden` was
    /// `depth` long.
    pub(super) fn way_from_here(
        &self,
        value: Option<(ValueId, IrType)>,
        depth: usize,
        borrows: bool,
    ) -> Option<Way> {
        (!self.builder.is_current_block_terminated()).then(|| Way {
            end: self.builder.current_block(),
            value,
            vars: self.variables_at(depth),
            borrows,
        })
    }

    /// Lowers `code`, which starts at the block `at`, in a scope of its own.
    fn lower_way(
        &mut self,
        names: &Names,
        at: BlockId,
        code: Code,
        keep_ref: bool,
        wanted: Option<&IrType>,
        span: Span,
    ) -> Result<Option<Way>, LowerError> {
        self.set_names(names);
        self.builder.set_current_block(at);
        let depth = self.hidden.len();
        let value = self.in_scope(kept, |this| {
            let value = this.wanting(wanted, |this| this.lower_code(code, keep_ref))?;
            this.give(value, wanted, span)
        })?;
        Ok(self.way_from_here(value, depth, code.is_borrow()))
    }

    /// Goes on at `to`, where `ways` meet, with the value that each brings.
    /// The names mean what they do in `names`, except for what was assigned
    /// on the way.
    pub(super) fn join(
        &mut self,
        to: BlockId,
        result_name: &str,
        names: &Names,
        ways: Vec<Way>,
        span: Span,
    ) -> Lowered {
        let is_unit = |way: &Way| way.value.as_ref().is_some_and(|(_, ty)| is_unit_type(ty));
        let is_int = |way: &Way| way.value.as_ref().is_some_and(|(_, ty)| *ty == i64_ty());
        // A way without a value, as in `if c { f() } else { }`, leaves none to
        // use, and brings the 0 that stands for unit. One that calls a `unit`
        // function brings a `unit` value and `{}` the 0; merged as they were,
        // the native build failed (#195).
        let nothing = ways.iter().any(|way| way.value.is_none())
            || (ways.iter().any(is_unit)
                && ways.iter().any(is_int)
                && ways.iter().all(|way| is_unit(way) || is_int(way)));
        let borrows = ways.iter().any(|way| way.borrows);
        let types = || {
            ways.iter()
                .filter_map(|way| way.value.as_ref().map(|(_, ty)| ty))
        };
        if ways.is_empty() {
            self.builder.note_never(to);
        }
        let result_ty = if nothing {
            i64_ty()
        } else {
            types()
                .find(|ty| !matches!(ty, IrType::MutRef(_)))
                .or_else(|| types().next())
                .cloned()
                .unwrap_or_else(i64_ty)
        };

        let mut values = Vec::new();
        let mut vars = Vec::new();
        for way in ways {
            self.builder.set_current_block(way.end);
            let value = match way.value {
                // The borrow checker compares how the ways lend a variable,
                // and then reads the ones that lend it to change.
                Some((val, _)) if !nothing && borrows => val,
                Some((val, ty)) if !nothing => {
                    self.coerce_branch_mut_ref(val, ty, &result_ty, span).0
                }
                _ => self.int_const(0),
            };
            self.jump(to, vec![]);
            values.push((way.end, value));
            vars.push((way.end, way.vars));
        }
        self.builder.set_current_block(to);
        self.set_names(names);
        let result = self.meeting_param(to, result_name, &result_ty, &values);
        self.merge_variables(to, &names.vars, &vars);
        Ok((result, result_ty))
    }

    /// Whether every way through the code so far has returned, stopped or
    /// jumped elsewhere: what follows `if c { return a } else { return b }`
    /// never runs, and has no value to give.
    pub(super) fn has_left(&self) -> bool {
        !super::generics::can_reach(self.builder.func(), self.builder.current_block())
    }

    /// The types of an operator's operands. One that never comes, as in
    /// `"a" + panic(..)`, has that of the other.
    pub(super) fn operand_types(&self, lhs: IrType, rhs: IrType) -> (IrType, IrType) {
        let float = |ty: &IrType| matches!(ty, IrType::Scalar(DType::F32 | DType::F64));
        if lhs == rhs || float(&lhs) && float(&rhs) || !self.has_left() {
            return (lhs, rhs);
        }
        let ty = if lhs == i64_ty() { rhs } else { lhs };
        (ty.clone(), ty)
    }

    /// What a closure being lowered should return, where the program says so.
    pub(super) fn take_wanted_return(&mut self) -> Option<IrType> {
        match self.take_wanted() {
            Some(IrType::Fn { ret, .. }) => Some(*ret),
            _ => None,
        }
    }

    /// Lowers the body of a closure that should return a `returns`, and gives
    /// its return type.
    pub(super) fn lower_closure_body(
        &mut self,
        body: Code,
        returns: Option<IrType>,
    ) -> Result<IrType, LowerError> {
        self.current_return_ty = returns.clone();
        // `|x: f64| { println(x) }` where a `|f64| -> unit` is wanted: as at
        // the end of a function, the last value is dropped.
        let nothing = returns.clone().filter(super::types::is_unit_type);
        if let Some(nothing) = nothing.filter(|_| body.runs_for_effect()) {
            self.lower_code(body, false)?;
            if !self.has_left() {
                self.leave_function(&[])?;
            }
            self.builder
                .push_instr(IrInstr::Return { values: vec![] }, None);
            return Ok(nothing);
        }
        let value = self.wanting(returns.as_ref(), |this| this.lower_value(body))?;
        let (value, ty) = self
            .give(Some(value), returns.as_ref(), body.span())?
            .unwrap_or_else(|| (self.int_const(0), i64_ty()));
        self.end_closure(value, ty)
    }

    /// Ends the body of a closure or an effect handler, whose value is
    /// `value`, and gives its return type. When every way through it has
    /// returned, that is the type of what they return; when none returns, as
    /// in `|x| panic(..)`, the one it should have.
    pub(super) fn end_closure(&mut self, value: ValueId, ty: IrType) -> Result<IrType, LowerError> {
        if self.has_left() {
            let func = self.builder.func();
            let returned = func.blocks().iter().find_map(|b| match b.instrs.last() {
                Some(IrInstr::Return { values }) => func.value_type(*values.first()?).cloned(),
                _ => None,
            });
            self.builder
                .push_instr(IrInstr::Return { values: vec![] }, None);
            return Ok(returned
                .or_else(|| self.current_return_ty.clone())
                .unwrap_or(ty));
        }
        self.leave_function(&[value])?;
        self.builder.push_instr(
            IrInstr::Return {
                values: vec![value],
            },
            None,
        );
        Ok(ty)
    }

    /// The parameter of `to` that stands for one of `values`: each comes with
    /// the block that brings it.
    fn meeting_param(
        &mut self,
        to: BlockId,
        name: &str,
        ty: &IrType,
        values: &[(BlockId, ValueId)],
    ) -> ValueId {
        let param = self.builder.add_block_param(to, Some(name), ty.clone());
        for (from, value) in values {
            let given = self.builder.append_br_arg(*from, to, *value);
            debug_assert!(given, "a way ends with a jump to where it meets others");
        }
        param
    }

    /// The current block `to` is where `ways` meet: blocks that end by jumping
    /// there, each with the variables as it leaves them. A variable of `outer`
    /// that one of them assigned becomes a parameter.
    pub(super) fn merge_variables(
        &mut self,
        to: BlockId,
        outer: &Variables,
        ways: &[(BlockId, Variables)],
    ) {
        let mut names: Vec<&String> = outer
            .keys()
            .filter(|name| !self.cell_vars.contains_key(*name))
            .collect();
        names.sort();
        for name in names {
            let (before, ty) = &outer[name];
            let values: Vec<(BlockId, ValueId)> = ways
                .iter()
                .map(|(from, vars)| (*from, vars.get(name).map_or(*before, |(val, _)| *val)))
                .collect();
            let value = if values.iter().all(|(_, value)| value == before) {
                *before
            } else {
                let param = self.meeting_param(to, name, ty, &values);
                if let Some(&slot) = self.scope_slots.get(name) {
                    self.builder.map_value_slot_if_unset(param, slot);
                }
                param
            };
            self.scope.insert(name.clone(), (value, ty.clone()));
        }
    }

    /// `if cond { then } else { otherwise }`. Without an `else` it is a
    /// statement, whose value is unit.
    pub(super) fn lower_if(
        &mut self,
        cond: Code,
        then: Code,
        otherwise: Option<Code>,
        span: Span,
        keep_ref: bool,
    ) -> Lowered {
        let wanted = self.wanted_of_ways(span);
        let (cond, _) = self.lower_value(cond)?;
        let names = self.names();
        let from = self.builder.current_block();
        let then_bb = self.builder.create_block(Some("then"));
        let otherwise = otherwise.map(|code| (code, self.builder.create_block(Some("else"))));
        let merge_bb = self.builder.create_block(Some("merge"));
        let Some((otherwise, else_bb)) = otherwise else {
            self.branch(cond, then_bb, merge_bb);
            let way = self.lower_way(&names, then_bb, then, false, None, span)?;
            let mut ways = vec![(from, names.vars.clone())];
            if let Some(way) = way {
                self.jump(merge_bb, vec![]);
                ways.push((way.end, way.vars));
            }
            self.builder.set_current_block(merge_bb);
            self.set_names(&names);
            self.merge_variables(merge_bb, &names.vars, &ways);
            return Ok((self.int_const(0), i64_ty()));
        };
        self.branch(cond, then_bb, else_bb);
        let mut ways = Vec::new();
        for (at, code) in [(then_bb, then), (else_bb, otherwise)] {
            ways.extend(self.lower_way(&names, at, code, keep_ref, wanted.as_ref(), span)?);
        }
        self.join(merge_bb, "if_result", &names, ways, span)
    }

    /// Whether `val`, an option or a result, holds the value `?` and `??`
    /// give, and the type of that value; `None` for any other type.
    fn holds_value(&mut self, val: ValueId, ty: &IrType) -> Option<(ValueId, IrType)> {
        let result = self.builder.fresh_value();
        let (instr, inner) = match ty {
            IrType::Option(inner) => (
                IrInstr::IsSome {
                    result,
                    operand: val,
                },
                (**inner).clone(),
            ),
            IrType::ResultType(ok, _) => (
                IrInstr::IsOk {
                    result,
                    operand: val,
                },
                (**ok).clone(),
            ),
            _ => return None,
        };
        self.builder.push_instr(instr, Some(bool_ty()));
        Some((result, inner))
    }

    fn unwrap_held(&mut self, operand: ValueId, ty: &IrType, inner: &IrType) -> ValueId {
        let result = self.builder.fresh_value();
        let result_ty = inner.clone();
        let instr = match ty {
            IrType::Option(_) => IrInstr::OptionUnwrap {
                result,
                operand,
                result_ty,
            },
            _ => IrInstr::ResultUnwrap {
                result,
                operand,
                result_ty,
            },
        };
        self.builder.push_instr(instr, Some(inner.clone()));
        result
    }

    /// `val?`: the value inside, or out of the `try` body or the function
    /// with the error or `none`. What the scopes on the way hold is dropped,
    /// and their `defer`s run.
    pub(super) fn lower_question_mark(&mut self, val: ValueId, ty: IrType, span: Span) -> Lowered {
        let Some((is_there, inner)) = self.holds_value(val, &ty) else {
            return Err(LowerError::TypeMismatch {
                expected: "result<T,E> or option<T>".to_owned(),
                found: hints::type_name(&ty),
                span,
            });
        };
        let there_bb = self.builder.create_block(Some("try_there"));
        let missing_bb = self.builder.create_block(Some("try_missing"));
        let cont_bb = self.builder.create_block(Some("try_cont"));
        self.branch(is_there, there_bb, missing_bb);

        self.builder.set_current_block(there_bb);
        let there = self.unwrap_held(val, &ty, &inner);
        self.jump(cont_bb, vec![there]);

        self.builder.set_current_block(missing_bb);
        match &ty {
            IrType::ResultType(_, err_ty) => self.raise_error(val, err_ty, span)?,
            _ => {
                let result = self.builder.fresh_value();
                // The function's declared option, not the operand's.
                let result_ty = match &self.current_return_ty {
                    Some(declared @ IrType::Option(_)) => declared.clone(),
                    _ => ty.clone(),
                };
                self.builder.push_instr(
                    IrInstr::MakeNone {
                        result,
                        result_ty: result_ty.clone(),
                    },
                    Some(result_ty),
                );
                self.return_early(result)?;
            }
        }

        self.builder.set_current_block(cont_bb);
        let result = self
            .builder
            .add_block_param(cont_bb, Some("try_result"), inner.clone());
        Ok((result, inner))
    }

    fn return_early(&mut self, value: ValueId) -> Result<(), LowerError> {
        self.leave_function(&[value])?;
        if !self.builder.is_current_block_terminated() {
            self.builder.push_instr(
                IrInstr::Return {
                    values: vec![value],
                },
                None,
            );
        }
        Ok(())
    }

    /// The error in `val` goes to the catch of the enclosing `try`, or is
    /// returned.
    fn raise_error(&mut self, val: ValueId, err_ty: &IrType, span: Span) -> Result<(), LowerError> {
        let error = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::ResultUnwrapErr {
                result: error,
                operand: val,
                result_ty: err_ty.clone(),
            },
            Some(err_ty.clone()),
        );
        if let Some(body) = &mut self.try_body {
            // Every `?` in the body must agree on the error's type.
            match &body.err_ty {
                None => body.err_ty = Some(err_ty.clone()),
                Some(prev) if !assignable(err_ty, prev) && !assignable(prev, err_ty) => {
                    return Err(LowerError::TypeMismatch {
                        expected: format!(
                            "{prev} (the error an earlier `?` in this `try` carries)"
                        ),
                        found: hints::type_name(err_ty),
                        span,
                    });
                }
                Some(_) => {}
            }
            let (catch_bb, drop_depth, hidden_depth) =
                (body.catch_bb, body.drop_depth, body.hidden_depth);
            self.leave_scopes(drop_depth, &[error])?;
            if !self.builder.is_current_block_terminated() {
                let vars = self.variables_at(hidden_depth);
                let from = self.builder.current_block();
                self.jump(catch_bb, vec![error]);
                if let Some(body) = &mut self.try_body {
                    body.jumps.push((from, vars));
                }
            }
            return Ok(());
        }
        // The success side is that of the function's declared result.
        let ok_ty = match &self.current_return_ty {
            Some(IrType::ResultType(ok, _)) => ok.clone(),
            other => {
                return Err(LowerError::TypeMismatch {
                    expected: "a function returning `result` for `?` to return from".into(),
                    found: other
                        .as_ref()
                        .map_or("no return type".to_string(), |t| t.to_string()),
                    span,
                });
            }
        };
        let result = self.builder.fresh_value();
        let result_ty = IrType::ResultType(ok_ty, Box::new(err_ty.clone()));
        self.builder.push_instr(
            IrInstr::MakeErr {
                result,
                value: error,
                result_ty: result_ty.clone(),
            },
            Some(result_ty),
        );
        self.return_early(result)
    }

    /// `try { body } catch param { handler }`.
    pub(super) fn lower_try_catch(
        &mut self,
        body: Code,
        param: &str,
        handler: Code,
        span: Span,
    ) -> Lowered {
        let wanted = self.wanted_of_ways(span);
        let names = self.names();
        let catch_bb = self.builder.create_block(Some("catch"));
        let depth = self.hidden.len();
        let enclosing = self.try_body.replace(TryBody {
            catch_bb,
            err_ty: None,
            drop_depth: self.drop_stack.len(),
            hidden_depth: depth,
            jumps: Vec::new(),
        });
        let at = self.builder.current_block();
        let way = self.lower_way(&names, at, body, true, wanted.as_ref(), span);
        // A `?` in the handler goes to the enclosing `try`, or returns.
        let ended = std::mem::replace(&mut self.try_body, enclosing);
        let mut ways: Vec<Way> = way?.into_iter().collect();

        self.builder.set_current_block(catch_bb);
        self.set_names(&names);
        // Without a `?` in the body, nothing reaches the handler.
        let (err_ty, jumps) = ended.map_or((None, Vec::new()), |b| (b.err_ty, b.jumps));
        let err_ty = err_ty.unwrap_or(IrType::Str);
        let error = self
            .builder
            .add_block_param(catch_bb, Some(param), err_ty.clone());
        self.merge_variables(catch_bb, &names.vars, &jumps);
        let handled = self.in_scope(kept, |this| {
            this.lending(MutBorrows::of(handler), |this| {
                this.bind_scope_var(param, error, err_ty.clone())
            });
            this.own_binding(param, error, &err_ty);
            let value = this.wanting(wanted.as_ref(), |this| this.lower_code(handler, true))?;
            this.give(value, wanted.as_ref(), span)
        })?;
        ways.extend(self.way_from_here(handled, depth, handler.is_borrow()));

        let cont_bb = self.builder.create_block(Some("try_cont"));
        self.join(cont_bb, "try_result", &names, ways, span)
    }

    /// `val ?? default`: the value inside `val`, or else `default`, which
    /// runs only then.
    pub(super) fn lower_null_coal(&mut self, val: Code, default: Code, whole: Span) -> Lowered {
        let wanted = self.wanted_of_ways(whole);
        let span = default.span();
        let (val, ty) = self.lower_value(val)?;
        let Some((is_there, inner)) = self.holds_value(val, &ty) else {
            return Ok((val, ty));
        };
        // Either one is what the other is.
        let wanted = wanted.unwrap_or_else(|| inner.clone());
        let there_bb = self.builder.create_block(Some("nullcoal_there"));
        let default_bb = self.builder.create_block(Some("nullcoal_default"));
        let merge_bb = self.builder.create_block(Some("nullcoal_merge"));
        self.branch(is_there, there_bb, default_bb);

        let names = self.names();
        self.builder.set_current_block(there_bb);
        let there = self.unwrap_held(val, &ty, &inner);
        let there = self.give(Some((there, inner)), Some(&wanted), span)?;
        let mut ways: Vec<Way> = self
            .way_from_here(there, self.hidden.len(), false)
            .into_iter()
            .collect();
        ways.extend(self.lower_way(&names, default_bb, default, false, Some(&wanted), span)?);
        self.join(merge_bb, "nullcoal_res", &names, ways, span)
    }

    /// `lhs && rhs` (`is_or` false) or `lhs || rhs`: `rhs` runs only when
    /// `lhs` leaves the answer open.
    pub(super) fn lower_lazy_bool(
        &mut self,
        lhs: ValueId,
        is_or: bool,
        rhs: Code,
        span: Span,
    ) -> Lowered {
        let known_bb = self.builder.create_block(Some("sc_known"));
        let rhs_bb = self.builder.create_block(Some("sc_rhs"));
        let merge_bb = self.builder.create_block(Some("sc_merge"));
        if is_or {
            self.branch(lhs, known_bb, rhs_bb);
        } else {
            self.branch(lhs, rhs_bb, known_bb);
        }

        let names = self.names();
        self.builder.set_current_block(known_bb);
        let known = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::ConstBool {
                result: known,
                value: is_or,
            },
            Some(bool_ty()),
        );
        let mut ways: Vec<Way> = self
            .way_from_here(Some((known, bool_ty())), self.hidden.len(), false)
            .into_iter()
            .collect();
        ways.extend(self.lower_way(&names, rhs_bb, rhs, false, None, span)?);
        self.join(merge_bb, "sc_result", &names, ways, span)
    }

    /// `select { x from ch => body, ... default => .. }`: runs the arm of a
    /// channel that has a value. Without a default, it asks again until one
    /// has.
    pub(super) fn lower_select(
        &mut self,
        arms: &[SelectArm],
        default: Option<Code>,
        span: Span,
    ) -> Result<(), LowerError> {
        let names = self.names();
        let depth = self.hidden.len();
        let loop_bb = self.builder.create_block(Some("select_loop"));
        let merge_bb = self.builder.create_block(Some("select_merge"));
        self.jump(loop_bb, vec![]);
        self.builder.set_current_block(loop_bb);
        let mut channels = Vec::new();
        for arm in arms {
            channels.push(self.lower_value(arm.channel)?);
        }
        let ready = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::BuiltinCall {
                result: ready,
                name: "select".to_string(),
                args: channels.iter().map(|(channel, _)| *channel).collect(),
                result_ty: i64_ty(),
            },
            Some(i64_ty()),
        );

        let mut ways = Vec::new();
        for (i, (arm, (channel, channel_ty))) in arms.iter().zip(channels).enumerate() {
            let index = self.int_const(i as i64);
            let is_ready = self.builder.fresh_value();
            self.builder.push_instr(
                IrInstr::BinOp {
                    result: is_ready,
                    op: BinOp::CmpEq,
                    lhs: ready,
                    rhs: index,
                    ty: bool_ty(),
                },
                Some(bool_ty()),
            );
            let arm_bb = self.builder.create_block(Some(&format!("select_arm_{i}")));
            let next_bb = self
                .builder
                .create_block(Some(&format!("select_check_{}", i + 1)));
            self.branch(is_ready, arm_bb, next_bb);

            self.builder.set_current_block(arm_bb);
            let elem_ty = match (self.chan_elem_types.get(&channel), channel_ty) {
                (Some(ty), _) => ty.clone(),
                (None, IrType::Chan(elem)) => *elem,
                (None, IrType::Infer) => {
                    return Err(self.undetermined(arm.channel.span(), "what this channel carries"))
                }
                (None, other) => return Err(not_a_channel(arm.channel, arm.binding, &other)),
            };
            let received = self.builder.fresh_value();
            self.builder.push_instr(
                IrInstr::ChanRecv {
                    result: received,
                    chan: channel,
                    elem_ty: elem_ty.clone(),
                },
                Some(elem_ty.clone()),
            );
            self.in_scope(
                |_| None,
                |this| {
                    this.lending(MutBorrows::of(arm.body), |this| {
                        this.bind_scope_var(arm.binding, received, elem_ty.clone())
                    });
                    this.own_binding(arm.binding, received, &elem_ty);
                    this.lower_code(arm.body, false).map(|_| ())
                },
            )?;
            ways.extend(self.way_from_here(None, depth, false));
            self.builder.set_current_block(next_bb);
            self.set_names(&names);
        }
        if let Some(default) = default {
            self.in_scope(|_| None, |this| this.lower_code(default, false).map(|_| ()))?;
            ways.extend(self.way_from_here(None, depth, false));
        } else {
            let ms = self.int_const(1);
            let slept = self.builder.fresh_value();
            self.builder
                .push_instr(IrInstr::SleepMs { result: slept, ms }, Some(i64_ty()));
            self.jump(loop_bb, vec![]);
        }
        self.join(merge_bb, "select_result", &names, ways, span)?;
        Ok(())
    }
}

/// E0124 for a `select` arm that waits on a value of type `ty`.
fn not_a_channel(on: Code, name: &str, ty: &IrType) -> LowerError {
    let span = on.span();
    LowerError::rich(
        "E0124",
        crate::diagnostics::Diagnostic::error(format!(
            "`select` waits on channels, and this is `{}`",
            hints::type_name(ty)
        ))
        .with_primary_span(span.start.0, span.end.0, None)
        .with_help(format!(
            "write the channel itself: `{name} = c => {{ .. }}` receives from `c`, without `recv`"
        )),
    )
}
