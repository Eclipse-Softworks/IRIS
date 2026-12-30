//! Structured THIR expression and statement lowering.

use crate::error::LowerError;
use crate::ir::function::Param;
use crate::ir::instr::{BinOp, IrInstr, ScalarUnaryOp};
use crate::ir::module::IrFunctionBuilder;
use crate::ir::types::{DType, IrType};
use crate::ir::value::ValueId;
use crate::parser::ast::AstBinOp;
use crate::parser::lexer::Span;

use super::control::Code;
use super::rebound::{unwrap_mut_borrow_target_thir, Stmts};
use super::{
    assignable, binop_mismatch_thir, get_qualified_enum_name_thir, hints, no_such_field,
    not_indexable, resolve_qualifier, synth_marker_at, thir_block_migratable, thir_expr_migratable,
    Lowerer, SynthMarker, IN_THIR_LOWER,
};

impl<'m> Lowerer<'m> {
    /// Try to lower a THIR expression structurally, auto-dereferencing `MutRef(T)`
    /// to `T`. Returns `None` when the form is not migrated yet (caller falls
    /// back to the AST), and `Some` with the result or a real error otherwise.
    pub(super) fn try_lower_thir_expr(
        &mut self,
        e: &crate::thir::ThirExpr,
    ) -> Option<Result<(ValueId, IrType), LowerError>> {
        let (val, ty) = match self.try_lower_thir_expr_keep_ref(e)? {
            Ok(r) => r,
            Err(err) => return Some(Err(err)),
        };
        Some(Ok(self.auto_deref_if_mut_ref(val, ty, e.span)))
    }

    pub(super) fn try_lower_thir_expr_keep_ref(
        &mut self,
        e: &crate::thir::ThirExpr,
    ) -> Option<Result<(ValueId, IrType), LowerError>> {
        self.as_expression(|this| this.try_lower_thir_expr_here(e))
    }

