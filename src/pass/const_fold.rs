//! Constant folding and identity simplification pass for `IrModule`.
//!
//! `ConstFoldPass` performs a forward, single-pass walk of each function's
//! instructions and applies two categories of reduction:
//!
//! **A. Constant arithmetic** — when both operands of a `BinOp` are known
//! compile-time constants the instruction is replaced with a single `Const`:
//! - `ConstFloat op ConstFloat` → folded `ConstFloat`  (Add, Sub, Mul, Div)
//! - `ConstInt   op ConstInt`   → folded `ConstInt`    (`ir::ints`, at the type)
//!
//! **B. Identity simplification** — when one operand is a neutral element the
//! result is replaced with the other operand and the instruction is dropped:
//! - `x + 0 → x`  |  `0 + x → x` (for a float, `-0.0`)
//! - `x * 1 → x`  |  `1 * x → x`
//!
//! Passes `DCE` and `CSE` run afterward and remove any constants whose results
//! become unused after folding.

use std::collections::HashMap;

use crate::error::PassError;
use crate::ir::function::IrFunction;
use crate::ir::instr::{BinOp, IrInstr, ScalarUnaryOp};
use crate::ir::ints;
use crate::ir::module::IrModule;
use crate::ir::types::{DType, IrType};
use crate::ir::value::ValueId;
use crate::pass::Pass;

pub struct ConstFoldPass;

