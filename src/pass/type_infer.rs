//! Type consistency checking pass.
//!
//! For bootstrap: validates that type constraints are locally consistent
//! without doing full unification. A full unification-based inference engine
//! is the natural next step once the IR stabilizes.

use crate::error::PassError;
use crate::ir::instr::{IrInstr, ScalarUnaryOp, TensorOp};
use crate::ir::module::IrModule;
use crate::ir::types::{DType, IrType};
use crate::pass::derive_ops;
use crate::pass::operator_rules::{self, written as src};
use crate::pass::Pass;

/// Whether a closure value of type `value` can be returned as `declared`.
///
/// A lambda's type lists the variables it captures ahead of its own
/// parameters (calls skip them: see `CallClosure` lowering), so the closure
/// `|x: i64| x + n` is `fn(i64, i64) -> i64` while the function returning it
/// declares `|i64| -> i64`. The two agree when the declared parameters are the
/// lambda's trailing ones and the results match, and so inside a tuple, an
/// option or another type (known-issues #302).
fn fits(value: &IrType, declared: &IrType) -> bool {
    use IrType as T;
    let all = |v: &[T], d: &[T]| v.len() == d.len() && v.iter().zip(d).all(|(v, d)| fits(v, d));
    match (value, declared) {
        (
            T::Fn {
                params: vp,
                ret: vr,
            },
            T::Fn {
                params: dp,
                ret: dr,
            },
        ) => vp.len() >= dp.len() && all(&vp[vp.len() - dp.len()..], dp) && fits(vr, dr),
        (T::Struct { name: a, .. }, T::Struct { name: b, .. })
        | (T::Enum { name: a, .. }, T::Enum { name: b, .. })
        | (T::TraitObject { name: a, .. }, T::TraitObject { name: b, .. }) => a == b,
        (T::Tuple(v), T::Tuple(d)) => all(v, d),
        (T::Array { elem: v, len: a }, T::Array { elem: d, len: b }) => a == b && fits(v, d),
        (T::Map(vk, vv), T::Map(dk, dv)) | (T::ResultType(vk, vv), T::ResultType(dk, dv)) => {
            fits(vk, dk) && fits(vv, dv)
        }
        (T::Option(v), T::Option(d))
        | (T::List(v), T::List(d))
        | (T::Chan(v), T::Chan(d))
        | (T::Task(v), T::Task(d))
        | (T::Atomic(v), T::Atomic(d))
        | (T::Mutex(v), T::Mutex(d))
        | (T::MutRef(v), T::MutRef(d)) => fits(v, d),
        _ => value == declared,
    }
}

/// Checks that tensor operation result types are consistent with their inputs,
/// and that binary operations do not mix incompatible types: a consistency
/// check of what lowering produced (every value already typed), not inference.
pub struct TypeInferPass;

impl Pass for TypeInferPass {
    fn name(&self) -> &'static str {
        "type-infer"
    }

    fn run(&mut self, module: &mut IrModule) -> Result<(), PassError> {
        let mut found: Vec<PassError> = Vec::new();
        for func in module.functions() {
            for (bi, block) in func.blocks().iter().enumerate() {
                for (ii, instr) in block.instrs.iter().enumerate() {
                    if let Err(e) = judge(module, func, bi, ii, instr) {
                        found.push(e);
                    }
                }
            }
        }
        PassError::all(found)
    }
}

