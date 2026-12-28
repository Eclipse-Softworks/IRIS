//! Pattern-matching (`when`, `Option`, `Result`, literal/struct/enum patterns) lowering.

use crate::error::LowerError;
use crate::ir::block::BlockId;
use crate::ir::instr::{BinOp, IrInstr, ScalarUnaryOp};
use crate::ir::types::{DType, IrType};
use crate::ir::value::ValueId;
use crate::parser::ast::{payload_of, AstWhenPattern};
use crate::parser::lexer::Span;

use super::control::{Code, Lowered, Names, Way};
use super::rebound::MutBorrows;
use super::{hints, Lowerer};

/// One arm of a `when`, from either tree.
pub(super) struct Arm<'a> {
    pub(super) pattern: &'a AstWhenPattern,
    pub(super) guard: Option<Code<'a>>,
    pub(super) body: Code<'a>,
    /// Where the pattern is written.
    pub(super) span: Span,
}

/// Which values of an option or a result the arms so far take in any case.
#[derive(Default)]
struct Taken {
    /// `some` or `ok`.
    good: bool,
    /// `none` or `err`.
    other: bool,
}

impl Taken {
    /// Whether an arm with `pattern` takes every value that is left.
    fn leaves_only(&self, pattern: &AstWhenPattern) -> bool {
        match pattern {
            AstWhenPattern::Wildcard => true,
            AstWhenPattern::OptionSome { .. } | AstWhenPattern::ResultOk { .. } => self.other,
            AstWhenPattern::OptionNone | AstWhenPattern::ResultErr { .. } => self.good,
            AstWhenPattern::Binding { pattern, .. } => self.leaves_only(pattern),
            _ => false,
        }
    }

    fn add(&mut self, pattern: &AstWhenPattern) {
        match pattern {
            AstWhenPattern::OptionSome { .. } | AstWhenPattern::ResultOk { .. } => self.good = true,
            AstWhenPattern::OptionNone | AstWhenPattern::ResultErr { .. } => self.other = true,
            AstWhenPattern::Binding { pattern, .. } => self.add(pattern),
            _ => {}
        }
    }
}

/// What each arm of a `when` gives.
#[derive(Clone, Copy)]
struct Giving<'a> {
    wanted: Option<&'a IrType>,
    keep_ref: bool,
}

impl<'m> Lowerer<'m> {
    /// Lowers `when scrutinee { pattern if guard => body, ... }`. The first
    /// arm that fits runs. What is matched, when it has no name, is held until
    /// that arm is over.
    pub(super) fn lower_when(
        &mut self,
        scrutinee: Code,
        arms: &[Arm],
        span: Span,
        keep_ref: bool,
    ) -> Lowered {
        if arms.is_empty() {
            return Err(LowerError::rich(
                "E0127",
                crate::diagnostics::Diagnostic::error(
                    "a `when` needs at least one arm".to_string(),
                )
                .with_primary_span(span.start.0, span.end.0, None),
            ));
        }
        let wanted = self.wanted_of_ways(span);
        let (scrut, ty) = self.lower_value(scrutinee)?;
        self.mark_shared_scrutinee(scrutinee.place_root(), scrut);
        let by_variant = matches!(ty, IrType::Enum { .. })
            && arms
                .iter()
                .all(|arm| arm.guard.is_none() && self.names_variants(&ty, arm.pattern));
        let names = self.names();
        let merge_bb = self.builder.create_block(Some("when_merge"));
        let result = Giving {
            wanted: wanted.as_ref(),
            keep_ref,
        };
        let ways = if by_variant {
            self.lower_arms_by_variant(&names, scrut, &ty, arms, result)?
        } else {
            self.lower_arms_in_turn(&names, scrut, &ty, arms, result)?
        };
        self.join(merge_bb, "when_result", &names, ways, span)
    }

    /// The body of `arm`, which starts at the block `at`. `depth` is how long
    /// `hidden` was before the pattern bound its names; `bound` is what a
    /// guard has bound already.
    #[allow(clippy::too_many_arguments)]
    fn lower_arm(
        &mut self,
        at: BlockId,
        scrut: ValueId,
        ty: &IrType,
        arm: &Arm,
        depth: usize,
        bound: Option<&[&str]>,
        giving: Giving,
    ) -> Result<Option<Way>, LowerError> {
        self.builder.set_current_block(at);
        let lent = MutBorrows::of(arm.body);
        let lent_outside = std::mem::replace(&mut self.mut_borrowed_vars, lent);
        let temporary = !self.builder.derives_from_named_place(scrut);
        let value = self.in_scope(
            |value: &Option<(ValueId, IrType)>| value.as_ref().map(|(val, _)| *val),
            |this| {
                this.hold_temporary(scrut, ty);
                let names = match bound {
                    Some(names) => {
                        this.lend_after_guard(scrut, names);
                        names.to_vec()
                    }
                    None => this.bind_names(scrut, ty, arm)?,
                };
                this.own_changed(
                    &names,
                    temporary && !names_a_part_twice(arm.pattern),
                    arm.span,
                );
                let value = this.wanting(giving.wanted, |this| {
                    this.lower_code(arm.body, giving.keep_ref)
                })?;
                if let Some((val, ty)) = &value {
                    let root = arm.body.place_root();
                    this.check_branch_gives(root, *val, ty, arm.body.span())?;
                }
                this.give(value, giving.wanted, arm.body.span())
            },
        );
        self.mut_borrowed_vars = lent_outside;
        Ok(self.way_from_here(value?, depth, arm.body.is_borrow()))
    }