    fn try_lower_thir_expr_here(
        &mut self,
        e: &crate::thir::ThirExpr,
    ) -> Option<Result<(ValueId, IrType), LowerError>> {
        struct InThirGuard(bool);
        impl Drop for InThirGuard {
            fn drop(&mut self) {
                IN_THIR_LOWER.with(|c| c.set(self.0));
            }
        }
        let _in_thir_guard = InThirGuard(IN_THIR_LOWER.with(|c| c.replace(true)));
        let writeback_mark = self.thir_ref_writebacks.len();
        let result = match &e.kind {
            crate::thir::ThirExprKind::Literal(lit) => Some(self.lower_thir_literal(lit, e.span)),
            crate::thir::ThirExprKind::Value { name, .. } => {
                if name == "none" {
                    let elem = match self.wanted() {
                        Some(IrType::Option(el)) => Some((**el).clone()),
                        _ => self.typeck_hint(e.span).and_then(|h| h.part(0)),
                    };
                    let elem = match elem {
                        Some(el) => el,
                        None => {
                            return Some(Err(
                                self.undetermined(e.span, "what this `none` would hold")
                            ))
                        }
                    };
                    let result_ty = IrType::Option(Box::new(elem));
                    let result = self.builder.fresh_value();
                    self.builder.push_instr(
                        IrInstr::MakeNone {
                            result,
                            result_ty: result_ty.clone(),
                        },
                        Some(result_ty.clone()),
                    );
                    return Some(Ok((result, result_ty)));
                }
                let resolved_name = self.resolve_unqualified_name(name);
                if !self.scope.contains_key(&resolved_name) {
                    if let Some((_, ty)) = self.module.state_slot(name) {
                        let ty = ty.clone();
                        return Some(Ok(self.state_get(name, ty)));
                    }
                    if let Some(function) = super::declaration_of(&resolved_name) {
                        let params: Vec<crate::thir::ThirParam> = function
                            .params
                            .iter()
                            .enumerate()
                            .map(|(index, parameter)| crate::thir::ThirParam {
                                name: format!("__fnref_arg_{index}"),
                                ty: Some(parameter.ty.clone()),
                                default: None,
                            })
                            .collect();
                        let body = crate::thir::ThirExpr {
                            kind: crate::thir::ThirExprKind::Call {
                                callee: resolved_name.clone(),
                                target: crate::hir::Resolution::Unknown,
                                args: params
                                    .iter()
                                    .map(|p| crate::thir::ThirExpr {
                                        kind: crate::thir::ThirExprKind::Value {
                                            name: p.name.clone(),
                                            resolution: crate::hir::Resolution::Local,
                                        },
                                        ty: crate::thir::ThirType::Open,
                                        span: e.span,
                                    })
                                    .collect(),
                                named_args: vec![],
                            },
                            ty: crate::thir::ThirType::Open,
                            span: e.span,
                        };
                        return Some(self.lower_thir_lambda(&params, &body, e.span));
                    }
                    if let Some(ret_ty) = self.fn_sigs.get(&resolved_name).cloned() {
                        let fn_ty = IrType::Fn {
                            params: vec![],
                            ret: Box::new(ret_ty),
                        };
                        let result = self.builder.fresh_value();
                        self.builder.push_instr(
                            IrInstr::MakeClosure {
                                result,
                                fn_name: resolved_name,
                                captures: vec![],
                                result_ty: fn_ty.clone(),
                            },
                            Some(fn_ty.clone()),
                        );
                        return Some(Ok((result, fn_ty)));
                    }
                }
                let r = self
                    .load_scope_var(&resolved_name)
                    .ok_or_else(|| self.unknown_name_thir(name, e.span, None));
                if r.is_ok() {
                    self.record_read_place(name, e.span);
                }
                Some(r)
            }
            crate::thir::ThirExprKind::UnaryOp { op, expr: inner } => {
                if let (
                    crate::parser::ast::AstUnaryOp::Neg,
                    crate::thir::ThirExprKind::Literal(crate::thir::ThirLiteral::Int(value)),
                ) = (op, &inner.kind)
                {
                    if let Some(value) = value.checked_neg() {
                        return Some(Ok(self.whole_number(value, inner.span)));
                    }
                }
                match self.try_lower_thir_expr(inner) {
                    Some(Ok((v, t))) => Some(self.lower_thir_unary(*op, v, t, e.span)),
                    Some(Err(err)) => Some(Err(err)),
                    None => None,
                }
            }
            crate::thir::ThirExprKind::Tuple(elements) => {
                let mut vals = Vec::with_capacity(elements.len());
                let mut tys = Vec::with_capacity(elements.len());
                let mut shared = None;
                let wanted = self.take_wanted();
                for (i, el) in elements.iter().enumerate() {
                    // The parts of a payload matched together: what is
                    // borrowed stays borrowed in the tuple.
                    let is_payload = Self::is_payload_name(Self::thir_place_root_name(el));
                    let lowered = if is_payload {
                        self.lower_thir_expr_req(el)
                    } else {
                        let wanted = wanted.clone().and_then(|ty| super::part_type(ty, Some(i)));
                        self.lower_thir_assigned(el, wanted.as_ref())
                    };
                    let (v, t) = match lowered {
                        Ok(part) => part,
                        Err(err) => return Some(Err(err)),
                    };
                    if is_payload {
                        shared =
                            shared.or_else(|| self.builder.shared_ref_name(v).map(str::to_owned));
                    }
                    vals.push(v);
                    tys.push(t);
                }
                let result_ty = if tys.is_empty() {
                    super::types::unit_type()
                } else {
                    IrType::Tuple(tys)
                };
                let result = self.builder.fresh_value();
                self.builder.push_instr(
                    IrInstr::MakeTuple {
                        result,
                        elements: vals,
                        result_ty: result_ty.clone(),
                    },
                    Some(result_ty.clone()),
                );
                if let Some(root) = shared {
                    self.builder.mark_shared_ref(result, &root);
                }
                Some(Ok((result, result_ty)))
            }
            crate::thir::ThirExprKind::TupleIndex { base, index } => {
                match self.resolve_thir_place(base) {
                    Some(Ok((base_val, base_ty, base_place))) => {
                        let (base_val, base_ty) =
                            self.held_in_ref(base_val, base_ty, *index, e.span);
                        if let Some(part) = self.read_payload(base_val, &base_ty, *index, e.span) {
                            return Some(Ok(part));
                        }
                        let elem_types =
                            match &base_ty {
                                IrType::Tuple(elems) => elems.clone(),
                                _ => {
                                    return Some(Err(LowerError::rich(
                                        "E0124",
                                        crate::diagnostics::Diagnostic::error(format!(
                                            "`.N` takes an element of a tuple, but this is `{}`",
                                            hints::type_name(&base_ty)
                                        ))
                                        .with_primary_span(e.span.start.0, e.span.end.0, None),
                                    )));
                                }
                            };
                        if *index >= elem_types.len() {
                            return Some(Err(LowerError::rich(
                                "E0125",
                                crate::diagnostics::Diagnostic::error(format!(
                                    "tuple index {} is out of range: the tuple has {} elements",
                                    index,
                                    elem_types.len()
                                ))
                                .with_primary_span(
                                    e.span.start.0,
                                    e.span.end.0,
                                    None,
                                ),
                            )));
                        }
                        let result_ty = elem_types[*index].clone();
                        if let Some((slot, mut projections)) = base_place {
                            projections.push(*index);
                            self.builder.record_place_event(
                                crate::ir::function::PlaceEventKind::Read { slot, projections },
                                e.span.start.0,
                                e.span.end.0,
                            );
                        }
                        let result = self.builder.fresh_value();
                        self.builder.push_instr(
                            IrInstr::GetElement {
                                result,
                                base: base_val,
                                index: *index,
                                result_ty: result_ty.clone(),
                            },
                            Some(result_ty.clone()),
                        );
                        Some(Ok((result, result_ty)))
                    }
                    Some(Err(err)) => Some(Err(err)),
                    None => None,
                }
            }
            crate::thir::ThirExprKind::Field { base, field, index } => {
                if let crate::thir::ThirExprKind::Value {
                    name: base_name, ..
                } = &base.as_ref().kind
                {
                    if !self.scope.contains_key(base_name) {
                        let full = format!("{}__{}", resolve_qualifier(base_name), field);
                        if let Some(value) = self.constant(&full) {
                            return Some(value);
                        }
                        // `lib.twice`: a function of a brought file as a value.
                        if self.is_function(&full) {
                            return self.try_lower_thir_expr(&crate::thir::ThirExpr {
                                kind: crate::thir::ThirExprKind::Value {
                                    name: full,
                                    resolution: crate::hir::Resolution::Unknown,
                                },
                                ty: crate::thir::ThirType::Open,
                                span: e.span,
                            });
                        }
                    }
                    let resolved_enum = self.resolve_unqualified_name(base_name);
                    if let Some(variants) = self.module.enum_def(&resolved_enum) {
                        let variants = variants.clone();
                        let variant_idx =
                            match variants.iter().position(|v| v == field) {
                                Some(idx) => idx,
                                None => {
                                    return Some(Err(LowerError::rich(
                                        "E0122",
                                        crate::diagnostics::Diagnostic::error(format!(
                                            "`{1}` has no variant `{0}`",
                                            field,
                                            hints::own_name(&resolved_enum)
                                        ))
                                        .with_primary_span(e.span.start.0, e.span.end.0, None),
                                    )));
                                }
                            };
                        let none: &[crate::thir::ThirExpr] = &[];
                        return Some(self.make_variant(
                            &resolved_enum,
                            variants,
                            variant_idx,
                            none,
                            &[],
                            e.span,
                        ));
                    }
                }
                if let Some(enum_name) = get_qualified_enum_name_thir(base.as_ref()) {
                    if let Some(variants) = self.module.enum_def(&enum_name) {
                        let variants = variants.clone();
                        let variant_idx =
                            match variants.iter().position(|v| v == field) {
                                Some(idx) => idx,
                                None => {
                                    return Some(Err(LowerError::rich(
                                        "E0122",
                                        crate::diagnostics::Diagnostic::error(format!(
                                            "`{1}` has no variant `{0}`",
                                            field,
                                            hints::own_name(&enum_name)
                                        ))
                                        .with_primary_span(e.span.start.0, e.span.end.0, None),
                                    )));
                                }
                            };
                        let none: &[crate::thir::ThirExpr] = &[];
                        return Some(self.make_variant(
                            &enum_name,
                            variants,
                            variant_idx,
                            none,
                            &[],
                            e.span,
                        ));
                    }
                }
                match self.resolve_thir_place(base) {
                    Some(Ok((base_val, base_ty, base_place))) => {
                        // `r.f` where `r: &mut Rec` reads the record it points to,
                        // as `(*r).f` does (`&Rec` is already the record itself).
                        let (base_val, base_ty, base_place) =
                            if matches!(base_ty, IrType::MutRef(_)) {
                                let (v, t) =
                                    self.auto_deref_if_mut_ref(base_val, base_ty, base.span);
                                (v, t, None)
                            } else {
                                (base_val, base_ty, base_place)
                            };
                        if let IrType::Grad(inner) = &base_ty {
                            let inner_ty = *inner.clone();
                            let result = self.builder.fresh_value();
                            let (instr, ret_ty) =
                                if field == "value" {
                                    (
                                        IrInstr::GradValue {
                                            result,
                                            operand: base_val,
                                            ty: inner_ty.clone(),
                                        },
                                        inner_ty,
                                    )
                                } else if field == "grad" || field == "tangent" {
                                    (
                                        IrInstr::GradTangent {
                                            result,
                                            operand: base_val,
                                            ty: inner_ty.clone(),
                                        },
                                        inner_ty,
                                    )
                                } else {
                                    return Some(Err(LowerError::rich(
                                        "E0113",
                                        crate::diagnostics::Diagnostic::error(format!(
                                            "`grad<T>` has no field `{}`: use `.value` or `.grad`",
                                            field
                                        ))
                                        .with_primary_span(e.span.start.0, e.span.end.0, None),
                                    )));
                                };
                            self.builder.push_instr(instr, Some(ret_ty.clone()));
                            Some(Ok((result, ret_ty)))
                        } else {
                            let struct_fields = match &base_ty {
                                IrType::Struct {
                                    name: s_name,
                                    fields,
                                } => {
                                    if let Some(def_fields) = self.local_struct_defs.get(s_name) {
                                        def_fields.clone()
                                    } else if let Some(def_fields) = self.module.struct_def(s_name)
                                    {
                                        def_fields.clone()
                                    } else {
                                        let resolved = self.resolve_unqualified_name(s_name);
                                        if let Some(def_fields) = self.module.struct_def(&resolved)
                                        {
                                            def_fields.clone()
                                        } else {
                                            fields.to_vec()
                                        }
                                    }
                                }
                                _ => {
                                    return Some(Err(LowerError::rich(
                                        "E0124",
                                        crate::diagnostics::Diagnostic::error(format!(
                                            "`{}` has no fields: only records do",
                                            hints::type_name(&base_ty)
                                        ))
                                        .with_primary_span(e.span.start.0, e.span.end.0, None),
                                    )));
                                }
                            };
                            let field_index = match index {
                                Some(i)
                                    if struct_fields
                                        .get(*i)
                                        .map(|(n, _)| n == field)
                                        .unwrap_or(false) =>
                                {
                                    *i
                                }
                                _ => match struct_fields.iter().position(|(n, _)| n == field) {
                                    Some(i) => i,
                                    None => {
                                        let at = Span::new(
                                            e.span.end.0.saturating_sub(field.len() as u32),
                                            e.span.end.0,
                                        );
                                        return Some(Err(no_such_field(
                                            &hints::type_name(&base_ty),
                                            field,
                                            &struct_fields,
                                            at,
                                        )));
                                    }
                                },
                            };
                            let result_ty = struct_fields[field_index].1.clone();
                            if let Some((slot, mut projections)) = base_place {
                                projections.push(field_index);
                                self.builder.record_place_event(
                                    crate::ir::function::PlaceEventKind::Read { slot, projections },
                                    e.span.start.0,
                                    e.span.end.0,
                                );
                            }
                            let result = self.builder.fresh_value();
                            self.builder.push_instr(
                                IrInstr::GetField {
                                    result,
                                    base: base_val,
                                    field_index,
                                    result_ty: result_ty.clone(),
                                },
                                Some(result_ty.clone()),
                            );
                            Some(Ok((result, result_ty)))
                        }
                    }
                    Some(Err(err)) => Some(Err(err)),
                    None => None,
                }
            }
            crate::thir::ThirExprKind::Map {
                entries,
                key_ty,
                val_ty,
            } => {
                let (key_ty, val_ty) = if let Some(IrType::Map(k, v)) = self.wanted() {
                    (*k.clone(), *v.clone())
                } else {
                    let k = key_ty
                        .clone()
                        .or_else(|| self.typeck_hint(e.span).and_then(|h| h.part(0)))
                        .or_else(|| {
                            entries
                                .first()
                                .and_then(|(k, _)| self.infer_thir_expr_type_simple(k))
                        });
                    let v = val_ty
                        .clone()
                        .or_else(|| self.typeck_hint(e.span).and_then(|h| h.part(1)))
                        .or_else(|| {
                            entries
                                .first()
                                .and_then(|(_, v)| self.infer_thir_expr_type_simple(v))
                        });
                    match (k, v) {
                        (Some(k), Some(v)) => (k, v),
                        _ => {
                            return Some(Err(
                                self.undetermined(e.span, "the key and value types of this map")
                            ));
                        }
                    }
                };
                let map_ty = IrType::Map(Box::new(key_ty.clone()), Box::new(val_ty.clone()));
                let result = self.builder.fresh_value();
                self.builder.push_instr(
                    IrInstr::MapNew {
                        result,
                        key_ty: key_ty.clone(),
                        val_ty: val_ty.clone(),
                    },
                    Some(map_ty.clone()),
                );
                for (k, v) in entries {
                    let key_id = match self.lower_thir_assigned(k, Some(&key_ty)) {
                        Ok((v, _)) => v,
                        Err(err) => return Some(Err(err)),
                    };
                    let val_id = match self.lower_thir_assigned(v, Some(&val_ty)) {
                        Ok((v, _)) => v,
                        Err(err) => return Some(Err(err)),
                    };
                    self.builder.push_instr(
                        IrInstr::MapSet {
                            map: result,
                            key: key_id,
                            value: val_id,
                        },
                        None,
                    );
                }
                Some(Ok((result, map_ty)))
            }
            crate::thir::ThirExprKind::BinOp { op, lhs, rhs } => {
                if matches!(op, AstBinOp::And | AstBinOp::Or) {
                    return Some(self.lower_thir_short_circuit(*op, lhs, rhs, e.span));
                }
                let (lhs_val, lhs_ty) = match self.try_lower_thir_expr(lhs) {
                    Some(Ok(r)) => r,
                    Some(Err(e)) => return Some(Err(e)),
                    None => return None,
                };
                let (rhs_val, rhs_ty) = match self.try_lower_thir_expr(rhs) {
                    Some(Ok(r)) => r,
                    Some(Err(e)) => return Some(Err(e)),
                    None => return None,
                };
                let (lhs_ty, rhs_ty) = self.operand_types(lhs_ty, rhs_ty);
                let is_mul = matches!(op, AstBinOp::Mul);
                let special = matches!(
                    (&lhs_ty, &rhs_ty),
                    (IrType::Str, IrType::Str)
                        | (IrType::Scalar(DType::F32), IrType::Scalar(DType::F64))
                        | (IrType::Scalar(DType::F64), IrType::Scalar(DType::F32))
                        | (IrType::Grad(_), IrType::Scalar(_))
                        | (IrType::Scalar(_), IrType::Grad(_))
                ) || (is_mul
                    && matches!(
                        (&lhs_ty, &rhs_ty),
                        (IrType::Str, _)
                            | (_, IrType::Str)
                            | (IrType::Sparse(_), IrType::Scalar(_))
                            | (IrType::Scalar(_), IrType::Sparse(_))
                    ));
                if lhs_ty != rhs_ty && !special {
                    return Some(Err(binop_mismatch_thir(
                        *op, lhs, &lhs_ty, rhs, &rhs_ty, e.span,
                    )));
                }
                Some(self.lower_binop_expr(*op, lhs_val, lhs_ty, rhs_val, rhs_ty, e.span))
            }
            crate::thir::ThirExprKind::Index { base, indices } => {
                let (base_val, base_ty) = match self.try_lower_thir_expr(base) {
                    Some(Ok(r)) => r,
                    Some(Err(e)) => return Some(Err(e)),
                    None => return None,
                };
                if let IrType::Array { elem, .. } | IrType::Slice { elem, .. } = &base_ty {
                    let elem_ty = (**elem).clone();
                    if indices.len() != 1 {
                        return Some(Err(LowerError::rich(
                            "E0125",
                            crate::diagnostics::Diagnostic::error(
                                "an array or slice takes exactly 1 index".to_string(),
                            )
                            .with_primary_span(
                                e.span.start.0,
                                e.span.end.0,
                                None,
                            ),
                        )));
                    }
                    let (idx_val, _) = match self.try_lower_thir_expr(&indices[0]) {
                        Some(Ok(r)) => r,
                        Some(Err(e)) => return Some(Err(e)),
                        None => return None,
                    };
                    let result = self.builder.fresh_value();
                    self.builder.push_instr(
                        IrInstr::ArrayLoad {
                            result,
                            array: base_val,
                            index: idx_val,
                            elem_ty: elem_ty.clone(),
                        },
                        Some(elem_ty.clone()),
                    );
                    return Some(Ok((result, elem_ty)));
                }
                if let IrType::List(elem) = &base_ty {
                    let elem_ty = (**elem).clone();
                    if indices.len() != 1 {
                        return Some(Err(LowerError::rich(
                            "E0125",
                            crate::diagnostics::Diagnostic::error(
                                "a list takes exactly 1 index".to_string(),
                            )
                            .with_primary_span(
                                e.span.start.0,
                                e.span.end.0,
                                None,
                            ),
                        )));
                    }
                    let (index, _) = match self.try_lower_thir_expr(&indices[0]) {
                        Some(Ok(r)) => r,
                        Some(Err(e)) => return Some(Err(e)),
                        None => return None,
                    };
                    let result = self.builder.fresh_value();
                    self.builder.push_instr(
                        IrInstr::ListGet {
                            result,
                            list: base_val,
                            index,
                            elem_ty: elem_ty.clone(),
                        },
                        Some(elem_ty.clone()),
                    );
                    return Some(Ok((result, elem_ty)));
                }
                let elem_ty = match &base_ty {
                    IrType::Tensor { dtype, .. } => IrType::Scalar(*dtype),
                    other => {
                        return Some(Err(not_indexable(other, e.span)));
                    }
                };
                let mut idx_vals = Vec::new();
                for idx in indices {
                    let (iv, _) = match self.try_lower_thir_expr(idx) {
                        Some(Ok(r)) => r,
                        Some(Err(e)) => return Some(Err(e)),
                        None => return None,
                    };
                    idx_vals.push(iv);
                }
                let result = self.builder.fresh_value();
                self.builder.push_instr(
                    IrInstr::Load {
                        result,
                        tensor: base_val,
                        indices: idx_vals,
                        result_ty: elem_ty.clone(),
                    },
                    Some(elem_ty.clone()),
                );
                Some(Ok((result, elem_ty)))
            }
            crate::thir::ThirExprKind::Cast {
                expr: inner,
                ty,
                resolved,
            } => {
                let (operand_val, from_ty) = match self.try_lower_thir_expr(inner) {
                    Some(Ok(r)) => r,
                    Some(Err(e)) => return Some(Err(e)),
                    None => return None,
                };
                let to_ty = if !self.type_param_subs.is_empty() {
                    match self.resolve_ty(ty) {
                        Ok(t) => t,
                        Err(e) => return Some(Err(e)),
                    }
                } else {
                    match resolved {
                        Some(t) => t.clone(),
                        None => match self.resolve_ty(ty) {
                            Ok(t) => t,
                            Err(e) => return Some(Err(e)),
                        },
                    }
                };
                let result = self.builder.fresh_value();
                self.builder.push_instr(
                    IrInstr::Cast {
                        result,
                        operand: operand_val,
                        from_ty: from_ty.clone(),
                        to_ty: to_ty.clone(),
                    },
                    Some(to_ty.clone()),
                );
                Some(Ok((result, to_ty)))
            }
            crate::thir::ThirExprKind::Block(b) => {
                if !thir_block_migratable(b) {
                    return None;
                }
                Some(self.lower_scoped_thir_block_expr(b, true))
            }
            crate::thir::ThirExprKind::If {
                cond,
                then_block,
                else_block,
            } => {
                if !thir_expr_migratable(cond) {
                    return None;
                }
                if !thir_block_migratable(then_block) {
                    return None;
                }
                if let Some(eb) = else_block {
                    if !thir_block_migratable(eb) {
                        return None;
                    }
                }
                Some(self.lower_if(
                    Code::Thir(cond),
                    Code::ThirBlock(then_block),
                    else_block.as_ref().map(Code::ThirBlock),
                    e.span,
                    true,
                ))
            }
            crate::thir::ThirExprKind::Ref(inner) => {
                if let Some(name) = unwrap_mut_borrow_target_thir(inner) {
                    let resolved = self.resolve_unqualified_name(name);
                    if self.cell_vars.contains_key(&resolved) {
                        let (_, _, slot_proj) = match self.resolve_thir_place(inner)? {
                            Ok(r) => r,
                            Err(err) => return Some(Err(err)),
                        };
                        let (loaded, elem_ty) = self
                            .load_scope_var(&resolved)
                            .expect("checked in cell_vars");
                        return Some(Ok(
                            self.emit_borrow_marker(loaded, elem_ty, false, slot_proj, e.span)
                        ));
                    }
                }
                match self.resolve_thir_place(inner) {
                    Some(Ok((val, ty, slot_proj))) => Some(Ok(
                        self.emit_borrow_marker(val, ty, false, slot_proj, e.span)
                    )),
                    Some(Err(err)) => Some(Err(err)),
                    None => None,
                }
            }
            crate::thir::ThirExprKind::RefMut(inner) => {
                if let Some(name) = unwrap_mut_borrow_target_thir(inner) {
                    let resolved = self.resolve_unqualified_name(name);
                    let cell = self.cell_vars.get(&resolved).cloned();
                    if let Some((cell_val, elem_ty)) = cell.filter(|(_, ty)| !self.lends_on(ty)) {
                        let (_, _, slot_proj) = match self.resolve_thir_place(inner)? {
                            Ok(r) => r,
                            Err(err) => return Some(Err(err)),
                        };
                        let mut_ref_ty = IrType::MutRef(Box::new(elem_ty));
                        return Some(Ok(
                            self.emit_borrow_marker(cell_val, mut_ref_ty, true, slot_proj, e.span)
                        ));
                    }
                }
                if let crate::thir::ThirExprKind::Deref(ptr_inner) = &inner.kind {
                    match self.try_lower_thir_expr_keep_ref(ptr_inner) {
                        Some(Ok((inner_val, inner_ty)))
                            if matches!(inner_ty, IrType::MutRef(_)) =>
                        {
                            return Some(Ok(
                                self.emit_borrow_marker(inner_val, inner_ty, true, None, e.span)
                            ));
                        }
                        Some(Err(err)) => return Some(Err(err)),
                        _ => {}
                    }
                }
                let inner = &match self.pin_indices_thir(inner) {
                    Ok(e) => e,
                    Err(err) => return Some(Err(err)),
                };
                match self.resolve_thir_place(inner) {
                    Some(Ok((val, ty, slot_proj))) => {
                        if matches!(ty, IrType::Slice { .. } | IrType::MutRef(_)) {
                            Some(Ok(self.emit_borrow_marker(val, ty, true, slot_proj, e.span)))
                        } else {
                            let val = self.own_array(val, &ty, Self::thir_makes_array(inner, &ty));
                            let cell = self.builder.fresh_value();
                            let mut_ref_ty = IrType::MutRef(Box::new(ty.clone()));
                            self.builder.push_instr(
                                IrInstr::CellNew {
                                    result: cell,
                                    init: val,
                                    elem_ty: ty.clone(),
                                },
                                Some(mut_ref_ty.clone()),
                            );
                            // A part of a local: copied back after the
                            // call that borrows it (#193).
                            let lendable = self.thir_lendable_place(inner);
                            let lent =
                                self.emit_borrow_marker(cell, mut_ref_ty, true, slot_proj, e.span);
                            if lendable != super::Lendable::No {
                                self.builder.place_meta_mut().lent.insert(cell);
                                self.thir_ref_writebacks.push((
                                    lent.0,
                                    cell,
                                    ty,
                                    inner.clone(),
                                    lendable,
                                ));
                            }
                            Some(Ok(lent))
                        }
                    }
                    Some(Err(err)) => Some(Err(err)),
                    None => None,
                }
            }
            crate::thir::ThirExprKind::Move(inner) => match self.resolve_thir_place(inner) {
                Some(Ok((val, ty, slot_proj))) => {
                    Some(Ok(self.emit_move_marker(val, ty, slot_proj, e.span)))
                }
                Some(Err(err)) => Some(Err(err)),
                None => None,
            },
            crate::thir::ThirExprKind::Deref(inner) => {
                match self.try_lower_thir_expr_keep_ref(inner) {
                    Some(Ok((val, ty))) => {
                        Some(Ok(self.auto_deref_if_mut_ref(val, ty, inner.span)))
                    }
                    other => other,
                }
            }
            crate::thir::ThirExprKind::Unsafe(inner) | crate::thir::ThirExprKind::Splat(inner) => {
                self.same_expression(|this| this.try_lower_thir_expr_keep_ref(inner))
            }
            crate::thir::ThirExprKind::Array(elems) => {
                if elems.is_empty() {
                    return Some(Err(LowerError::rich(
                        "E0103",
                        crate::diagnostics::Diagnostic::error(
                            "an empty array literal `[]` is not supported: use `list()` with a type annotation, e.g. `val xs: list<i64> = list()`".to_string(),
                        )
                        .with_primary_span(e.span.start.0, e.span.end.0, None),
                    )));
                }
                // Trait objects or lists where the program asks for them
                // (`array_lit_expect`), as the AST path does.
                let (want, as_list) = self.array_lit_expect(e.span).unwrap_or((None, false));
                let mut elem_vals = Vec::with_capacity(elems.len());
                let mut elem_tys = Vec::with_capacity(elems.len());
                for e in elems {
                    match self.try_lower_thir_expr(e) {
                        Some(Ok((v, t))) => {
                            let (v, t) = match &want {
                                Some(w) => match self.coerce_to_elem(Some(w), v, t, e.span) {
                                    Ok(r) => r,
                                    Err(err) => return Some(Err(err)),
                                },
                                None => (v, t),
                            };
                            elem_vals.push(v);
                            elem_tys.push(t);
                        }
                        Some(Err(err)) => return Some(Err(err)),
                        None => return None,
                    }
                }
                let elem_ty = match want {
                    Some(w) => w,
                    None => elem_tys.pop().expect("non-empty checked above"),
                };
                let size = elem_vals.len();
                let result_ty = IrType::Array {
                    elem: Box::new(elem_ty.clone()),
                    len: size,
                };
                let result = self.builder.fresh_value();
                self.builder.push_instr(
                    IrInstr::AllocArray {
                        result,
                        elem_ty: elem_ty.clone(),
                        size,
                        init: elem_vals,
                    },
                    Some(result_ty.clone()),
                );
                if as_list {
                    return Some(Ok(self.array_into_list(result, &elem_ty, size, &elem_ty)));
                }
                Some(Ok((result, result_ty)))
            }
            crate::thir::ThirExprKind::Await(inner) => {
                let (val, ty) = match self.try_lower_thir_expr(inner) {
                    Some(Ok(r)) => r,
                    Some(Err(e)) => return Some(Err(e)),
                    None => return None,
                };
                match ty {
                    IrType::Task(elem) => {
                        let elem_ty = (*elem).clone();
                        let name = if self.async_task.is_some() {
                            "async_await"
                        } else {
                            "async_block_on"
                        };
                        let result = self.builder.fresh_value();
                        self.builder.push_instr(
                            IrInstr::BuiltinCall {
                                result,
                                name: name.to_owned(),
                                args: vec![val],
                                result_ty: elem_ty.clone(),
                            },
                            Some(elem_ty.clone()),
                        );
                        Some(Ok((result, elem_ty)))
                    }
                    IrType::Chan(elem) if self.async_task.is_some() => {
                        let elem_ty = (*elem).clone();
                        let receive = self.builder.fresh_value();
                        let receive_ty = IrType::Task(Box::new(elem_ty.clone()));
                        self.builder.push_instr(
                            IrInstr::BuiltinCall {
                                result: receive,
                                name: "async_recv".to_owned(),
                                args: vec![val],
                                result_ty: receive_ty.clone(),
                            },
                            Some(receive_ty),
                        );
                        let result = self.builder.fresh_value();
                        self.builder.push_instr(
                            IrInstr::BuiltinCall {
                                result,
                                name: "async_await".to_owned(),
                                args: vec![receive],
                                result_ty: elem_ty.clone(),
                            },
                            Some(elem_ty.clone()),
                        );
                        Some(Ok((result, elem_ty)))
                    }
                    IrType::Chan(elem) => {
                        let elem_ty = (*elem).clone();
                        let result = self.builder.fresh_value();
                        self.builder.push_instr(
                            IrInstr::ChanRecv {
                                result,
                                chan: val,
                                elem_ty: elem_ty.clone(),
                            },
                            Some(elem_ty.clone()),
                        );
                        Some(Ok((result, elem_ty)))
                    }
                    other => Some(Err(LowerError::TypeMismatch {
                        expected: "task<T> or chan<T>".to_owned(),
                        found: format!("{}", other),
                        span: e.span,
                    })),
                }
            }
            crate::thir::ThirExprKind::Try(inner) => {
                let (val, ty) = match self.try_lower_thir_expr(inner) {
                    Some(Ok(r)) => r,
                    Some(Err(err)) => return Some(Err(err)),
                    None => return None,
                };
                Some(self.lower_question_mark(val, ty, e.span))
            }
            crate::thir::ThirExprKind::Mask {
                effects: _effects,
                body,
            } => {
                if !thir_block_migratable(body) {
                    return None;
                }
                Some(self.lower_thir_mask_block(body, e.span))
            }
            crate::thir::ThirExprKind::Raise { effect, args, .. } => {
                if !args.iter().all(thir_expr_migratable) {
                    return None;
                }
                let mut lowered_args = Vec::new();
                for a in args {
                    match self.try_lower_thir_expr(a) {
                        Some(Ok((v, _))) => lowered_args.push(v),
                        Some(Err(err)) => return Some(Err(err)),
                        None => return None,
                    }
                }
                let effect_name = effect.clone();
                let ret_ty = self
                    .module
                    .extern_fns
                    .iter()
                    .find(|ef| ef.name == effect_name)
                    .map(|ef| ef.ret_ty.clone())
                    .ok_or_else(|| {
                        LowerError::rich(
                            "E0100",
                            crate::diagnostics::Diagnostic::error(format!(
                                "no effect operation `{}` is declared",
                                effect_name
                            ))
                            .with_code("E0100")
                            .with_primary_span(e.span.start.0, e.span.end.0, None)
                            .with_help(format!(
                                "declare it: `extern def {}(...) -> T`",
                                effect_name
                            )),
                        )
                    });
                match ret_ty {
                    Ok(rt) => {
                        let result = self.builder.fresh_value();
                        self.builder.push_instr(
                            IrInstr::CallExtern {
                                result: Some(result),
                                name: effect_name,
                                args: lowered_args,
                                ret_ty: rt.clone(),
                            },
                            Some(rt.clone()),
                        );
                        Some(Ok((result, rt)))
                    }
                    Err(err) => Some(Err(err)),
                }
            }
            crate::thir::ThirExprKind::StructLit {
                name,
                fields,
                spread,
                ..
            } => {
                if !fields.iter().all(|f| thir_expr_migratable(&f.value)) {
                    return None;
                }
                if let Some(s) = spread {
                    if !thir_expr_migratable(s) {
                        return None;
                    }
                }
                Some(self.lower_thir_struct_lit(name, fields, spread, e.span))
            }
            crate::thir::ThirExprKind::TryCatch {
                body,
                catch_param,
                catch_body,
            } => Some(self.lower_try_catch(
                Code::Thir(body),
                catch_param,
                Code::Thir(catch_body),
                e.span,
            )),
            crate::thir::ThirExprKind::NullCoal { expr, default } => {
                Some(self.lower_null_coal(Code::Thir(expr), Code::Thir(default), e.span))
            }
            crate::thir::ThirExprKind::MacroCall { name, .. } => {
                Some(Err(crate::error::LowerError::rich(
                    "E0100",
                    crate::diagnostics::Diagnostic::error(format!("no macro named `{}`", name))
                        .with_primary_span(e.span.start.0, e.span.end.0, None),
                )))
            }
            crate::thir::ThirExprKind::Handle {
                expr,
                arms,
                return_ty,
            } => {
                let arms: Vec<_> = arms.iter().map(super::handlers::Arm::from).collect();
                Some(self.lower_handle(Code::Thir(expr), &arms, return_ty))
            }
            crate::thir::ThirExprKind::MethodCall {
                receiver,
                method,
                args,
                names,
                ..
            } => Some(self.lower_thir_method_call(receiver, method, args, names, e.span)),
            crate::thir::ThirExprKind::When {
                scrutinee, arms, ..
            } => {
                let arms: Vec<super::patterns::Arm> = arms
                    .iter()
                    .map(|arm| super::patterns::Arm {
                        pattern: &arm.pattern,
                        guard: arm.guard.as_ref().map(Code::Thir),
                        body: Code::Thir(&arm.body),
                        span: arm.pattern_span,
                    })
                    .collect();
                Some(self.lower_when(Code::Thir(scrutinee), &arms, e.span, true))
            }
            crate::thir::ThirExprKind::Call {
                callee,
                args,
                named_args,
                ..
            } => Some(self.lower_thir_call(callee, args, named_args, e.span)),
            crate::thir::ThirExprKind::Destructure { base, index, count } => {
                let (whole, ty) = match self.try_lower_thir_expr(base) {
                    Some(Ok(r)) => r,
                    Some(Err(e)) => return Some(Err(e)),
                    None => return None,
                };
                let parts: Option<Vec<IrType>> = match (&ty, self.fields_of(&ty)) {
                    (IrType::Tuple(parts), _) => Some(parts.clone()),
                    (_, fields) => fields.map(|f| f.into_iter().map(|(_, ty)| ty).collect()),
                };
                Some(match parts {
                    Some(parts) if parts.len() == *count => {
                        let part_ty = parts[*index].clone();
                        Ok((self.part(whole, &ty, *index, &part_ty), part_ty))
                    }
                    parts => {
                        let code = if parts.is_some() { "E0125" } else { "E0124" };
                        let (ty, has) = (hints::type_name(&ty), parts.map(|p| p.len()));
                        let d = super::coverage::wrong_names(*count, &ty, has);
                        let at = base.span;
                        let d = d.with_primary_span(at.start.0, at.end.0, None);
                        Err(LowerError::rich(code, d))
                    }
                })
            }
            crate::thir::ThirExprKind::Lambda { params, body, .. } => {
                Some(self.lower_thir_lambda(params, body, e.span))
            }
        };
        if let Some(Ok((v, _))) = &result {
            self.builder.note_value_span(*v, e.span.start.0);
            // The call has returned: copy back the fields its arguments
            // lent with `&mut` (#193).
            if matches!(
                e.kind,
                crate::thir::ThirExprKind::Call { .. }
                    | crate::thir::ThirExprKind::MethodCall { .. }
            ) {
                if let Err(err) = self.flush_thir_ref_writebacks(writeback_mark, e.span) {
                    return Some(Err(err));
                }
            }
        }
        result
    }