/// Whether instruction `ii` of block `bi` has values of the types it needs.
fn judge(
    module: &IrModule,
    func: &crate::ir::function::IrFunction,
    bi: usize,
    ii: usize,
    instr: &IrInstr,
) -> Result<(), PassError> {
    let at = |message: String| located(func, bi, ii, instr, message);
    match instr {
        IrInstr::BinOp { op, lhs, rhs, .. } => {
            if let (Some(l), Some(r)) = (func.value_type(*lhs), func.value_type(*rhs)) {
                if let Some(m) = operator_rules::binary(*op, l, r, module) {
                    return Err(misuse(m, &at));
                }
            }
        }

        IrInstr::UnaryOp { op, operand, .. } => {
            if let Some(ty) = func.value_type(*operand) {
                let name = format!("{op:?}").to_lowercase();
                let has = matches!(
                    op,
                    ScalarUnaryOp::Neg | ScalarUnaryOp::Not | ScalarUnaryOp::BitNot
                );
                if let Some(m) = operator_rules::no_dual(&name, ty).filter(|_| !has) {
                    return Err(misuse(m, &at));
                }
                match op {
                    ScalarUnaryOp::Neg => {
                        if !matches!(
                            ty,
                            IrType::Scalar(
                                DType::F32 | DType::F64 | DType::I32 | DType::I64 | DType::I8
                            ) | IrType::Grad(_)
                                | IrType::Tensor { .. }
                        ) {
                            return Err(at(match ty {
                                IrType::Scalar(d) if d.is_integer() => {
                                    format!("`{d}` has no negative numbers, so no `-x`")
                                }
                                _ => format!("`-` needs a number, but this is `{}`", src(ty)),
                            }));
                        }
                    }
                    ScalarUnaryOp::Not => {
                        if !matches!(ty, IrType::Scalar(DType::Bool)) {
                            return Err(at(format!(
                                "`!` needs a `bool`, but this is `{}`",
                                src(ty)
                            )));
                        }
                    }
                    // Math builtins — accept any numeric scalar.
                    ScalarUnaryOp::Sqrt
                    | ScalarUnaryOp::Abs
                    | ScalarUnaryOp::Floor
                    | ScalarUnaryOp::Ceil
                    | ScalarUnaryOp::Sin
                    | ScalarUnaryOp::Cos
                    | ScalarUnaryOp::Tan
                    | ScalarUnaryOp::Exp
                    | ScalarUnaryOp::Log
                    | ScalarUnaryOp::Log2
                    | ScalarUnaryOp::Round
                    | ScalarUnaryOp::Sign => {
                        if !matches!(
                            ty,
                            IrType::Scalar(
                                DType::F32
                                    | DType::F64
                                    | DType::I32
                                    | DType::I64
                                    | DType::U8
                                    | DType::I8
                                    | DType::U32
                                    | DType::U64
                                    | DType::USize
                            )
                        ) {
                            return Err(at(format!(
                                "`{name}` needs a number, but this is `{}`",
                                src(ty)
                            )));
                        }
                    }
                    // BitNot — integer scalars only.
                    ScalarUnaryOp::BitNot => {
                        if !matches!(
                            ty,
                            IrType::Scalar(
                                DType::I32
                                    | DType::I64
                                    | DType::U8
                                    | DType::I8
                                    | DType::U32
                                    | DType::U64
                                    | DType::USize
                            )
                        ) {
                            return Err(at(format!(
                                "`~` needs an integer, but this is `{}`",
                                src(ty)
                            )));
                        }
                    }
                }
            }
        }

        IrInstr::TensorOp {
            op: TensorOp::Einsum { notation: _ },
            inputs,
            result_ty,
            ..
        } => {
            // Validate all inputs are tensor types.
            for &input in inputs {
                if let Some(ty) = func.value_type(input) {
                    if !matches!(ty, IrType::Tensor { .. }) {
                        return Err(at(format!(
                            "`einsum` input {} must be a tensor, but it is `{}`",
                            input,
                            src(ty)
                        )));
                    }
                }
            }

            // Result must also be a tensor.
            if !matches!(result_ty, IrType::Tensor { .. }) {
                return Err(at(format!(
                    "`einsum` must produce a tensor, not `{}`",
                    src(result_ty)
                )));
            }
        }

        IrInstr::Load { result_ty, .. } => {
            // Load result must be a scalar.
            if !matches!(result_ty, IrType::Scalar(_)) {
                return Err(at(format!(
                    "loading this element gives `{}`, not a number",
                    src(result_ty)
                )));
            }
        }

        IrInstr::Cast { operand, to_ty, .. } => {
            let from = func.value_type(*operand);
            if let Some(m) = from.and_then(operator_rules::cast) {
                return Err(misuse(m, &at));
            }
            // Cast result must be a scalar type.
            if !matches!(to_ty, IrType::Scalar(_)) {
                return Err(at(format!(
                    "`to` converts between number types, not to `{}`",
                    src(to_ty)
                )));
            }
        }

        IrInstr::GetField {
            base, field_index, ..
        } => {
            if let Some(ty) = func.value_type(*base) {
                if !matches!(ty, IrType::Struct { .. }) {
                    return Err(at(format!("`{}` has no fields: only records do", src(ty))));
                }
            }
            let _ = field_index;
        }

        IrInstr::ArrayLoad { array, .. } => {
            if let Some(ty) = func.value_type(*array) {
                if !matches!(ty, IrType::Array { .. } | IrType::Slice { .. }) {
                    return Err(at(format!(
                        "only arrays and slices are indexed this way, but this is `{}`",
                        src(ty)
                    )));
                }
            }
        }

        IrInstr::ArrayStore { array, .. } => {
            if let Some(ty) = func.value_type(*array) {
                if !matches!(ty, IrType::Array { .. } | IrType::Slice { .. }) {
                    return Err(at(format!(
                        "only arrays and slices are indexed this way, but this is `{}`",
                        src(ty)
                    )));
                }
            }
        }

        IrInstr::CellLoad { cell, .. } | IrInstr::CellStore { cell, .. } => {
            if let Some(ty) = func.value_type(*cell) {
                if !matches!(ty, IrType::MutRef(_) | IrType::Infer) {
                    return Err(at(format!(
                        "cannot dereference `{}`: expected `&mut`",
                        src(ty)
                    )));
                }
            }
        }

        IrInstr::GetElement { base, .. } => {
            if let Some(ty) = func.value_type(*base) {
                if !matches!(ty, IrType::Tuple(_) | IrType::Struct { .. }) {
                    return Err(at(format!(
                        "`.N` takes an element of a tuple, but this is `{}`",
                        src(ty)
                    )));
                }
            }
        }

        // A record or enum has no text form on either backend:
        // natively `to_str` gave the record's address and the
        // variant's number, interpreted `{1, "s"}` and
        // `variant(1)` (known-issues #166). This covers
        // `to_str`, `print`, `format`, f-strings and `assert`
        // messages, which all lower to these two.
        IrInstr::ValueToStr { operand, .. } | IrInstr::Print { operand } => {
            if let Some(ty) = func.value_type(*operand) {
                if let Some(part) = without_text(ty) {
                    // `DeriveOpsPass` gives records, choices
                    // and arrays their text; one still here
                    // holds something that has none.
                    let part =
                        derive_ops::part_without_text(ty, module).unwrap_or_else(|| part.clone());
                    return Err(at(without_form(
                        ty,
                        &part,
                        ["shown as text", "text", "show"],
                    )));
                }
            }
        }

        // It wrote `null` for these (known-issues #248).
        IrInstr::BuiltinCall { name, args, .. } if name == "json_stringify" => {
            let ty = args.first().and_then(|a| func.value_type(*a));
            let part = ty.and_then(|t| derive_ops::part_without_text(t, module));
            if let (Some(ty), Some(part)) = (ty, part) {
                return Err(at(without_form(
                    ty,
                    &part,
                    ["written as JSON", "JSON", "write"],
                )));
            }
        }

        // A list or map instruction on another value was
        // invalid LLVM, a misread pointer or a silent 0 natively,
        // and a type error interpreted (known-issues #165). The
        // checker and `len` say so first; this catches the rest.
        IrInstr::ListPush { list, .. }
        | IrInstr::ListLen { list, .. }
        | IrInstr::ListGet { list, .. }
        | IrInstr::ListSet { list, .. }
        | IrInstr::ListPop { list, .. }
        | IrInstr::MapSet { map: list, .. }
        | IrInstr::MapGet { map: list, .. }
        | IrInstr::MapContains { map: list, .. }
        | IrInstr::MapRemove { map: list, .. }
        | IrInstr::MapLen { map: list, .. } => {
            let (builtin, wants_map) = match instr {
                IrInstr::ListPush { .. } => ("list_push", false),
                IrInstr::ListLen { .. } => ("list_len", false),
                IrInstr::ListGet { .. } => ("list_get", false),
                IrInstr::ListSet { .. } => ("list_set", false),
                IrInstr::ListPop { .. } => ("list_pop", false),
                IrInstr::MapSet { .. } => ("map_set", true),
                IrInstr::MapGet { .. } => ("map_get", true),
                IrInstr::MapContains { .. } => ("map_contains", true),
                IrInstr::MapRemove { .. } => ("map_remove", true),
                _ => ("map_len", true),
            };
            if let Some(ty) = func.value_type(*list) {
                let inner = match ty {
                    IrType::MutRef(inner) => inner.as_ref(),
                    t => t,
                };
                let fits = match inner {
                    IrType::List(_) | IrType::Slice { .. } => !wants_map,
                    IrType::Map(..) => wants_map,
                    IrType::Infer | IrType::TypeParam(_) | IrType::HktApp { .. } => true,
                    IrType::Struct { name, .. } => name.is_empty(),
                    _ => false,
                };
                if !fits {
                    return Err(at(format!(
                        "`{builtin}` takes a {}, but this argument is `{}`",
                        if wants_map { "map" } else { "list" },
                        src(ty)
                    )));
                }
                // A fixed array stored as an element of a
                // `list<list<T>>` (or a map of lists) where
                // lowering did not make it a list: natively it
                // was read back as a list and crashed (#168).
                let stored = match instr {
                    IrInstr::ListPush { value, .. }
                    | IrInstr::ListSet { value, .. }
                    | IrInstr::MapSet { value, .. } => Some(*value),
                    _ => None,
                };
                let elem = match inner {
                    IrType::List(e) => Some(e.as_ref()),
                    IrType::Map(_, v) => Some(v.as_ref()),
                    _ => None,
                };
                if let (Some(v), Some(IrType::List(_))) = (stored, elem) {
                    if let Some(vt @ IrType::Array { .. }) = func.value_type(v) {
                        return Err(at(array_for_list(vt, elem.unwrap())));
                    }
                }
            }
        }

        // An array passed for a `list<T>` parameter where
        // lowering did not make it a list (#168).
        IrInstr::Call { callee, args, .. } => {
            if let Some(f) = module.function_by_name(callee) {
                for (a, p) in args.iter().zip(f.params.iter()) {
                    if let (Some(at_ty @ IrType::Array { .. }), IrType::List(_)) =
                        (func.value_type(*a), &p.ty)
                    {
                        return Err(at(array_for_list(at_ty, &p.ty)));
                    }
                }
            }
        }

        // A branch is taken on an `i1`: any other value would be
        // invalid LLVM natively and a run-time error in the
        // interpreter (known-issues #164).
        IrInstr::CondBr { cond, .. } => {
            if let Some(ty) = func.value_type(*cond) {
                if !matches!(ty, IrType::Scalar(DType::Bool)) {
                    return Err(at(format!(
                        "a condition must be `bool`, but this is `{}`",
                        src(ty)
                    )));
                }
            }
        }

        IrInstr::Return { values } => {
            // Check single-value returns match the declared return type.
            if values.len() == 1 {
                if let (Some(val_ty), ret_ty) = (func.value_type(values[0]), &func.return_ty) {
                    if !fits(val_ty, ret_ty) {
                        return Err(at(format!(
                            "`{}` returns `{}`, but this value is `{}`",
                            func.name,
                            src(ret_ty),
                            src(val_ty)
                        )));
                    }
                }
            }
        }

        _ => {}
    }
    Ok(())
}

