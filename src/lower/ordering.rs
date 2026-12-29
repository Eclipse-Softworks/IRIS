//! What `<` means for each type, and the sorting built on it.
//!
//! Numbers, `bool`, `str` and choices whose variants hold nothing have an
//! order of their own, a record the one its `impl Ord` gives, and a tuple is
//! compared part by part: the first part that differs decides. `list_sort`,
//! `list_sorted`, `list_min` and `list_max` order exactly the values that `<`
//! orders. Only numbers, `bool` and `str` could be sorted before
//! (known-issues #155).

use crate::diagnostics::Diagnostic;
use crate::error::LowerError;
use crate::ir::instr::{BinOp, IrInstr};
use crate::ir::types::{DType, IrType};
use crate::ir::value::ValueId;
use crate::parser::ast::AstBinOp;
use crate::parser::lexer::Span;
use crate::pass::derive_ops::{holds_drop, part_without_text};

use super::{dotted, instances, Lowerer};

const I64: IrType = IrType::Scalar(DType::I64);

/// The type as the program writes it.
fn written(ty: &IrType) -> String {
    super::hints::type_name(ty)
        .replace('%', "")
        .replace("enum.", "")
}

/// Whether the runtimes order values of `ty` themselves.
fn runtime_orders(ty: &IrType) -> bool {
    matches!(ty, IrType::Scalar(_) | IrType::Str)
}