    pub(super) fn lower_thir_expr_req(
        &mut self,
        e: &crate::thir::ThirExpr,
    ) -> Result<(ValueId, IrType), LowerError> {
        match self.try_lower_thir_expr(e) {
            Some(r) => r,
            None => Err(LowerError::rich(
                "E0902",
                crate::diagnostics::Diagnostic::error(
                    "internal compiler error: unmigratable THIR expression".to_string(),
                )
                .with_code("E0902"),
            )),
        }
    }

    pub(super) fn lower_thir_expr_keep_ref_req(
        &mut self,
        e: &crate::thir::ThirExpr,
    ) -> Result<(ValueId, IrType), LowerError> {
        match self.try_lower_thir_expr_keep_ref(e) {
            Some(r) => r,
            None => Err(LowerError::rich(
                "E0902",
                crate::diagnostics::Diagnostic::error(
                    "internal compiler error: unmigratable THIR expression".to_string(),
                )
                .with_code("E0902"),
            )),
        }
    }

    pub(super) fn lower_thir_block_opt_with_keep_ref(
        &mut self,
        b: &crate::thir::ThirBlock,
        keep_ref: bool,
    ) -> Result<Option<(ValueId, IrType)>, LowerError> {
        let wanted = self.take_wanted();
        for (stmt, lent) in b.stmts.iter().zip(Stmts::of_thir(b).lends()) {
            if self.builder.is_current_block_terminated() {
                break;
            }
            match self.lending(lent, |this| this.lower_thir_stmt(stmt)) {
                Some(Ok(())) => {}
                Some(Err(e)) => return Err(e),
                None => {
                    return Err(LowerError::rich(
                        "E0902",
                        crate::diagnostics::Diagnostic::error(
                            "internal compiler error: unmigratable THIR statement".to_string(),
                        )
                        .with_code("E0902"),
                    ))
                }
            }
        }
        if let Some(tail) = &b.tail {
            self.builder.set_line_span(tail.span.start.0);
            if self.builder.is_current_block_terminated() {
                return Ok(None);
            }
            let lowered = self.wanting(wanted.as_ref(), |this| {
                if keep_ref {
                    this.try_lower_thir_expr_keep_ref(tail)
                } else {
                    this.try_lower_thir_expr(tail)
                }
            });
            match lowered {
                Some(Ok(r)) => return Ok(Some(r)),
                Some(Err(e)) => return Err(e),
                None => {
                    return Err(LowerError::rich(
                        "E0902",
                        crate::diagnostics::Diagnostic::error(
                            "internal compiler error: unmigratable THIR expr".to_string(),
                        )
                        .with_code("E0902"),
                    ))
                }
            }
        }
        Ok(None)
    }