/// A type as written in source: `Point`, not `%Point`.
/// The part of `ty` that has no text form, if any (known-issues #166): a
/// record or enum (natively neither carries its names at run time), a trait
/// object, a function, a fixed-size array (natively read as a boxed value:
/// `<val:10>` for `[10, 20, 30]`) or a handle (a channel printed as
/// `<val:-977285648>`), alone or inside a container.
/// The message for a fixed array where a list was expected (#168).
fn array_for_list(array: &IrType, list: &IrType) -> String {
    format!(
        "this is a fixed-size array `{}`, but a `{}` is expected here; make it a list with `array_to_list` or `list(...)`",
        src(array),
        src(list)
    )
}

fn without_text(ty: &IrType) -> Option<&IrType> {
    match ty {
        IrType::Struct { name, fields } => {
            let unit = name == "unit" && fields.is_empty();
            if unit || name.is_empty() {
                None
            } else {
                Some(ty)
            }
        }
        IrType::Enum { .. }
        | IrType::TraitObject { .. }
        | IrType::Fn { .. }
        | IrType::Array { .. }
        | IrType::Chan(_)
        | IrType::Task(_)
        | IrType::TaskGroup
        | IrType::WeakRef(_)
        | IrType::Atomic(_)
        | IrType::Mutex(_) => Some(ty),
        IrType::List(e) | IrType::Option(e) | IrType::MutRef(e) => without_text(e),
        IrType::Map(k, v) | IrType::ResultType(k, v) => without_text(k).or_else(|| without_text(v)),
        IrType::Tuple(ts) => ts.iter().find_map(without_text),
        _ => None,
    }
}