    /// Arms that name variants of a choice: a `SwitchVariant` terminator
    /// dispatches to one block per arm.
    fn lower_arms_by_variant(
        &mut self,
        names: &Names,
        scrut: ValueId,
        ty: &IrType,
        arms: &[Arm],
        giving: Giving,
    ) -> Result<Vec<Way>, LowerError> {
        let IrType::Enum { name, variants } = ty else {
            return Err(self.undetermined(arms[0].span, "the choice this `when` matches"));
        };
        let mut default_block = None;
        let mut switch_arms: Vec<(usize, BlockId)> = Vec::new();
        let mut blocks = Vec::new();
        for (i, arm) in arms.iter().enumerate() {
            let alternatives = match arm.pattern {
                AstWhenPattern::Wildcard => {
                    let bb = self
                        .builder
                        .create_block(Some(&format!("when_{name}_wildcard")));
                    default_block = default_block.or(Some(bb));
                    blocks.push(bb);
                    continue;
                }
                AstWhenPattern::Or(alternatives) => alternatives.as_slice(),
                one => std::slice::from_ref(one),
            };
            let bb = self.builder.create_block(Some(&match arm.pattern {
                AstWhenPattern::EnumVariant { variant_name, .. } => {
                    format!("when_{name}_{variant_name}")
                }
                _ => format!("when_or_{i}"),
            }));
            blocks.push(bb);
            for pattern in alternatives {
                let AstWhenPattern::EnumVariant { variant_name, .. } = pattern else {
                    return Err(self.cannot_match(pattern, ty, arm.span));
                };
                let Some(variant) = variants.iter().position(|v| v == variant_name) else {
                    return Err(LowerError::rich(
                        "E0122",
                        crate::diagnostics::Diagnostic::error(format!(
                            "`{name}` has no variant `{variant_name}`"
                        ))
                        .with_primary_span(
                            arm.span.start.0,
                            arm.span.end.0,
                            None,
                        ),
                    ));
                };
                if !switch_arms.iter().any(|(v, _)| *v == variant) {
                    switch_arms.push((variant, bb));
                }
            }
        }
        self.builder.push_instr(
            IrInstr::SwitchVariant {
                scrutinee: scrut,
                arms: switch_arms,
                default_block,
            },
            None,
        );
        let depth = self.hidden.len();
        let mut ways = Vec::new();
        for (arm, at) in arms.iter().zip(blocks) {
            self.set_names(names);
            ways.extend(self.lower_arm(at, scrut, ty, arm, depth, None, giving)?);
        }
        Ok(ways)
    }