    pub(super) fn lower_thir_block(
        &mut self,
        b: &crate::thir::ThirBlock,
    ) -> Result<(ValueId, IrType), LowerError> {
        self.lower_thir_block_with_keep_ref(b, false)
    }

    /// Lower a THIR block expression with structured scope markers when it
    /// came from a real source-level `{ ... }` block.
    fn lower_scoped_thir_block_expr(
        &mut self,
        b: &crate::thir::ThirBlock,
        keep_ref: bool,
    ) -> Result<(ValueId, IrType), LowerError> {
        let tracked = b.scope_id != 0 && !self.builder.is_current_block_terminated();
        let scope = tracked.then(|| self.builder.alloc_drop_scope(None));
        if let Some(scope) = scope {
            self.builder.push_instr(IrInstr::EnterBlock { scope }, None);
            self.enter_drop_scope();
        }
        // Ensure errors still close the scope in the IR we have built so far.
        let result = self.lower_thir_block_with_keep_ref(b, keep_ref);
        if let Some(scope) = scope {
            if !self.builder.is_current_block_terminated() {
                let keep_val = result.as_ref().ok().map(|(v, _)| *v);
                self.exit_drop_scope_with_drops(keep_val.as_slice())?;
                self.builder.push_instr(IrInstr::ExitBlock { scope }, None);
            } else {
                self.exit_drop_scope();
            }
        }
        result
    }

    pub(super) fn lower_thir_block_with_keep_ref(
        &mut self,
        b: &crate::thir::ThirBlock,
        keep_ref: bool,
    ) -> Result<(ValueId, IrType), LowerError> {
        if let Some(SynthMarker::Default(e)) = synth_marker_at(b.span) {
            return self.lower_default(&e);
        }
        if let Some(v) = self.lower_thir_block_opt_with_keep_ref(b, keep_ref)? {
            Ok(v)
        } else {
            Ok(self.emit_unit_value())
        }
    }

    pub(super) fn lower_thir_short_circuit(
        &mut self,
        op: AstBinOp,
        lhs: &crate::thir::ThirExpr,
        rhs: &crate::thir::ThirExpr,
        _span: Span,
    ) -> Result<(ValueId, IrType), LowerError> {
        let (lhs, _) = self.lower_thir_expr_req(lhs)?;
        self.lower_lazy_bool(lhs, matches!(op, AstBinOp::Or), Code::Thir(rhs), rhs.span)
    }

    pub(super) fn lower_thir_mask_block(
        &mut self,
        body: &crate::thir::ThirBlock,
        _span: Span,
    ) -> Result<(ValueId, IrType), LowerError> {
        self.lower_thir_block(body)
    }