/// What to say of a `ty` value that cannot be `done`, because its `part` has no
/// such `form`.
fn without_form(ty: &IrType, part: &IrType, [done, form, verb]: [&str; 3]) -> String {
    let (kind, instead) = match part {
        IrType::Enum { .. } => ("an enum", "the text of each variant"),
        IrType::Struct { .. } => ("a record", "its fields"),
        IrType::Fn { .. } => ("a function", "what it computes"),
        IrType::Array { .. } => ("a fixed-size array", "its elements"),
        IrType::TraitObject { .. } => ("a trait object", "what it holds"),
        _ => ("a handle", "what it holds"),
    };
    format!(
        "this `{}` value cannot be {done}: `{}` is {kind}, which has no {form} form; \
         {verb} {instead} instead",
        src(ty),
        src(part)
    )
}

/// The error for `m`, with its advice.
fn misuse(m: operator_rules::Misuse, at: &dyn Fn(String) -> PassError) -> PassError {
    match at(m.message) {
        PassError::Diag { code, diag } if !m.help.is_empty() => PassError::Diag {
            code,
            diag: Box::new(diag.with_help(m.help)),
        },
        e => e,
    }
}

/// A type error at instruction `ii` of block `bi`, located by the span table
/// (the expression's own position or its statement's, whichever is further in,
/// or an operand's).
fn located(
    func: &crate::ir::function::IrFunction,
    bi: usize,
    ii: usize,
    instr: &IrInstr,
    message: String,
) -> PassError {
    let byte = instr
        .result()
        .and_then(|v| func.span_table.get_for_val(v))
        .max(func.get_instr_span(bi as u32, ii))
        .or_else(|| {
            instr
                .operands()
                .iter()
                .find_map(|v| func.span_table.get_for_val(*v))
        })
        .or_else(|| func.debug_span(bi as u32, ii));
    let mut diag = crate::diagnostics::Diagnostic::error(message);
    if let Some(b) = byte {
        diag = diag.with_primary_span(b, b + 1, None);
    }
    PassError::rich("E0202", diag)
}