    /// Any other arms, each tried when those before it do not fit:
    ///
    /// ```text
    /// check:  condBr (the pattern fits) -> arm, next check
    /// arm:    bind the names; condBr guard -> body, next check
    /// ```
    fn lower_arms_in_turn(
        &mut self,
        names: &Names,
        scrut: ValueId,
        ty: &IrType,
        arms: &[Arm],
        giving: Giving,
    ) -> Result<Vec<Way>, LowerError> {
        // A guard may assign: the arms after it go on with that.
        let mut names = names.clone();
        let depth = self.hidden.len();
        let mut ways = Vec::new();
        let mut taken = Taken::default();
        for (i, arm) in arms.iter().enumerate() {
            let fits = match taken.leaves_only(arm.pattern) {
                true => None,
                false => self.lower_fits(scrut, ty, arm.pattern, arm.span)?,
            };
            let arm_bb = self.builder.create_block(Some(&format!("when_arm_{i}")));
            if fits.is_none() && arm.guard.is_none() {
                self.jump(arm_bb, vec![]);
                ways.extend(self.lower_arm(arm_bb, scrut, ty, arm, depth, None, giving)?);
                return Ok(ways);
            }
            let next_bb = self
                .builder
                .create_block(Some(&format!("when_check_{}", i + 1)));
            let mut to_next = Vec::new();
            match fits {
                None => self.jump(arm_bb, vec![]),
                Some(fits) => {
                    to_next.push((self.builder.current_block(), names.vars.clone()));
                    self.branch(fits, arm_bb, next_bb);
                }
            }
            match arm.guard {
                None => {
                    taken.add(arm.pattern);
                    ways.extend(self.lower_arm(arm_bb, scrut, ty, arm, depth, None, giving)?);
                }
                Some(guard) => {
                    self.builder.set_current_block(arm_bb);
                    let lent = MutBorrows::of(guard);
                    let lent_outside = std::mem::replace(&mut self.mut_borrowed_vars, lent);
                    let guard = self.bind_names(scrut, ty, arm).and_then(|bound| {
                        self.check_guard_changes(&bound, guard.span())?;
                        Ok((self.lower_value(guard)?.0, bound))
                    });
                    self.mut_borrowed_vars = lent_outside;
                    let (guard, bound) = guard?;
                    if !self.builder.is_current_block_terminated() {
                        to_next.push((self.builder.current_block(), self.variables_at(depth)));
                        let body_bb = self.builder.create_block(Some(&format!("when_body_{i}")));
                        self.branch(guard, body_bb, next_bb);
                        ways.extend(self.lower_arm(
                            body_bb,
                            scrut,
                            ty,
                            arm,
                            depth,
                            Some(&bound),
                            giving,
                        )?);
                    }
                    self.unhide_variables(depth);
                }
            }
            self.builder.set_current_block(next_bb);
            self.set_names(&names);
            self.merge_variables(next_bb, &names.vars, &to_next);
            names = self.names();
        }

        // No arm fits. The checker refuses a `when` that can get here
        // (E0210) wherever it knows the type of what is matched.
        let msg = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::ConstStr {
                result: msg,
                value: "when: no pattern matched".to_string(),
            },
            Some(IrType::Str),
        );
        self.builder.push_instr(
            IrInstr::Panic {
                msg,
                span_byte: None,
            },
            None,
        );
        Ok(ways)
    }

    /// `bind_pattern`, and the names that it has bound.
    fn bind_names<'a>(
        &mut self,
        scrut: ValueId,
        ty: &IrType,
        arm: &Arm<'a>,
    ) -> Result<Vec<&'a str>, LowerError> {
        let slot = |this: &Self, name: &str| this.scope_slots.get(name).copied();
        let names = names_in(arm.pattern).into_iter();
        let before: Vec<_> = names.map(|name| (name, slot(self, name))).collect();
        self.bind_pattern(scrut, ty, arm.pattern, arm.span)?;
        let bound = before
            .into_iter()
            .filter(|(name, was)| slot(self, name) != *was);
        Ok(bound.map(|(name, _)| name).collect())
    }

    /// The arm's own are the parts `names` that it lends with `&mut` or
    /// changes: they leave what is matched, and are dropped where the arm
    /// ends. Without a scope of its own such a part was dropped after the
    /// last line that names it, and `set(&mut g); println(g.id)` read what
    /// was gone (#256). Of a `temporary` the other parts go with them, so
    /// that parts are always dropped first to last.
    fn own_changed(&mut self, names: &[&str], temporary: bool, span: Span) {
        let mut parts = Vec::new();
        let mut any = false;
        for &name in names {
            let changed = self.cell_vars.contains_key(name) || self.mut_borrowed_vars.changes(name);
            if self.is_shared_ref_binding(name) || !(changed || temporary) {
                continue;
            }
            if let Some((val, ty)) = self.scope.get(name).filter(|(_, ty)| self.needs_drop(ty)) {
                any |= changed;
                parts.push((name, *val, ty.clone()));
            }
        }
        if !any {
            return;
        }
        for (name, val, ty) in &mut parts {
            if !self.cell_vars.contains_key(*name) {
                self.is_fresh(name, *val);
                (*val, _) = self.emit_move_marker(*val, ty.clone(), None, span);
                self.bind_scope_var(*name, *val, ty.clone());
            }
        }
        for (name, val, ty) in parts.iter().rev() {
            self.own_binding(name, *val, ty);
        }
    }

    /// After a guard that has bound `names`: a cell for each one that the
    /// body lends. In the guard that would have taken the part from the arms
    /// after this one.
    fn lend_after_guard(&mut self, scrut: ValueId, names: &[&str]) {
        for &name in names {
            if self.cell_vars.contains_key(name) || !self.mut_borrowed_vars.needs_cell(name, false)
            {
                continue;
            }
            if let Some((val, ty)) = self.scope.get(name).cloned() {
                self.bind_payload(scrut, name, val, ty);
            }
        }
    }

    /// E0507 for a guard that changes a part that has to be dropped, or lends
    /// it with `&mut`. The part would leave what is matched, which the next
    /// arms still need when the guard is false.
    fn check_guard_changes(&self, names: &[&str], guard: Span) -> Result<(), LowerError> {
        for name in names {
            let ty = match (self.cell_vars.get(*name), self.scope.get(*name)) {
                (Some((_, ty)), _) => ty,
                (None, Some((_, ty))) if self.mut_borrowed_vars.changes(name) => ty,
                _ => continue,
            };
            if self.needs_drop(ty) {
                let ty = hints::type_name(ty);
                return Err(LowerError::rich(
                    "E0507",
                    crate::diagnostics::Diagnostic::error(format!(
                        "a guard cannot change `{name}` or lend it with `&mut`: the arms after it may still need this `{ty}`"
                    ))
                    .with_primary_span(guard.start.0, guard.end.0, None)
                    .with_help("do that in the body of the arm; a guard may read it, or lend it with `&`"),
                ));
            }
        }
        Ok(())
    }

    /// The name, variants and payload types of the choice `ty`.
    #[allow(clippy::type_complexity)]
    fn choice_of(&self, ty: &IrType) -> Option<(String, Vec<String>, Vec<Vec<IrType>>)> {
        let IrType::Enum { name, .. } = ty else {
            return None;
        };
        Some((
            name.clone(),
            self.module.enum_def(name)?.clone(),
            self.module
                .enum_variant_fields(name)
                .cloned()
                .unwrap_or_default(),
        ))
    }

    /// Whether `pattern` is a name alone, which stands for any value of type
    /// `ty`, and not one of its variants.
    fn is_name_alone(&self, ty: &IrType, pattern: &AstWhenPattern) -> bool {
        matches!(pattern, AstWhenPattern::EnumVariant { enum_name, variant_name, bindings }
            if enum_name.is_empty()
                && bindings.is_empty()
                && !self
                    .choice_of(ty)
                    .is_some_and(|(_, variants, _)| variants.contains(variant_name)))
    }

    /// `part` was read out of `of`: borrowed if that is (#177).
    fn share_part(&mut self, of: ValueId, part: ValueId) {
        if let Some(root) = self.builder.shared_ref_name(of).map(str::to_owned) {
            self.builder.mark_shared_ref(part, &root);
        }
    }

    /// Whether `pattern` says which variants of the choice `ty` it takes and
    /// nothing more, so that an arm with it can be found by its variant.
    fn names_variants(&self, ty: &IrType, pattern: &AstWhenPattern) -> bool {
        match pattern {
            AstWhenPattern::Wildcard => true,
            AstWhenPattern::EnumVariant { .. } => !self.is_name_alone(ty, pattern),
            AstWhenPattern::Or(any) => any
                .iter()
                .all(|p| !matches!(p, AstWhenPattern::Wildcard) && self.names_variants(ty, p)),
            _ => false,
        }
    }

    fn cannot_match(&self, pattern: &AstWhenPattern, ty: &IrType, span: Span) -> LowerError {
        LowerError::rich(
            "E0124",
            crate::diagnostics::Diagnostic::error(super::coverage::cannot_match(
                pattern,
                &hints::type_name(ty),
            ))
            .with_primary_span(span.start.0, span.end.0, None),
        )
    }

    fn emit(&mut self, ty: IrType, instr: impl FnOnce(ValueId) -> IrInstr) -> ValueId {
        let result = self.builder.fresh_value();
        self.builder.push_instr(instr(result), Some(ty));
        result
    }

    /// `lhs op rhs`, for two values of type `ty`.
    fn compares(&mut self, op: BinOp, lhs: ValueId, rhs: ValueId) -> ValueId {
        self.emit(BOOL, |result| IrInstr::BinOp {
            result,
            op,
            lhs,
            rhs,
            ty: BOOL,
        })
    }

    fn not(&mut self, operand: ValueId) -> ValueId {
        self.emit(BOOL, |result| IrInstr::UnaryOp {
            result,
            op: ScalarUnaryOp::Not,
            operand,
            ty: BOOL,
        })
    }

    /// Both of two conditions, where `None` always holds.
    fn both(&mut self, a: Option<ValueId>, b: Option<ValueId>) -> Option<ValueId> {
        match (a, b) {
            (Some(a), Some(b)) => Some(self.compares(BinOp::BitAnd, a, b)),
            (one, other) => one.or(other),
        }
    }

    /// The number `value`, of type `ty`.
    fn whole(&mut self, value: i64, ty: &IrType) -> ValueId {
        self.emit(ty.clone(), |result| IrInstr::ConstInt {
            result,
            value,
            ty: ty.clone(),
        })
    }

    fn fraction(&mut self, value: f64, ty: &IrType) -> ValueId {
        self.emit(ty.clone(), |result| IrInstr::ConstFloat {
            result,
            value,
            ty: ty.clone(),
        })
    }

    /// The fields of the record `ty`.
    pub(super) fn fields_of(&self, ty: &IrType) -> Option<Vec<(String, IrType)>> {
        let IrType::Struct { name, fields } = ty else {
            return None;
        };
        Some(
            self.module
                .struct_def(name)
                .cloned()
                .unwrap_or_else(|| fields.to_vec()),
        )
    }

    /// The types of what the tuple pattern `pattern` takes apart: the parts of
    /// a tuple, or the fields of a record in their order.
    fn part_types(
        &self,
        ty: &IrType,
        pattern: &AstWhenPattern,
        span: Span,
    ) -> Result<Vec<IrType>, LowerError> {
        let tys: Vec<IrType> = match (ty, self.fields_of(ty)) {
            (IrType::Tuple(tys), _) => tys.clone(),
            (_, Some(fields)) => fields.into_iter().map(|(_, ty)| ty).collect(),
            _ => return Err(self.cannot_match(pattern, ty, span)),
        };
        match pattern {
            AstWhenPattern::Tuple(parts) if parts.len() != tys.len() => Err(LowerError::rich(
                "E0125",
                crate::diagnostics::Diagnostic::error(super::coverage::wrong_count(
                    parts.len(),
                    &hints::type_name(ty),
                    tys.len(),
                ))
                .with_primary_span(span.start.0, span.end.0, None),
            )),
            _ => Ok(tys),
        }
    }

    /// Part `index`, of type `ty`, of the tuple or record `base`.
    pub(super) fn part(
        &mut self,
        base: ValueId,
        whole: &IrType,
        index: usize,
        ty: &IrType,
    ) -> ValueId {
        match whole {
            IrType::Tuple(_) => self.element(base, index, ty),
            _ => self.field(base, index, ty),
        }
    }

    fn field(&mut self, base: ValueId, field_index: usize, ty: &IrType) -> ValueId {
        self.emit(ty.clone(), |result| IrInstr::GetField {
            result,
            base,
            field_index,
            result_ty: ty.clone(),
        })
    }

    fn element(&mut self, base: ValueId, index: usize, ty: &IrType) -> ValueId {
        self.emit(ty.clone(), |result| IrInstr::GetElement {
            result,
            base,
            index,
            result_ty: ty.clone(),
        })
    }

    /// The type of the payload `index` (`payload_index`) of a `ty`.
    pub(super) fn payload_type(&self, ty: &IrType, index: usize) -> Option<IrType> {
        let (variant, field) = payload_of(index)?;
        match (ty, variant, field) {
            (IrType::Option(inner), 1, 0) => Some((**inner).clone()),
            (IrType::ResultType(ok, _), 0, 0) => Some((**ok).clone()),
            (IrType::ResultType(_, err), 1, 0) => Some((**err).clone()),
            (IrType::Enum { .. }, ..) => {
                let (_, _, fields) = self.choice_of(ty)?;
                fields.get(variant)?.get(field).cloned()
            }
            _ => None,
        }
    }

    /// The payload `index` of `base`. It is there, unless the arm that names
    /// it has put another variant in its place; then the program stops.
    pub(super) fn read_payload(
        &mut self,
        base: ValueId,
        ty: &IrType,
        index: usize,
        span: Span,
    ) -> Option<(ValueId, IrType)> {
        let part_ty = self.payload_type(ty, index)?;
        let (variant, field) = payload_of(index)?;
        self.check_variant(base, ty, variant, span);
        let part = self.payload(base, ty, variant, field, &part_ty);
        Some((part, part_ty))
    }

    fn payload(
        &mut self,
        operand: ValueId,
        of: &IrType,
        variant_idx: usize,
        field_idx: usize,
        ty: &IrType,
    ) -> ValueId {
        let result_ty = ty.clone();
        self.emit(ty.clone(), |result| match (of, variant_idx) {
            (IrType::Option(_), _) => IrInstr::OptionUnwrap {
                result,
                operand,
                result_ty,
            },
            (IrType::ResultType(..), 0) => IrInstr::ResultUnwrap {
                result,
                operand,
                result_ty,
            },
            (IrType::ResultType(..), _) => IrInstr::ResultUnwrapErr {
                result,
                operand,
                result_ty,
            },
            _ => IrInstr::ExtractVariantField {
                result,
                operand,
                variant_idx,
                field_idx,
                result_ty,
            },
        })
    }

    /// Stops the program unless `base` is the variant `variant`.
    fn check_variant(&mut self, base: ValueId, ty: &IrType, variant: usize, span: Span) {
        let is_it = match ty {
            IrType::Option(_) => self.emit(BOOL, |result| IrInstr::IsSome {
                result,
                operand: base,
            }),
            IrType::ResultType(..) => {
                let ok = self.emit(BOOL, |result| IrInstr::IsOk {
                    result,
                    operand: base,
                });
                if variant == 0 {
                    ok
                } else {
                    self.not(ok)
                }
            }
            _ => {
                let tag = self.emit(I64, |result| IrInstr::GetVariantTag {
                    result,
                    operand: base,
                });
                let want = self.whole(variant as i64, &I64);
                self.compares(BinOp::CmpEq, tag, want)
            }
        };
        let yes = self.builder.create_block(Some("payload"));
        let no = self.builder.create_block(Some("no_payload"));
        self.branch(is_it, yes, no);
        self.builder.set_current_block(no);
        let msg = self.emit(IrType::Str, |result| IrInstr::ConstStr {
            result,
            value:
                "a name in this pattern refers to a part of a value that has become another variant"
                    .to_string(),
        });
        self.builder.push_instr(
            IrInstr::Panic {
                msg,
                span_byte: Some(span.start.0),
            },
            None,
        );
        self.builder.set_current_block(yes);
    }

    /// `base` built again with `value` as its payload `index`, for
    /// `rebuild_with`.
    pub(super) fn rebuild_payload(
        &mut self,
        base: ValueId,
        ty: &IrType,
        index: usize,
        value: ValueId,
        span: Span,
    ) -> ValueId {
        let (variant_idx, field) = payload_of(index).expect("the index of a payload");
        self.check_variant(base, ty, variant_idx, span);
        let result_ty = ty.clone();
        let result = match (ty, variant_idx) {
            (IrType::Option(_), _) => self.emit(ty.clone(), |result| IrInstr::MakeSome {
                result,
                value,
                result_ty,
            }),
            (IrType::ResultType(..), 0) => self.emit(ty.clone(), |result| IrInstr::MakeOk {
                result,
                value,
                result_ty,
            }),
            (IrType::ResultType(..), _) => self.emit(ty.clone(), |result| IrInstr::MakeErr {
                result,
                value,
                result_ty,
            }),
            _ => {
                let all = self.choice_of(ty).map(|(_, _, fields)| fields);
                let all =
                    all.and_then(|mut fields| Some(std::mem::take(fields.get_mut(variant_idx)?)));
                let mut fields = Vec::new();
                for (i, part_ty) in all.unwrap_or_default().iter().enumerate() {
                    fields.push(if i == field {
                        value
                    } else {
                        self.payload(base, ty, variant_idx, i, part_ty)
                    });
                }
                self.emit(ty.clone(), |result| IrInstr::MakeVariant {
                    result,
                    variant_idx,
                    fields,
                    result_ty,
                })
            }
        };
        self.builder
            .place_meta_mut()
            .rebuilds
            .insert(result, (base, index));
        result
    }

    /// Element `index` of `of`, a list or a fixed array of type `ty`.
    fn item(&mut self, of: ValueId, ty: &IrType, index: usize) -> Option<(ValueId, IrType)> {
        let elem_ty = match ty {
            IrType::List(elem) | IrType::Array { elem, .. } => (**elem).clone(),
            _ => return None,
        };
        let index = self.whole(index as i64, &I64);
        let item = self.emit(elem_ty.clone(), |result| match ty {
            IrType::List(_) => IrInstr::ListGet {
                result,
                list: of,
                index,
                elem_ty: elem_ty.clone(),
            },
            _ => IrInstr::ArrayLoad {
                result,
                array: of,
                index,
                elem_ty: elem_ty.clone(),
            },
        });
        Some((item, elem_ty))
    }

    /// Whether `pattern` fits `value`; `None` when it fits any value of its
    /// type `ty`.
    fn lower_fits(
        &mut self,
        value: ValueId,
        ty: &IrType,
        pattern: &AstWhenPattern,
        span: Span,
    ) -> Result<Option<ValueId>, LowerError> {
        use AstWhenPattern as P;
        if self.is_name_alone(ty, pattern) {
            return Ok(None);
        }
        let wrong = |this: &Self| Err(this.cannot_match(pattern, ty, span));
        Ok(match pattern {
            P::Wildcard => None,
            P::Binding { pattern, .. } => return self.lower_fits(value, ty, pattern, span),
            P::Or(any) => {
                let mut fits: Option<ValueId> = None;
                for pattern in any {
                    let Some(one) = self.lower_fits(value, ty, pattern, span)? else {
                        return Ok(None);
                    };
                    fits = Some(match fits {
                        Some(before) => self.compares(BinOp::BitOr, before, one),
                        None => one,
                    });
                }
                fits
            }
            P::IntLit(n) => {
                let n = self.whole(n.value as i64, ty);
                Some(self.compares(BinOp::CmpEq, value, n))
            }
            P::FloatLit(f) => {
                let f = self.fraction(*f, ty);
                Some(self.compares(BinOp::CmpEq, value, f))
            }
            P::BoolLit(b) => {
                let b = self.emit(BOOL, |result| IrInstr::ConstBool { result, value: *b });
                Some(self.compares(BinOp::CmpEq, value, b))
            }
            P::StringLit(s) => {
                let text = self.emit(IrType::Str, |result| IrInstr::ConstStr {
                    result,
                    value: s.clone(),
                });
                Some(self.emit(BOOL, |result| IrInstr::StrEq {
                    result,
                    lhs: value,
                    rhs: text,
                }))
            }
            P::Range { lo, hi } => {
                let (lo, hi) = (
                    self.whole(lo.value as i64, ty),
                    self.whole(hi.value as i64, ty),
                );
                Some(self.between(value, lo, hi))
            }
            P::FloatRange { lo, hi } => {
                let (lo, hi) = (self.fraction(*lo, ty), self.fraction(*hi, ty));
                Some(self.between(value, lo, hi))
            }
            P::OptionSome { .. } | P::OptionNone => {
                if !matches!(ty, IrType::Option(_)) {
                    return wrong(self);
                }
                let some = self.emit(BOOL, |result| IrInstr::IsSome {
                    result,
                    operand: value,
                });
                Some(match pattern {
                    P::OptionNone => self.not(some),
                    _ => some,
                })
            }
            P::ResultOk { .. } | P::ResultErr { .. } => {
                if !matches!(ty, IrType::ResultType(..)) {
                    return wrong(self);
                }
                let ok = self.emit(BOOL, |result| IrInstr::IsOk {
                    result,
                    operand: value,
                });
                Some(match pattern {
                    P::ResultErr { .. } => self.not(ok),
                    _ => ok,
                })
            }
            P::EnumVariant { variant_name, .. } => {
                let Some((choice, variants, _)) = self.choice_of(ty) else {
                    return wrong(self);
                };
                let Some(variant) = variants.iter().position(|v| v == variant_name) else {
                    return Err(LowerError::rich(
                        "E0122",
                        crate::diagnostics::Diagnostic::error(format!(
                            "`{choice}` has no variant `{variant_name}`"
                        ))
                        .with_primary_span(span.start.0, span.end.0, None),
                    ));
                };
                let tag = self.emit(I64, |result| IrInstr::GetVariantTag {
                    result,
                    operand: value,
                });
                let variant = self.whole(variant as i64, &I64);
                Some(self.compares(BinOp::CmpEq, tag, variant))
            }
            P::Tuple(parts) => {
                let mut fits = None;
                for (i, part_ty) in self.part_types(ty, pattern, span)?.iter().enumerate() {
                    if self.fits_any(part_ty, &parts[i]) {
                        continue;
                    }
                    let part = self.part(value, ty, i, part_ty);
                    let one = self.lower_fits(part, part_ty, &parts[i], span)?;
                    fits = self.both(fits, one);
                }
                fits
            }
            P::Struct { fields, .. } => {
                let Some(def) = self.fields_of(ty) else {
                    return wrong(self);
                };
                let mut fits = None;
                for (name, part) in fields {
                    let Some(i) = def.iter().position(|(n, _)| n == name) else {
                        return Err(LowerError::rich(
                            "E0113",
                            crate::diagnostics::Diagnostic::error(format!(
                                "`{}` has no field `{name}`",
                                hints::type_name(ty)
                            ))
                            .with_primary_span(
                                span.start.0,
                                span.end.0,
                                None,
                            ),
                        ));
                    };
                    if self.fits_any(&def[i].1, part) {
                        continue;
                    }
                    let field = self.field(value, i, &def[i].1);
                    let one = self.lower_fits(field, &def[i].1, part, span)?;
                    fits = self.both(fits, one);
                }
                fits
            }
            P::Slice { prefix, rest } => match ty {
                IrType::List(_) => Some(self.lower_list_fits(value, ty, prefix, rest, span)?),
                IrType::Array { len, .. } => {
                    if prefix.len() > *len || (rest.is_none() && prefix.len() < *len) {
                        return wrong(self);
                    }
                    self.lower_items_fit(value, ty, prefix, span)?
                }
                _ => return wrong(self),
            },
        })
    }

    /// Whether `pattern` fits every value of type `ty` without a look at one.
    fn fits_any(&self, ty: &IrType, pattern: &AstWhenPattern) -> bool {
        match pattern {
            AstWhenPattern::Wildcard => true,
            AstWhenPattern::Binding { pattern, .. } => self.fits_any(ty, pattern),
            _ => self.is_name_alone(ty, pattern),
        }
    }

    fn between(&mut self, value: ValueId, lo: ValueId, hi: ValueId) -> ValueId {
        let above = self.compares(BinOp::CmpLe, lo, value);
        let below = self.compares(BinOp::CmpLe, value, hi);
        self.compares(BinOp::BitAnd, above, below)
    }

    /// Whether the first elements of `of` fit `prefix`, one for one.
    fn lower_items_fit(
        &mut self,
        of: ValueId,
        ty: &IrType,
        prefix: &[AstWhenPattern],
        span: Span,
    ) -> Result<Option<ValueId>, LowerError> {
        let mut fits = None;
        for (i, part) in prefix.iter().enumerate() {
            let (IrType::List(elem) | IrType::Array { elem, .. }) = ty else {
                break;
            };
            if self.fits_any(elem, part) {
                continue;
            }
            if let Some((item, elem)) = self.item(of, ty, i) {
                let one = self.lower_fits(item, &elem, part, span)?;
                fits = self.both(fits, one);
            }
        }
        Ok(fits)
    }

    /// A list pattern: the length, and only if that fits, the elements.
    fn lower_list_fits(
        &mut self,
        list: ValueId,
        ty: &IrType,
        prefix: &[AstWhenPattern],
        rest: &Option<String>,
        span: Span,
    ) -> Result<ValueId, LowerError> {
        let len = self.emit(I64, |result| IrInstr::ListLen { result, list });
        let want = self.whole(prefix.len() as i64, &I64);
        let op = match rest {
            Some(_) => BinOp::CmpGe,
            None => BinOp::CmpEq,
        };
        let long_enough = self.compares(op, len, want);
        let IrType::List(elem) = ty else {
            return Err(self.undetermined(span, "the list this slice pattern matches"));
        };
        if prefix.iter().all(|p| self.fits_any(elem, p)) {
            return Ok(long_enough);
        }
        let items_bb = self.builder.create_block(Some("check_elems"));
        let short_bb = self.builder.create_block(Some("no_match"));
        let merge_bb = self.builder.create_block(Some("merge"));
        self.branch(long_enough, items_bb, short_bb);
        self.builder.set_current_block(short_bb);
        let no = self.emit(BOOL, |result| IrInstr::ConstBool {
            result,
            value: false,
        });
        self.jump(merge_bb, vec![no]);
        self.builder.set_current_block(items_bb);
        let fits = self
            .lower_items_fit(list, ty, prefix, span)?
            .unwrap_or(long_enough);
        self.jump(merge_bb, vec![fits]);
        let result = self
            .builder
            .add_block_param(merge_bb, Some("slice_match"), BOOL);
        self.builder.set_current_block(merge_bb);
        Ok(result)
    }

    /// Gives the names in `pattern` the parts of `value` they stand for.
    fn bind_pattern(
        &mut self,
        value: ValueId,
        ty: &IrType,
        pattern: &AstWhenPattern,
        span: Span,
    ) -> Result<(), LowerError> {
        use AstWhenPattern as P;
        match pattern {
            P::EnumVariant { variant_name, .. } if self.is_name_alone(ty, pattern) => {
                self.bind_payload(value, variant_name.clone(), value, ty.clone());
            }
            P::Binding { name, pattern, .. } => {
                self.bind_payload(value, name.clone(), value, ty.clone());
                self.bind_pattern(value, ty, pattern, span)?;
            }
            P::OptionSome {
                binding: Some(name),
            } => {
                let IrType::Option(inner) = ty else {
                    return Err(self.cannot_match(pattern, ty, span));
                };
                let part = self.emit((**inner).clone(), |result| IrInstr::OptionUnwrap {
                    result,
                    operand: value,
                    result_ty: (**inner).clone(),
                });
                self.bind_payload(value, name.clone(), part, (**inner).clone());
            }
            P::ResultOk {
                binding: Some(name),
            } => {
                let IrType::ResultType(ok, _) = ty else {
                    return Err(self.cannot_match(pattern, ty, span));
                };
                let part = self.emit((**ok).clone(), |result| IrInstr::ResultUnwrap {
                    result,
                    operand: value,
                    result_ty: (**ok).clone(),
                });
                self.bind_payload(value, name.clone(), part, (**ok).clone());
            }
            P::ResultErr {
                binding: Some(name),
            } => {
                let IrType::ResultType(_, err) = ty else {
                    return Err(self.cannot_match(pattern, ty, span));
                };
                let part = self.emit((**err).clone(), |result| IrInstr::ResultUnwrapErr {
                    result,
                    operand: value,
                    result_ty: (**err).clone(),
                });
                self.bind_payload(value, name.clone(), part, (**err).clone());
            }
            P::EnumVariant {
                variant_name,
                bindings,
                ..
            } => {
                let Some((choice, variants, fields)) = self.choice_of(ty) else {
                    return Ok(());
                };
                let Some(variant_idx) = variants.iter().position(|v| v == variant_name) else {
                    return Ok(());
                };
                let fields = fields.get(variant_idx).cloned().unwrap_or_default();
                if bindings.len() > fields.len() {
                    return Err(LowerError::rich(
                        "E0125",
                        crate::diagnostics::Diagnostic::error(super::coverage::wrong_payload(
                            &format!("{choice}.{variant_name}"),
                            fields.len(),
                            bindings.len(),
                        ))
                        .with_primary_span(span.start.0, span.end.0, None),
                    ));
                }
                for (field_idx, (name, ty)) in bindings.iter().zip(fields).enumerate() {
                    let part = self.emit(ty.clone(), |result| IrInstr::ExtractVariantField {
                        result,
                        operand: value,
                        variant_idx,
                        field_idx,
                        result_ty: ty.clone(),
                    });
                    self.bind_payload(value, name.clone(), part, ty);
                }
            }
            P::Struct { fields, .. } => {
                let def = self.fields_of(ty).unwrap_or_default();
                for (name, part) in fields.iter().filter(|(_, p)| has_names(p)) {
                    if let Some(i) = def.iter().position(|(n, _)| n == name) {
                        let field = self.field(value, i, &def[i].1);
                        self.share_part(value, field);
                        self.bind_pattern(field, &def[i].1, part, span)?;
                    }
                }
            }
            P::Tuple(parts) => {
                for (i, part_ty) in self.part_types(ty, pattern, span)?.iter().enumerate() {
                    if has_names(&parts[i]) {
                        let part = self.part(value, ty, i, part_ty);
                        self.share_part(value, part);
                        self.bind_pattern(part, part_ty, &parts[i], span)?;
                    }
                }
            }
            P::Slice { prefix, rest } => {
                for (i, part) in prefix.iter().enumerate().filter(|(_, p)| has_names(p)) {
                    if let Some((item, elem)) = self.item(value, ty, i) {
                        self.share_part(value, item);
                        self.bind_pattern(item, &elem, part, span)?;
                    }
                }
                if let Some(name) = rest.as_ref().filter(|n| *n != "_") {
                    let (list, list_ty) = self.array_as_list(value, ty.clone());
                    let start = self.whole(prefix.len() as i64, &I64);
                    let end = self.emit(I64, |result| IrInstr::ListLen { result, list });
                    let part = self.emit(list_ty.clone(), |result| IrInstr::ListSlice {
                        result,
                        list,
                        start,
                        end,
                    });
                    self.bind_payload(value, name.clone(), part, list_ty);
                }
            }
            _ => {}
        }
        Ok(())
    }
}