    pub(super) fn lower_thir_struct_lit(
        &mut self,
        name: &str,
        fields: &[crate::thir::ThirFieldInit],
        spread: &Option<Box<crate::thir::ThirExpr>>,
        span: Span,
    ) -> Result<(ValueId, IrType), LowerError> {
        let (mut resolved_name, mut struct_fields) = self.resolve_struct_lit_header(
            name,
            |this| {
                fields
                    .iter()
                    .map(|f| (f.name.clone(), this.typeck_type(f.value.span)))
                    .collect()
            },
            span,
        )?;

        let spread_val = if let Some(spread_expr) = spread {
            match self.try_lower_thir_expr(spread_expr) {
                Some(Ok(r)) => Some(r),
                Some(Err(e)) => return Err(e),
                None => {
                    return Err(LowerError::rich(
                        "E0902",
                        crate::diagnostics::Diagnostic::error(
                            "internal compiler error: unmigratable THIR spread".to_string(),
                        )
                        .with_code("E0902"),
                    ))
                }
            }
        } else {
            None
        };
        let base_name = super::resolve_brought_name(name, self.module);
        if let Some(of) = self.instance_spread(&base_name, spread_val.as_ref()) {
            (resolved_name, struct_fields) = of;
        }
        let mut params = self.literal_params(span);

        let field_defaults = self
            .local_struct_defaults
            .get(&resolved_name)
            .or_else(|| self.module.struct_defaults.get(&resolved_name))
            .cloned();

        // Reuse original field validation with synthesized AstExpr placeholders.
        let synth_fields: Vec<(String, crate::parser::ast::AstExpr)> = fields
            .iter()
            .map(|f| {
                (
                    f.name.clone(),
                    crate::parser::ast::AstExpr::Ident(crate::parser::ast::Ident {
                        name: String::new(),
                        span: f.value.span,
                    }),
                )
            })
            .collect();
        let synth_spans: Vec<Span> = fields.iter().map(|f| f.value.span).collect();
        self.check_struct_literal_fields(
            name,
            &struct_fields,
            &synth_fields,
            &synth_spans,
            spread.is_some(),
            field_defaults.as_ref(),
            span,
        )?;

        let mut field_vals = Vec::with_capacity(struct_fields.len());
        let mut field_actual_tys = Vec::with_capacity(struct_fields.len());
        for (field_idx, (field_name, field_ty)) in struct_fields.iter().enumerate() {
            if let Some(provided) = fields.iter().find(|f| f.name == *field_name) {
                let wanted = self.wanted_of_field(&resolved_name, field_name, field_ty, &params);
                let (val, actual_ty) = self.wanting(wanted.as_ref(), |this| {
                    this.lower_thir_expr_req(&provided.value)
                })?;
                let (val, actual_ty) = self.coerce_to_trait_object(
                    val,
                    actual_ty,
                    wanted.as_ref().unwrap_or(field_ty),
                    provided.value.span,
                )?;
                self.learn_params(&resolved_name, field_name, &actual_ty, &mut params);
                let (val, actual_ty) = self.consume_owned_thir(&provided.value, val, actual_ty)?;
                let made = matches!(provided.value.kind, crate::thir::ThirExprKind::Array(_))
                    || Self::read_copies(&actual_ty);
                let val = self.own_array(val, &actual_ty, made);
                field_vals.push(val);
                field_actual_tys.push(actual_ty);
            } else if let Some((spread_val_id, spread_ty)) = &spread_val {
                let spread_struct_fields = match spread_ty {
                    IrType::Struct { fields, .. } => fields.clone(),
                    _ => {
                        return Err(LowerError::rich(
                            "E0124",
                            crate::diagnostics::Diagnostic::error(
                                "the value after `..` must be a record of the same type"
                                    .to_string(),
                            )
                            .with_primary_span(
                                span.start.0,
                                span.end.0,
                                None,
                            ),
                        ));
                    }
                };
                let field_index = spread_struct_fields
                    .iter()
                    .position(|(n, _)| n == field_name)
                    .ok_or_else(|| {
                        LowerError::rich(
                            "E0113",
                            crate::diagnostics::Diagnostic::error(format!(
                                "the record after `..` has no field `{}`",
                                field_name
                            ))
                            .with_primary_span(
                                span.start.0,
                                span.end.0,
                                None,
                            ),
                        )
                    })?;
                let result = self.builder.fresh_value();
                self.builder.push_instr(
                    IrInstr::GetField {
                        result,
                        base: *spread_val_id,
                        field_index,
                        result_ty: field_ty.clone(),
                    },
                    Some(field_ty.clone()),
                );
                field_vals.push(result);
                field_actual_tys.push(field_ty.clone());
            } else if let Some(defaults) = &field_defaults {
                if let Some(Some(default_expr)) = defaults.get(field_idx) {
                    let wanted = self
                        .wanted_of_field(&resolved_name, field_name, field_ty, &params)
                        .unwrap_or_else(|| field_ty.clone());
                    let (val, actual_ty) =
                        self.wanting(Some(&wanted), |this| this.lower_default(default_expr))?;
                    let (val, actual_ty) =
                        self.coerce_to_trait_object(val, actual_ty, &wanted, default_expr.span())?;
                    field_vals.push(val);
                    field_actual_tys.push(actual_ty);
                } else {
                    return Err(LowerError::rich(
                        "E0114",
                        crate::diagnostics::Diagnostic::error(format!(
                            "missing field `{}`",
                            field_name
                        ))
                        .with_primary_span(span.start.0, span.end.0, None),
                    ));
                }
            } else {
                return Err(LowerError::rich(
                    "E0114",
                    crate::diagnostics::Diagnostic::error(format!(
                        "missing field `{}`",
                        field_name
                    ))
                    .with_primary_span(span.start.0, span.end.0, None),
                ));
            }
        }

        self.finish_generic_struct_lit(
            name,
            &mut resolved_name,
            &mut struct_fields,
            &field_actual_tys,
            spread.is_some(),
        );
        self.fit_generic_fields(&struct_fields, &mut field_vals, &field_actual_tys, span)?;

        let result_ty = IrType::Struct {
            name: resolved_name,
            fields: struct_fields.into(),
        };
        let result = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::MakeStruct {
                result,
                fields: field_vals,
                result_ty: result_ty.clone(),
            },
            Some(result_ty.clone()),
        );
        Ok((result, result_ty))
    }

    pub(super) fn lower_thir_stmt(
        &mut self,
        s: &crate::thir::ThirStmt,
    ) -> Option<Result<(), LowerError>> {
        let writeback_mark = self.thir_ref_writebacks.len();
        let pin_mark = self.pinned_indices.len();
        let lowered = self.lower_thir_stmt_inner(s);
        self.unpin_indices(pin_mark);
        // A `&mut` of a field or element lent to no call (`val r = &mut
        // h.n`) would change only its copy (#193).
        if self.thir_ref_writebacks.len() > writeback_mark {
            let place = &self.thir_ref_writebacks[writeback_mark].3;
            let whole = matches!(place.kind, crate::thir::ThirExprKind::Value { .. });
            let span = place.span;
            self.thir_ref_writebacks.truncate(writeback_mark);
            if matches!(lowered, Some(Ok(()))) {
                return Some(Err(Self::unlent_part_ref(span, whole)));
            }
        }
        lowered
    }

    fn lower_thir_stmt_inner(
        &mut self,
        s: &crate::thir::ThirStmt,
    ) -> Option<Result<(), LowerError>> {
        self.builder.set_span_byte(s.span.start.0);
        match &s.kind {
            crate::thir::ThirStmtKind::Let {
                name,
                ty,
                init,
                is_var,
            } => {
                let mut ann_ty: Option<IrType> = None;
                if let Some(ast_ty) = ty {
                    let ann = match self.resolve_ty(ast_ty) {
                        Ok(a) => a,
                        Err(e) => return Some(Err(e)),
                    };
                    ann_ty = Some(ann);
                }
                let keep_ref = ty.is_none()
                    || ann_ty
                        .as_ref()
                        .is_some_and(|a| matches!(a, IrType::MutRef(_)));
                let lowered = self.wanting(ann_ty.as_ref(), |this| {
                    if keep_ref {
                        this.try_lower_thir_expr_keep_ref(init)
                    } else {
                        this.try_lower_thir_expr(init)
                    }
                });
                let (mut val, mut tyval) = match lowered {
                    Some(Ok(r)) => r,
                    Some(Err(e)) => return Some(Err(e)),
                    None => return None,
                };
                if let (Some(ast_ty), Some(ann)) = (ty, ann_ty.as_ref()) {
                    let (nv, nt) =
                        match self.coerce_to_trait_object(val, tyval.clone(), ann, ast_ty.span()) {
                            Ok(r) => r,
                            Err(e) => return Some(Err(e)),
                        };
                    val = nv;
                    tyval = nt;
                    let written = Some(ast_ty.span());
                    if let Err(e) = super::flows::check_bound(&tyval, ann, init.span, written) {
                        return Some(Err(e));
                    }
                }
                // `val b = a` for a non-Copy binding transfers ownership in Rust.
                let is_ref_binding = matches!(init.kind, crate::thir::ThirExprKind::Ref(..))
                    || ty.as_ref().is_some_and(|t| {
                        super::is_shared_ref_ast_ty(t) || super::is_mut_ref_ast_ty(t)
                    });
                let is_shared_borrow_let = matches!(init.kind, crate::thir::ThirExprKind::Ref(..))
                    || ty.as_ref().is_some_and(super::is_shared_ref_ast_ty);
                if !is_ref_binding {
                    let (moved, moved_ty) = match self.consume_owned_thir(init, val, tyval) {
                        Ok(r) => r,
                        Err(e) => return Some(Err(e)),
                    };
                    val = self.own_array(moved, &moved_ty, Self::thir_makes_array(init, &moved_ty));
                    tyval = moved_ty;
                }
                if is_shared_borrow_let
                    && self.strict_ownership_active()
                    && !matches!(init.kind, crate::thir::ThirExprKind::Ref(..))
                {
                    let place = self
                        .resolve_thir_place_slot_only(init)
                        .map(|(slot, path, _)| (slot, path));
                    (val, tyval) = self.emit_borrow_marker(val, tyval, false, place, init.span);
                }
                if is_ref_binding {
                    self.hold_lent(val, &tyval);
                }
                if !name.starts_with('_') {
                    self.builder.name_value(val, name);
                }
                self.bind_scope_var(name.clone(), val, tyval.clone());
                // A declaration creates a fresh value on every loop iteration.
                // Kill moves carried around the back edge for this slot only.
                if name != "_" {
                    self.record_assign_place(name, None, val, init.span);
                }
                if !is_ref_binding {
                    self.own_binding(name, val, &tyval);
                }
                if is_shared_borrow_let {
                    self.record_shared_binding(name, val);
                }
                let _ = is_var;
                Some(Ok(()))
            }
            crate::thir::ThirStmtKind::Expr(e) => {
                let by_branch = self.discard_branches_thir(e);
                let e = by_branch.as_ref().unwrap_or(e);
                match self.try_lower_thir_expr(e) {
                    Some(Ok(_)) => Some(Ok(())),
                    Some(Err(err)) => Some(Err(err)),
                    None => None,
                }
            }
            crate::thir::ThirStmtKind::Return(value) => {
                let ret_values = if let Some(expr) = value {
                    let keep_ref = self
                        .current_return_ty
                        .as_ref()
                        .is_some_and(|t| matches!(t, IrType::MutRef(_)));
                    let wanted = self.current_return_ty.clone();
                    let lowered = self.wanting(wanted.as_ref(), |this| {
                        if keep_ref {
                            this.try_lower_thir_expr_keep_ref(expr)
                        } else {
                            this.try_lower_thir_expr(expr)
                        }
                    });
                    let (val, ty) = match lowered {
                        Some(Ok(r)) => r,
                        Some(Err(e)) => return Some(Err(e)),
                        None => return None,
                    };
                    let (val, ty) = if !keep_ref {
                        match self.consume_owned_thir(expr, val, ty) {
                            Ok(r) => r,
                            Err(e) => return Some(Err(e)),
                        }
                    } else {
                        (val, ty)
                    };
                    let (val, _ty) = if let Some(expected) = self.current_return_ty.clone() {
                        match self.coerce_to_trait_object(val, ty, &expected, expr.span) {
                            Ok(r) => r,
                            Err(e) => return Some(Err(e)),
                        }
                    } else {
                        (val, ty)
                    };
                    vec![val]
                } else {
                    vec![]
                };
                if let Err(e) = self.leave_function(&ret_values) {
                    return Some(Err(e));
                }
                self.builder
                    .push_instr(IrInstr::Return { values: ret_values }, None);
                Some(Ok(()))
            }
            crate::thir::ThirStmtKind::Assign { target, op, value } => {
                let pinned;
                let target = if matches!(
                    target.kind,
                    crate::thir::ThirExprKind::Field { .. }
                        | crate::thir::ThirExprKind::TupleIndex { .. }
                ) {
                    pinned = match self.pin_indices_thir(target) {
                        Ok(t) => t,
                        Err(e) => return Some(Err(e)),
                    };
                    &pinned
                } else {
                    target
                };
                match &target.kind {
                    crate::thir::ThirExprKind::Value { name, .. } => {
                        let resolved = self.resolve_unqualified_name(name);
                        if !self.scope.contains_key(name) && !self.scope.contains_key(&resolved) {
                            if let Some((_, state_ty)) = self.module.state_slot(name) {
                                let state_ty = state_ty.clone();
                                let (value_val, value_ty) = if let Some(bin_op) = op {
                                    let (current, _) = self.state_get(name, state_ty.clone());
                                    let (rhs_val, _) = match self.try_lower_thir_expr(value) {
                                        Some(Ok(r)) => r,
                                        Some(Err(e)) => return Some(Err(e)),
                                        None => return None,
                                    };
                                    (self.compound(*bin_op, current, &state_ty, rhs_val), state_ty.clone())
                                } else {
                                    match self.lower_thir_assigned(value, Some(&state_ty)) {
                                        Ok(assigned) => assigned,
                                        Err(e) => return Some(Err(e)),
                                    }
                                };
                                if !assignable(&value_ty, &state_ty) {
                                    return Some(Err(LowerError::TypeMismatch {
                                        expected: format!("{state_ty} (the type of program state '{}')", name),
                                        found: hints::type_name(&value_ty),
                                        span: s.span,
                                    }));
                                }
                                self.state_set(name, value_val);
                                return Some(Ok(()));
                            }
                        }
                        if let Some((cell, elem_ty)) = self.cell_vars.get(&resolved).cloned() {
                            let new_val = if let Some(bin_op) = op {
                                let (lhs_val, lhs_ty) = self
                                    .load_scope_var(&resolved)
                                    .expect("checked in cell_vars");
                                let (rhs_val, _) = match self.try_lower_thir_expr(value) {
                                    Some(Ok(r)) => r,
                                    Some(Err(e)) => return Some(Err(e)),
                                    None => return None,
                                };
                                self.compound(*bin_op, lhs_val, &lhs_ty, rhs_val)
                            } else {
                                let (val, val_ty) = match self.lower_thir_assigned(value, Some(&elem_ty)) {
                                    Ok(assigned) => assigned,
                                    Err(e) => return Some(Err(e)),
                                };
                                if !assignable(&val_ty, &elem_ty) {
                                    return Some(Err(LowerError::TypeMismatch {
                                        expected: hints::type_name(&elem_ty),
                                        found: hints::type_name(&val_ty),
                                        span: s.span,
                                    }));
                                }
                                val
                            };
                            self.builder.name_value(new_val, name);
                            self.record_assign_place(name, None, new_val, target.span);
                            self.builder.push_instr(
                                IrInstr::CellStore {
                                    cell,
                                    value: new_val,
                                },
                                None,
                            );
                            return Some(Ok(()));
                        }
                        let new_val = if let Some(bin_op) = op {
                            let (lhs_val, lhs_ty) = match self
                                .scope
                                .get(name)
                                .cloned()
                                .or_else(|| self.scope.get(&resolved).cloned())
                            {
                                Some(r) => r,
                                None => {
                                    return Some(Err(LowerError::rich(
                                        "E0100",
                                        crate::diagnostics::Diagnostic::error(format!(
                                            "cannot find `{}` in this scope",
                                            name
                                        ))
                                        .with_primary_span(s.span.start.0, s.span.end.0, None),
                                    )))
                                }
                            };
                            let (rhs_val, _) = match self.try_lower_thir_expr(value) {
                                Some(Ok(r)) => r,
                                Some(Err(e)) => return Some(Err(e)),
                                None => return None,
                            };
                            (self.compound(*bin_op, lhs_val, &lhs_ty, rhs_val), lhs_ty)
                        } else {
                            let expected_ty = self
                                .scope
                                .get(name)
                                .or_else(|| self.scope.get(&resolved))
                                .map(|(_, ty)| ty.clone());
                            let new_val = match self.lower_thir_assigned(value, expected_ty.as_ref()) {
                                Ok(assigned) => assigned,
                                Err(e) => return Some(Err(e)),
                            };
                            let fits = |want| super::flows::check_bound(&new_val.1, want, value.span, None);
                            if let Some(Err(e)) = expected_ty.as_ref().map(fits) {
                                return Some(Err(e));
                            }
                            new_val
                        };
                        self.drop_before_reassign(name, new_val.0);
                        self.mark_owned(new_val.0, &new_val.1);
                        self.builder.name_value(new_val.0, name);
                        self.record_assign_place(name, None, new_val.0, target.span);
                        self.scope.insert(name.clone(), (new_val.0, new_val.1));
                        Some(Ok(()))
                    }
                    crate::thir::ThirExprKind::Deref(ptr_expr) => {
                        Some(self.lower_thir_deref_assign(ptr_expr, *op, value, s.span))
                    }
                    crate::thir::ThirExprKind::Index { base, indices } => {
                        // `a[i][j] = v`: the element `a[i]` is read here once, with
                        // its parent and index kept, so a fixed array of scalars
                        // (a value, copied when read) can be written back (#170).
                        let (base_val, base_ty, chain) = match self.lower_thir_element_place(base) {
                            Some(Ok(r)) => r,
                            Some(Err(e)) => return Some(Err(e)),
                            None => return None,
                        };
                        let (single, elem_ty) = match &base_ty {
                            IrType::Array { elem, .. }
                            | IrType::Slice { elem, .. }
                            | IrType::List(elem) => (true, (**elem).clone()),
                            IrType::Tensor { dtype, .. } => (false, IrType::Scalar(*dtype)),
                            other => return Some(Err(not_indexable(other, target.span))),
                        };
                        if single && indices.len() != 1 {
                            return Some(Err(LowerError::rich(
                                "E0125",
                                crate::diagnostics::Diagnostic::error(format!(
                                    "`{}` takes exactly 1 index",
                                    hints::type_name(&base_ty)
                                ))
                                .with_primary_span(target.span.start.0, target.span.end.0, None),
                            )));
                        }
                        let mut idx_vals = Vec::with_capacity(indices.len());
                        for idx in indices {
                            let (iv, _) = match self.try_lower_thir_expr(idx) {
                                Some(Ok(r)) => r,
                                Some(Err(e)) => return Some(Err(e)),
                                None => return None,
                            };
                            idx_vals.push(iv);
                        }
                        let lowered = match op {
                            Some(_) => self.lower_thir_expr_req(value),
                            None => self.lower_thir_assigned(value, Some(&elem_ty)),
                        };
                        let mut value_val = match lowered {
                            Ok((val, _)) => val,
                            Err(e) => return Some(Err(e)),
                        };
                        if let Some(bin_op) = op {
                            let current = self.builder.fresh_value();
                            let load = match &base_ty {
                                IrType::Array { .. } | IrType::Slice { .. } => IrInstr::ArrayLoad {
                                    result: current,
                                    array: base_val,
                                    index: idx_vals[0],
                                    elem_ty: elem_ty.clone(),
                                },
                                IrType::List(_) => IrInstr::ListGet {
                                    result: current,
                                    list: base_val,
                                    index: idx_vals[0],
                                    elem_ty: elem_ty.clone(),
                                },
                                _ => IrInstr::Load {
                                    result: current,
                                    tensor: base_val,
                                    indices: idx_vals.clone(),
                                    result_ty: elem_ty.clone(),
                                },
                            };
                            self.builder.push_instr(load, Some(elem_ty.clone()));
                            value_val = self.compound(*bin_op, current, &elem_ty, value_val);
                        }
                        let store = match &base_ty {
                            IrType::Array { .. } | IrType::Slice { .. } => IrInstr::ArrayStore {
                                array: base_val,
                                index: idx_vals[0],
                                value: value_val,
                            },
                            IrType::List(_) => IrInstr::ListSet {
                                list: base_val,
                                index: idx_vals[0],
                                value: value_val,
                            },
                            _ => IrInstr::Store {
                                tensor: base_val,
                                indices: idx_vals,
                                value: value_val,
                            },
                        };
                        self.builder.push_instr(store, None);
                        if matches!(base_ty, IrType::Array { .. }) {
                            if let Err(e) =
                                self.write_back_thir_element(base, base_val, chain, target.span)
                            {
                                return Some(Err(e));
                            }
                        }
                        Some(Ok(()))
                    }
                    crate::thir::ThirExprKind::Field { base, field, .. } => {
                        let value_val = match self.try_lower_thir_assign_rhs(*op, target, value) {
                            Some(Ok(v)) => v,
                            Some(Err(e)) => return Some(Err(e)),
                            None => return None,
                        };
                        Some(self.lower_thir_field_assignment(base, field, value_val, target.span))
                    }
                    crate::thir::ThirExprKind::TupleIndex { base, index } => {
                        let value_val = match self.try_lower_thir_assign_rhs(*op, target, value) {
                            Some(Ok(v)) => v,
                            Some(Err(e)) => return Some(Err(e)),
                            None => return None,
                        };
                        Some(self.lower_thir_tuple_assignment(base, *index, value_val, target.span))
                    }
                    _ => Some(Err(LowerError::rich(
                        "E0128",
                        crate::diagnostics::Diagnostic::error(
                            "cannot assign to this: the left of `=` must be a variable, an index, a field or a tuple element".to_string(),
                        )
                        .with_primary_span(s.span.start.0, s.span.end.0, None),
                    ))),
                }
            }
            crate::thir::ThirStmtKind::While { label, cond, body } => {
                Some(self.lower_while(Code::Thir(cond), Code::ThirBlock(body), label))
            }
            crate::thir::ThirStmtKind::Loop { label, body } => {
                Some(self.lower_loop(Code::ThirBlock(body), label))
            }
            crate::thir::ThirStmtKind::ForRange {
                label,
                var,
                start,
                end,
                inclusive,
                step,
                body,
            } => Some(self.lower_for_range(
                var,
                Code::Thir(start),
                Code::Thir(end),
                Code::ThirBlock(body),
                *inclusive,
                step.as_ref().map(Code::Thir),
                label,
                s.span,
            )),
            crate::thir::ThirStmtKind::ParFor {
                label: _,
                var,
                start,
                end,
                inclusive,
                body,
            } => Some(self.lower_thir_par_for(var, start, end, body, *inclusive, s.span)),
            crate::thir::ThirStmtKind::ForEach {
                label,
                var,
                iter,
                body,
            } => Some(self.lower_foreach(
                var,
                Code::Thir(iter),
                Code::ThirBlock(body),
                label,
                s.span,
            )),
            crate::thir::ThirStmtKind::Mask { effects: _, body } => {
                Some(self.in_scope(|_| None, |this| this.lower_thir_block(body).map(|_| ())))
            }
            crate::thir::ThirStmtKind::Defer(expr) => {
                let hidden = self.hidden.len();
                self.drop_stack
                    .push(super::AtExit::DeferThir(expr.clone(), hidden));
                Some(Ok(()))
            }
            crate::thir::ThirStmtKind::Yield(expr) => {
                Some(self.lower_thir_expr_req(expr).map(|_| ()))
            }
            crate::thir::ThirStmtKind::Select { arms, default } => {
                let arms: Vec<super::control::SelectArm> = arms
                    .iter()
                    .map(|arm| super::control::SelectArm {
                        binding: &arm.binding,
                        channel: Code::Thir(&arm.channel),
                        body: Code::ThirBlock(&arm.body),
                    })
                    .collect();
                Some(self.lower_select(&arms, default.as_ref().map(Code::ThirBlock), s.span))
            }
            crate::thir::ThirStmtKind::Handle {
                expr,
                arms,
                return_ty,
            } => {
                let arms: Vec<_> = arms.iter().map(super::handlers::Arm::from).collect();
                Some(
                    self.lower_handle(Code::Thir(expr), &arms, return_ty)
                        .map(|_| ()),
                )
            }
            crate::thir::ThirStmtKind::Spawn { body, group } => {
                Some(self.lower_thir_spawn(body, group.as_ref(), s.span))
            }
            crate::thir::ThirStmtKind::Break { label } => {
                Some(self.lower_break(label, s.span).map(|_| ()))
            }
            crate::thir::ThirStmtKind::Continue { label } => {
                Some(self.lower_continue(label, s.span).map(|_| ()))
            }
        }
    }

    pub(super) fn lower_thir_deref_assign(
        &mut self,
        ptr_expr: &crate::thir::ThirExpr,
        op: Option<BinOp>,
        value: &crate::thir::ThirExpr,
        span: Span,
    ) -> Result<(), LowerError> {
        let (ptr_val, ptr_ty) = self.lower_thir_expr_keep_ref_req(ptr_expr)?;
        let IrType::MutRef(inner_box) = ptr_ty else {
            return Err(Self::deref_assign_error(&ptr_ty, span));
        };
        let elem_ty = *inner_box;
        let new_val = if let Some(bin_op) = op {
            let cur_val = self.builder.fresh_value();
            self.builder.push_instr(
                IrInstr::CellLoad {
                    result: cur_val,
                    cell: ptr_val,
                    result_ty: elem_ty.clone(),
                },
                Some(elem_ty.clone()),
            );
            self.builder.note_value_span(cur_val, span.start.0);
            let (rhs_val, _) = self.lower_thir_expr_req(value)?;
            self.compound(bin_op, cur_val, &elem_ty, rhs_val)
        } else {
            let (val, val_ty) = self.lower_thir_assigned(value, Some(&elem_ty))?;
            if !assignable(&val_ty, &elem_ty) {
                return Err(LowerError::TypeMismatch {
                    expected: hints::type_name(&elem_ty),
                    found: hints::type_name(&val_ty),
                    span,
                });
            }
            val
        };
        self.builder.push_instr(
            IrInstr::CellStore {
                cell: ptr_val,
                value: new_val,
            },
            None,
        );
        Ok(())
    }

    pub(super) fn try_lower_thir_assign_rhs(
        &mut self,
        op: Option<crate::ir::instr::BinOp>,
        target: &crate::thir::ThirExpr,
        value: &crate::thir::ThirExpr,
    ) -> Option<Result<ValueId, LowerError>> {
        if let Some(bin_op) = op {
            let (lhs_val, lhs_ty) = match self.try_lower_thir_expr(target) {
                Some(Ok(r)) => r,
                Some(Err(e)) => return Some(Err(e)),
                None => return None,
            };
            let (rhs_val, _) = match self.try_lower_thir_expr(value) {
                Some(Ok(r)) => r,
                Some(Err(e)) => return Some(Err(e)),
                None => return None,
            };
            Some(Ok(self.compound(bin_op, lhs_val, &lhs_ty, rhs_val)))
        } else {
            let want = self.thir_place_type(target);
            Some(
                self.lower_thir_assigned(value, want.as_ref())
                    .map(|(val, _)| val),
            )
        }
    }

    /// The value that an assignment gives to a place which holds a `want`:
    /// the place is its owner from here on.
    fn lower_thir_assigned(
        &mut self,
        value: &crate::thir::ThirExpr,
        want: Option<&IrType>,
    ) -> Result<(ValueId, IrType), LowerError> {
        let (val, ty) = self.lower_thir_expr_for_expected_ty(value, want)?;
        let (val, ty) = self.consume_owned_thir(value, val, ty)?;
        let made = Self::thir_makes_array(value, &ty);
        Ok((self.own_array(val, &ty, made), ty))
    }

    /// The type of what the place `expr` holds.
    fn thir_place_type(&self, expr: &crate::thir::ThirExpr) -> Option<IrType> {
        use crate::thir::ThirExprKind;
        match &expr.kind {
            ThirExprKind::Value { name, .. } => self.variable_type(name),
            ThirExprKind::Field { base, field, .. } => {
                self.field_type(&self.thir_place_type(base)?, field)
            }
            ThirExprKind::TupleIndex { base, index } => {
                let of = self.thir_place_type(base)?;
                self.payload_type(&of, *index)
                    .or_else(|| super::part_type(of, Some(*index)))
            }
            ThirExprKind::Index { base, .. } => super::part_type(self.thir_place_type(base)?, None),
            ThirExprKind::Deref(inner) => self.thir_place_type(inner),
            _ => None,
        }
        .or_else(|| self.typeck_type(expr.span))
    }

    /// Read the place `expr` for an assignment into one of its elements. When
    /// `expr` is an element of an array or list (`a[i]` of `a[i][j] = v`, or
    /// `a[i][k]` of `a[i][k][j] = v`), every container on the way down is
    /// returned with the index read from it, outermost first, for
    /// `write_back_thir_element`. Each part is lowered once.
    #[allow(clippy::type_complexity)]
    pub(super) fn lower_thir_element_place(
        &mut self,
        expr: &crate::thir::ThirExpr,
    ) -> Option<Result<(ValueId, IrType, Vec<(ValueId, IrType, ValueId)>), LowerError>> {
        if let crate::thir::ThirExprKind::Index { base, indices } = &expr.kind {
            if indices.len() == 1 {
                let (pv, pt, mut chain) = match self.lower_thir_element_place(base)? {
                    Ok(r) => r,
                    Err(e) => return Some(Err(e)),
                };
                let (iv, _) = match self.try_lower_thir_expr(&indices[0])? {
                    Ok(r) => r,
                    Err(e) => return Some(Err(e)),
                };
                let result = self.builder.fresh_value();
                let (load, elem_ty) = match &pt {
                    IrType::List(elem) => (
                        IrInstr::ListGet {
                            result,
                            list: pv,
                            index: iv,
                            elem_ty: (**elem).clone(),
                        },
                        (**elem).clone(),
                    ),
                    IrType::Array { elem, .. } | IrType::Slice { elem, .. } => (
                        IrInstr::ArrayLoad {
                            result,
                            array: pv,
                            index: iv,
                            elem_ty: (**elem).clone(),
                        },
                        (**elem).clone(),
                    ),
                    IrType::Tensor { dtype, .. } => {
                        // A tensor element is a scalar: nothing to store back.
                        chain.clear();
                        let et = IrType::Scalar(*dtype);
                        (
                            IrInstr::Load {
                                result,
                                tensor: pv,
                                indices: vec![iv],
                                result_ty: et.clone(),
                            },
                            et,
                        )
                    }
                    other => return Some(Err(not_indexable(other, expr.span))),
                };
                self.builder.push_instr(load, Some(elem_ty.clone()));
                chain.push((pv, pt, iv));
                // An array of arrays is shared with the other copies of what
                // it was read from: change one of this place's own.
                let own = self.part_array(result, &elem_ty);
                return Some(Ok((own, elem_ty, chain)));
            }
        }
        let (v, t) = match self.try_lower_thir_expr(expr)? {
            Ok(r) => r,
            Err(e) => return Some(Err(e)),
        };
        // A variable's array is its own already.
        let part = matches!(
            expr.kind,
            crate::thir::ThirExprKind::Field { .. } | crate::thir::ThirExprKind::TupleIndex { .. }
        );
        let v = if part { self.part_array(v, &t) } else { v };
        Some(Ok((v, t, Vec::new())))
    }

    /// Store `value`, an updated fixed array read from the place `place`,
    /// back where it came from. A fixed array is a value: reading it from a
    /// list, an outer array or a record field gives a copy (natively for
    /// arrays of scalars, interpreted for every array), so `a[i][j] = v`,
    /// `rows[i][j] = v` and (interpreted) `p.a[j] = v` changed only the copy
    /// (#170). Each array on the way up is stored into its own container in
    /// turn; a list is shared, so the walk stops there. At the top, a record
    /// or tuple field is assigned; a variable was updated in place.
    pub(super) fn write_back_thir_element(
        &mut self,
        place: &crate::thir::ThirExpr,
        value: ValueId,
        chain: Vec<(ValueId, IrType, ValueId)>,
        span: Span,
    ) -> Result<(), LowerError> {
        let mut cur = value;
        for (pv, pt, iv) in chain.into_iter().rev() {
            let store = if matches!(pt, IrType::List(_)) {
                IrInstr::ListSet {
                    list: pv,
                    index: iv,
                    value: cur,
                }
            } else {
                IrInstr::ArrayStore {
                    array: pv,
                    index: iv,
                    value: cur,
                }
            };
            self.builder.push_instr(store, None);
            if !matches!(pt, IrType::Array { .. }) {
                return Ok(());
            }
            cur = pv;
        }
        // `cur` is now the outermost array; `root` is where it was read from.
        let mut root = place;
        while let crate::thir::ThirExprKind::Index { base, indices } = &root.kind {
            if indices.len() != 1 {
                break;
            }
            root = base;
        }
        match &root.kind {
            crate::thir::ThirExprKind::Field { base, field, .. } => {
                self.lower_thir_field_assignment(base, field, cur, span)
            }
            crate::thir::ThirExprKind::TupleIndex { base, index } => {
                self.lower_thir_tuple_assignment(base, *index, cur, span)
            }
            crate::thir::ThirExprKind::Value { name, .. } => {
                self.store_array_root(name, cur);
                Ok(())
            }
            crate::thir::ThirExprKind::Deref(inner) => {
                if let (cell, IrType::MutRef(_)) = self.lower_thir_expr_keep_ref_req(inner)? {
                    self.builder
                        .push_instr(IrInstr::CellStore { cell, value: cur }, None);
                }
                Ok(())
            }
            _ => self.check_array_temporary(cur, root.span),
        }
    }

    pub(super) fn lower_thir_field_assignment(
        &mut self,
        base: &crate::thir::ThirExpr,
        field: &str,
        value_val: ValueId,
        span: Span,
    ) -> Result<(), LowerError> {
        let place = self.resolve_thir_place_slot_only(base);
        let part = match &place {
            Some((_, _, IrType::Struct { fields, .. })) => {
                fields.iter().position(|(n, _)| n == field)
            }
            _ => None,
        };
        let root = Self::thir_place_root_name(base).map(str::to_owned);
        let began = part.is_some_and(|i| self.begin_part_write(root.as_deref(), place, i, span));
        let done = self.lower_thir_field_assignment_inner(base, field, value_val, span);
        if began {
            self.part_write_recorded = false;
        }
        done
    }

    fn lower_thir_field_assignment_inner(
        &mut self,
        base: &crate::thir::ThirExpr,
        field: &str,
        value_val: ValueId,
        span: Span,
    ) -> Result<(), LowerError> {
        // A local record is read field by field below, not as a whole.
        let (base_val, base_ty, local_place) = match self.load_thir_field_assign_base(base) {
            Some(found) => {
                let (v, t, place) = found?;
                (v, t, Some(place))
            }
            None => {
                let (v, t) = self.lower_thir_expr_req(base)?;
                (v, t, None)
            }
        };
        let struct_fields = match &base_ty {
            IrType::Struct { fields, .. } => fields.clone(),
            _ => {
                return Err(LowerError::rich(
                    "E0124",
                    crate::diagnostics::Diagnostic::error(format!(
                        "cannot assign a field of `{}`: only records have fields",
                        hints::type_name(&base_ty)
                    ))
                    .with_primary_span(span.start.0, span.end.0, None),
                ));
            }
        };
        let field_index = struct_fields
            .iter()
            .position(|(n, _)| n == field)
            .ok_or_else(|| {
                LowerError::rich(
                    "E0113",
                    crate::diagnostics::Diagnostic::error(format!(
                        "this record has no field `{}`",
                        field
                    ))
                    .with_primary_span(span.start.0, span.end.0, None),
                )
            })?;

        // `b.items = [4, 5]` for a `list<i64>` field (#168).
        let value_val = match self.builder.value_type(value_val).cloned() {
            Some(vty @ IrType::Array { .. }) => {
                let want = struct_fields[field_index].1.clone();
                self.coerce_to_elem(Some(&want), value_val, vty, span)?.0
            }
            _ => value_val,
        };
        if let Some(place) = &local_place {
            let kept: Vec<usize> = (0..struct_fields.len())
                .filter(|&i| i != field_index)
                .collect();
            self.record_read_fields(place, &kept, base.span);
        }
        let (result, result_ty) = self.rebuild_with(base_val, base_ty, field_index, value_val);
        self.store_aggregate_to_thir_base(
            base,
            field_index,
            result,
            result_ty,
            span,
            "cannot assign to this field: it must belong to a variable",
        )
    }

    pub(super) fn lower_thir_tuple_assignment(
        &mut self,
        base: &crate::thir::ThirExpr,
        index: usize,
        value_val: ValueId,
        span: Span,
    ) -> Result<(), LowerError> {
        let place = self.resolve_thir_place_slot_only(base);
        let part = Some(index);
        let root = Self::thir_place_root_name(base).map(str::to_owned);
        let began = part.is_some_and(|i| self.begin_part_write(root.as_deref(), place, i, span));
        let done = self.lower_thir_tuple_assignment_inner(base, index, value_val, span);
        if began {
            self.part_write_recorded = false;
        }
        done
    }

    fn lower_thir_tuple_assignment_inner(
        &mut self,
        base: &crate::thir::ThirExpr,
        index: usize,
        value_val: ValueId,
        span: Span,
    ) -> Result<(), LowerError> {
        let (base_val, base_ty) = self.lower_thir_expr_req(base)?;
        if self.payload_type(&base_ty, index).is_some() {
            let result = self.rebuild_payload(base_val, &base_ty, index, value_val, span);
            return self.store_aggregate_to_thir_base(
                base,
                index,
                result,
                base_ty,
                span,
                "cannot change this payload: it must belong to a variable",
            );
        }
        let elem_types = match &base_ty {
            IrType::Tuple(elems) => elems.clone(),
            _ => {
                return Err(LowerError::rich(
                    "E0124",
                    crate::diagnostics::Diagnostic::error(format!(
                        "`.N` takes an element of a tuple, but this is `{}`",
                        hints::type_name(&base_ty)
                    ))
                    .with_primary_span(span.start.0, span.end.0, None),
                ));
            }
        };
        if index >= elem_types.len() {
            return Err(LowerError::rich(
                "E0125",
                crate::diagnostics::Diagnostic::error(format!(
                    "tuple index {} is out of range: the tuple has {} elements",
                    index,
                    elem_types.len()
                ))
                .with_primary_span(span.start.0, span.end.0, None),
            ));
        }

        let (result, result_ty) = self.rebuild_with(base_val, base_ty, index, value_val);
        self.store_aggregate_to_thir_base(
            base,
            index,
            result,
            result_ty,
            span,
            "cannot assign to this tuple element: the tuple must be a variable",
        )
    }

    fn store_aggregate_to_thir_base(
        &mut self,
        base: &crate::thir::ThirExpr,
        place_idx: usize,
        result: ValueId,
        result_ty: IrType,
        span: Span,
        not_var_msg: &str,
    ) -> Result<(), LowerError> {
        match &base.kind {
            crate::thir::ThirExprKind::Value { name, .. }
                if !self.scope.contains_key(name) && self.module.state_slot(name).is_some() =>
            {
                self.state_set(name, result);
                Ok(())
            }
            crate::thir::ThirExprKind::Value { name, .. } => {
                let resolved = self.resolve_unqualified_name(name);
                if let Some((cell, _)) = self.cell_vars.get(&resolved).cloned() {
                    self.builder.push_instr(
                        IrInstr::CellStore {
                            cell,
                            value: result,
                        },
                        None,
                    );
                    return Ok(());
                }
                if let Some((cell, IrType::MutRef(_))) = self.load_scope_var(&resolved) {
                    self.builder.push_instr(
                        IrInstr::CellStore {
                            cell,
                            value: result,
                        },
                        None,
                    );
                    return Ok(());
                }
                self.record_assign_place(name, Some(place_idx), result, span);
                self.scope.insert(name.clone(), (result, result_ty));
                Ok(())
            }
            crate::thir::ThirExprKind::Deref(ptr_expr) => {
                let (ptr_val, ptr_ty) = self.lower_thir_expr_keep_ref_req(ptr_expr)?;
                if !matches!(ptr_ty, IrType::MutRef(_)) {
                    return Err(Self::deref_assign_error(&ptr_ty, span));
                }
                self.builder.push_instr(
                    IrInstr::CellStore {
                        cell: ptr_val,
                        value: result,
                    },
                    None,
                );
                Ok(())
            }
            crate::thir::ThirExprKind::Field {
                base: parent_base,
                field: parent_field,
                ..
            } => self.lower_thir_field_assignment(parent_base, parent_field, result, base.span),
            crate::thir::ThirExprKind::TupleIndex {
                base: parent_base,
                index: parent_index,
            } => self.lower_thir_tuple_assignment(parent_base, *parent_index, result, base.span),
            // `rows[i].n = v`: the updated record goes back into its list or
            // array. Any index with effects was computed before (`pin_indices`).
            crate::thir::ThirExprKind::Index {
                base: container,
                indices,
            } if indices.len() == 1 && super::thir_effect_free(container) => {
                let (cv, ct, mut chain) = match self.lower_thir_element_place(container) {
                    Some(r) => r?,
                    None => {
                        return Err(crate::thir::incomplete(vec![
                            "lowering needs THIR for an assigned element's container".into(),
                        ]))
                    }
                };
                let (iv, _) = self.lower_thir_expr_req(&indices[0])?;
                if !matches!(
                    ct,
                    IrType::List(_) | IrType::Array { .. } | IrType::Slice { .. }
                ) {
                    return Err(not_indexable(&ct, span));
                }
                chain.push((cv, ct, iv));
                self.write_back_thir_element(base, result, chain, span)
            }
            _ => {
                Err(LowerError::rich(
                    "E0128",
                    crate::diagnostics::Diagnostic::error(not_var_msg.to_string())
                        .with_primary_span(span.start.0, span.end.0, None),
                ))
            }
        }
    }

    pub(super) fn lower_thir_block_stmts(
        &mut self,
        b: &crate::thir::ThirBlock,
    ) -> Result<(), LowerError> {
        for (stmt, lent) in b.stmts.iter().zip(Stmts::of_thir(b).lends()) {
            if self.builder.is_current_block_terminated() {
                break;
            }
            match self.lending(lent, |this| this.lower_thir_stmt(stmt)) {
                Some(Ok(())) => {}
                Some(Err(e)) => return Err(e),
                None => {
                    return Err(LowerError::rich(
                        "E0902",
                        crate::diagnostics::Diagnostic::error(
                            "internal compiler error: unmigratable THIR statement".to_string(),
                        )
                        .with_code("E0902"),
                    ))
                }
            }
        }
        Ok(())
    }

    pub(super) fn lower_thir_spawn(
        &mut self,
        body: &crate::thir::ThirBlock,
        group: Option<&crate::thir::ThirExpr>,
        span: Span,
    ) -> Result<(), LowerError> {
        let counter = self.lambda_counter.get();
        self.lambda_counter.set(counter + 1);
        let fn_name = format!("__spawn_{}", counter);
        super::note_lambda_owner(&fn_name, self.builder.func_name());

        let mut capture_names: Vec<String> = self.scope.keys().cloned().collect();
        capture_names.sort();
        let mut captures: Vec<(String, ValueId, IrType)> = Vec::new();
        let mut capture_scope_ids: Vec<(ValueId, ValueId)> = Vec::new();
        for name in &capture_names {
            let Some(orig_vid) = self.scope.get(name).map(|(v, _)| *v) else {
                continue;
            };
            if let Some((loaded_vid, ty)) = self.load_scope_var(name) {
                captures.push((name.clone(), loaded_vid, ty));
                capture_scope_ids.push((orig_vid, loaded_vid));
            }
        }

        let lifted_params: Vec<crate::ir::function::Param> = captures
            .iter()
            .map(|(name, _, ty)| crate::ir::function::Param {
                name: name.clone(),
                ty: ty.clone(),
            })
            .collect();

        let temp_builder =
            IrFunctionBuilder::new(&fn_name, lifted_params, IrType::Scalar(DType::I64));
        let mut spawn_lowerer = self.new_sub_lowerer(temp_builder, Code::ThirBlock(body));
        let entry = spawn_lowerer.builder.create_block(Some("entry"));
        spawn_lowerer.builder.set_current_block(entry);
        let mut capture_val_map: Vec<(ValueId, ValueId)> = Vec::new();
        for ((name, outer_val, ty), (orig_vid, _)) in captures.iter().zip(capture_scope_ids.iter())
        {
            let inner_val = spawn_lowerer
                .builder
                .add_block_param(entry, Some(name), ty.clone());
            spawn_lowerer.bind_copy(name, inner_val, ty.clone());
            capture_val_map.push((*orig_vid, inner_val));
            if *outer_val != *orig_vid {
                capture_val_map.push((*outer_val, inner_val));
            }
        }
        for (outer_val, inner_val) in &capture_val_map {
            if let Some(elem_ty) = self.chan_elem_types.get(outer_val) {
                spawn_lowerer
                    .chan_elem_types
                    .insert(*inner_val, elem_ty.clone());
            }
        }
        if body.tail.is_some() {
            let _ = spawn_lowerer.lower_thir_block(body)?;
        } else {
            spawn_lowerer.lower_thir_block_stmts(body)?;
        }
        for (outer_val, inner_val) in &capture_val_map {
            if let Some(elem_ty) = spawn_lowerer.chan_elem_types.get(inner_val) {
                self.chan_elem_types
                    .entry(*outer_val)
                    .or_insert_with(|| elem_ty.clone());
            }
        }
        let dummy_ret = spawn_lowerer.builder.fresh_value();
        spawn_lowerer.builder.push_instr(
            IrInstr::ConstInt {
                result: dummy_ret,
                value: 0,
                ty: IrType::Scalar(DType::I64),
            },
            Some(IrType::Scalar(DType::I64)),
        );
        spawn_lowerer.builder.push_instr(
            IrInstr::Return {
                values: vec![dummy_ret],
            },
            None,
        );
        spawn_lowerer.builder.seal_unterminated_blocks();
        let mut ir_func = spawn_lowerer.builder.build();
        Self::prepare_worker_captures(&mut ir_func, &mut captures, 0, span)?;
        self.lifted_fns.borrow_mut().push(ir_func);

        let capture_vals = self.spawn_arguments(captures, span)?;
        if let Some(group_expr) = group {
            let (group_val, _) = self.lower_thir_expr_req(group_expr)?;
            self.builder.push_instr(
                IrInstr::TaskGroupSpawn {
                    group: group_val,
                    body_fn: fn_name,
                    args: capture_vals,
                },
                None,
            );
        } else {
            self.builder.push_instr(
                IrInstr::Spawn {
                    body_fn: fn_name,
                    args: capture_vals,
                },
                None,
            );
        }
        let _ = span;
        Ok(())
    }

    pub(super) fn lower_thir_lambda(
        &mut self,
        params: &[crate::thir::ThirParam],
        body: &crate::thir::ThirExpr,
        span: Span,
    ) -> Result<(ValueId, IrType), LowerError> {
        let returns = self.take_wanted_return();
        // Convert THIR params to AST params for the existing resolver path.
        let mut ast_params = Vec::with_capacity(params.len());
        for p in params {
            let ty = p.ty.clone().ok_or_else(|| {
                LowerError::rich(
                    "E0100",
                    crate::diagnostics::Diagnostic::error(
                        "lambda parameter needs a type".to_string(),
                    )
                    .with_primary_span(span.start.0, span.end.0, None),
                )
            })?;
            ast_params.push(crate::parser::ast::AstParam {
                name: crate::parser::ast::Ident {
                    name: p.name.clone(),
                    span,
                },
                ty,
                default: None,
            });
        }

        let counter = self.lambda_counter.get();
        self.lambda_counter.set(counter + 1);
        let fn_name = format!("__lambda_{}", counter);
        super::note_lambda_owner(&fn_name, self.builder.func_name());

        let own = params.iter().map(|p| p.name.as_str()).collect();
        let captures = self.captures_of(Code::Thir(body), &own);

        let mut lifted_params: Vec<Param> = captures
            .iter()
            .map(|(name, _, ty)| Param {
                name: name.clone(),
                ty: ty.clone(),
            })
            .collect();
        for p in &ast_params {
            lifted_params.push(Param {
                name: p.name.name.clone(),
                ty: self.resolve_ty(&p.ty)?,
            });
        }

        let temp_builder =
            IrFunctionBuilder::new_return_decided_by_body(&fn_name, lifted_params.clone());
        let mut lambda_lowerer = self.new_sub_lowerer(temp_builder, Code::Thir(body));

        let entry = lambda_lowerer.builder.create_block(Some("entry"));
        lambda_lowerer.builder.set_current_block(entry);

        for (name, _, ty) in &captures {
            let val = lambda_lowerer
                .builder
                .add_block_param(entry, Some(name), ty.clone());
            lambda_lowerer.bind_copy(name, val, ty.clone());
            if self.is_shared_ref_binding(name) {
                lambda_lowerer.record_shared_binding(name, val);
            }
        }
        for p in &ast_params {
            let ty = self.resolve_ty(&p.ty)?;
            let val = lambda_lowerer
                .builder
                .add_block_param(entry, Some(&p.name.name), ty.clone());
            let val = if super::is_shared_ref_ast_ty(&p.ty) {
                val
            } else {
                lambda_lowerer.own_array(val, &ty, false)
            };
            lambda_lowerer.bind_scope_var(p.name.name.clone(), val, ty.clone());
            lambda_lowerer.own_parameter(&p.name.name, val, &ty, &p.ty);
            if super::is_shared_ref_ast_ty(&p.ty) {
                lambda_lowerer.record_shared_binding(&p.name.name, val);
            }
        }

        let ret_ty = lambda_lowerer.lower_closure_body(Code::Thir(body), returns)?;
        lambda_lowerer.builder.seal_unterminated_blocks();

        let mut ir_func = lambda_lowerer.builder.build_returning(ret_ty.clone());
        ir_func.capture_count = captures.len();
        self.lifted_fns.borrow_mut().push(ir_func);

        let capture_vals: Vec<ValueId> = captures.iter().map(|(_, v, _)| *v).collect();
        let closure_ty = IrType::Fn {
            params: lifted_params.iter().map(|p| p.ty.clone()).collect(),
            ret: Box::new(ret_ty),
        };
        let result = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::MakeClosure {
                result,
                fn_name: fn_name.clone(),
                captures: capture_vals,
                result_ty: closure_ty.clone(),
            },
            Some(closure_ty.clone()),
        );
        let _ = span;
        Ok((result, closure_ty))
    }

    pub(super) fn lower_thir_literal(
        &mut self,
        lit: &crate::thir::ThirLiteral,
        span: crate::parser::lexer::Span,
    ) -> Result<(ValueId, IrType), LowerError> {
        match lit {
            crate::thir::ThirLiteral::Int(value) => Ok(self.whole_number(*value, span)),
            crate::thir::ThirLiteral::Float(value) => {
                let result = self.builder.fresh_value();
                let ty = match self.typeck_type(span) {
                    Some(IrType::Scalar(DType::F32)) => IrType::Scalar(DType::F32),
                    _ => IrType::Scalar(DType::F64),
                };
                self.builder.push_instr(
                    IrInstr::ConstFloat {
                        result,
                        value: *value,
                        ty: ty.clone(),
                    },
                    Some(ty.clone()),
                );
                Ok((result, ty))
            }
            crate::thir::ThirLiteral::Bool(value) => {
                let result = self.builder.fresh_value();
                let ty = IrType::Scalar(DType::Bool);
                self.builder.push_instr(
                    IrInstr::ConstBool {
                        result,
                        value: *value,
                    },
                    Some(ty.clone()),
                );
                Ok((result, ty))
            }
            crate::thir::ThirLiteral::Str(value) => {
                let result = self.builder.fresh_value();
                self.builder.push_instr(
                    IrInstr::ConstStr {
                        result,
                        value: value.clone(),
                    },
                    Some(IrType::Str),
                );
                Ok((result, IrType::Str))
            }
        }
    }

    pub(super) fn lower_thir_unary(
        &mut self,
        op: crate::parser::ast::AstUnaryOp,
        val: ValueId,
        ty: IrType,
        span: crate::parser::lexer::Span,
    ) -> Result<(ValueId, IrType), LowerError> {
        let result = self.builder.fresh_value();
        let ir_op = match op {
            crate::parser::ast::AstUnaryOp::Neg => ScalarUnaryOp::Neg,
            crate::parser::ast::AstUnaryOp::Not => ScalarUnaryOp::Not,
        };
        self.builder.push_instr(
            IrInstr::UnaryOp {
                result,
                op: ir_op,
                operand: val,
                ty: ty.clone(),
            },
            Some(ty.clone()),
        );
        let _ = span;
        Ok((result, ty))
    }
}