impl Lowerer<'_> {
    /// The part of `ty` that keeps it from having an order, if any.
    fn unordered_part(&self, ty: &IrType) -> Option<IrType> {
        let fits = match ty {
            IrType::Scalar(_) | IrType::Str | IrType::Infer => true,
            IrType::Tuple(parts) if !parts.is_empty() => {
                return parts.iter().find_map(|p| self.unordered_part(p));
            }
            IrType::Enum { name, .. } => self
                .module
                .enum_variant_fields(name)
                .is_none_or(|variants| variants.iter().all(Vec::is_empty)),
            IrType::Struct { .. } => self.less_method(ty).is_some(),
            _ => false,
        };
        (!fits).then(|| ty.clone())
    }

    /// The `lt` of a record's `impl Ord`.
    fn less_method(&self, ty: &IrType) -> Option<String> {
        dotted::trait_method_of(self.trait_dispatch.get("lt"), "Ord", ty, "lt", self.module)
    }

    /// E0110 when `func`, which orders the elements of a list, is given
    /// elements without an order.
    pub(super) fn order_diag(&self, func: &str, elem: &IrType, span: Span) -> Option<Diagnostic> {
        let part = self.unordered_part(elem)?;
        let mut message = format!("`{func}` cannot order `{}` values", written(elem));
        if part != *elem {
            message.push_str(&format!(": `{}` has no order", written(&part)));
        }
        let help = match part {
            IrType::Struct { .. } => {
                "give the record an order with `impl Ord`, or work on a list of one of its fields"
            }
            IrType::Enum { .. } => {
                "only a choice whose variants hold nothing has an order; work on a list of keys"
            }
            _ => "work on a list of keys: numbers, text, or tuples of them",
        };
        Some(
            Diagnostic::error(message)
                .with_code("E0110")
                .with_primary_span(span.start.0, span.end.0, None)
                .with_help(help),
        )
    }

    /// E0110 when `func`, which compares the elements of a list, is given
    /// elements without `==`.
    pub(super) fn equality_diag(
        &self,
        func: &str,
        elem: &IrType,
        span: Span,
    ) -> Option<Diagnostic> {
        let part = part_without_text(elem, self.module).or_else(|| {
            matches!(elem, IrType::Tensor { .. } | IrType::Sparse(_)).then(|| elem.clone())
        })?;
        let mut message = format!("`{func}` cannot compare `{}` values", written(elem));
        if part != *elem {
            message.push_str(&format!(": `{}` has no `==`", written(&part)));
        }
        Some(
            Diagnostic::error(message)
                .with_code("E0110")
                .with_primary_span(span.start.0, span.end.0, None)
                .with_help("work on a list of keys that can be compared"),
        )
    }

    /// E0110 when `func` cannot list the keys of a map: a map keeps a key
    /// that has a `drop` by its text only, so that the key is dropped as any
    /// other value is, and does not find one without text again.
    pub(super) fn keys_diag(&self, func: &str, key: &IrType, span: Span) -> Option<Diagnostic> {
        let help = if part_without_text(key, self.module).is_some() {
            "a key is found by its text, and a part of this one has none"
        } else if holds_drop(key, self.module) {
            "a map keeps only the text of keys with a `drop`; keep the keys in a `list`"
        } else if func == "sorted_keys" {
            return self.order_diag(func, key, span);
        } else {
            return None;
        };
        Some(
            Diagnostic::error(format!("`{func}` cannot give back `{}` keys", written(key)))
                .with_code("E0110")
                .with_primary_span(span.start.0, span.end.0, None)
                .with_help(help),
        )
    }

    /// `lhs op rhs` for two tuples, or for two records whose `impl Ord` has `lt`
    /// but no method for `op`, if `op` asks for an order they have.
    pub(super) fn lower_by_less(
        &mut self,
        op: AstBinOp,
        lhs: ValueId,
        rhs: ValueId,
        ty: &IrType,
        span: Span,
    ) -> Option<Result<ValueId, LowerError>> {
        // `a > b` is `b < a`, and `a <= b` is `!(b < a)`.
        let (first, second, not) = match op {
            AstBinOp::CmpLt => (lhs, rhs, false),
            AstBinOp::CmpGt => (rhs, lhs, false),
            AstBinOp::CmpLe => (rhs, lhs, true),
            AstBinOp::CmpGe => (lhs, rhs, true),
            _ => return None,
        };
        if !matches!(ty, IrType::Tuple(_) | IrType::Struct { .. })
            || self.unordered_part(ty).is_some()
        {
            return None;
        }
        Some(self.less(first, second, ty, span).and_then(|less| {
            if !not {
                return Ok(less);
            }
            let swapped = self.choose(
                "not_less",
                less,
                vec![IrType::Scalar(DType::Bool)],
                |s| Ok(vec![s.const_bool(false)]),
                |s| Ok(vec![s.const_bool(true)]),
            )?;
            Ok(swapped[0])
        }))
    }

    /// `a < b`, for a type with an order (`unordered_part`).
    pub(super) fn less(
        &mut self,
        a: ValueId,
        b: ValueId,
        ty: &IrType,
        span: Span,
    ) -> Result<ValueId, LowerError> {
        match ty {
            IrType::Struct { .. } => {
                let bool_ty = IrType::Scalar(DType::Bool);
                let Some(full) = self.less_method(ty) else {
                    return Ok(self.bin(BinOp::CmpLt, a, b, ty));
                };
                let callee = instances::instance(&full, ty, self.module)?;
                let result = self.builder.fresh_value();
                self.builder.push_instr(
                    IrInstr::Call {
                        result: Some(result),
                        callee,
                        args: vec![a, b],
                        result_ty: Some(bool_ty.clone()),
                    },
                    Some(bool_ty),
                );
                Ok(result)
            }
            IrType::Tuple(parts) => self.less_from(0, a, b, parts, span),
            _ => Ok(self.bin(BinOp::CmpLt, a, b, ty)),
        }
    }

    /// `a < b` by the parts of two tuples from `at` on: the first part that
    /// differs decides.
    fn less_from(
        &mut self,
        at: usize,
        a: ValueId,
        b: ValueId,
        parts: &[IrType],
        span: Span,
    ) -> Result<ValueId, LowerError> {
        let ty = &parts[at];
        let x = self.tuple_part(a, at, ty);
        let y = self.tuple_part(b, at, ty);
        let less = self.less(x, y, ty, span)?;
        if at + 1 == parts.len() {
            return Ok(less);
        }
        let bool_ty = IrType::Scalar(DType::Bool);
        let decided = self.choose(
            "tuple_less",
            less,
            vec![bool_ty.clone()],
            |s| Ok(vec![s.const_bool(true)]),
            |s| {
                let greater = s.less(y, x, ty, span)?;
                s.choose(
                    "tuple_greater",
                    greater,
                    vec![bool_ty],
                    |s| Ok(vec![s.const_bool(false)]),
                    |s| Ok(vec![s.less_from(at + 1, a, b, parts, span)?]),
                )
            },
        )?;
        Ok(decided[0])
    }

    fn tuple_part(&mut self, base: ValueId, index: usize, ty: &IrType) -> ValueId {
        let result = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::GetElement {
                result,
                base,
                index,
                result_ty: ty.clone(),
            },
            Some(ty.clone()),
        );
        result
    }

    fn const_bool(&mut self, value: bool) -> ValueId {
        let result = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::ConstBool { result, value },
            Some(IrType::Scalar(DType::Bool)),
        );
        result
    }

    /// Sorts `list` in place; equal elements keep their order.
    ///
    /// The runtimes sort what they order themselves. Everything else is
    /// sorted by the same merge sort on both backends: runs of `width`
    /// sorted elements are merged in pairs, from a copy back into the list,
    /// with `width` doubled every time.
    pub(super) fn sort_in_place(
        &mut self,
        list: ValueId,
        elem: &IrType,
        span: Span,
    ) -> Result<(), LowerError> {
        if runtime_orders(elem) || matches!(elem, IrType::Infer) {
            self.builder.push_instr(IrInstr::ListSort { list }, None);
            return Ok(());
        }
        let list_ty = IrType::List(Box::new(elem.clone()));
        let len = self.list_len(list);
        let one = self.const_i64(1);
        self.while_loop(
            "sort_width",
            vec![(one, I64)],
            |s, st| s.bin(BinOp::CmpLt, st[0], len, &I64),
            |s, st| {
                let width = st[0];
                let empty = s.list_new(elem);
                let from = s.builder.fresh_value();
                s.builder.push_instr(
                    IrInstr::ListConcat {
                        result: from,
                        lhs: list,
                        rhs: empty,
                    },
                    Some(list_ty.clone()),
                );
                let zero = s.const_i64(0);
                s.while_loop(
                    "sort_runs",
                    vec![(zero, I64)],
                    |s, st| s.bin(BinOp::CmpLt, st[0], len, &I64),
                    |s, st| {
                        let low = st[0];
                        let mid = s.bin(BinOp::Add, low, width, &I64);
                        let mid = s.bin(BinOp::Min, mid, len, &I64);
                        let high = s.bin(BinOp::Add, mid, width, &I64);
                        let high = s.bin(BinOp::Min, high, len, &I64);
                        s.merge_runs([list, from], [low, mid, high], elem, span)?;
                        Ok(vec![high])
                    },
                )?;
                Ok(vec![s.bin(BinOp::Add, width, width, &I64)])
            },
        )?;
        Ok(())
    }

    /// Merges the sorted runs `low..mid` and `mid..high` of `from` into the
    /// same places of `list`.
    fn merge_runs(
        &mut self,
        [list, from]: [ValueId; 2],
        [low, mid, high]: [ValueId; 3],
        elem: &IrType,
        span: Span,
    ) -> Result<(), LowerError> {
        let bool_ty = IrType::Scalar(DType::Bool);
        self.while_loop(
            "sort_merge",
            vec![(low, I64), (low, I64), (mid, I64)],
            |s, st| s.bin(BinOp::CmpLt, st[0], high, &I64),
            |s, st| {
                let (at, left, right) = (st[0], st[1], st[2]);
                let left_done = s.bin(BinOp::CmpGe, left, mid, &I64);
                let take_right = s.choose(
                    "sort_left_done",
                    left_done,
                    vec![bool_ty.clone()],
                    |s| Ok(vec![s.const_bool(true)]),
                    |s| {
                        let right_done = s.bin(BinOp::CmpGe, right, high, &I64);
                        s.choose(
                            "sort_right_done",
                            right_done,
                            vec![bool_ty.clone()],
                            |s| Ok(vec![s.const_bool(false)]),
                            |s| {
                                // The left one goes first unless the right
                                // one is less: equal elements keep their order.
                                let x = s.list_get(from, left, elem);
                                let y = s.list_get(from, right, elem);
                                Ok(vec![s.less(y, x, elem, span)?])
                            },
                        )
                    },
                )?;
                let one = s.const_i64(1);
                let next = s.choose(
                    "sort_take",
                    take_right[0],
                    vec![I64, I64],
                    |s| {
                        s.move_element(list, at, from, right, elem);
                        Ok(vec![left, s.bin(BinOp::Add, right, one, &I64)])
                    },
                    |s| {
                        s.move_element(list, at, from, left, elem);
                        Ok(vec![s.bin(BinOp::Add, left, one, &I64), right])
                    },
                )?;
                Ok(vec![s.bin(BinOp::Add, at, one, &I64), next[0], next[1]])
            },
        )?;
        Ok(())
    }

    /// `list[at] = from[index]`
    fn move_element(
        &mut self,
        list: ValueId,
        at: ValueId,
        from: ValueId,
        index: ValueId,
        elem: &IrType,
    ) {
        let value = self.list_get(from, index, elem);
        self.builder.push_instr(
            IrInstr::ListSet {
                list,
                index: at,
                value,
            },
            None,
        );
    }

    /// `while cond(state) { state = body(state) }`; returns the last state.
    pub(super) fn while_loop<C, B>(
        &mut self,
        label: &str,
        state: Vec<(ValueId, IrType)>,
        cond: C,
        body: B,
    ) -> Result<Vec<ValueId>, LowerError>
    where
        C: FnOnce(&mut Self, &[ValueId]) -> ValueId,
        B: FnOnce(&mut Self, &[ValueId]) -> Result<Vec<ValueId>, LowerError>,
    {
        let [header, body_bb, exit] = ["header", "body", "exit"].map(|part| {
            self.builder
                .create_block(Some(format!("{label}_{part}").as_str()))
        });
        let params: Vec<ValueId> = state
            .iter()
            .map(|(_, t)| self.builder.add_block_param(header, None, t.clone()))
            .collect();
        let finals: Vec<ValueId> = state
            .iter()
            .map(|(_, t)| self.builder.add_block_param(exit, None, t.clone()))
            .collect();
        let args = state.iter().map(|(v, _)| *v).collect();
        self.builder.push_instr(
            IrInstr::Br {
                target: header,
                args,
            },
            None,
        );
        self.builder.set_current_block(header);
        let more = cond(self, &params);
        self.builder.push_instr(
            IrInstr::CondBr {
                cond: more,
                then_block: body_bb,
                then_args: vec![],
                else_block: exit,
                else_args: params.clone(),
            },
            None,
        );
        self.builder.set_current_block(body_bb);
        let args = body(self, &params)?;
        self.builder.push_instr(
            IrInstr::Br {
                target: header,
                args,
            },
            None,
        );
        self.builder.set_current_block(exit);
        Ok(finals)
    }
}