const BOOL: IrType = IrType::Scalar(DType::Bool);
const I64: IrType = IrType::Scalar(DType::I64);

/// The names in `pattern` that are bound for certain. A name alone may turn
/// out to be a variant of what is matched.
pub(super) fn sure_names_in(pattern: &AstWhenPattern) -> Vec<&str> {
    let mut names = Vec::new();
    push_names(pattern, false, &mut names);
    names
}

/// The names that `pattern` may bind.
pub(crate) fn names_in(pattern: &AstWhenPattern) -> Vec<&str> {
    let mut names = Vec::new();
    push_names(pattern, true, &mut names);
    names
}

/// Adds the names that `pattern` binds, and with `alone` also those that may
/// be variants.
fn push_names<'a>(pattern: &'a AstWhenPattern, alone: bool, names: &mut Vec<&'a str>) {
    use AstWhenPattern as P;
    match pattern {
        P::Binding { name, pattern, .. } => {
            push_names(pattern, alone, names);
            names.push(name);
        }
        P::OptionSome { binding } | P::ResultOk { binding } | P::ResultErr { binding } => {
            names.extend(binding.as_deref());
        }
        P::EnumVariant {
            enum_name,
            variant_name,
            bindings,
        } if enum_name.is_empty() && bindings.is_empty() => {
            if alone {
                names.push(variant_name);
            }
        }
        P::EnumVariant { bindings, .. } => names.extend(bindings.iter().map(String::as_str)),
        P::Tuple(parts) | P::Or(parts) => {
            for part in parts {
                push_names(part, alone, names);
            }
        }
        P::Struct { fields, .. } => {
            for (_, part) in fields {
                push_names(part, alone, names);
            }
        }
        P::Slice { prefix, rest } => {
            for part in prefix {
                push_names(part, alone, names);
            }
            names.extend(rest.as_deref());
        }
        _ => {}
    }
}

/// Whether `pattern` names a value and a part of it, as `all @ C.One(g)` does.
fn names_a_part_twice(pattern: &AstWhenPattern) -> bool {
    use AstWhenPattern as P;
    match pattern {
        P::Binding { pattern, .. } => has_names(pattern),
        P::Tuple(parts) | P::Or(parts) => parts.iter().any(names_a_part_twice),
        P::Slice { prefix, .. } => prefix.iter().any(names_a_part_twice),
        P::Struct { fields, .. } => fields.iter().any(|(_, part)| names_a_part_twice(part)),
        _ => false,
    }
}

fn has_names(pattern: &AstWhenPattern) -> bool {
    !names_in(pattern).is_empty()
}