impl Pass for ConstFoldPass {
    fn name(&self) -> &'static str {
        "const-fold"
    }

    fn run(&mut self, module: &mut IrModule) -> Result<(), PassError> {
        for func in &mut module.functions {
            const_fold_func(func);
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Internal representation of a known constant value
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum KnownVal {
    Int(i64),
    Float(f64),
}

// ---------------------------------------------------------------------------
// Per-function folding pass
// ---------------------------------------------------------------------------

fn const_fold_func(func: &mut IrFunction) {
    let mut known: HashMap<ValueId, KnownVal> = HashMap::new();
    let mut reps: HashMap<ValueId, ValueId> = HashMap::new();

    for block in &mut func.blocks {
        let mut new_instrs = Vec::new();
        for mut instr in block.instrs.drain(..) {
            // Apply pending value replacements to this instruction's operands.
            apply_reps(&mut instr, &reps);

            match &instr {
                IrInstr::ConstInt { result, value, .. } => {
                    known.insert(*result, KnownVal::Int(*value));
                    new_instrs.push(instr);
                }
                IrInstr::ConstFloat { result, value, ty } => {
                    let (rounded, val) = folded_float(*result, *value, ty);
                    known.insert(*result, val);
                    new_instrs.push(rounded);
                }
                IrInstr::UnaryOp {
                    result,
                    op,
                    operand,
                    ty,
                } => {
                    if let Some(kv) = known.get(operand).cloned() {
                        let folded = match kv {
                            KnownVal::Int(i) => int_type(ty)
                                .and_then(|d| ints::unary(*op, d, ints::wrap(d, i128::from(i))))
                                .and_then(Result::ok)
                                .map(|v| folded_int(*result, v, ty)),
                            KnownVal::Float(f) => {
                                float_unary(*op, f, ty).map(|v| folded_float(*result, v, ty))
                            }
                        };
                        if let Some((folded_instr, folded_val)) = folded {
                            known.insert(*result, folded_val);
                            new_instrs.push(folded_instr);
                            continue;
                        }
                    }
                    new_instrs.push(instr);
                }

                IrInstr::BinOp {
                    result,
                    op,
                    lhs,
                    rhs,
                    ty,
                } => {
                    let lv = known.get(lhs).cloned();
                    let rv = known.get(rhs).cloned();

                    // Case A: both operands are known constants — fold.
                    if let (Some(lv), Some(rv)) = (lv, rv) {
                        if let Some((folded_instr, folded_val)) =
                            eval_binop(*op, *result, &lv, &rv, ty)
                        {
                            known.insert(*result, folded_val);
                            new_instrs.push(folded_instr);
                            continue;
                        }
                    }

                    // Case B: identity simplification — drop instr, record rep.
                    if let Some(rep) = identity_rep(*op, *lhs, *rhs, &known) {
                        // Chase existing replacements so the chain stays flat.
                        let canonical = *reps.get(&rep).unwrap_or(&rep);
                        reps.insert(*result, canonical);
                        continue;
                    }

                    new_instrs.push(instr);
                }

                _ => new_instrs.push(instr),
            }
        }
        block.instrs = new_instrs;
    }

    // Blocks are not in the order they run, so a value replaced in one block
    // may be used in a block that came before it here.
    if !reps.is_empty() {
        let last = |mut v: ValueId| {
            while let Some(&next) = reps.get(&v) {
                v = next;
            }
            v
        };
        let reps: HashMap<ValueId, ValueId> = reps.iter().map(|(k, v)| (*k, last(*v))).collect();
        for instr in func.blocks.iter_mut().flat_map(|b| &mut b.instrs) {
            apply_reps(instr, &reps);
        }
    }

    // Remove stale type/def entries for values that were replaced (like CsePass).
    for old in reps.keys() {
        func.value_types.remove(old);
        func.value_defs.remove(old);
    }
}

// ---------------------------------------------------------------------------
// Constant arithmetic evaluation
// ---------------------------------------------------------------------------

fn int_type(ty: &IrType) -> Option<DType> {
    match ty {
        IrType::Scalar(d) if d.is_integer() => Some(*d),
        _ => None,
    }
}

/// The constant `value`, which fits `ty`; a large `u64` is held by its bits.
fn folded_int(result: ValueId, value: i128, ty: &IrType) -> (IrInstr, KnownVal) {
    let value = value as i64;
    (
        IrInstr::ConstInt {
            result,
            value,
            ty: ty.clone(),
        },
        KnownVal::Int(value),
    )
}

/// Tries to evaluate `lhs op rhs` when both operands are known constants.
/// Returns the replacement instruction and the folded `KnownVal`, or `None`
/// if the operation cannot be folded (e.g. division by zero).
fn eval_binop(
    op: BinOp,
    result: ValueId,
    lv: &KnownVal,
    rv: &KnownVal,
    ty: &IrType,
) -> Option<(IrInstr, KnownVal)> {
    if let (KnownVal::Int(a), KnownVal::Int(b)) = (lv, rv) {
        // One that stops the program is left for run time, which says where.
        let at = int_type(ty)?;
        let held = |v: &i64| ints::wrap(at, i128::from(*v));
        let value = ints::binary(op, at, held(a), held(b))?.ok()?;
        return Some(folded_int(result, value, ty));
    }
    let (KnownVal::Float(a), KnownVal::Float(b)) = (lv, rv) else {
        return None;
    };
    let (a, b) = (at_width(*a, ty), at_width(*b, ty));
    let value = match op {
        BinOp::Add => a + b,
        BinOp::Sub => a - b,
        BinOp::Mul => a * b,
        BinOp::Div if b != 0.0 => a / b,
        BinOp::Mod if b != 0.0 => a % b,
        BinOp::Pow if is_f32(ty) => f64::from((a as f32).powf(b as f32)),
        BinOp::Pow => a.powf(b),
        BinOp::Min => a.min(b),
        BinOp::Max => a.max(b),
        _ => return None,
    };
    Some(folded_float(result, value, ty))
}

fn is_f32(ty: &IrType) -> bool {
    matches!(ty, IrType::Scalar(DType::F32))
}

/// `v` as a value of `ty`: an `f32` holds the nearest number it can, so `0.1`
/// is `0.10000000149011612`. Computing `+ - * / %` and `sqrt` in `f64` and
/// then rounding gives what `f32` arithmetic gives.
fn at_width(v: f64, ty: &IrType) -> f64 {
    if is_f32(ty) {
        f64::from(v as f32)
    } else {
        v
    }
}

fn folded_float(result: ValueId, value: f64, ty: &IrType) -> (IrInstr, KnownVal) {
    let value = at_width(value, ty);
    (
        IrInstr::ConstFloat {
            result,
            value,
            ty: ty.clone(),
        },
        KnownVal::Float(value),
    )
}

fn float_unary(op: ScalarUnaryOp, v: f64, ty: &IrType) -> Option<f64> {
    let v = at_width(v, ty);
    // The functions the program would call for the type.
    macro_rules! at_type {
        ($name:ident) => {
            if is_f32(ty) {
                f64::from((v as f32).$name())
            } else {
                v.$name()
            }
        };
    }
    Some(match op {
        ScalarUnaryOp::Neg => -v,
        ScalarUnaryOp::Sqrt => at_type!(sqrt),
        ScalarUnaryOp::Abs => v.abs(),
        ScalarUnaryOp::Floor => v.floor(),
        ScalarUnaryOp::Ceil => v.ceil(),
        ScalarUnaryOp::Round => v.round(),
        ScalarUnaryOp::Sin => at_type!(sin),
        ScalarUnaryOp::Cos => at_type!(cos),
        ScalarUnaryOp::Tan => at_type!(tan),
        ScalarUnaryOp::Exp => at_type!(exp),
        ScalarUnaryOp::Log => at_type!(ln),
        ScalarUnaryOp::Log2 => at_type!(log2),
        // -1, 0 or 1, as at run time (`signum` gives 1 for 0.0).
        ScalarUnaryOp::Sign if v > 0.0 => 1.0,
        ScalarUnaryOp::Sign if v < 0.0 => -1.0,
        ScalarUnaryOp::Sign => 0.0,
        _ => return None,
    })
}

// ---------------------------------------------------------------------------
// Identity simplification
// ---------------------------------------------------------------------------

/// Returns the value that `result` should be replaced with if one operand is
/// a neutral element for `op`, or `None` if no simplification applies.
fn identity_rep(
    op: BinOp,
    lhs: ValueId,
    rhs: ValueId,
    known: &HashMap<ValueId, KnownVal>,
) -> Option<ValueId> {
    // `-0.0 + 0.0` is `0.0`, so for a float only `-0.0` changes nothing.
    let is_zero = |v: ValueId| {
        matches!(known.get(&v), Some(KnownVal::Float(f)) if *f == 0.0 && f.is_sign_negative())
            || matches!(known.get(&v), Some(KnownVal::Int(i)) if *i == 0)
    };
    let is_one = |v: ValueId| {
        matches!(known.get(&v), Some(KnownVal::Float(f)) if *f == 1.0)
            || matches!(known.get(&v), Some(KnownVal::Int(i)) if *i == 1)
    };

    match op {
        BinOp::Add => {
            if is_zero(rhs) {
                return Some(lhs);
            }
            if is_zero(lhs) {
                return Some(rhs);
            }
        }
        BinOp::Mul => {
            if is_one(rhs) {
                return Some(lhs);
            }
            if is_one(lhs) {
                return Some(rhs);
            }
        }
        _ => {}
    }
    None
}

// ---------------------------------------------------------------------------
// Operand replacement (mirrors CsePass::apply_replacements)
// ---------------------------------------------------------------------------

fn apply_reps(instr: &mut IrInstr, reps: &HashMap<ValueId, ValueId>) {
    let replace = |v: &mut ValueId| {
        if let Some(&r) = reps.get(v) {
            *v = r;
        }
    };
    match instr {
        IrInstr::BinOp { lhs, rhs, .. } => {
            replace(lhs);
            replace(rhs);
        }
        IrInstr::UnaryOp { operand, .. } => {
            replace(operand);
        }
        IrInstr::Cast { operand, .. } => {
            replace(operand);
        }
        IrInstr::TensorOp { inputs, .. } => {
            for v in inputs {
                replace(v);
            }
        }
        IrInstr::Load {
            tensor, indices, ..
        } => {
            replace(tensor);
            for v in indices {
                replace(v);
            }
        }
        IrInstr::Store {
            tensor,
            indices,
            value,
        } => {
            replace(tensor);
            replace(value);
            for v in indices {
                replace(v);
            }
        }
        IrInstr::Br { args, .. } => {
            for v in args {
                replace(v);
            }
        }
        IrInstr::CondBr {
            cond,
            then_args,
            else_args,
            ..
        } => {
            replace(cond);
            for v in then_args {
                replace(v);
            }
            for v in else_args {
                replace(v);
            }
        }
        IrInstr::Return { values } => {
            for v in values {
                replace(v);
            }
        }
        IrInstr::Call { args, .. } => {
            for v in args {
                replace(v);
            }
        }
        IrInstr::ConstFloat { .. } | IrInstr::ConstInt { .. } | IrInstr::ConstBool { .. } => {}
        IrInstr::MakeStruct { fields, .. } => {
            for v in fields {
                replace(v);
            }
        }
        IrInstr::GetField { base, .. } => {
            replace(base);
        }
        IrInstr::MakeTraitObject { value, .. } => {
            replace(value);
        }
        IrInstr::DynCall { obj, args, .. } => {
            replace(obj);
            for v in args {
                replace(v);
            }
        }
        IrInstr::MakeVariant { fields, .. } => {
            for v in fields {
                replace(v);
            }
        }
        IrInstr::SwitchVariant { scrutinee, .. } => {
            replace(scrutinee);
        }
        IrInstr::ExtractVariantField { operand, .. } => {
            replace(operand);
        }
        IrInstr::MakeTuple { elements, .. } => {
            for v in elements {
                replace(v);
            }
        }
        IrInstr::GetElement { base, .. } => {
            replace(base);
        }
        IrInstr::AllocArray { init, .. } => {
            for v in init {
                replace(v);
            }
        }
        IrInstr::ArrayCopy { array, .. } => {
            replace(array);
        }
        IrInstr::ArrayLoad { array, index, .. } => {
            replace(array);
            replace(index);
        }
        IrInstr::ArrayStore {
            array,
            index,
            value,
        } => {
            replace(array);
            replace(index);
            replace(value);
        }
        IrInstr::Borrow { place, .. } | IrInstr::Move { place, .. } => {
            replace(place);
        }
        IrInstr::EnterBlock { .. }
        | IrInstr::ExitBlock { .. }
        | IrInstr::EnterScope { .. }
        | IrInstr::ExitScope { .. } => {}
        IrInstr::Drop { value, .. } => {
            replace(value);
        }
        IrInstr::ConstStr { .. } => {}
        IrInstr::StrLen { operand, .. } => {
            replace(operand);
        }
        IrInstr::StrConcat { lhs, rhs, .. } => {
            replace(lhs);
            replace(rhs);
        }
        IrInstr::Print { operand } => {
            replace(operand);
        }
        IrInstr::MakeClosure { captures, .. } => {
            for v in captures {
                replace(v);
            }
        }
        IrInstr::CallClosure { closure, args, .. } => {
            replace(closure);
            for v in args {
                replace(v);
            }
        }
        IrInstr::ParFor {
            start, end, args, ..
        } => {
            replace(start);
            replace(end);
            for v in args {
                replace(v);
            }
        }
        IrInstr::ChanNew { capacity, .. } => {
            replace(capacity);
        }
        IrInstr::ChanSend { chan, value } => {
            replace(chan);
            replace(value);
        }
        IrInstr::ChanRecv { chan, .. } => {
            replace(chan);
        }
        IrInstr::Spawn { args, .. } => {
            for v in args {
                replace(v);
            }
        }
        IrInstr::TaskGroupNew { .. } => {}
        IrInstr::TaskGroupSpawn { group, args, .. } => {
            replace(group);
            for v in args {
                replace(v);
            }
        }
        IrInstr::TaskGroupJoin { group, .. } => {
            replace(group);
        }
        IrInstr::TaskGroupCancel { group, .. } => {
            replace(group);
        }
        IrInstr::AtomicNew { value, .. } => {
            replace(value);
        }
        IrInstr::AtomicLoad { atomic, .. } => {
            replace(atomic);
        }
        IrInstr::AtomicStore { atomic, value } => {
            replace(atomic);
            replace(value);
        }
        IrInstr::CellNew { init, .. } => {
            replace(init);
        }
        IrInstr::CellLoad { cell, .. } => {
            replace(cell);
        }
        IrInstr::CellStore { cell, value } => {
            replace(cell);
            replace(value);
        }
        IrInstr::AtomicAdd { atomic, value, .. } => {
            replace(atomic);
            replace(value);
        }
        IrInstr::MutexNew { value, .. } => {
            replace(value);
        }
        IrInstr::MutexLock { mutex, .. } => {
            replace(mutex);
        }
        IrInstr::MutexUnlock { mutex } => {
            replace(mutex);
        }
        IrInstr::MakeSome { value, .. } => {
            replace(value);
        }
        IrInstr::MakeNone { .. } => {}
        IrInstr::IsSome { operand, .. } => {
            replace(operand);
        }
        IrInstr::OptionUnwrap { operand, .. } => {
            replace(operand);
        }
        IrInstr::MakeOk { value, .. } => {
            replace(value);
        }
        IrInstr::MakeErr { value, .. } => {
            replace(value);
        }
        IrInstr::IsOk { operand, .. } => {
            replace(operand);
        }
        IrInstr::ResultUnwrap { operand, .. } => {
            replace(operand);
        }
        IrInstr::ResultUnwrapErr { operand, .. } => {
            replace(operand);
        }
        IrInstr::Barrier => {}
        IrInstr::Sparsify { operand, .. } => {
            replace(operand);
        }
        IrInstr::Densify { operand, .. } => {
            replace(operand);
        }
        IrInstr::SparseNnz { operand, .. } => {
            replace(operand);
        }
        IrInstr::MakeGrad { value, tangent, .. } => {
            replace(value);
            replace(tangent);
        }
        IrInstr::GradValue { operand, .. } => {
            replace(operand);
        }
        IrInstr::GradTangent { operand, .. } => {
            replace(operand);
        }
        IrInstr::TapeRecord { value, parents, .. } => {
            replace(value);
            for p in parents.iter_mut() {
                replace(p);
            }
        }
        IrInstr::Backward { loss, .. } => {
            replace(loss);
        }
        IrInstr::TapeGrad { tape_node, .. } => {
            replace(tape_node);
        }
        IrInstr::StrContains {
            haystack, needle, ..
        } => {
            replace(haystack);
            replace(needle);
        }
        IrInstr::StrStartsWith {
            haystack, prefix, ..
        } => {
            replace(haystack);
            replace(prefix);
        }
        IrInstr::StrEndsWith {
            haystack, suffix, ..
        } => {
            replace(haystack);
            replace(suffix);
        }
        IrInstr::StrToUpper { operand, .. } => {
            replace(operand);
        }
        IrInstr::StrToLower { operand, .. } => {
            replace(operand);
        }
        IrInstr::StrTrim { operand, .. } => {
            replace(operand);
        }
        IrInstr::StrRepeat { operand, count, .. } => {
            replace(operand);
            replace(count);
        }
        IrInstr::Panic { msg, .. } => {
            replace(msg);
        }
        IrInstr::ValueToStr { operand, .. } => {
            replace(operand);
        }
        IrInstr::ReadLine { .. } => {}
        IrInstr::ReadI64 { .. } => {}
        IrInstr::ReadF64 { .. } => {}
        IrInstr::ParseI64 { operand, .. } => {
            replace(operand);
        }
        IrInstr::ParseF64 { operand, .. } => {
            replace(operand);
        }
        IrInstr::StrIndex { string, index, .. } => {
            replace(string);
            replace(index);
        }
        IrInstr::StrSlice {
            string, start, end, ..
        } => {
            replace(string);
            replace(start);
            replace(end);
        }
        IrInstr::StrFind {
            haystack, needle, ..
        } => {
            replace(haystack);
            replace(needle);
        }
        IrInstr::StrReplace {
            string, from, to, ..
        } => {
            replace(string);
            replace(from);
            replace(to);
        }
        IrInstr::ListNew { .. } => {}
        IrInstr::ListPush { list, value } => {
            replace(list);
            replace(value);
        }
        IrInstr::ListLen { list, .. } => {
            replace(list);
        }
        IrInstr::ListGet { list, index, .. } => {
            replace(list);
            replace(index);
        }
        IrInstr::ListSet { list, index, value } => {
            replace(list);
            replace(index);
            replace(value);
        }
        IrInstr::ListPop { list, .. } => {
            replace(list);
        }
        IrInstr::MapNew { .. } => {}
        IrInstr::MapSet { map, key, value } => {
            replace(map);
            replace(key);
            replace(value);
        }
        IrInstr::MapGet { map, key, .. } => {
            replace(map);
            replace(key);
        }
        IrInstr::MapContains { map, key, .. } => {
            replace(map);
            replace(key);
        }
        IrInstr::MapRemove { map, key } => {
            replace(map);
            replace(key);
        }
        IrInstr::MapLen { map, .. } => {
            replace(map);
        }
        // Phase 56: File I/O
        IrInstr::FileReadAll { path, .. } => {
            replace(path);
        }
        IrInstr::FileWriteAll { path, content, .. } => {
            replace(path);
            replace(content);
        }
        IrInstr::FileExists { path, .. } => {
            replace(path);
        }
        IrInstr::FileLines { path, .. } => {
            replace(path);
        }
        // Phase 58: Extended collections
        IrInstr::ListContains { list, value, .. } => {
            replace(list);
            replace(value);
        }
        IrInstr::ListSort { list } => {
            replace(list);
        }
        IrInstr::MapKeys { map, .. } => {
            replace(map);
        }
        IrInstr::MapValues { map, .. } => {
            replace(map);
        }
        IrInstr::ListConcat { lhs, rhs, .. } => {
            replace(lhs);
            replace(rhs);
        }
        IrInstr::ListSlice {
            list, start, end, ..
        } => {
            replace(list);
            replace(start);
            replace(end);
        }
        // Phase 59: Process / environment
        IrInstr::ProcessExit { code } => {
            replace(code);
        }
        IrInstr::ProcessArgs { .. } => {}
        IrInstr::EnvVar { name, .. } => {
            replace(name);
        }
        // Phase 61: Pattern matching helpers
        IrInstr::GetVariantTag { operand, .. } => {
            replace(operand);
        }
        IrInstr::StrEq { lhs, rhs, .. } => {
            replace(lhs);
            replace(rhs);
        }
        // Phase 81: FFI
        IrInstr::CallExtern { args, .. } => {
            for a in args {
                replace(a);
            }
        }
        // Phase 83: GC
        IrInstr::Retain { ptr } => {
            replace(ptr);
        }
        IrInstr::Release { ptr, .. } => {
            replace(ptr);
        }
        IrInstr::TcpConnect { host, port, .. } => {
            replace(host);
            replace(port);
        }
        IrInstr::TcpListen { port, .. } => {
            replace(port);
        }
        IrInstr::TcpAccept { listener, .. } => {
            replace(listener);
        }
        IrInstr::TcpRead { conn, .. } => {
            replace(conn);
        }
        IrInstr::TcpWrite { conn, data } => {
            replace(conn);
            replace(data);
        }
        IrInstr::TcpClose { conn } => {
            replace(conn);
        }
        IrInstr::StrSplit { str_val, delim, .. } => {
            replace(str_val);
            replace(delim);
        }
        IrInstr::StrJoin {
            list_val, delim, ..
        } => {
            replace(list_val);
            replace(delim);
        }
        IrInstr::NowMs { .. } => {}
        IrInstr::SleepMs { ms, .. } => {
            replace(ms);
        }
        IrInstr::DbOpen { path, .. } => {
            replace(path);
        }
        IrInstr::DbExec { db, sql, .. } => {
            replace(db);
            replace(sql);
        }
        IrInstr::DbExecParams {
            db, sql, params, ..
        } => {
            replace(db);
            replace(sql);
            replace(params);
        }
        IrInstr::DbQuery { db, sql, .. } => {
            replace(db);
            replace(sql);
        }
        IrInstr::DbQueryParams {
            db, sql, params, ..
        } => {
            replace(db);
            replace(sql);
            replace(params);
        }
        IrInstr::DbClose { db, .. } => {
            replace(db);
        }
        IrInstr::BuiltinCall { args, .. } => {
            for a in args {
                replace(a);
            }
        }
        IrInstr::PushHandler { arms } => {
            for closure in arms.iter_mut().filter_map(|arm| arm.closure.as_mut()) {
                replace(closure);
            }
        }
        IrInstr::PopHandler { closures } => {
            for closure in closures {
                replace(closure);
            }
        }
        IrInstr::ResumeCont { cont, value, .. } => {
            replace(cont);
            replace(value);
        }
    }
}
