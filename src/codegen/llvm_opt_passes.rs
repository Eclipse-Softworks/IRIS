//! Codegen optimization analyses and fast-path loop emitters for LLVM IR.

use std::collections::{HashMap, HashSet};
use std::fmt::Write;

use crate::error::CodegenError;
use crate::ir::block::BlockId;
use crate::ir::function::IrFunction;
use crate::ir::instr::{BinOp, IrInstr};
use crate::ir::module::IrModule;
use crate::ir::types::{DType, IrType};
use crate::ir::value::ValueId;

use super::llvm_ir::{
    bit_width, block_label_by_id, ends_block_with_unreachable, inferred_value_type,
    instr_result_id, llvm_type_complete, llvm_val, pack_location, param_ref,
    runtime_rc_kind_for_type,
};

/// Find lookups of an `i64` by a `str` or an `i64` whose uses allow skipping the option and integer boxes.
pub(super) fn find_unboxed_map_gets(func: &IrFunction) -> HashSet<ValueId> {
    let mut candidates: HashSet<ValueId> = HashSet::new();
    for block in func.blocks() {
        for instr in &block.instrs {
            if let IrInstr::MapGet {
                result,
                key,
                val_ty: IrType::Scalar(DType::I64),
                ..
            } = instr
            {
                if matches!(
                    inferred_value_type(func, *key, func.value_type(*key)).as_ref(),
                    Some(IrType::Str | IrType::Scalar(DType::I64))
                ) {
                    candidates.insert(*result);
                }
            }
        }
    }
    if candidates.is_empty() {
        return candidates;
    }
    for block in func.blocks() {
        for instr in &block.instrs {
            let allowed = matches!(
                instr,
                IrInstr::Retain { .. }
                    | IrInstr::Release { .. }
                    | IrInstr::IsSome { .. }
                    | IrInstr::OptionUnwrap {
                        result_ty: IrType::Scalar(DType::I64),
                        ..
                    }
            );
            if !allowed {
                for op in instr.operands() {
                    candidates.remove(&op);
                }
            }
        }
    }
    candidates
}

pub(super) struct StackConcatPlan {
    pub(super) concats: HashMap<ValueId, (ValueId, ValueId)>,
    pub(super) skip_vts: HashSet<ValueId>,
}

pub(super) fn find_stack_concat_i64(
    func: &IrFunction,
    emitted_types: &HashMap<ValueId, String>,
    panic_blocks: &HashSet<BlockId>,
) -> StackConcatPlan {
    let mut vts_defs: HashMap<ValueId, (BlockId, usize, ValueId)> = HashMap::new();
    for block in func.blocks() {
        if panic_blocks.contains(&block.id) {
            continue;
        }
        for (idx, instr) in block.instrs.iter().enumerate() {
            if let IrInstr::ValueToStr { result, operand } = instr {
                let is_i64 = inferred_value_type(func, *operand, func.value_type(*operand))
                    == Some(IrType::Scalar(DType::I64))
                    && emitted_types.get(operand).map(|s| s.as_str()) == Some("i64");
                if is_i64 {
                    vts_defs.insert(*result, (block.id, idx, *operand));
                }
            }
        }
    }

    let mut raw_cands: HashMap<ValueId, (ValueId, ValueId, ValueId)> = HashMap::new();
    let mut vts_use_count: HashMap<ValueId, usize> = HashMap::new();
    for block in func.blocks() {
        if panic_blocks.contains(&block.id) {
            continue;
        }
        for (idx, instr) in block.instrs.iter().enumerate() {
            if let IrInstr::StrConcat { result, lhs, rhs } = instr {
                if let Some(&(vts_bid, vts_idx, int_val)) = vts_defs.get(rhs) {
                    if vts_bid == block.id
                        && vts_idx < idx
                        && *lhs != *rhs
                        && emitted_types.get(lhs).map(|s| s.as_str()) == Some("ptr")
                    {
                        raw_cands.insert(*result, (*lhs, int_val, *rhs));
                        *vts_use_count.entry(*rhs).or_insert(0) += 1;
                    }
                }
            }
        }
    }

    if raw_cands.is_empty() {
        return StackConcatPlan {
            concats: HashMap::new(),
            skip_vts: HashSet::new(),
        };
    }

    let mut valid: HashMap<ValueId, (ValueId, ValueId, ValueId)> = raw_cands;
    let mut has_release: HashSet<ValueId> = HashSet::new();
    let mut bad_vts: HashSet<ValueId> = vts_use_count
        .iter()
        .filter_map(|(k, &cnt)| if cnt != 1 { Some(*k) } else { None })
        .collect();

    for block in func.blocks() {
        for instr in &block.instrs {
            // Check uses of any candidate rhs (ValueToStr output).
            for op in instr.operands() {
                if vts_defs.contains_key(&op) {
                    let ok = match instr {
                        IrInstr::Retain { .. } | IrInstr::Release { .. } => true,
                        IrInstr::StrConcat { rhs, .. } => *rhs == op,
                        _ => false,
                    };
                    if !ok {
                        bad_vts.insert(op);
                    }
                }
            }
            // Check uses of any candidate StrConcat output.
            for op in instr.operands() {
                if !valid.contains_key(&op) {
                    continue;
                }
                if matches!(instr, IrInstr::Release { ptr, .. } if *ptr == op) {
                    has_release.insert(op);
                }
                let allowed = match instr {
                    IrInstr::Retain { ptr } => *ptr == op,
                    IrInstr::Release { ptr, .. } => *ptr == op,
                    IrInstr::MapGet { map, key, .. } => *key == op && *map != op,
                    IrInstr::MapSet { map, key, value } => *key == op && *map != op && *value != op,
                    IrInstr::MapContains { map, key, .. } => *key == op && *map != op,
                    IrInstr::MapRemove { map, key } => *key == op && *map != op,
                    IrInstr::StrEq { .. }
                    | IrInstr::StrLen { .. }
                    | IrInstr::StrContains { .. }
                    | IrInstr::StrStartsWith { .. }
                    | IrInstr::StrEndsWith { .. } => true,
                    _ => false,
                };
                if !allowed {
                    valid.remove(&op);
                }
            }
        }
    }

    valid.retain(|cid, (_, _, vts_id)| has_release.contains(cid) && !bad_vts.contains(vts_id));

    let mut concats = HashMap::new();
    let mut skip_vts = HashSet::new();
    for (cid, (lhs, int_val, vts_id)) in valid {
        concats.insert(cid, (lhs, int_val));
        skip_vts.insert(vts_id);
    }
    StackConcatPlan { concats, skip_vts }
}

pub(super) fn non_overflow_iv_adds(
    func: &IrFunction,
    consts: &HashMap<ValueId, String>,
    emitted_types: &HashMap<ValueId, String>,
    preds: &HashMap<BlockId, Vec<BlockId>>,
    panic_blocks: &HashSet<BlockId>,
) -> HashSet<ValueId> {
    let mut out = HashSet::new();
    let block_map: HashMap<BlockId, &crate::ir::IrBlock> =
        func.blocks().iter().map(|b| (b.id, b)).collect();

    for b in func.blocks() {
        if panic_blocks.contains(&b.id) {
            continue;
        }
        let Some(IrInstr::CondBr {
            cond, then_block, ..
        }) = b.instrs.last()
        else {
            continue;
        };
        if panic_blocks.contains(then_block) {
            continue;
        }
        let is_single_entry = preds
            .get(then_block)
            .is_some_and(|ps| ps.len() == 1 && ps[0] == b.id);
        if !is_single_entry {
            continue;
        }
        let Some(iv) = b.instrs.iter().find_map(|instr| match instr {
            IrInstr::BinOp {
                result,
                op: BinOp::CmpLt,
                lhs,
                ..
            } if result == cond && emitted_types.get(lhs).map(|s| s.as_str()) == Some("i64") => {
                Some(*lhs)
            }
            _ => None,
        }) else {
            continue;
        };

        // Expand strictly dominated region inside the `then_block` true arm.
        let mut dom_set: HashSet<BlockId> = HashSet::new();
        dom_set.insert(*then_block);
        let mut queue: Vec<BlockId> = vec![*then_block];
        while let Some(cur) = queue.pop() {
            let Some(cur_blk) = block_map.get(&cur) else {
                continue;
            };
            let succs: Vec<BlockId> = match cur_blk.instrs.last() {
                Some(IrInstr::Br { target, .. }) => vec![*target],
                Some(IrInstr::CondBr {
                    then_block,
                    else_block,
                    ..
                }) => vec![*then_block, *else_block],
                _ => Vec::new(),
            };
            for s in succs {
                if s == b.id || dom_set.contains(&s) || panic_blocks.contains(&s) {
                    continue;
                }
                if preds
                    .get(&s)
                    .is_some_and(|ps| !ps.is_empty() && ps.iter().all(|p| dom_set.contains(p)))
                {
                    dom_set.insert(s);
                    queue.push(s);
                }
            }
        }

        for bid in dom_set {
            let Some(blk) = block_map.get(&bid) else {
                continue;
            };
            for instr in &blk.instrs {
                if let IrInstr::BinOp {
                    result,
                    op: BinOp::Add,
                    lhs,
                    rhs,
                    ty: IrType::Scalar(DType::I64),
                } = instr
                {
                    let lhs_one = consts.get(lhs).is_some_and(|s| s == "1");
                    let rhs_one = consts.get(rhs).is_some_and(|s| s == "1");
                    if (*lhs == iv && rhs_one) || (*rhs == iv && lhs_one) {
                        out.insert(*result);
                    }
                }
            }
        }
    }
    out
}

pub(super) struct BranchlessDiamond {
    pub(super) cond: ValueId,
    pub(super) then_block: BlockId,
    pub(super) else_block: BlockId,
    pub(super) merge_block: BlockId,
    pub(super) then_args: Vec<ValueId>,
    pub(super) else_args: Vec<ValueId>,
    pub(super) even_div: Option<(ValueId, i64, u32, bool)>,
}

// These operations need intrinsics or special lowering in the regular emitter.
// Keep them out of all three specialized emitters, even for floating operands.
/// Whether an operation has to be written by the ordinary code generator: the
/// rewritten loops below know floats, `bool`, and the signed `i64` and `i32`.
fn needs_regular_code(
    func: &IrFunction,
    consts: &HashMap<ValueId, String>,
    instr: &IrInstr,
) -> bool {
    let other_int = |t: &IrType| matches!(t, IrType::Scalar(d) if d.is_integer() && !matches!(d, DType::I64 | DType::I32));
    match instr {
        IrInstr::BinOp {
            op, lhs, rhs, ty, ..
        } => {
            // A shift needs its amount taken modulo the width, unless it is known.
            let width = if *ty == IrType::Scalar(DType::I32) {
                32
            } else {
                64
            };
            let known = parse_lin_const(*rhs, consts).is_some_and(|by| (0..width).contains(&by));
            // Whether two bytes are the same does not ask for their sign.
            let same = matches!(op, BinOp::CmpEq | BinOp::CmpNe)
                && func.value_type(*lhs) == Some(&IrType::Scalar(DType::U8));
            matches!(op, BinOp::Pow | BinOp::FloorDiv | BinOp::Min | BinOp::Max)
                || (matches!(op, BinOp::Shl | BinOp::Shr) && !known)
                || (other_int(ty) && !same)
                || (func.value_type(*lhs).is_some_and(other_int) && !same)
        }
        // A byte becomes a wider number without any check.
        IrInstr::Cast {
            from_ty: IrType::Scalar(DType::U8),
            to_ty: IrType::Scalar(DType::I64 | DType::F64),
            ..
        } => false,
        IrInstr::Cast { from_ty, to_ty, .. } => other_int(from_ty) || other_int(to_ty),
        _ => false,
    }
}

fn is_pure_diamond_arm(
    func: &IrFunction,
    arm: &crate::ir::IrBlock,
    consts: &HashMap<ValueId, String>,
    emitted_types: &HashMap<ValueId, String>,
) -> Option<(BlockId, Vec<ValueId>, bool)> {
    if !arm.params.is_empty() || arm.instrs.is_empty() || arm.instrs.len() > 17 {
        return None;
    }
    let Some(IrInstr::Br { target, args }) = arm.instrs.last() else {
        return None;
    };
    let mut has_checked_int = false;
    for instr in &arm.instrs[..arm.instrs.len() - 1] {
        match instr {
            IrInstr::ConstInt { .. } | IrInstr::ConstBool { .. } | IrInstr::ConstFloat { .. } => {}
            IrInstr::BinOp {
                op, lhs, rhs, ty, ..
            } => {
                let ty_ok = llvm_type_complete(ty)
                    .is_ok_and(|s| matches!(s.as_str(), "i64" | "i32" | "double" | "float" | "i1"));
                let lhs_ty = emitted_types.get(lhs).map(|s| s.as_str());
                if !ty_ok || matches!(lhs_ty, Some("ptr") | None) {
                    return None;
                }
                if needs_regular_code(func, consts, instr) {
                    return None;
                }
                if matches!(op, BinOp::Div | BinOp::Mod)
                    && !matches!(lhs_ty, Some("double" | "float"))
                {
                    let safe_const = consts
                        .get(rhs)
                        .and_then(|s| s.parse::<i64>().ok())
                        .is_some_and(|d| d != 0 && d != -1);
                    if !safe_const {
                        return None;
                    }
                }
                if matches!(op, BinOp::Add | BinOp::Sub | BinOp::Mul)
                    && matches!(ty, IrType::Scalar(DType::I64 | DType::I32))
                {
                    has_checked_int = true;
                }
            }
            _ => return None,
        }
    }
    Some((*target, args.clone(), has_checked_int))
}

pub(super) fn find_branchless_diamonds(
    func: &IrFunction,
    consts: &HashMap<ValueId, String>,
    emitted_types: &HashMap<ValueId, String>,
    preds: &HashMap<BlockId, Vec<BlockId>>,
    phi_casts: &HashMap<(BlockId, usize, BlockId), String>,
    panic_blocks: &HashSet<BlockId>,
) -> HashMap<BlockId, BranchlessDiamond> {
    let block_map: HashMap<BlockId, &crate::ir::IrBlock> =
        func.blocks().iter().map(|b| (b.id, b)).collect();
    let mut use_blocks: HashMap<ValueId, HashSet<BlockId>> = HashMap::new();
    for b in func.blocks() {
        for instr in &b.instrs {
            for op in instr.operands() {
                use_blocks.entry(op).or_default().insert(b.id);
            }
        }
    }

    let mut out = HashMap::new();
    for b in func.blocks() {
        if panic_blocks.contains(&b.id) {
            continue;
        }
        let Some(IrInstr::CondBr {
            cond,
            then_block,
            then_args,
            else_block,
            else_args,
        }) = b.instrs.last()
        else {
            continue;
        };
        if then_block == else_block
            || !then_args.is_empty()
            || !else_args.is_empty()
            || panic_blocks.contains(then_block)
            || panic_blocks.contains(else_block)
        {
            continue;
        }
        if preds
            .get(then_block)
            .is_none_or(|ps| ps.as_slice() != [b.id])
            || preds
                .get(else_block)
                .is_none_or(|ps| ps.as_slice() != [b.id])
        {
            continue;
        }
        let (Some(&t_blk), Some(&e_blk)) = (block_map.get(then_block), block_map.get(else_block))
        else {
            continue;
        };
        let Some((tm, t_args, t_chk)) = is_pure_diamond_arm(func, t_blk, consts, emitted_types)
        else {
            continue;
        };
        let Some((em, e_args, e_chk)) = is_pure_diamond_arm(func, e_blk, consts, emitted_types)
        else {
            continue;
        };
        if tm != em || (!t_chk && !e_chk) || panic_blocks.contains(&tm) {
            continue;
        }
        let merge_preds_ok = preds
            .get(&tm)
            .is_some_and(|ps| ps.len() == 2 && ps.contains(then_block) && ps.contains(else_block));
        let Some(m_blk) = block_map.get(&tm) else {
            continue;
        };
        if !merge_preds_ok
            || t_args.len() != m_blk.params.len()
            || e_args.len() != m_blk.params.len()
        {
            continue;
        }
        let has_phi_cast = (0..m_blk.params.len()).any(|pi| {
            phi_casts.contains_key(&(tm, pi, *then_block))
                || phi_casts.contains_key(&(tm, pi, *else_block))
        });
        if has_phi_cast {
            continue;
        }
        let locals_escape = [&t_blk, &e_blk].into_iter().any(|arm| {
            arm.instrs.iter().any(|instr| {
                instr.result().is_some_and(|r| {
                    use_blocks
                        .get(&r)
                        .is_some_and(|bs| bs.iter().any(|ub| *ub != arm.id))
                })
            })
        });
        if locals_escape {
            continue;
        }
        // Check if `cond` tests `(x % pow2) == 0` (or `!= 0`) so exact division
        // by `pow2` on the zero-remainder arm lowers to single-cycle `ashr`.
        let even_div = b.instrs.iter().find_map(|ci| match ci {
            IrInstr::BinOp {
                result,
                op: cmp_op @ (BinOp::CmpEq | BinOp::CmpNe),
                lhs,
                rhs,
                ..
            } if result == cond => {
                let (mod_val, zero_val) = if consts.get(rhs).is_some_and(|s| s == "0") {
                    (*lhs, true)
                } else if consts.get(lhs).is_some_and(|s| s == "0") {
                    (*rhs, true)
                } else {
                    (*lhs, false)
                };
                if !zero_val {
                    return None;
                }
                b.instrs.iter().find_map(|mi| match mi {
                    IrInstr::BinOp {
                        result: mr,
                        op: BinOp::Mod,
                        lhs: mx,
                        rhs: mk,
                        ty: IrType::Scalar(DType::I64),
                    } if *mr == mod_val => {
                        let k = consts.get(mk).and_then(|s| s.parse::<i64>().ok())?;
                        if k >= 2 && (k & (k - 1)) == 0 {
                            Some((*mx, k, k.trailing_zeros(), *cmp_op == BinOp::CmpEq))
                        } else {
                            None
                        }
                    }
                    _ => None,
                })
            }
            _ => None,
        });
        out.insert(
            b.id,
            BranchlessDiamond {
                cond: *cond,
                then_block: *then_block,
                else_block: *else_block,
                merge_block: tm,
                then_args: t_args,
                else_args: e_args,
                even_div,
            },
        );
    }
    out
}

#[derive(Clone)]
pub(super) enum LinOperand {
    Const(i64),
    Val(ValueId),
}

#[derive(Clone)]
enum LinIdx {
    Invariant(LinOperand),
    Linear {
        stride: LinOperand,
        offset: LinOperand,
    },
}

pub(super) enum VersionedIndexKind {
    Affine {
        stride: LinOperand,
        offset: LinOperand,
    },
    AuxLagNext,
}

pub(super) struct VersionedListAccess {
    block_id: BlockId,
    instr_idx: usize,
    is_set: bool,
    list: ValueId,
    value: Option<ValueId>,
    elem_llvm_ty: &'static str,
    index_kind: VersionedIndexKind,
}

pub(super) struct VersionedLoopDiamond {
    cond: ValueId,
    then_id: BlockId,
    /// `None` for an `if` without `else`: the body itself goes on to `merge_id`.
    else_id: Option<BlockId>,
    else_args: Vec<ValueId>,
    merge_id: BlockId,
}

pub(super) struct GcEdgeExit {
    pub(super) real_exit_id: BlockId,
    pub(super) releases: Vec<(ValueId, i32)>,
    pub(super) br_args: Vec<ValueId>,
}

pub(super) struct VersionedLoopPlan {
    pub(super) preheader_id: BlockId,
    pub(super) header_id: BlockId,
    pub(super) body_id: BlockId,
    pub(super) exit_id: BlockId,
    pub(super) limit_id: ValueId,
    pub(super) start_id: ValueId,
    pub(super) inclusive: bool,
    pub(super) iv_step: LinOperand,
    pub(super) iv_next_id: ValueId,
    pub(super) wrap_add_iv_next: bool,
    pub(super) lists: Vec<(ValueId, u8)>,
    pub(super) accesses: Vec<VersionedListAccess>,
    /// What the limit, the step and `bounded_inputs` may be at most.
    pub(super) bound: i64,
    pub(super) bounded_inputs: Vec<ValueId>,
    pub(super) has_list_set: bool,
    pub(super) diamond: Option<VersionedLoopDiamond>,
    pub(super) aux_lag: Option<(usize, ValueId, ValueId, bool)>,
    pub(super) aux_accum: Vec<(usize, ValueId)>,
    pub(super) gc_edge_exit: Option<GcEdgeExit>,
}

/// How far a loop may count for its numbers to need no check. The farthest is tried first;
/// a loop that multiplies has to stay nearer, so that no result is above `VERSIONED_ABS_MAX`.
const VERSIONED_BOUNDS: [i64; 3] = [1 << 40, 2_000_000_000, VERSIONED_BOUND_MAX];
const VERSIONED_BOUND_MAX: i64 = 100_000_000;
const VERSIONED_ABS_MAX: u128 = 4_000_000_000_000_000_000;

fn parse_lin_const(v: ValueId, consts: &HashMap<ValueId, String>) -> Option<i64> {
    consts.get(&v).and_then(|s| s.parse::<i64>().ok())
}

pub(super) struct MonotoneAddTre {
    param_id: ValueId,
    base_limit: i64,
    base_returns_param: bool,
    base_const: i64,
    step_call: i64,
    step_loop: i64,
    call_loc: i64,
    add_loc: i64,
}

pub(super) fn find_monotone_add_tre(
    func: &IrFunction,
    consts: &HashMap<ValueId, String>,
    entry_rename: Option<(&str, &str)>,
    module: &IrModule,
) -> Option<MonotoneAddTre> {
    if entry_rename.is_some_and(|(orig, _)| orig == func.name)
        || func.capture_count > 0
        || func.name.starts_with("__lambda_")
        || func.name.starts_with("__par_body_")
        || func.params.len() != 1
        || func.params[0].ty != IrType::Scalar(DType::I64)
        || func.return_ty != IrType::Scalar(DType::I64)
        || func.blocks().len() != 4
    {
        return None;
    }
    let entry_blk = &func.blocks()[0];
    let param_id = entry_blk
        .params
        .first()
        .filter(|p| p.ty == IrType::Scalar(DType::I64))
        .map(|p| p.id)
        .unwrap_or(ValueId(0));
    if entry_blk.params.len() > 1 {
        return None;
    }
    let Some(IrInstr::CondBr {
        cond,
        then_block,
        then_args,
        else_block,
        else_args,
    }) = entry_blk.instrs.last()
    else {
        return None;
    };
    if then_block == else_block || !then_args.is_empty() || !else_args.is_empty() {
        return None;
    }
    if !entry_blk.instrs[..entry_blk.instrs.len() - 1]
        .iter()
        .all(|i| {
            matches!(
                i,
                IrInstr::ConstInt { .. }
                    | IrInstr::ConstBool { .. }
                    | IrInstr::BinOp {
                        op: BinOp::CmpLe | BinOp::CmpLt,
                        ..
                    }
            )
        })
    {
        return None;
    }
    let base_limit = entry_blk.instrs[..entry_blk.instrs.len() - 1]
        .iter()
        .find_map(|i| match i {
            IrInstr::BinOp {
                result,
                op: cmp_op @ (BinOp::CmpLe | BinOp::CmpLt),
                lhs,
                rhs,
                ..
            } if result == cond && *lhs == param_id => {
                let k = parse_lin_const(*rhs, consts)?;
                if *cmp_op == BinOp::CmpLe && (0..i64::MAX).contains(&k) {
                    Some(k)
                } else if *cmp_op == BinOp::CmpLt && k >= 1 {
                    Some(k - 1)
                } else {
                    None
                }
            }
            _ => None,
        })?;

    let block_map: HashMap<BlockId, &crate::ir::IrBlock> =
        func.blocks().iter().map(|b| (b.id, b)).collect();
    let then_blk = block_map.get(then_block)?;
    let else_blk = block_map.get(else_block)?;
    if !then_blk.params.is_empty() || !else_blk.params.is_empty() {
        return None;
    }
    if !then_blk.instrs[..then_blk.instrs.len().saturating_sub(1)]
        .iter()
        .all(|i| matches!(i, IrInstr::ConstInt { .. }))
    {
        return None;
    }
    let Some(IrInstr::Br {
        target: t_target,
        args: t_args,
    }) = then_blk.instrs.last()
    else {
        return None;
    };
    if t_args.len() != 1 {
        return None;
    }
    let (base_returns_param, base_const) = if t_args[0] == param_id {
        (true, 0)
    } else {
        let c = parse_lin_const(t_args[0], consts).filter(|&c| c >= 0)?;
        (false, c)
    };

    let merge_blk = block_map.get(t_target)?;
    if merge_blk.id == entry_blk.id
        || merge_blk.id == then_blk.id
        || merge_blk.id == else_blk.id
        || merge_blk.params.len() != 1
        || !merge_blk.instrs[..merge_blk.instrs.len().saturating_sub(1)]
            .iter()
            .all(|i| matches!(i, IrInstr::ConstInt { .. }))
    {
        return None;
    }
    let Some(IrInstr::Return { values }) = merge_blk.instrs.last() else {
        return None;
    };
    if values.as_slice() != [merge_blk.params[0].id] {
        return None;
    }

    let Some(IrInstr::Br {
        target: e_target,
        args: e_args,
    }) = else_blk.instrs.last()
    else {
        return None;
    };
    if *e_target != merge_blk.id || e_args.len() != 1 {
        return None;
    }

    let loc_for = |ii: usize| -> i64 {
        module
            .source
            .as_deref()
            .and_then(|src| {
                func.error_span(else_blk.id.0, ii)
                    .and_then(|byte| src.locate(byte))
            })
            .map(|(f, l, c)| pack_location(f, l, c))
            .unwrap_or(0)
    };

    let mut sub_deltas: HashMap<ValueId, i64> = HashMap::new();
    let mut call_info: Vec<(ValueId, i64, i64)> = Vec::new();
    let mut final_add: Option<(ValueId, i64)> = None;
    for (ii, instr) in else_blk.instrs[..else_blk.instrs.len() - 1]
        .iter()
        .enumerate()
    {
        if final_add.is_some() {
            return None;
        }
        match instr {
            IrInstr::ConstInt { .. } => {}
            IrInstr::BinOp {
                result,
                op: BinOp::Sub,
                lhs,
                rhs,
                ty: IrType::Scalar(DType::I64),
            } if *lhs == param_id => {
                let d = parse_lin_const(*rhs, consts)?;
                if d < 1 || d > base_limit + 1 {
                    return None;
                }
                sub_deltas.insert(*result, d);
            }
            IrInstr::Call {
                result: Some(res),
                callee,
                args,
                ..
            } if callee == &func.name && args.len() == 1 => {
                let d = *sub_deltas.get(&args[0])?;
                call_info.push((*res, d, loc_for(ii)));
            }
            IrInstr::BinOp {
                result,
                op: BinOp::Add,
                lhs,
                rhs,
                ty: IrType::Scalar(DType::I64),
            } if call_info.len() == 2 => {
                let (c0, _, _) = call_info[0];
                let (c1, _, _) = call_info[1];
                if !((*lhs == c0 && *rhs == c1) || (*lhs == c1 && *rhs == c0)) {
                    return None;
                }
                final_add = Some((*result, loc_for(ii)));
            }
            _ => return None,
        }
    }
    let (sum_id, add_loc) = final_add?;
    if e_args[0] != sum_id || call_info.len() != 2 {
        return None;
    }
    let (_, d1, cloc1) = call_info[0];
    let (_, d2, cloc2) = call_info[1];
    let (step_call, step_loop, call_loc) = if d1 <= d2 {
        (d1, d2, cloc1)
    } else {
        (d2, d1, cloc2)
    };
    Some(MonotoneAddTre {
        param_id,
        base_limit,
        base_returns_param,
        base_const,
        step_call,
        step_loop,
        call_loc,
        add_loc,
    })
}

pub(super) fn emit_monotone_add_tre_fast_worker(
    func: &IrFunction,
    llvm_name: &str,
    entry_rename: Option<(&str, &str)>,
    module: &IrModule,
    out: &mut String,
) -> Result<Option<(String, i64)>, CodegenError> {
    let mut consts: HashMap<ValueId, String> = HashMap::new();
    for block in func.blocks() {
        for instr in &block.instrs {
            match instr {
                IrInstr::ConstInt { result, value, .. } => {
                    consts.insert(*result, value.to_string());
                }
                IrInstr::ConstBool { result, value } => {
                    consts.insert(*result, if *value { "true" } else { "false" }.to_owned());
                }
                _ => {}
            }
        }
    }
    let Some(plan) = find_monotone_add_tre(func, &consts, entry_rename, module) else {
        return Ok(None);
    };
    if plan.base_limit < 0 {
        return Ok(None);
    }
    let max_base: u128 = if plan.base_returns_param {
        plan.base_limit.max(1) as u128
    } else {
        plan.base_const.unsigned_abs().max(1) as u128
    };
    if max_base > (1u128 << 50) {
        return Ok(None);
    }
    let k_safe = (61i64 - max_base.ilog2() as i64).min(61);
    if k_safe <= 0 {
        return Ok(None);
    }
    let n_safe_max = plan.base_limit.saturating_add(k_safe);
    let san: String = llvm_name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let fast_fn = format!("__iris_tre_fast_{san}");

    writeln!(
        out,
        "define internal dso_local i64 @{fast_fn}(i64 %n) nounwind align 32 {{"
    )?;
    writeln!(out, "entry:")?;
    writeln!(out, "  %b = icmp sle i64 %n, {}", plan.base_limit)?;
    writeln!(out, "  br i1 %b, label %base, label %loop")?;
    writeln!(out, "base:")?;
    if plan.base_returns_param {
        writeln!(out, "  ret i64 %n")?;
    } else {
        writeln!(out, "  ret i64 {}", plan.base_const)?;
    }
    writeln!(out, "loop:")?;
    writeln!(out, "  %cur = phi i64 [ %n, %entry ], [ %n2, %loop ]")?;
    writeln!(out, "  %acc = phi i64 [ 0, %entry ], [ %acc2, %loop ]")?;
    writeln!(out, "  %n1 = sub nsw i64 %cur, {}", plan.step_call)?;
    writeln!(out, "  %v1 = call i64 @{fast_fn}(i64 %n1)")?;
    writeln!(out, "  %acc2 = add nsw i64 %acc, %v1")?;
    writeln!(out, "  %n2 = sub nsw i64 %cur, {}", plan.step_loop)?;
    writeln!(out, "  %cont = icmp sgt i64 %n2, {}", plan.base_limit)?;
    writeln!(out, "  br i1 %cont, label %loop, label %done")?;
    writeln!(out, "done:")?;
    let tail_val = if plan.base_returns_param {
        "%n2".to_owned()
    } else {
        plan.base_const.to_string()
    };
    writeln!(out, "  %ret = add nsw i64 %acc2, {tail_val}")?;
    writeln!(out, "  ret i64 %ret")?;
    writeln!(out, "}}\n")?;
    Ok(Some((fast_fn, n_safe_max)))
}

pub(super) fn emit_monotone_add_tre_body(
    func: &IrFunction,
    plan: &MonotoneAddTre,
    llvm_name: &str,
    tre_fast_worker: Option<(&str, i64)>,
    out: &mut String,
) -> Result<(), CodegenError> {
    let _ = plan.param_id;
    let pname = func
        .params
        .first()
        .map(|p| param_ref(&p.name))
        .unwrap_or_else(|| "%p.n".to_owned());
    let bl = plan.base_limit;
    writeln!(out, "entry0:")?;
    writeln!(out, "  %tre_base_chk = icmp sle i64 {pname}, {bl}")?;
    writeln!(
        out,
        "  br i1 %tre_base_chk, label %tre_fast_ret, label %tre_pre"
    )?;
    writeln!(out, "tre_fast_ret:")?;
    if plan.base_returns_param {
        writeln!(out, "  ret i64 {pname}")?;
    } else {
        writeln!(out, "  ret i64 {}", plan.base_const)?;
    }
    writeln!(out, "tre_pre:")?;
    if let Some((fast_fn, n_safe_max)) = tre_fast_worker {
        writeln!(out, "  %tre_n_ok = icmp sle i64 {pname}, {n_safe_max}")?;
        writeln!(out, "  %tre_sp = call ptr @llvm.stacksave.p0()")?;
        writeln!(out, "  %tre_spi = ptrtoint ptr %tre_sp to i64")?;
        writeln!(
            out,
            "  %tre_lim = load i64, ptr @iris_stack_warn_limit, align 8"
        )?;
        writeln!(out, "  %tre_head = add i64 %tre_lim, 8192")?;
        writeln!(out, "  %tre_sp_ok = icmp ugt i64 %tre_spi, %tre_head")?;
        writeln!(out, "  %tre_can_fast = and i1 %tre_n_ok, %tre_sp_ok")?;
        writeln!(
            out,
            "  br i1 %tre_can_fast, label %tre_go_fast, label %tre_checked, !prof !90008"
        )?;
        writeln!(out, "tre_go_fast:")?;
        writeln!(out, "  %tre_fast_v = call i64 @{fast_fn}(i64 {pname})")?;
        writeln!(out, "  ret i64 %tre_fast_v")?;
        writeln!(out, "tre_checked:")?;
    }
    if tre_fast_worker.is_some() {
        writeln!(
            out,
            "  call void @__iris_chk_call_loc(i64 {})",
            plan.call_loc
        )?;
        writeln!(out, "  br label %tre_loop")?;
    } else {
        writeln!(out, "  br label %tre_checked")?;
        writeln!(out, "tre_checked:")?;
        writeln!(
            out,
            "  call void @__iris_chk_call_loc(i64 {})",
            plan.call_loc
        )?;
        writeln!(out, "  br label %tre_loop")?;
    }
    writeln!(out, "tre_loop:")?;
    writeln!(
        out,
        "  %tre_n = phi i64 [ {pname}, %tre_checked ], [ %tre_n2, %tre_step ]"
    )?;
    writeln!(
        out,
        "  %tre_acc = phi i64 [ 0, %tre_checked ], [ %tre_acc2, %tre_step ]"
    )?;
    writeln!(out, "  %tre_n1 = sub nsw i64 %tre_n, {}", plan.step_call)?;
    writeln!(out, "  %tre_v1 = call i64 @{llvm_name}(i64 %tre_n1)")?;
    writeln!(
        out,
        "  %tre_acc2 = call i64 @__iris_chk_add_i64(i64 %tre_acc, i64 %tre_v1, i64 {})",
        plan.add_loc
    )?;
    writeln!(out, "  %tre_n2 = sub nsw i64 %tre_n, {}", plan.step_loop)?;
    writeln!(out, "  %tre_cont = icmp sgt i64 %tre_n2, {bl}")?;
    writeln!(out, "  br i1 %tre_cont, label %tre_step, label %tre_done")?;
    writeln!(out, "tre_step:")?;
    writeln!(out, "  br label %tre_loop")?;
    writeln!(out, "tre_done:")?;
    let tail_val = if plan.base_returns_param {
        "%tre_n2".to_owned()
    } else {
        plan.base_const.to_string()
    };
    writeln!(
        out,
        "  %tre_ret = call i64 @__iris_chk_add_i64(i64 %tre_acc2, i64 {tail_val}, i64 {})",
        plan.add_loc
    )?;
    writeln!(out, "  ret i64 %tre_ret")?;
    Ok(())
}

pub(super) fn find_versioned_list_loops(
    func: &IrFunction,
    consts: &HashMap<ValueId, String>,
    emitted_types: &HashMap<ValueId, String>,
    preds: &HashMap<BlockId, Vec<BlockId>>,
    phi_casts: &HashMap<(BlockId, usize, BlockId), String>,
    panic_blocks: &HashSet<BlockId>,
) -> HashMap<BlockId, VersionedLoopPlan> {
    let mut found = HashMap::new();
    for bound in VERSIONED_BOUNDS {
        let mut too_far = false;
        for (at, plan) in versioned_list_loops_up_to(
            bound,
            &mut too_far,
            func,
            consts,
            emitted_types,
            preds,
            phi_casts,
            panic_blocks,
        ) {
            found.entry(at).or_insert(plan);
        }
        if !too_far {
            break;
        }
    }
    found
}

/// `too_far` tells that a loop was refused only because `bound` is large.
#[allow(clippy::too_many_arguments)]
fn versioned_list_loops_up_to(
    bound: i64,
    too_far: &mut bool,
    func: &IrFunction,
    consts: &HashMap<ValueId, String>,
    emitted_types: &HashMap<ValueId, String>,
    preds: &HashMap<BlockId, Vec<BlockId>>,
    phi_casts: &HashMap<(BlockId, usize, BlockId), String>,
    panic_blocks: &HashSet<BlockId>,
) -> HashMap<BlockId, VersionedLoopPlan> {
    let block_map: HashMap<BlockId, &crate::ir::IrBlock> =
        func.blocks().iter().map(|b| (b.id, b)).collect();
    let mut def_block: HashMap<ValueId, BlockId> = HashMap::new();
    let mut use_blocks: HashMap<ValueId, HashSet<BlockId>> = HashMap::new();
    for b in func.blocks() {
        for p in &b.params {
            def_block.insert(p.id, b.id);
        }
        for instr in &b.instrs {
            if let Some(r) = instr.result() {
                def_block.insert(r, b.id);
            }
            for op in instr.operands() {
                use_blocks.entry(op).or_default().insert(b.id);
            }
        }
    }

    let mut out = HashMap::new();
    for hdr in func.blocks() {
        if panic_blocks.contains(&hdr.id) || hdr.params.is_empty() {
            continue;
        }
        let Some(hdr_preds) = preds.get(&hdr.id) else {
            continue;
        };
        if hdr_preds.len() != 2 {
            continue;
        }
        let Some(IrInstr::CondBr {
            cond,
            then_block: body_id,
            then_args,
            else_block: exit_id,
            else_args,
        }) = hdr.instrs.last()
        else {
            continue;
        };
        if !then_args.is_empty() || panic_blocks.contains(body_id) || panic_blocks.contains(exit_id)
        {
            continue;
        }
        let Some(body_blk) = block_map.get(body_id).copied() else {
            continue;
        };
        if !body_blk.params.is_empty()
            || preds
                .get(body_id)
                .is_none_or(|ps| ps.as_slice() != [hdr.id])
        {
            continue;
        }

        // Determine single-block vs 4-block diamond loop structure.
        let (latch_blk, back_args, diamond) = match body_blk.instrs.last() {
            Some(IrInstr::Br {
                target: back_target,
                args: bargs,
            }) if *back_target == hdr.id => (body_blk, bargs, None),
            Some(IrInstr::CondBr {
                cond: dcond,
                then_block: dt_id,
                then_args: dt_args,
                else_block: de_id,
                else_args: de_args,
            }) if dt_id != de_id
                && dt_args.is_empty()
                && !panic_blocks.contains(dt_id)
                && !panic_blocks.contains(de_id)
                && preds
                    .get(dt_id)
                    .is_some_and(|ps| ps.as_slice() == [*body_id]) =>
            {
                let Some(&t_blk) = block_map.get(dt_id) else {
                    continue;
                };
                if !t_blk.params.is_empty() {
                    continue;
                }
                let Some(IrInstr::Br {
                    target: tm,
                    args: t_br_args,
                }) = t_blk.instrs.last()
                else {
                    continue;
                };
                let (else_id, else_from, e_br_args) = if de_id == tm {
                    (None, *body_id, de_args)
                } else {
                    let Some(&e_blk) = block_map.get(de_id) else {
                        continue;
                    };
                    let Some(IrInstr::Br {
                        target: em,
                        args: e_br_args,
                    }) = e_blk.instrs.last()
                    else {
                        continue;
                    };
                    let alone = preds
                        .get(de_id)
                        .is_some_and(|ps| ps.as_slice() == [*body_id]);
                    if tm != em || !alone || !de_args.is_empty() || !e_blk.params.is_empty() {
                        continue;
                    }
                    (Some(*de_id), *de_id, e_br_args)
                };
                if panic_blocks.contains(tm) {
                    continue;
                }
                let Some(m_blk) = block_map.get(tm).copied() else {
                    continue;
                };
                let merge_preds_ok = preds.get(tm).is_some_and(|ps| {
                    ps.len() == 2 && ps.contains(dt_id) && ps.contains(&else_from)
                });
                if !merge_preds_ok
                    || t_br_args.len() != m_blk.params.len()
                    || e_br_args.len() != m_blk.params.len()
                {
                    continue;
                }
                let merge_casts = (0..m_blk.params.len()).any(|pi| {
                    phi_casts.contains_key(&(*tm, pi, *dt_id))
                        || phi_casts.contains_key(&(*tm, pi, else_from))
                });
                if merge_casts {
                    continue;
                }
                let Some(IrInstr::Br {
                    target: back_target,
                    args: bargs,
                }) = m_blk.instrs.last()
                else {
                    continue;
                };
                if *back_target != hdr.id {
                    continue;
                }
                (
                    m_blk,
                    bargs,
                    Some(VersionedLoopDiamond {
                        cond: *dcond,
                        then_id: *dt_id,
                        else_id,
                        else_args: e_br_args.clone(),
                        merge_id: *tm,
                    }),
                )
            }
            _ => continue,
        };

        if back_args.len() != hdr.params.len() {
            continue;
        }
        let latch_id = latch_blk.id;
        let preheader_id = if hdr_preds[0] == latch_id {
            hdr_preds[1]
        } else if hdr_preds[1] == latch_id {
            hdr_preds[0]
        } else {
            continue;
        };
        if preheader_id == hdr.id
            || preheader_id == *body_id
            || preheader_id == latch_id
            || panic_blocks.contains(&preheader_id)
        {
            continue;
        }
        let Some(pre_blk) = block_map.get(&preheader_id).copied() else {
            continue;
        };
        let Some(IrInstr::Br {
            target: pre_target,
            args: pre_args,
        }) = pre_blk.instrs.last()
        else {
            continue;
        };
        if *pre_target != hdr.id || pre_args.len() != hdr.params.len() {
            continue;
        }

        // Collect all internal blocks and verify exit/latch definitions.
        let mut internal_blocks: Vec<BlockId> = vec![hdr.id, *body_id];
        if let Some(ref dm) = diamond {
            internal_blocks.push(dm.then_id);
            internal_blocks.extend(dm.else_id);
            internal_blocks.push(dm.merge_id);
        }
        let internal_set: HashSet<BlockId> = internal_blocks.iter().copied().collect();

        // Check scalar header params & no phi casts across pre/latch/exit.
        let params_scalar = hdr.params.iter().all(|p| {
            emitted_types
                .get(&p.id)
                .is_some_and(|s| matches!(s.as_str(), "i64" | "i32" | "double" | "float" | "i1"))
        });
        if !params_scalar {
            continue;
        }
        let exit_blk = block_map.get(exit_id).copied();
        let has_phi_cast = (0..hdr.params.len()).any(|pi| {
            phi_casts.contains_key(&(hdr.id, pi, preheader_id))
                || phi_casts.contains_key(&(hdr.id, pi, latch_id))
        }) || exit_blk.is_some_and(|eb| {
            (0..eb.params.len()).any(|pi| phi_casts.contains_key(&(*exit_id, pi, hdr.id)))
        });
        if has_phi_cast {
            continue;
        }

        // Handle GC-edge exit wrappers (e.g. hdr -> gc_edge -> while_merge with Release only).
        let mut gc_edge_exit: Option<GcEdgeExit> = None;
        if let Some(eb) = exit_blk {
            if else_args.is_empty()
                && eb.params.is_empty()
                && preds
                    .get(exit_id)
                    .is_some_and(|ps| ps.as_slice() == [hdr.id])
            {
                if let Some(IrInstr::Br {
                    target: real_exit,
                    args: real_args,
                }) = eb.instrs.last()
                {
                    let mut releases = Vec::new();
                    let mut gc_ok = !panic_blocks.contains(real_exit);
                    for ins in &eb.instrs[..eb.instrs.len() - 1] {
                        if let IrInstr::Release { ptr, ty } = ins {
                            let inv = !def_block.get(ptr).is_some_and(|d| internal_set.contains(d));
                            if let (true, Some(kind)) = (inv, runtime_rc_kind_for_type(ty)) {
                                releases.push((*ptr, kind));
                            } else {
                                gc_ok = false;
                                break;
                            }
                        } else {
                            gc_ok = false;
                            break;
                        }
                    }
                    if gc_ok {
                        if let Some(reb) = block_map.get(real_exit).copied() {
                            let real_casts = (0..reb.params.len())
                                .any(|pi| phi_casts.contains_key(&(*real_exit, pi, *exit_id)));
                            let args_in_hdr = real_args.iter().all(|a| {
                                consts.contains_key(a)
                                    || def_block
                                        .get(a)
                                        .is_none_or(|d| !internal_set.contains(d) || *d == hdr.id)
                            });
                            if !real_casts && real_args.len() == reb.params.len() && args_in_hdr {
                                gc_edge_exit = Some(GcEdgeExit {
                                    real_exit_id: *real_exit,
                                    releases,
                                    br_args: real_args.clone(),
                                });
                            }
                        }
                    }
                }
            }
        }

        // Check `else_args` don't reference values defined after `hdr` in the loop.
        let after_hdr_defs: HashSet<ValueId> = internal_blocks[1..]
            .iter()
            .filter_map(|bid| block_map.get(bid).copied())
            .flat_map(|b| {
                b.params
                    .iter()
                    .map(|p| p.id)
                    .chain(b.instrs.iter().filter_map(|i| i.result()))
            })
            .collect();
        if else_args.iter().any(|a| after_hdr_defs.contains(a)) {
            continue;
        }

        // Ensure nothing outside `{internal_blocks}` (and optional `gc_edge_exit`) uses internal values.
        let allowed_ext_exit = gc_edge_exit.as_ref().map(|_| *exit_id);
        let internal_escape = internal_blocks
            .iter()
            .filter_map(|bid| block_map.get(bid).copied())
            .flat_map(|b| {
                b.params
                    .iter()
                    .map(|p| p.id)
                    .chain(b.instrs.iter().filter_map(|i| i.result()))
            })
            .any(|v| {
                use_blocks.get(&v).is_some_and(|bs| {
                    bs.iter()
                        .any(|ub| !internal_set.contains(ub) && Some(*ub) != allowed_ext_exit)
                })
            });
        if internal_escape {
            continue;
        }

        // Header must be pure scalars ending in CmpLt(iv, limit) or CmpLe(iv, limit).
        let hdr_pure = hdr.instrs[..hdr.instrs.len() - 1].iter().all(|i| {
            matches!(
                i,
                IrInstr::ConstInt { .. }
                    | IrInstr::ConstFloat { .. }
                    | IrInstr::ConstBool { .. }
                    | IrInstr::BinOp { .. }
            ) && !needs_regular_code(func, consts, i)
        });
        if !hdr_pure {
            continue;
        }
        let Some((iv_param_idx, iv_id, limit_id, inclusive)) = hdr.instrs[..hdr.instrs.len() - 1]
            .iter()
            .find_map(|i| match i {
                IrInstr::BinOp {
                    result,
                    op: cmp_op @ (BinOp::CmpLt | BinOp::CmpLe),
                    lhs,
                    rhs,
                    ..
                } if result == cond
                    && emitted_types.get(lhs).map(|s| s.as_str()) == Some("i64")
                    && emitted_types.get(rhs).map(|s| s.as_str()) == Some("i64") =>
                {
                    let def_in_loop = def_block.get(rhs).is_some_and(|d| internal_set.contains(d))
                        && !consts.contains_key(rhs);
                    if def_in_loop {
                        return None;
                    }
                    hdr.params
                        .iter()
                        .position(|p| p.id == *lhs)
                        .map(|pi| (pi, *lhs, *rhs, *cmp_op == BinOp::CmpLe))
                }
                _ => None,
            })
        else {
            continue;
        };

        let is_invariant = |v: ValueId| -> bool {
            consts.contains_key(&v) || !def_block.get(&v).is_some_and(|d| internal_set.contains(d))
        };

        // Check iv_next = iv + iv_step in latch_blk.
        let iv_next_id = back_args[iv_param_idx];
        let mut wrap_add_iv_next = false;
        let iv_step = latch_blk.instrs[..latch_blk.instrs.len() - 1]
            .iter()
            .find_map(|i| match i {
                IrInstr::BinOp {
                    result,
                    op: op @ (BinOp::Add | BinOp::WrapAdd),
                    lhs,
                    rhs,
                    ty: IrType::Scalar(DType::I64),
                } if *result == iv_next_id => {
                    if *op == BinOp::WrapAdd {
                        wrap_add_iv_next = true;
                    }
                    let step_v = if *lhs == iv_id {
                        Some(*rhs)
                    } else if *rhs == iv_id {
                        Some(*lhs)
                    } else {
                        None
                    }?;
                    if let Some(c) = parse_lin_const(step_v, consts) {
                        if (1..=bound).contains(&c) {
                            Some(LinOperand::Const(c))
                        } else {
                            None
                        }
                    } else if is_invariant(step_v)
                        && emitted_types.get(&step_v).map(|s| s.as_str()) == Some("i64")
                    {
                        Some(LinOperand::Val(step_v))
                    } else {
                        None
                    }
                }
                _ => None,
            });
        let Some(iv_step) = iv_step else {
            continue;
        };

        // Classify extra header params (invariant, lagging counter `aux_lag`, or +1 accumulator).
        let mut aux_lag: Option<(usize, ValueId, ValueId, bool)> = None;
        let mut aux_accum: Vec<(usize, ValueId)> = Vec::new();
        let mut aux_next_ids: HashSet<ValueId> = HashSet::new();
        let mut params_ok = true;
        for (pi, p) in hdr.params.iter().enumerate() {
            if pi == iv_param_idx {
                continue;
            }
            if matches!(
                emitted_types.get(&p.id).map(|s| s.as_str()),
                Some("double" | "float" | "i1")
            ) {
                continue;
            }
            let bv = back_args[pi];
            if bv == p.id {
                continue;
            }
            // Without a branch in the loop any `i64` may go from pass to pass. Nothing is
            // known of its size, so a checked operation on it refuses the loop below.
            if diamond.is_none() && emitted_types.get(&p.id).map(|s| s.as_str()) == Some("i64") {
                continue;
            }
            let Some(ref dm) = diamond else {
                params_ok = false;
                break;
            };
            let t_blk = block_map[&dm.then_id];
            // Without `else` nothing is done there, and what the body has goes on.
            let e_blk = block_map[&dm.else_id.unwrap_or(*body_id)];
            let m_blk = block_map[&dm.merge_id];
            let e_br = &dm.else_args;
            let Some(IrInstr::Br { args: t_br, .. }) = t_blk.instrs.last() else {
                params_ok = false;
                break;
            };
            let Some(mi) = m_blk.params.iter().position(|mp| mp.id == bv) else {
                params_ok = false;
                break;
            };
            let tv = t_br[mi];
            let ev = e_br[mi];
            let is_p_plus_one = |blk: &crate::ir::IrBlock, vid: ValueId| -> bool {
                blk.instrs[..blk.instrs.len() - 1]
                    .iter()
                    .any(|ins| match ins {
                        IrInstr::BinOp {
                            result,
                            op: BinOp::Add | BinOp::WrapAdd,
                            lhs,
                            rhs,
                            ty: IrType::Scalar(DType::I64),
                        } if *result == vid => {
                            (*lhs == p.id && parse_lin_const(*rhs, consts) == Some(1))
                                || (*rhs == p.id && parse_lin_const(*lhs, consts) == Some(1))
                        }
                        _ => false,
                    })
            };
            let (arm_blk, next_v, next_in_then) = if ev == p.id && is_p_plus_one(t_blk, tv) {
                (t_blk, tv, true)
            } else if tv == p.id && dm.else_id.is_some() && is_p_plus_one(e_blk, ev) {
                (e_blk, ev, false)
            } else {
                params_ok = false;
                break;
            };
            let used_as_list_idx = arm_blk.instrs.iter().any(|ins| match ins {
                IrInstr::ListGet { index, .. } | IrInstr::ListSet { index, .. } => *index == next_v,
                _ => false,
            });
            if used_as_list_idx {
                if aux_lag.is_some()
                    || !matches!(iv_step, LinOperand::Const(1))
                    || emitted_types.get(&p.id).map(|s| s.as_str()) != Some("i64")
                {
                    params_ok = false;
                    break;
                }
                aux_lag = Some((pi, p.id, next_v, next_in_then));
                aux_next_ids.insert(next_v);
            } else if emitted_types.get(&p.id).map(|s| s.as_str()) == Some("i64") {
                aux_accum.push((pi, p.id));
                aux_next_ids.insert(next_v);
            } else {
                params_ok = false;
                break;
            }
        }
        if !params_ok {
            continue;
        }

        // Verify all loop body blocks (body; and then/else/merge when diamond present)
        // and collect ListGet/ListSet accesses.
        let mut lin_env: HashMap<ValueId, LinIdx> = HashMap::new();
        lin_env.insert(
            iv_id,
            LinIdx::Linear {
                stride: LinOperand::Const(1),
                offset: LinOperand::Const(0),
            },
        );
        let mut abs_env: HashMap<ValueId, u128> = HashMap::new();
        abs_env.insert(iv_id, bound as u128);
        if let Some((_, aid, _, _)) = aux_lag {
            abs_env.insert(aid, bound as u128);
        }
        for &(_, acid) in &aux_accum {
            abs_env.insert(acid, (2 * bound) as u128);
        }
        let mut bounded_inputs: Vec<ValueId> = Vec::new();
        let mut accesses: Vec<VersionedListAccess> = Vec::new();
        let mut list_set: Vec<(ValueId, u8)> = Vec::new();
        let mut has_list_set = false;
        let mut body_ok = true;

        let get_lin = |v: ValueId, env: &HashMap<ValueId, LinIdx>| -> Option<LinIdx> {
            if let Some(c) = parse_lin_const(v, consts) {
                return Some(LinIdx::Invariant(LinOperand::Const(c)));
            }
            if let Some(x) = env.get(&v) {
                return Some(x.clone());
            }
            if is_invariant(v) && emitted_types.get(&v).map(|s| s.as_str()) == Some("i64") {
                return Some(LinIdx::Invariant(LinOperand::Val(v)));
            }
            None
        };

        let check_blocks: Vec<BlockId> = if let Some(ref dm) = diamond {
            let mut all = vec![*body_id, dm.then_id];
            all.extend(dm.else_id);
            all.push(dm.merge_id);
            all
        } else {
            vec![*body_id]
        };

        for bid in check_blocks {
            let blk = block_map[&bid];
            let arm_lag_next = match diamond {
                Some(ref dm) => aux_lag.and_then(|(_, _, nv, in_then)| {
                    if (in_then && bid == dm.then_id) || (!in_then && Some(bid) == dm.else_id) {
                        Some(nv)
                    } else {
                        None
                    }
                }),
                None => None,
            };
            for (i_idx, instr) in blk.instrs[..blk.instrs.len() - 1].iter().enumerate() {
                if needs_regular_code(func, consts, instr) {
                    body_ok = false;
                    break;
                }
                match instr {
                    IrInstr::ConstInt { result, value, .. } => {
                        lin_env.insert(*result, LinIdx::Invariant(LinOperand::Const(*value)));
                        abs_env.insert(*result, value.unsigned_abs() as u128);
                    }
                    IrInstr::ConstFloat { .. } | IrInstr::ConstBool { .. } => {}
                    IrInstr::Cast {
                        result,
                        operand,
                        from_ty,
                        to_ty,
                    } => {
                        let scalar_cast = matches!(from_ty, IrType::Scalar(_))
                            && matches!(to_ty, IrType::Scalar(_));
                        if !scalar_cast {
                            body_ok = false;
                            break;
                        }
                        let _ = (result, operand);
                    }
                    IrInstr::ListGet {
                        list,
                        index,
                        elem_ty,
                        ..
                    } => {
                        if !is_invariant(*list)
                            || emitted_types.get(list).map(|s| s.as_str()) != Some("ptr")
                        {
                            body_ok = false;
                            break;
                        }
                        let (elem_kind, elem_llvm_ty) = match elem_ty {
                            IrType::Scalar(DType::I64) => (1u8, "i64"),
                            IrType::Scalar(DType::U8) => (3u8, "i8"),
                            IrType::Scalar(DType::F64) => (2u8, "double"),
                            _ => {
                                body_ok = false;
                                break;
                            }
                        };
                        let index_kind = if let Some(LinIdx::Linear { stride, offset }) =
                            get_lin(*index, &lin_env)
                        {
                            VersionedIndexKind::Affine { stride, offset }
                        } else if arm_lag_next == Some(*index) {
                            VersionedIndexKind::AuxLagNext
                        } else {
                            body_ok = false;
                            break;
                        };
                        if !list_set.iter().any(|&(l, k)| l == *list && k == elem_kind) {
                            list_set.push((*list, elem_kind));
                        }
                        accesses.push(VersionedListAccess {
                            block_id: bid,
                            instr_idx: i_idx,
                            is_set: false,
                            list: *list,
                            value: None,
                            elem_llvm_ty,
                            index_kind,
                        });
                    }
                    IrInstr::ListSet { list, index, value } => {
                        if !is_invariant(*list)
                            || emitted_types.get(list).map(|s| s.as_str()) != Some("ptr")
                        {
                            body_ok = false;
                            break;
                        }
                        let vty = func.value_type(*value);
                        let elem_ty = match func.value_type(*list) {
                            Some(IrType::List(inner)) => Some((**inner).clone()),
                            _ => inferred_value_type(func, *value, vty),
                        };
                        let (elem_kind, elem_llvm_ty, expected_val_ty) = match elem_ty {
                            Some(IrType::Scalar(DType::I64)) => (1u8, "i64", "i64"),
                            Some(IrType::Scalar(DType::U8)) => (3u8, "i8", "i8"),
                            Some(IrType::Scalar(DType::F64)) => (2u8, "double", "double"),
                            _ => {
                                body_ok = false;
                                break;
                            }
                        };
                        if emitted_types.get(value).map(|s| s.as_str()) != Some(expected_val_ty) {
                            body_ok = false;
                            break;
                        }
                        has_list_set = true;
                        let index_kind = if let Some(LinIdx::Linear { stride, offset }) =
                            get_lin(*index, &lin_env)
                        {
                            VersionedIndexKind::Affine { stride, offset }
                        } else if arm_lag_next == Some(*index) {
                            VersionedIndexKind::AuxLagNext
                        } else {
                            body_ok = false;
                            break;
                        };
                        if !list_set.iter().any(|&(l, k)| l == *list && k == elem_kind) {
                            list_set.push((*list, elem_kind));
                        }
                        accesses.push(VersionedListAccess {
                            block_id: bid,
                            instr_idx: i_idx,
                            is_set: true,
                            list: *list,
                            value: Some(*value),
                            elem_llvm_ty,
                            index_kind,
                        });
                    }
                    IrInstr::BinOp {
                        result,
                        op,
                        lhs,
                        rhs,
                        ty,
                    } => {
                        let ty_s = llvm_type_complete(ty).unwrap_or_default();
                        let lhs_s = emitted_types.get(lhs).map(|s| s.as_str());
                        let same = matches!(op, BinOp::CmpEq | BinOp::CmpNe);
                        if matches!(lhs_s, Some("ptr") | None)
                            || !(matches!(ty_s.as_str(), "i64" | "double" | "float" | "i1")
                                || ty_s == "i8" && same)
                        {
                            body_ok = false;
                            break;
                        }
                        let is_fp = matches!(lhs_s, Some("double" | "float"));
                        if !is_fp {
                            if matches!(op, BinOp::Div | BinOp::Mod) {
                                let Some(d) = parse_lin_const(*rhs, consts) else {
                                    body_ok = false;
                                    break;
                                };
                                if d == 0 || d == -1 {
                                    body_ok = false;
                                    break;
                                }
                                if let Some(&la) = abs_env.get(lhs) {
                                    let mag = if *op == BinOp::Div {
                                        la / (d.unsigned_abs() as u128)
                                    } else {
                                        (d.unsigned_abs() as u128).saturating_sub(1)
                                    };
                                    abs_env.insert(*result, mag);
                                }
                            } else if *result == iv_next_id {
                                // Safely bounded by pre-loop `limit <= bound` and `iv_step <= bound`.
                                abs_env.insert(*result, (2 * bound) as u128);
                            } else if aux_next_ids.contains(result) {
                                abs_env.insert(*result, (2 * bound + 1) as u128);
                            } else if matches!(op, BinOp::Add | BinOp::Sub | BinOp::Mul)
                                && *ty == IrType::Scalar(DType::I64)
                            {
                                let mut get_abs = |v: ValueId| -> Option<u128> {
                                    if let Some(c) = parse_lin_const(v, consts) {
                                        return Some(c.unsigned_abs() as u128);
                                    }
                                    if let Some(&a) = abs_env.get(&v) {
                                        return Some(a);
                                    }
                                    if is_invariant(v) {
                                        if !bounded_inputs.contains(&v) {
                                            bounded_inputs.push(v);
                                        }
                                        return Some(bound as u128);
                                    }
                                    None
                                };
                                let (Some(la), Some(ra)) = (get_abs(*lhs), get_abs(*rhs)) else {
                                    body_ok = false;
                                    break;
                                };
                                let combined = match op {
                                    BinOp::Add | BinOp::Sub => la.saturating_add(ra),
                                    BinOp::Mul => la.saturating_mul(ra),
                                    _ => unreachable!(),
                                };
                                if combined > VERSIONED_ABS_MAX {
                                    *too_far = true;
                                    body_ok = false;
                                    break;
                                }
                                abs_env.insert(*result, combined);
                            }
                            match op {
                                BinOp::Add | BinOp::WrapAdd => {
                                    match (get_lin(*lhs, &lin_env), get_lin(*rhs, &lin_env)) {
                                        (
                                            Some(LinIdx::Linear {
                                                stride,
                                                offset: LinOperand::Const(0),
                                            }),
                                            Some(LinIdx::Invariant(inv)),
                                        )
                                        | (
                                            Some(LinIdx::Invariant(inv)),
                                            Some(LinIdx::Linear {
                                                stride,
                                                offset: LinOperand::Const(0),
                                            }),
                                        ) => {
                                            lin_env.insert(
                                                *result,
                                                LinIdx::Linear {
                                                    stride,
                                                    offset: inv,
                                                },
                                            );
                                        }
                                        _ => {}
                                    }
                                }
                                BinOp::Mul | BinOp::WrapMul => {
                                    match (get_lin(*lhs, &lin_env), get_lin(*rhs, &lin_env)) {
                                        (
                                            Some(LinIdx::Linear {
                                                stride: LinOperand::Const(1),
                                                offset: LinOperand::Const(0),
                                            }),
                                            Some(LinIdx::Invariant(s)),
                                        )
                                        | (
                                            Some(LinIdx::Invariant(s)),
                                            Some(LinIdx::Linear {
                                                stride: LinOperand::Const(1),
                                                offset: LinOperand::Const(0),
                                            }),
                                        ) => {
                                            lin_env.insert(
                                                *result,
                                                LinIdx::Linear {
                                                    stride: s,
                                                    offset: LinOperand::Const(0),
                                                },
                                            );
                                        }
                                        _ => {}
                                    }
                                }
                                _ => {}
                            }
                        } else if *op == BinOp::Pow {
                            body_ok = false;
                            break;
                        }
                    }
                    _ => {
                        body_ok = false;
                        break;
                    }
                }
            }
            if !body_ok {
                break;
            }
        }

        if !body_ok || accesses.is_empty() {
            continue;
        }

        out.insert(
            preheader_id,
            VersionedLoopPlan {
                preheader_id,
                header_id: hdr.id,
                body_id: *body_id,
                exit_id: *exit_id,
                limit_id,
                start_id: pre_args[iv_param_idx],
                inclusive,
                iv_step,
                iv_next_id,
                wrap_add_iv_next,
                lists: list_set,
                accesses,
                bound,
                bounded_inputs,
                has_list_set,
                diamond,
                aux_lag,
                aux_accum,
                gc_edge_exit,
            },
        );
    }
    out
}

#[allow(clippy::too_many_arguments)]
pub(super) fn emit_diamond_speculative_arm(
    arm: &crate::ir::IrBlock,
    arm_args: &[ValueId],
    even_div: Option<(ValueId, i64, u32)>,
    tag: &str,
    consts: &HashMap<ValueId, String>,
    func: &IrFunction,
    emitted_types: &HashMap<ValueId, String>,
    gep_counter: &mut u32,
    out: &mut String,
) -> Result<(String, HashMap<ValueId, String>), CodegenError> {
    let mut local_vals: HashMap<ValueId, String> = HashMap::new();
    let mut ov_acc = "false".to_owned();
    let resolve = |v: ValueId, locals: &HashMap<ValueId, String>| -> String {
        if let Some(s) = locals.get(&v) {
            s.clone()
        } else {
            llvm_val(v, consts, func)
        }
    };
    let append_ov = |out: &mut String,
                     gep: &mut u32,
                     ov_acc: &mut String,
                     obit: String|
     -> Result<(), CodegenError> {
        if *ov_acc == "false" {
            *ov_acc = obit;
        } else {
            *gep += 1;
            let next_ov = format!("%dmov_{}", *gep);
            writeln!(out, "  {next_ov} = or i1 {ov_acc}, {obit}")?;
            *ov_acc = next_ov;
        }
        Ok(())
    };

    let body = &arm.instrs[..arm.instrs.len() - 1];
    let mut idx = 0usize;
    while idx < body.len() {
        let instr = &body[idx];
        match instr {
            IrInstr::ConstInt { .. } | IrInstr::ConstBool { .. } | IrInstr::ConstFloat { .. } => {}
            IrInstr::BinOp {
                result,
                op,
                lhs,
                rhs,
                ty,
            } => {
                let ty_s = emitted_types
                    .get(lhs)
                    .cloned()
                    .or_else(|| llvm_type_complete(ty).ok())
                    .unwrap_or_else(|| "i64".to_owned());
                let lv = resolve(*lhs, &local_vals);
                let rv = resolve(*rhs, &local_vals);
                let is_fp = ty_s == "double" || ty_s == "float";
                let dst = format!("%dm_{}_{}", tag, result.0);

                let const_mul_arg =
                    if !is_fp && *op == BinOp::Mul && *ty == IrType::Scalar(DType::I64) {
                        if let Some(c) = parse_lin_const(*lhs, consts).filter(|&c| c >= 2) {
                            Some((*rhs, rv.clone(), c))
                        } else {
                            parse_lin_const(*rhs, consts)
                                .filter(|&c| c >= 2)
                                .map(|c| (*lhs, lv.clone(), c))
                        }
                    } else {
                        None
                    };

                if let Some((_xid, x_s, c)) = const_mul_arg {
                    let mul_lo = i64::MIN / c;
                    let mul_hi = i64::MAX / c;
                    let span = (mul_hi as i128 - mul_lo as i128) as u64;

                    let fused_next = if idx + 1 < body.len() {
                        match &body[idx + 1] {
                            IrInstr::BinOp {
                                result: r2,
                                op: op2 @ (BinOp::Add | BinOp::Sub),
                                lhs: l2,
                                rhs: r2_rhs,
                                ty: IrType::Scalar(DType::I64),
                            } => {
                                let uses_after = body[idx + 2..]
                                    .iter()
                                    .any(|bi| bi.operands().contains(result))
                                    || arm_args.contains(result);
                                if !uses_after {
                                    let off_opt = if *l2 == *result {
                                        parse_lin_const(*r2_rhs, consts).map(|k| {
                                            if *op2 == BinOp::Add {
                                                k as i128
                                            } else {
                                                -(k as i128)
                                            }
                                        })
                                    } else if *op2 == BinOp::Add && *r2_rhs == *result {
                                        parse_lin_const(*l2, consts).map(|k| k as i128)
                                    } else {
                                        None
                                    };
                                    off_opt.and_then(|off| {
                                        let lo_ok = (c as i128) * (mul_lo as i128) + off
                                            >= i64::MIN as i128;
                                        let hi_ok = (c as i128) * (mul_hi as i128) + off
                                            <= i64::MAX as i128;
                                        if lo_ok && hi_ok {
                                            Some((*r2, off as i64))
                                        } else {
                                            None
                                        }
                                    })
                                } else {
                                    None
                                }
                            }
                            _ => None,
                        }
                    } else {
                        None
                    };

                    *gep_counter += 1;
                    let n = *gep_counter;
                    let rng = format!("%dmrng_{n}");
                    let obit = format!("%dmo_{n}");
                    writeln!(out, "  {rng} = sub i64 {x_s}, {mul_lo}")?;
                    writeln!(out, "  {obit} = icmp ugt i64 {rng}, {span}")?;
                    append_ov(out, gep_counter, &mut ov_acc, obit)?;
                    writeln!(out, "  {dst} = mul i64 {x_s}, {c}")?;
                    local_vals.insert(*result, dst.clone());
                    if let Some((r2, off)) = fused_next {
                        let dst2 = format!("%dm_{}_{}", tag, r2.0);
                        writeln!(out, "  {dst2} = add i64 {dst}, {off}")?;
                        local_vals.insert(r2, dst2);
                        idx += 2;
                        continue;
                    }
                } else if !is_fp
                    && matches!(op, BinOp::Add | BinOp::Sub | BinOp::Mul)
                    && matches!(ty, IrType::Scalar(DType::I64 | DType::I32))
                {
                    let intr = match op {
                        BinOp::Add => "sadd",
                        BinOp::Sub => "ssub",
                        BinOp::Mul => "smul",
                        _ => unreachable!(),
                    };
                    *gep_counter += 1;
                    let n = *gep_counter;
                    let pair = format!("%dmp_{n}");
                    let obit = format!("%dmo_{n}");
                    writeln!(
                        out,
                        "  {pair} = call {{ {ty_s}, i1 }} @llvm.{intr}.with.overflow.{ty_s}({ty_s} {lv}, {ty_s} {rv})"
                    )?;
                    writeln!(out, "  {dst} = extractvalue {{ {ty_s}, i1 }} {pair}, 0")?;
                    writeln!(out, "  {obit} = extractvalue {{ {ty_s}, i1 }} {pair}, 1")?;
                    append_ov(out, gep_counter, &mut ov_acc, obit)?;
                } else {
                    let div_expr =
                        if !is_fp && *op == BinOp::Div && *ty == IrType::Scalar(DType::I64) {
                            if let Some((ex, ek, sh)) = even_div {
                                if *lhs == ex && parse_lin_const(*rhs, consts) == Some(ek) {
                                    Some(format!("ashr i64 {lv}, {sh}"))
                                } else {
                                    None
                                }
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                    let expr = if let Some(de) = div_expr {
                        de
                    } else {
                        match (op, is_fp) {
                            (BinOp::Add | BinOp::WrapAdd, false) => {
                                format!("add {ty_s} {lv}, {rv}")
                            }
                            (BinOp::Sub | BinOp::WrapSub, false) => {
                                format!("sub {ty_s} {lv}, {rv}")
                            }
                            (BinOp::Mul | BinOp::WrapMul, false) => {
                                format!("mul {ty_s} {lv}, {rv}")
                            }
                            (BinOp::Div, false) => format!("sdiv {ty_s} {lv}, {rv}"),
                            (BinOp::Mod, false) => format!("srem {ty_s} {lv}, {rv}"),
                            (BinOp::Add, true) => format!("fadd {ty_s} {lv}, {rv}"),
                            (BinOp::Sub, true) => format!("fsub {ty_s} {lv}, {rv}"),
                            (BinOp::Mul, true) => format!("fmul {ty_s} {lv}, {rv}"),
                            (BinOp::Div, true) => format!("fdiv {ty_s} {lv}, {rv}"),
                            (BinOp::Mod, true) => format!("frem {ty_s} {lv}, {rv}"),
                            (BinOp::BitAnd, false) => format!("and {ty_s} {lv}, {rv}"),
                            (BinOp::BitOr, false) => format!("or {ty_s} {lv}, {rv}"),
                            (BinOp::BitXor, false) => format!("xor {ty_s} {lv}, {rv}"),
                            (BinOp::Shl, false) => format!("shl {ty_s} {lv}, {rv}"),
                            (BinOp::Shr, false) => format!("ashr {ty_s} {lv}, {rv}"),
                            (BinOp::CmpEq, false) => format!("icmp eq {ty_s} {lv}, {rv}"),
                            (BinOp::CmpNe, false) => format!("icmp ne {ty_s} {lv}, {rv}"),
                            (BinOp::CmpLt, false) => format!("icmp slt {ty_s} {lv}, {rv}"),
                            (BinOp::CmpLe, false) => format!("icmp sle {ty_s} {lv}, {rv}"),
                            (BinOp::CmpGt, false) => format!("icmp sgt {ty_s} {lv}, {rv}"),
                            (BinOp::CmpGe, false) => format!("icmp sge {ty_s} {lv}, {rv}"),
                            (BinOp::CmpEq, true) => format!("fcmp oeq {ty_s} {lv}, {rv}"),
                            (BinOp::CmpNe, true) => format!("fcmp une {ty_s} {lv}, {rv}"),
                            (BinOp::CmpLt, true) => format!("fcmp olt {ty_s} {lv}, {rv}"),
                            (BinOp::CmpLe, true) => format!("fcmp ole {ty_s} {lv}, {rv}"),
                            (BinOp::CmpGt, true) => format!("fcmp ogt {ty_s} {lv}, {rv}"),
                            (BinOp::CmpGe, true) => format!("fcmp oge {ty_s} {lv}, {rv}"),
                            _ => {
                                return Err(CodegenError::Unsupported {
                                    backend: "llvm".into(),
                                    detail: format!(
                                        "unsupported optimized operation {op:?} for {ty_s}"
                                    ),
                                })
                            }
                        }
                    };
                    writeln!(out, "  {dst} = {expr}")?;
                }
                local_vals.insert(*result, dst);
            }
            _ => {}
        }
        idx += 1;
    }
    Ok((ov_acc, local_vals))
}

/// `dst = operand to to_ty`, for the numbers that the rewritten loops know.
fn emit_scalar_cast(
    out: &mut String,
    dst: &str,
    from_ty: &IrType,
    from_s: &str,
    to_ty: &IrType,
    operand: &str,
) -> Result<(), CodegenError> {
    let to_s = llvm_type_complete(to_ty)?;
    let from_float = matches!(from_s, "float" | "double");
    let to_float = matches!(to_s.as_str(), "float" | "double");
    let unsigned = matches!(
        from_ty,
        IrType::Scalar(DType::Bool | DType::U8 | DType::U32 | DType::U64 | DType::USize)
    );
    let op = if from_s == to_s {
        "bitcast"
    } else if from_float && !to_float {
        writeln!(
            out,
            "  {dst} = call {to_s} @llvm.fptosi.sat.{to_s}.{from_s}({from_s} {operand})"
        )?;
        return Ok(());
    } else if from_float {
        if from_s == "float" {
            "fpext"
        } else {
            "fptrunc"
        }
    } else if to_float {
        if unsigned {
            "uitofp"
        } else {
            "sitofp"
        }
    } else if bit_width(from_s) > bit_width(&to_s) {
        "trunc"
    } else if unsigned {
        "zext"
    } else {
        "sext"
    };
    writeln!(out, "  {dst} = {op} {from_s} {operand} to {to_s}")?;
    Ok(())
}

/// How a list keeps an element that is a plain number: the kind, and the type.
fn list_number(ty: &IrType) -> Option<(u8, &'static str)> {
    match ty {
        IrType::Scalar(DType::I64) => Some((1, "i64")),
        IrType::Scalar(DType::F64) => Some((2, "double")),
        IrType::Scalar(DType::U8) => Some((3, "i8")),
        _ => None,
    }
}

/// What a counted loop uses to look into lists and what needs no look at every pass: numbers
/// that go up or down evenly with the counter are good in between if they are good at the
/// first and at the last pass, and no byte is too large for a list of 256.
#[derive(Default)]
pub(super) struct StraightIndexes {
    /// Results of `+`, `-` and `*` that go evenly, in the order of the loop.
    steps: Vec<ValueId>,
    /// What they are made of besides the counter and constants.
    inputs: Vec<ValueId>,
    /// Numbers that were a byte.
    bytes: HashSet<ValueId>,
}

/// The largest input, and the farthest count, for which the numbers of `StraightIndexes` are
/// formed without a check.
const STRAIGHT_INPUT_MAX: i64 = 1 << 40;

fn plain_op(op: &BinOp) -> &'static str {
    match op {
        BinOp::Add => "add",
        BinOp::Sub => "sub",
        _ => "mul",
    }
}

fn straight_indexes(
    func: &IrFunction,
    body: &crate::ir::IrBlock,
    counter: ValueId,
    consts: &HashMap<ValueId, String>,
    is_invariant: impl Fn(ValueId) -> bool,
) -> StraightIndexes {
    let mut found = StraightIndexes::default();
    // The largest size of each, and whether the counter is in it.
    let mut sizes: HashMap<ValueId, (u128, bool)> = HashMap::new();
    sizes.insert(counter, (STRAIGHT_INPUT_MAX as u128, true));
    let mut made_of: HashMap<ValueId, Vec<ValueId>> = HashMap::new();
    let mut wanted: Vec<ValueId> = Vec::new();
    for ins in &body.instrs {
        match ins {
            IrInstr::Cast {
                result,
                from_ty: IrType::Scalar(DType::U8),
                to_ty: IrType::Scalar(DType::I64),
                ..
            } => {
                found.bytes.insert(*result);
            }
            IrInstr::BinOp {
                result,
                op: op @ (BinOp::Add | BinOp::Sub | BinOp::Mul),
                lhs,
                rhs,
                ty: IrType::Scalar(DType::I64),
            } => {
                let size = |v: ValueId| {
                    if let Some(c) = parse_lin_const(v, consts) {
                        Some((c.unsigned_abs() as u128, false))
                    } else if let Some(&known) = sizes.get(&v) {
                        Some(known)
                    } else if is_invariant(v)
                        && func.value_type(v) == Some(&IrType::Scalar(DType::I64))
                    {
                        Some((STRAIGHT_INPUT_MAX as u128, false))
                    } else {
                        None
                    }
                };
                let (Some((l, l_counts)), Some((r, r_counts))) = (size(*lhs), size(*rhs)) else {
                    continue;
                };
                let (size, even) = match op {
                    BinOp::Mul => (l.saturating_mul(r), !(l_counts && r_counts)),
                    _ => (l.saturating_add(r), true),
                };
                if even && size <= VERSIONED_ABS_MAX {
                    sizes.insert(*result, (size, l_counts || r_counts));
                    made_of.insert(*result, vec![*lhs, *rhs]);
                }
            }
            IrInstr::ListGet { index, .. } => wanted.push(*index),
            _ => {}
        }
    }
    let mut used: HashSet<ValueId> = HashSet::new();
    while let Some(v) = wanted.pop() {
        if !used.insert(v) {
            continue;
        }
        if let Some(parts) = made_of.get(&v) {
            wanted.extend(parts);
        } else if v != counter
            && !consts.contains_key(&v)
            && is_invariant(v)
            && !found.inputs.contains(&v)
        {
            found.inputs.push(v);
        }
    }
    found.steps = body
        .instrs
        .iter()
        .filter_map(|ins| ins.result())
        .filter(|r| used.contains(r) && made_of.contains_key(r))
        .collect();
    found
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CountedPushKind {
    I64,
    F64,
    U8,
}

pub(super) struct CountedPushLoopPlan {
    pub(super) preheader_id: BlockId,
    pub(super) header_id: BlockId,
    pub(super) body_id: BlockId,
    pub(super) exit_id: BlockId,
    pub(super) iv_param_idx: usize,
    pub(super) iv_id: ValueId,
    pub(super) iv_next_id: ValueId,
    pub(super) start_id: ValueId,
    pub(super) limit_id: ValueId,
    pub(super) inclusive: bool,
    pub(super) list_id: ValueId,
    pub(super) push_kind: CountedPushKind,
    /// Lists that the loop reads, with the kind of their elements.
    pub(super) lists_read: Vec<(ValueId, u8)>,
    pub(super) straight: StraightIndexes,
    pub(super) varying_params: Vec<usize>,
    pub(super) pre_args: Vec<ValueId>,
    pub(super) back_args: Vec<ValueId>,
    pub(super) exit_args: Vec<ValueId>,
    pub(super) body_locs: Vec<i64>,
    pub(super) gc_edge_exit: Option<GcEdgeExit>,
}

/// Find single-block counted `while` loops that push one `i64`/`f64`/`u8` value
/// per iteration with step `+1` on `iv` (plus optional scalar recurrences such as
/// PRNG state, and reads of lists that cannot be the one that grows), so preheader dispatch can reserve exact capacity once via
/// `@iris_list_reserve_push_fast` and execute a flat indexed LLVM store loop.
#[allow(clippy::too_many_arguments)]
pub(super) fn find_counted_push_loops(
    func: &IrFunction,
    consts: &HashMap<ValueId, String>,
    emitted_types: &HashMap<ValueId, String>,
    cfg_preds: &HashMap<BlockId, Vec<BlockId>>,
    phi_casts: &HashMap<(BlockId, usize, BlockId), String>,
    reachable: &HashSet<BlockId>,
    panic_blocks: &HashSet<BlockId>,
    versioned_loops: &HashMap<BlockId, VersionedLoopPlan>,
    module: &IrModule,
) -> HashMap<BlockId, CountedPushLoopPlan> {
    let mut plans = HashMap::new();
    let block_map: HashMap<BlockId, &crate::ir::IrBlock> =
        func.blocks().iter().map(|b| (b.id, b)).collect();
    let mut use_blocks: HashMap<ValueId, HashSet<BlockId>> = HashMap::new();
    // Lists made here, and those that came in: no two of them are the same.
    let mut made_here: HashSet<ValueId> = HashSet::new();
    for b in func.blocks() {
        for instr in &b.instrs {
            for op in instr.operands() {
                use_blocks.entry(op).or_default().insert(b.id);
            }
            if let IrInstr::ListNew { result, .. } = instr {
                made_here.insert(*result);
            }
        }
    }
    let came_in: HashSet<ValueId> = func.blocks()[0].params.iter().map(|p| p.id).collect();
    let never_the_same = |a: ValueId, b: ValueId| {
        a != b
            && ((made_here.contains(&a) && (made_here.contains(&b) || came_in.contains(&b)))
                || (came_in.contains(&a) && made_here.contains(&b)))
    };

    for pre_blk in func.blocks() {
        if panic_blocks.contains(&pre_blk.id)
            || !reachable.contains(&pre_blk.id)
            || versioned_loops.contains_key(&pre_blk.id)
        {
            continue;
        }
        let Some(IrInstr::Br {
            target: hdr_id,
            args: pre_args,
        }) = pre_blk.instrs.last()
        else {
            continue;
        };
        if *hdr_id == pre_blk.id || panic_blocks.contains(hdr_id) || !reachable.contains(hdr_id) {
            continue;
        }
        let Some(hdr_blk) = block_map.get(hdr_id).copied() else {
            continue;
        };
        if hdr_blk.params.is_empty() || pre_args.len() != hdr_blk.params.len() {
            continue;
        }
        let Some(hdr_preds) = cfg_preds.get(hdr_id) else {
            continue;
        };
        if hdr_preds.len() != 2 {
            continue;
        }
        let Some(IrInstr::CondBr {
            cond,
            then_block: body_id,
            then_args,
            else_block: raw_exit_id,
            else_args,
        }) = hdr_blk.instrs.last()
        else {
            continue;
        };
        if !then_args.is_empty()
            || *body_id == *hdr_id
            || *body_id == pre_blk.id
            || *raw_exit_id == *hdr_id
            || *raw_exit_id == *body_id
            || panic_blocks.contains(body_id)
            || panic_blocks.contains(raw_exit_id)
            || !reachable.contains(body_id)
            || !reachable.contains(raw_exit_id)
        {
            continue;
        }
        let Some(body_blk) = block_map.get(body_id).copied() else {
            continue;
        };
        if !body_blk.params.is_empty()
            || cfg_preds
                .get(body_id)
                .is_none_or(|p| p.as_slice() != [*hdr_id])
        {
            continue;
        }
        if !hdr_preds.contains(&pre_blk.id) || !hdr_preds.contains(body_id) {
            continue;
        }

        // Verify header only contains pure constant/compare instructions.
        if !hdr_blk.instrs[..hdr_blk.instrs.len() - 1]
            .iter()
            .all(|ins| {
                matches!(
                    ins,
                    IrInstr::ConstInt { .. }
                        | IrInstr::ConstFloat { .. }
                        | IrInstr::ConstBool { .. }
                        | IrInstr::BinOp {
                            op: BinOp::CmpLt | BinOp::CmpLe,
                            ..
                        }
                ) && !needs_regular_code(func, consts, ins)
            })
        {
            continue;
        }
        let Some((cmp_op, iv_id, limit_id)) = hdr_blk.instrs[..hdr_blk.instrs.len() - 1]
            .iter()
            .find_map(|ins| match ins {
                IrInstr::BinOp {
                    result,
                    op: op @ (BinOp::CmpLt | BinOp::CmpLe),
                    lhs,
                    rhs,
                    ..
                } if result == cond => Some((*op, *lhs, *rhs)),
                _ => None,
            })
        else {
            continue;
        };
        let Some(iv_param_idx) = hdr_blk.params.iter().position(|p| p.id == iv_id) else {
            continue;
        };
        if hdr_blk.params[iv_param_idx].ty != IrType::Scalar(DType::I64)
            || (!consts.contains_key(&limit_id)
                && emitted_types.get(&limit_id).map(|s| s.as_str()) != Some("i64"))
        {
            continue;
        }
        let inclusive = cmp_op == BinOp::CmpLe;

        // Collect values defined inside the loop (header + body) so invariants
        // and escape safety are trivial to check.
        let mut hdr_def_ids: HashSet<ValueId> = hdr_blk.params.iter().map(|p| p.id).collect();
        for ins in &hdr_blk.instrs {
            if let Some(r) = instr_result_id(ins) {
                hdr_def_ids.insert(r);
            }
        }
        let mut body_def_ids: HashSet<ValueId> = HashSet::new();
        for ins in &body_blk.instrs {
            if let Some(r) = instr_result_id(ins) {
                body_def_ids.insert(r);
            }
        }
        let is_invariant =
            |v: ValueId| -> bool { !hdr_def_ids.contains(&v) && !body_def_ids.contains(&v) };
        if !is_invariant(limit_id) {
            continue;
        }

        // Verify body backedge & classify scalar header params (no phi casts, no ptrs varying).
        let Some(IrInstr::Br {
            target: back_target,
            args: back_args,
        }) = body_blk.instrs.last()
        else {
            continue;
        };
        if *back_target != *hdr_id || back_args.len() != hdr_blk.params.len() {
            continue;
        }
        let mut varying_params = Vec::new();
        let mut params_ok = true;
        for (pi, p) in hdr_blk.params.iter().enumerate() {
            if phi_casts.contains_key(&(*hdr_id, pi, pre_blk.id))
                || phi_casts.contains_key(&(*hdr_id, pi, *body_id))
            {
                params_ok = false;
                break;
            }
            if back_args[pi] != p.id {
                if !matches!(p.ty, IrType::Scalar(DType::I64 | DType::F64 | DType::Bool)) {
                    params_ok = false;
                    break;
                }
                varying_params.push(pi);
            }
        }
        if !params_ok || !varying_params.contains(&iv_param_idx) {
            continue;
        }

        // Inspect body: scalar ConstInt/ConstFloat/ConstBool, pure scalar BinOp,
        // one invariant-list ListPush(i64|f64), and one +1 iv step.
        let mut push_info: Option<(ValueId, CountedPushKind)> = None;
        let mut lists_read: Vec<(ValueId, u8)> = Vec::new();
        let mut step_result: Option<ValueId> = None;
        let mut body_ok = true;
        for ins in &body_blk.instrs[..body_blk.instrs.len() - 1] {
            match ins {
                IrInstr::ConstInt { .. }
                | IrInstr::ConstFloat { .. }
                | IrInstr::ConstBool { .. } => {}
                IrInstr::Cast { from_ty, to_ty, .. }
                    if matches!((from_ty, to_ty), (IrType::Scalar(_), IrType::Scalar(_)))
                        && !needs_regular_code(func, consts, ins) => {}
                IrInstr::ListGet {
                    list,
                    index,
                    elem_ty,
                    ..
                } if is_invariant(*list)
                    && emitted_types.get(list).map(|s| s.as_str()) == Some("ptr")
                    && list_number(elem_ty).is_some()
                    && (consts.contains_key(index)
                        || emitted_types.get(index).map(|s| s.as_str()) == Some("i64")) =>
                {
                    let read = (*list, list_number(elem_ty).map_or(0, |n| n.0));
                    if !lists_read.contains(&read) {
                        lists_read.push(read);
                    }
                }
                IrInstr::ListPush { list, value } => {
                    if push_info.is_some() || !is_invariant(*list) {
                        body_ok = false;
                        break;
                    }
                    let inferred_val = inferred_value_type(func, *value, func.value_type(*value));
                    let kind = match inferred_val {
                        Some(IrType::Scalar(DType::I64))
                            if consts.contains_key(value)
                                || emitted_types.get(value).map(|s| s.as_str()) == Some("i64") =>
                        {
                            CountedPushKind::I64
                        }
                        Some(IrType::Scalar(DType::F64))
                            if consts.contains_key(value)
                                || emitted_types.get(value).map(|s| s.as_str())
                                    == Some("double") =>
                        {
                            CountedPushKind::F64
                        }
                        Some(IrType::Scalar(DType::U8))
                            if consts.contains_key(value)
                                || emitted_types.get(value).map(|s| s.as_str()) == Some("i8") =>
                        {
                            CountedPushKind::U8
                        }
                        _ => {
                            body_ok = false;
                            break;
                        }
                    };
                    if let Some(IrType::List(inner)) = func.value_type(*list) {
                        let expected_elem = match kind {
                            CountedPushKind::I64 => IrType::Scalar(DType::I64),
                            CountedPushKind::F64 => IrType::Scalar(DType::F64),
                            CountedPushKind::U8 => IrType::Scalar(DType::U8),
                        };
                        if **inner != expected_elem && **inner != IrType::Infer {
                            body_ok = false;
                            break;
                        }
                    }
                    push_info = Some((*list, kind));
                }
                IrInstr::BinOp {
                    result,
                    op,
                    lhs,
                    rhs,
                    ty,
                } => {
                    let ty_s = llvm_type_complete(ty).unwrap_or_default();
                    let lhs_s = emitted_types.get(lhs).map(|s| s.as_str());
                    if needs_regular_code(func, consts, ins)
                        || matches!(lhs_s, Some("ptr") | None)
                        || !matches!(ty_s.as_str(), "i64" | "i32" | "double" | "float" | "i1")
                    {
                        body_ok = false;
                        break;
                    }
                    if matches!(op, BinOp::Add | BinOp::WrapAdd)
                        && *ty == IrType::Scalar(DType::I64)
                    {
                        let is_iv_plus_one = (*lhs == iv_id
                            && parse_lin_const(*rhs, consts) == Some(1))
                            || (*rhs == iv_id && parse_lin_const(*lhs, consts) == Some(1));
                        if is_iv_plus_one {
                            if step_result.is_some() {
                                body_ok = false;
                                break;
                            }
                            step_result = Some(*result);
                        }
                    }
                }
                _ => {
                    body_ok = false;
                    break;
                }
            }
        }
        if !body_ok {
            continue;
        }
        let (Some((list_id, push_kind)), Some(iv_next_id)) = (push_info, step_result) else {
            continue;
        };
        if back_args[iv_param_idx] != iv_next_id
            || !lists_read.iter().all(|&(l, _)| never_the_same(l, list_id))
        {
            continue;
        }

        // Check exit block (including optional gc_edge release block).
        let Some(raw_exit_blk) = block_map.get(raw_exit_id).copied() else {
            continue;
        };
        let gc_edge_exit = if else_args.is_empty()
            && raw_exit_blk.params.is_empty()
            && raw_exit_blk
                .instrs
                .iter()
                .any(|ins| matches!(ins, IrInstr::Release { .. }))
            && raw_exit_blk.instrs[..raw_exit_blk.instrs.len().saturating_sub(1)]
                .iter()
                .all(|ins| matches!(ins, IrInstr::Release { .. }))
        {
            if let Some(IrInstr::Br {
                target: real_exit_id,
                args: br_args,
            }) = raw_exit_blk.instrs.last()
            {
                let mut rels = Vec::new();
                let mut ok = *real_exit_id != *hdr_id
                    && *real_exit_id != *body_id
                    && *real_exit_id != *raw_exit_id
                    && reachable.contains(real_exit_id)
                    && !panic_blocks.contains(real_exit_id);
                for ins in &raw_exit_blk.instrs[..raw_exit_blk.instrs.len() - 1] {
                    if let IrInstr::Release { ptr, ty } = ins {
                        if !is_invariant(*ptr) && !hdr_blk.params.iter().any(|p| p.id == *ptr) {
                            ok = false;
                            break;
                        }
                        if let Some(kind) = runtime_rc_kind_for_type(ty) {
                            rels.push((*ptr, kind));
                        } else {
                            ok = false;
                            break;
                        }
                    }
                }
                if ok {
                    Some(GcEdgeExit {
                        real_exit_id: *real_exit_id,
                        releases: rels,
                        br_args: br_args.clone(),
                    })
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        // No value defined in hdr_blk or body_blk may be directly used outside
        // {hdr_blk, body_blk} (and the gc_edge release block if present).
        let allowed_ext_exit = gc_edge_exit.as_ref().map(|_| *raw_exit_id);
        let loop_escape = hdr_def_ids.iter().chain(body_def_ids.iter()).any(|v| {
            !consts.contains_key(v)
                && use_blocks.get(v).is_some_and(|bs| {
                    bs.iter().any(|ub| {
                        *ub != *hdr_id && *ub != *body_id && Some(*ub) != allowed_ext_exit
                    })
                })
        });
        if loop_escape {
            continue;
        }

        let target_exit_id = gc_edge_exit
            .as_ref()
            .map_or(*raw_exit_id, |g| g.real_exit_id);
        let source_pred_id = if gc_edge_exit.is_some() {
            *raw_exit_id
        } else {
            *hdr_id
        };
        let check_exit_args = gc_edge_exit
            .as_ref()
            .map_or(else_args.as_slice(), |g| g.br_args.as_slice());
        let Some(target_exit_blk) = block_map.get(&target_exit_id).copied() else {
            continue;
        };
        if target_exit_blk.params.len() != check_exit_args.len() {
            continue;
        }
        let exit_args_ok = check_exit_args.iter().enumerate().all(|(i, &av)| {
            if phi_casts.contains_key(&(target_exit_id, i, source_pred_id)) {
                return false;
            }
            if av == iv_id {
                target_exit_blk.params[i].ty == IrType::Scalar(DType::I64)
            } else {
                hdr_blk.params.iter().any(|p| p.id == av) || is_invariant(av)
            }
        });
        if !exit_args_ok {
            continue;
        }

        let body_locs: Vec<i64> = (0..body_blk.instrs.len())
            .map(|ii| {
                module
                    .source
                    .as_deref()
                    .and_then(|src| {
                        func.error_span(body_blk.id.0, ii)
                            .and_then(|byte| src.locate(byte))
                    })
                    .map(|(f, l, c)| pack_location(f, l, c))
                    .unwrap_or(0)
            })
            .collect();

        plans.insert(
            pre_blk.id,
            CountedPushLoopPlan {
                preheader_id: pre_blk.id,
                header_id: *hdr_id,
                body_id: *body_id,
                exit_id: *raw_exit_id,
                iv_param_idx,
                iv_id,
                iv_next_id,
                start_id: pre_args[iv_param_idx],
                limit_id,
                inclusive,
                list_id,
                push_kind,
                lists_read,
                straight: straight_indexes(func, body_blk, iv_id, consts, is_invariant),
                varying_params,
                pre_args: pre_args.clone(),
                back_args: back_args.clone(),
                exit_args: else_args.clone(),
                body_locs,
                gc_edge_exit,
            },
        );
    }

    plans
}

pub(super) fn emit_counted_push_loop(
    plan: &CountedPushLoopPlan,
    raw_list_ctx: Option<&RawListWorkerCtx<'_>>,
    consts: &HashMap<ValueId, String>,
    emitted_types: &HashMap<ValueId, String>,
    func: &IrFunction,
    gep_counter: &mut u32,
    out: &mut String,
) -> Result<(), CodegenError> {
    let hid = plan.header_id.0;
    let hdr_lbl = block_label_by_id(func.blocks(), plan.header_id);
    let fast_lbl = format!("cpush_fast_{hid}");
    let slow_lbl = format!("cpush_slow_{hid}");
    let pre_lbl = format!("cpush_pre_{hid}");
    let cp_hdr_lbl = format!("cpush_hdr_{hid}");
    let cp_body_lbl = format!("cpush_body_{hid}");
    let cp_done_lbl = format!("cpush_done_{hid}");
    let val = |v: ValueId| llvm_val(v, consts, func);
    let mut next_id = || {
        *gep_counter += 1;
        *gep_counter
    };

    let Some(hdr_blk) = func.blocks().iter().find(|b| b.id == plan.header_id) else {
        return Ok(());
    };
    let Some(body_blk) = func.blocks().iter().find(|b| b.id == plan.body_id) else {
        return Ok(());
    };

    let start_s = val(plan.start_id);
    let limit_s = val(plan.limit_id);
    let list_s = val(plan.list_id);

    let g_s0 = format!("%cpg0_{}", next_id());
    let g_sl = format!("%cpgsl_{}", next_id());
    let g_lm = format!("%cpglm_{}", next_id());
    let g_01 = format!("%cpg01_{}", next_id());
    let guard = format!("%cpg_{}", next_id());
    let cmp_pred = if plan.inclusive { "sle" } else { "slt" };
    writeln!(out, "  {g_s0} = icmp sge i64 {start_s}, 0")?;
    writeln!(out, "  {g_sl} = icmp {cmp_pred} i64 {start_s}, {limit_s}")?;
    writeln!(
        out,
        "  {g_lm} = icmp sle i64 {limit_s}, {STRAIGHT_INPUT_MAX}"
    )?;
    writeln!(out, "  {g_01} = and i1 {g_s0}, {g_sl}")?;
    writeln!(out, "  {guard} = and i1 {g_01}, {g_lm}")?;
    writeln!(
        out,
        "  br i1 {guard}, label %{fast_lbl}, label %{slow_lbl}, !prof !90008"
    )?;

    writeln!(out, "{fast_lbl}:")?;
    // The lists it reads do not change meanwhile: one look at each is enough.
    let mut read_from: HashMap<ValueId, (String, String)> = HashMap::new();
    for &(list, kind) in &plan.lists_read {
        if raw_list_ctx.is_some_and(|ctx| list == ctx.list_vid) {
            read_from.insert(list, ("%__raw_data".to_owned(), "%__raw_len".to_owned()));
            continue;
        }
        let ptr = val(list);
        let id = next_id();
        writeln!(out, "  %cprn_{id} = icmp ne ptr {ptr}, null")?;
        writeln!(
            out,
            "  br i1 %cprn_{id}, label %cpush_there_{id}, label %{slow_lbl}, !prof !90008"
        )?;
        writeln!(out, "cpush_there_{id}:")?;
        for (name, offset, ty, align) in [
            ("kind", 40, "i8", 1),
            ("len", 8, "i64", 8),
            ("data", 32, "ptr", 8),
        ] {
            writeln!(
                out,
                "  %cpr{name}p_{id} = getelementptr inbounds i8, ptr {ptr}, i64 {offset}"
            )?;
            writeln!(
                out,
                "  %cpr{name}_{id} = load {ty}, ptr %cpr{name}p_{id}, align {align}, !tbaa !90004"
            )?;
        }
        writeln!(out, "  %cprk_{id} = icmp eq i8 %cprkind_{id}, {kind}")?;
        writeln!(
            out,
            "  br i1 %cprk_{id}, label %cpush_plain_{id}, label %{slow_lbl}, !prof !90008"
        )?;
        writeln!(out, "cpush_plain_{id}:")?;
        read_from.insert(list, (format!("%cprdata_{id}"), format!("%cprlen_{id}")));
    }
    let diff = format!("%cpdiff_{}", next_id());
    writeln!(out, "  {diff} = sub nsw i64 {limit_s}, {start_s}")?;
    let count = if plan.inclusive {
        let cnt = format!("%cpcnt_{}", next_id());
        writeln!(out, "  {cnt} = add nsw i64 {diff}, 1")?;
        cnt
    } else {
        diff
    };
    // One look at the first and the last place of every index that goes evenly.
    let straight = &plan.straight;
    let steps: HashSet<ValueId> = straight.steps.iter().copied().collect();
    let even = |v: ValueId| -> bool {
        steps.contains(&v)
            || v == plan.iv_id
            || straight.inputs.contains(&v)
            || parse_lin_const(v, consts).is_some()
    };
    let ends: Vec<(&ValueId, &ValueId)> = body_blk
        .instrs
        .iter()
        .filter_map(|ins| match ins {
            IrInstr::ListGet { list, index, .. } if even(*index) => Some((list, index)),
            _ => None,
        })
        .collect();
    if !ends.is_empty() {
        let mut all_good = "true".to_owned();
        let mut and = |out: &mut String, good: String, id: u32| -> Result<(), CodegenError> {
            let both = format!("%cpend_all_{id}");
            writeln!(out, "  {both} = and i1 {all_good}, {good}")?;
            all_good = both;
            Ok(())
        };
        for &input in &straight.inputs {
            let id = next_id();
            writeln!(
                out,
                "  %cpend_in_{id} = add i64 {}, {STRAIGHT_INPUT_MAX}",
                val(input)
            )?;
            writeln!(
                out,
                "  %cpend_ok_{id} = icmp ule i64 %cpend_in_{id}, {}",
                2 * STRAIGHT_INPUT_MAX
            )?;
            and(out, format!("%cpend_ok_{id}"), id)?;
        }
        let last = format!("%cpend_last_{}", next_id());
        writeln!(
            out,
            "  {last} = sub i64 {limit_s}, {}",
            u8::from(!plan.inclusive)
        )?;
        for place in [start_s.clone(), last] {
            let round = next_id();
            let at = |v: ValueId| -> String {
                if v == plan.iv_id {
                    place.clone()
                } else if steps.contains(&v) {
                    format!("%cpend_{round}_{}", v.0)
                } else {
                    val(v)
                }
            };
            for ins in &body_blk.instrs {
                if let IrInstr::BinOp {
                    result,
                    op,
                    lhs,
                    rhs,
                    ..
                } = ins
                {
                    if steps.contains(result) {
                        writeln!(
                            out,
                            "  {} = {} i64 {}, {}",
                            at(*result),
                            plain_op(op),
                            at(*lhs),
                            at(*rhs)
                        )?;
                    }
                }
            }
            for &(list, index) in &ends {
                let id = next_id();
                writeln!(
                    out,
                    "  %cpend_ok_{id} = icmp ult i64 {}, {}",
                    at(*index),
                    read_from[list].1
                )?;
                and(out, format!("%cpend_ok_{id}"), id)?;
            }
        }
        let good = format!("cpush_good_{}", next_id());
        writeln!(
            out,
            "  br i1 {all_good}, label %{good}, label %{slow_lbl}, !prof !90008"
        )?;
        writeln!(out, "{good}:")?;
    }
    let (elem_kind_code, elem_llvm_ty) = match plan.push_kind {
        CountedPushKind::I64 => (1, "i64"),
        CountedPushKind::F64 => (2, "double"),
        CountedPushKind::U8 => (3, "i8"),
    };
    let cp_dst = format!("%cp_dst_{}", next_id());
    let cp_ok = format!("%cp_ok_{}", next_id());
    writeln!(
        out,
        "  {cp_dst} = call ptr @iris_list_reserve_push_fast(ptr {list_s}, i64 {count}, i32 {elem_kind_code})"
    )?;
    writeln!(out, "  {cp_ok} = icmp ne ptr {cp_dst}, null")?;
    writeln!(
        out,
        "  br i1 {cp_ok}, label %{pre_lbl}, label %{slow_lbl}, !prof !90008"
    )?;

    // Lists that a byte looks into: the loop is there twice, for full ones without a look.
    let mut by_byte: Vec<&str> = Vec::new();
    for ins in &body_blk.instrs {
        if let IrInstr::ListGet { list, index, .. } = ins {
            let len = read_from[list].1.as_str();
            if straight.bytes.contains(index) && !by_byte.contains(&len) {
                by_byte.push(len);
            }
        }
    }
    writeln!(out, "{pre_lbl}:")?;
    let versions: &[(&str, bool)] = if by_byte.is_empty() {
        writeln!(out, "  br label %{cp_hdr_lbl}")?;
        &[("", false)]
    } else {
        let mut full = "true".to_owned();
        for len in by_byte {
            let id = next_id();
            writeln!(out, "  %cpfull_{id} = icmp sge i64 {len}, 256")?;
            writeln!(out, "  %cpfulls_{id} = and i1 {full}, %cpfull_{id}")?;
            full = format!("%cpfulls_{id}");
        }
        writeln!(
            out,
            "  br i1 {full}, label %{cp_hdr_lbl}f, label %{cp_hdr_lbl}"
        )?;
        &[("f", true), ("", false)]
    };

    let mut hdr_param_map: HashMap<ValueId, String> = HashMap::new();
    for (pi, p) in hdr_blk.params.iter().enumerate() {
        if plan.varying_params.contains(&pi) {
            hdr_param_map.insert(p.id, format!("%cpin_phi_{hid}_{pi}"));
        } else {
            hdr_param_map.insert(p.id, val(plan.pre_args[pi]));
        }
    }
    let mut body_def_set: HashSet<ValueId> = HashSet::new();
    for ins in &body_blk.instrs[..body_blk.instrs.len() - 1] {
        if let Some(r) = ins.result() {
            if !consts.contains_key(&r) {
                body_def_set.insert(r);
            }
        }
    }
    let cp_k = format!("%cp_k_{hid}");
    let cp_knext = format!("%cp_knext_{hid}");
    let cp_cond = format!("%cp_cond_{hid}");
    for &(version, full) in versions {
        let cp_val = |v: ValueId| -> String {
            if let Some(c) = consts.get(&v) {
                c.clone()
            } else if let Some(h) = hdr_param_map.get(&v) {
                if h.starts_with("%cpin_phi_") {
                    format!("{h}{version}")
                } else {
                    h.clone()
                }
            } else if body_def_set.contains(&v) {
                format!("%cp_v_{hid}_{}{version}", v.0)
            } else {
                val(v)
            }
        };

        writeln!(out, "{cp_hdr_lbl}{version}:")?;
        writeln!(
        out,
        "  {cp_k}{version} = phi i64 [ 0, %{pre_lbl} ], [ {cp_knext}{version}, %{cp_body_lbl}{version} ]"
    )?;
        for &pi in &plan.varying_params {
            let ty_s = llvm_type_complete(&hdr_blk.params[pi].ty)?;
            let phi_name = format!("%cpin_phi_{hid}_{pi}{version}");
            let init_s = val(plan.pre_args[pi]);
            let back_s = cp_val(plan.back_args[pi]);
            writeln!(
            out,
            "  {phi_name} = phi {ty_s} [ {init_s}, %{pre_lbl} ], [ {back_s}, %{cp_body_lbl}{version} ]"
        )?;
        }
        writeln!(
            out,
            "  {cp_cond}{version} = icmp slt i64 {cp_k}{version}, {count}"
        )?;
        writeln!(
        out,
        "  br i1 {cp_cond}{version}, label %{cp_body_lbl}{version}, label %{cp_done_lbl}, !prof !90008"
    )?;

        writeln!(out, "{cp_body_lbl}{version}:")?;
        for (i_idx, ins) in body_blk.instrs[..body_blk.instrs.len() - 1]
            .iter()
            .enumerate()
        {
            match ins {
                IrInstr::ConstInt { .. }
                | IrInstr::ConstFloat { .. }
                | IrInstr::ConstBool { .. } => {}
                IrInstr::BinOp {
                    result,
                    op,
                    lhs,
                    rhs,
                    ty,
                } => {
                    let ty_s = emitted_types
                        .get(lhs)
                        .cloned()
                        .or_else(|| llvm_type_complete(ty).ok())
                        .unwrap_or_else(|| "i64".to_owned());
                    let lv = cp_val(*lhs);
                    let rv = cp_val(*rhs);
                    let dst = format!("%cp_v_{hid}_{}{version}", result.0);
                    let is_fp = ty_s == "double" || ty_s == "float";
                    let loc = plan.body_locs.get(i_idx).copied().unwrap_or(0);
                    if *result == plan.iv_next_id {
                        writeln!(out, "  {dst} = add nsw i64 {lv}, {rv}")?;
                    } else if steps.contains(result) {
                        writeln!(out, "  {dst} = {} nsw i64 {lv}, {rv}", plain_op(op))?;
                    } else if !is_fp
                        && matches!(ty_s.as_str(), "i64" | "i32")
                        && matches!(
                            op,
                            BinOp::Add
                                | BinOp::Sub
                                | BinOp::Mul
                                | BinOp::Div
                                | BinOp::Mod
                                | BinOp::FloorDiv
                        )
                    {
                        let chk_name = match op {
                            BinOp::Add => "add",
                            BinOp::Sub => "sub",
                            BinOp::Mul => "mul",
                            BinOp::Div => "div",
                            BinOp::Mod => "rem",
                            BinOp::FloorDiv => "floordiv",
                            _ => unreachable!(),
                        };
                        writeln!(
                        out,
                        "  {dst} = call {ty_s} @__iris_chk_{chk_name}_{ty_s}({ty_s} {lv}, {ty_s} {rv}, i64 {loc})"
                    )?;
                    } else {
                        let expr = match (op, is_fp) {
                            (BinOp::WrapAdd | BinOp::Add, false) => {
                                format!("add {ty_s} {lv}, {rv}")
                            }
                            (BinOp::WrapSub | BinOp::Sub, false) => {
                                format!("sub {ty_s} {lv}, {rv}")
                            }
                            (BinOp::WrapMul | BinOp::Mul, false) => {
                                format!("mul {ty_s} {lv}, {rv}")
                            }
                            (BinOp::Add, true) => format!("fadd {ty_s} {lv}, {rv}"),
                            (BinOp::Sub, true) => format!("fsub {ty_s} {lv}, {rv}"),
                            (BinOp::Mul, true) => format!("fmul {ty_s} {lv}, {rv}"),
                            (BinOp::Div, true) => format!("fdiv {ty_s} {lv}, {rv}"),
                            (BinOp::Mod, true) => format!("frem {ty_s} {lv}, {rv}"),
                            (BinOp::BitAnd, false) => format!("and {ty_s} {lv}, {rv}"),
                            (BinOp::BitOr, false) => format!("or {ty_s} {lv}, {rv}"),
                            (BinOp::BitXor, false) => format!("xor {ty_s} {lv}, {rv}"),
                            (BinOp::Shl, false) => format!("shl {ty_s} {lv}, {rv}"),
                            (BinOp::Shr, false) => format!("ashr {ty_s} {lv}, {rv}"),
                            (BinOp::CmpEq, false) => format!("icmp eq {ty_s} {lv}, {rv}"),
                            (BinOp::CmpNe, false) => format!("icmp ne {ty_s} {lv}, {rv}"),
                            (BinOp::CmpLt, false) => format!("icmp slt {ty_s} {lv}, {rv}"),
                            (BinOp::CmpLe, false) => format!("icmp sle {ty_s} {lv}, {rv}"),
                            (BinOp::CmpGt, false) => format!("icmp sgt {ty_s} {lv}, {rv}"),
                            (BinOp::CmpGe, false) => format!("icmp sge {ty_s} {lv}, {rv}"),
                            (BinOp::CmpEq, true) => format!("fcmp oeq {ty_s} {lv}, {rv}"),
                            (BinOp::CmpNe, true) => format!("fcmp une {ty_s} {lv}, {rv}"),
                            (BinOp::CmpLt, true) => format!("fcmp olt {ty_s} {lv}, {rv}"),
                            (BinOp::CmpLe, true) => format!("fcmp ole {ty_s} {lv}, {rv}"),
                            (BinOp::CmpGt, true) => format!("fcmp ogt {ty_s} {lv}, {rv}"),
                            (BinOp::CmpGe, true) => format!("fcmp oge {ty_s} {lv}, {rv}"),
                            _ => {
                                return Err(CodegenError::Unsupported {
                                    backend: "llvm".into(),
                                    detail: format!(
                                        "unsupported optimized operation {op:?} for {ty_s}"
                                    ),
                                })
                            }
                        };
                        writeln!(out, "  {dst} = {expr}")?;
                    }
                }
                IrInstr::Cast {
                    result,
                    operand,
                    from_ty,
                    to_ty,
                } => {
                    let from_s = emitted_types
                        .get(operand)
                        .cloned()
                        .or_else(|| llvm_type_complete(from_ty).ok())
                        .unwrap_or_else(|| "i64".to_owned());
                    let dst = format!("%cp_v_{hid}_{}{version}", result.0);
                    emit_scalar_cast(out, &dst, from_ty, &from_s, to_ty, &cp_val(*operand))?;
                }
                IrInstr::ListGet {
                    result,
                    list,
                    index,
                    elem_ty,
                } => {
                    let (_, ety) = list_number(elem_ty).expect("checked when planned");
                    let (data, len) = &read_from[list];
                    let known = even(*index) || (full && straight.bytes.contains(index));
                    let index = cp_val(*index);
                    let loc = plan.body_locs.get(i_idx).copied().unwrap_or(0);
                    let gp = format!("%cp_gp_{}", next_id());
                    if !known {
                        writeln!(
                            out,
                            "  call void @__iris_chk_index(i64 {index}, i64 {len}, i64 {loc})"
                        )?;
                    }
                    writeln!(
                        out,
                        "  {gp} = getelementptr inbounds {ety}, ptr {data}, i64 {index}"
                    )?;
                    writeln!(
                        out,
                        "  %cp_v_{hid}_{}{version} = load {ety}, ptr {gp}, align {}, !tbaa !90005",
                        result.0,
                        elem_align(ety)
                    )?;
                }
                IrInstr::ListPush { value, .. } => {
                    let ep = format!("%cp_ep_{}", next_id());
                    writeln!(
                    out,
                    "  {ep} = getelementptr inbounds {elem_llvm_ty}, ptr {cp_dst}, i64 {cp_k}{version}"
                )?;
                    writeln!(
                        out,
                        "  store {elem_llvm_ty} {}, ptr {ep}, align {}, !tbaa !90005",
                        cp_val(*value),
                        elem_align(elem_llvm_ty)
                    )?;
                }
                _ => {}
            }
        }
        writeln!(
            out,
            "  {cp_knext}{version} = add nuw nsw i64 {cp_k}{version}, 1"
        )?;
        writeln!(out, "  br label %{cp_hdr_lbl}{version}")?;
    }

    writeln!(out, "{cp_done_lbl}:")?;
    for &pi in &plan.varying_params {
        let from: Vec<String> = versions
            .iter()
            .map(|(v, _)| format!("[ %cpin_phi_{hid}_{pi}{v}, %{cp_hdr_lbl}{v} ]"))
            .collect();
        writeln!(
            out,
            "  %cpush_phi_{hid}_{pi} = phi {} {}",
            llvm_type_complete(&hdr_blk.params[pi].ty)?,
            from.join(", ")
        )?;
    }
    if let Some(ref gce) = plan.gc_edge_exit {
        for &(ptr_id, kind) in &gce.releases {
            let p_val = if let Some(pi) = hdr_blk.params.iter().position(|p| p.id == ptr_id) {
                if plan.varying_params.contains(&pi) {
                    format!("%cpush_phi_{hid}_{pi}")
                } else {
                    val(plan.pre_args[pi])
                }
            } else {
                val(ptr_id)
            };
            writeln!(
                out,
                "  call void @iris_release_kind(ptr {p_val}, i32 {kind})"
            )?;
        }
        let real_exit_lbl = block_label_by_id(func.blocks(), gce.real_exit_id);
        writeln!(out, "  br label %{real_exit_lbl}")?;
    } else {
        let exit_lbl = block_label_by_id(func.blocks(), plan.exit_id);
        writeln!(out, "  br label %{exit_lbl}")?;
    }

    writeln!(out, "{slow_lbl}:")?;
    writeln!(out, "  br label %{hdr_lbl}")?;
    Ok(())
}

/// Find non-escaping `i64` fixed `AllocArray` locals whose elements are only
/// ever initialized or stored from constants in `[0, size)` or loads from
/// other arrays in the same closed set. Enables attaching LLVM `!range ![0, N)`
/// metadata to `ArrayLoad` so LLVM elides downstream flip/permutation bounds checks.
pub(super) fn find_bounded_scalar_arrays(
    func: &IrFunction,
    scalar_arrays: &HashSet<ValueId>,
    consts: &HashMap<ValueId, String>,
) -> HashMap<ValueId, i64> {
    let mut candidates: HashMap<ValueId, i64> = HashMap::new();
    let mut alloc_inits: HashMap<ValueId, Vec<ValueId>> = HashMap::new();
    for block in func.blocks() {
        for instr in &block.instrs {
            if let IrInstr::AllocArray {
                result,
                elem_ty: IrType::Scalar(DType::I64),
                size,
                init,
            } = instr
            {
                if !scalar_arrays.contains(result)
                    || !(2..=1_000_000).contains(size)
                    || init.len() != *size
                {
                    continue;
                }
                let n = *size as i64;
                if init
                    .iter()
                    .all(|v| parse_lin_const(*v, consts).is_some_and(|c| (0..n).contains(&c)))
                {
                    candidates.insert(*result, n);
                    alloc_inits.insert(*result, init.clone());
                }
            }
        }
    }
    if candidates.is_empty() {
        return candidates;
    }

    let mut load_from: HashMap<ValueId, ValueId> = HashMap::new();
    let mut stores: Vec<(ValueId, ValueId)> = Vec::new();
    for block in func.blocks() {
        for instr in &block.instrs {
            match instr {
                IrInstr::ArrayLoad {
                    result,
                    array,
                    index,
                    ..
                } => {
                    load_from.insert(*result, *array);
                    candidates.remove(index);
                }
                IrInstr::ArrayStore {
                    array,
                    index,
                    value,
                } => {
                    candidates.remove(index);
                    candidates.remove(value);
                    stores.push((*array, *value));
                }
                IrInstr::Release { .. } => {}
                _ => {
                    for op in instr.operands() {
                        candidates.remove(&op);
                    }
                }
            }
        }
    }
    let _ = alloc_inits;

    loop {
        let before = candidates.len();
        let mut drop_ids: Vec<ValueId> = Vec::new();
        for &(arr, val) in &stores {
            let Some(&n) = candidates.get(&arr) else {
                continue;
            };
            if parse_lin_const(val, consts).is_some_and(|c| (0..n).contains(&c)) {
                continue;
            }
            if let Some(&src_arr) = load_from.get(&val) {
                if let Some(&src_n) = candidates.get(&src_arr) {
                    if src_n <= n {
                        continue;
                    }
                }
            }
            drop_ids.push(arr);
        }
        for id in drop_ids {
            candidates.remove(&id);
        }
        if candidates.len() == before {
            break;
        }
    }
    candidates
}

/// Analyze which `i64` parameters of internal direct-call functions are
/// provably non-negative (`>= 0`) across every call site in the module.
pub(super) fn analyze_nonneg_params(
    module: &IrModule,
    entry_name: Option<&str>,
) -> HashMap<String, Vec<bool>> {
    let mut escaped: HashSet<String> = HashSet::new();
    let mut has_callers: HashSet<String> = HashSet::new();
    for f in module.functions() {
        for b in f.blocks() {
            for instr in &b.instrs {
                match instr {
                    IrInstr::MakeClosure { fn_name, .. } => {
                        escaped.insert(fn_name.clone());
                    }
                    IrInstr::Call { callee, .. } => {
                        has_callers.insert(callee.clone());
                    }
                    _ => {}
                }
            }
        }
    }

    let mut params_map: HashMap<String, Vec<bool>> = HashMap::new();
    let mut any_eligible = false;
    for f in module.functions() {
        let is_exported = f
            .attrs
            .iter()
            .any(|a| matches!(a.name.as_str(), "export" | "extern" | "c_export"));
        let eligible = Some(f.name.as_str()) != entry_name
            && f.name != "main"
            && !is_exported
            && f.capture_count == 0
            && !f.name.starts_with("__par_body_")
            && !f.name.starts_with("__spawn_")
            && !f.name.starts_with("__async_spawn_")
            && !escaped.contains(&f.name)
            && !f.blocks().is_empty()
            && has_callers.contains(&f.name);
        if eligible {
            let flags: Vec<bool> = f
                .params
                .iter()
                .map(|p| p.ty == IrType::Scalar(DType::I64))
                .collect();
            if flags.iter().any(|&v| v) {
                any_eligible = true;
            }
            params_map.insert(f.name.clone(), flags);
        } else {
            params_map.insert(f.name.clone(), vec![false; f.params.len()]);
        }
    }
    if !any_eligible {
        return params_map;
    }

    for _ in 0..16 {
        let mut func_nonneg: HashMap<String, HashSet<ValueId>> = HashMap::new();
        for f in module.functions() {
            let ep = params_map.get(&f.name).map(Vec::as_slice).unwrap_or(&[]);
            func_nonneg.insert(f.name.clone(), analyze_func_nonneg_values(f, ep));
        }
        let mut changed = false;
        for f in module.functions() {
            if f.blocks().is_empty() {
                continue;
            }
            let reachable = compute_reachable_blocks(f);
            let caller_nn = &func_nonneg[&f.name];
            for b in f.blocks() {
                if !reachable.contains(&b.id) {
                    continue;
                }
                for instr in &b.instrs {
                    if let IrInstr::Call { callee, args, .. } = instr {
                        if let Some(flags) = params_map.get_mut(callee) {
                            for (pi, flag) in flags.iter_mut().enumerate() {
                                if *flag {
                                    let arg_ok =
                                        args.get(pi).is_some_and(|a| caller_nn.contains(a));
                                    if !arg_ok {
                                        *flag = false;
                                        changed = true;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        if !changed {
            break;
        }
    }
    params_map
}

fn compute_reachable_blocks(func: &IrFunction) -> HashSet<BlockId> {
    let mut visited = HashSet::new();
    if func.blocks().is_empty() {
        return visited;
    }
    let mut stack = vec![func.blocks()[0].id];
    while let Some(bid) = stack.pop() {
        if !visited.insert(bid) {
            continue;
        }
        if let Some(b) = func.blocks().iter().find(|blk| blk.id == bid) {
            for instr in &b.instrs {
                match instr {
                    IrInstr::Br { target, .. } => stack.push(*target),
                    IrInstr::CondBr {
                        then_block,
                        else_block,
                        ..
                    } => {
                        stack.push(*then_block);
                        stack.push(*else_block);
                    }
                    _ => {}
                }
            }
        }
    }
    visited
}

/// Sound optimistic greatest-fixed-point proof of non-negative (`>= 0`) `i64`
/// values within one function, seeded by `entry_param_nonneg`.
pub(super) fn analyze_func_nonneg_values(
    func: &IrFunction,
    entry_param_nonneg: &[bool],
) -> HashSet<ValueId> {
    if func.blocks().is_empty() {
        return HashSet::new();
    }
    let entry_id = func.blocks()[0].id;
    let reachable = compute_reachable_blocks(func);
    let panic_blocks: HashSet<BlockId> = func
        .blocks()
        .iter()
        .filter(|b| b.instrs.iter().any(ends_block_with_unreachable))
        .map(|b| b.id)
        .collect();

    let mut const_ints: HashMap<ValueId, i64> = HashMap::new();
    let mut phi_preds: HashMap<(BlockId, usize), Vec<ValueId>> = HashMap::new();
    for b in func.blocks() {
        if !reachable.contains(&b.id) {
            continue;
        }
        for ins in &b.instrs {
            if let IrInstr::ConstInt {
                result,
                value,
                ty: IrType::Scalar(DType::I64),
            } = ins
            {
                const_ints.insert(*result, *value);
            }
        }
        if panic_blocks.contains(&b.id) {
            continue;
        }
        match b.instrs.last() {
            Some(IrInstr::Br { target, args }) => {
                for (i, &a) in args.iter().enumerate() {
                    phi_preds.entry((*target, i)).or_default().push(a);
                }
            }
            Some(IrInstr::CondBr {
                then_block,
                then_args,
                else_block,
                else_args,
                ..
            }) => {
                for (i, &a) in then_args.iter().enumerate() {
                    phi_preds.entry((*then_block, i)).or_default().push(a);
                }
                for (i, &a) in else_args.iter().enumerate() {
                    phi_preds.entry((*else_block, i)).or_default().push(a);
                }
            }
            _ => {}
        }
    }

    let mut entry_nonneg: HashSet<ValueId> = HashSet::new();
    for (i, p) in func.blocks()[0].params.iter().enumerate() {
        if entry_param_nonneg.get(i) == Some(&true) && p.ty == IrType::Scalar(DType::I64) {
            entry_nonneg.insert(p.id);
        }
    }

    let mut nonneg_phis: Vec<(BlockId, usize, ValueId)> = Vec::new();
    for b in func.blocks() {
        if b.id == entry_id || !reachable.contains(&b.id) {
            continue;
        }
        for (i, p) in b.params.iter().enumerate() {
            if p.ty == IrType::Scalar(DType::I64)
                && phi_preds.get(&(b.id, i)).is_some_and(|v| !v.is_empty())
            {
                nonneg_phis.push((b.id, i, p.id));
            }
        }
    }

    loop {
        let mut round: HashSet<ValueId> = entry_nonneg.clone();
        for &(_, _, pid) in &nonneg_phis {
            round.insert(pid);
        }
        for (&cid, &cval) in &const_ints {
            if cval >= 0 {
                round.insert(cid);
            }
        }

        loop {
            let mut grew = false;
            for b in func.blocks() {
                if !reachable.contains(&b.id) {
                    continue;
                }
                for ins in &b.instrs {
                    match ins {
                        IrInstr::ListLen { result, .. }
                        | IrInstr::MapLen { result, .. }
                        | IrInstr::StrLen { result, .. } => {
                            if round.insert(*result) {
                                grew = true;
                            }
                        }
                        IrInstr::BinOp {
                            result,
                            op,
                            lhs,
                            rhs,
                            ty: IrType::Scalar(DType::I64),
                        } => {
                            let ok = match op {
                                BinOp::Add | BinOp::Mul => {
                                    round.contains(lhs) && round.contains(rhs)
                                }
                                BinOp::Div | BinOp::Mod => {
                                    round.contains(lhs)
                                        && (round.contains(rhs)
                                            || const_ints.get(rhs).copied().is_some_and(|c| c > 0))
                                }
                                BinOp::BitAnd => round.contains(lhs) || round.contains(rhs),
                                BinOp::Shr => {
                                    round.contains(lhs)
                                        && const_ints
                                            .get(rhs)
                                            .copied()
                                            .is_some_and(|c| (0..64).contains(&c))
                                }
                                _ => false,
                            };
                            if ok && round.insert(*result) {
                                grew = true;
                            }
                        }
                        _ => {}
                    }
                }
            }
            if !grew {
                break;
            }
        }

        let before_len = nonneg_phis.len();
        nonneg_phis.retain(|&(bid, pi, _)| {
            phi_preds
                .get(&(bid, pi))
                .is_some_and(|args| args.iter().all(|a| round.contains(a)))
        });
        if nonneg_phis.len() == before_len {
            return round;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RawListElemKind {
    I64,
    F64,
    U8,
}

/// The alignment of an element in a list of plain numbers.
pub(super) fn elem_align(llvm_ty: &str) -> u32 {
    if llvm_ty == "i8" {
        1
    } else {
        8
    }
}

impl RawListElemKind {
    pub(super) fn runtime_tag(self) -> i32 {
        match self {
            RawListElemKind::I64 => 1,
            RawListElemKind::F64 => 2,
            RawListElemKind::U8 => 3,
        }
    }

    pub(super) fn llvm_elem_ty(self) -> &'static str {
        match self {
            RawListElemKind::I64 => "i64",
            RawListElemKind::F64 => "double",
            RawListElemKind::U8 => "i8",
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct RawListSpec {
    pub(super) param_idx: usize,
    pub(super) param_val_id: ValueId,
    pub(super) elem_kind: RawListElemKind,
    pub(super) other_ptr_params: bool,
}

#[derive(Debug, Clone)]
pub(super) struct RawListWorkerCtx<'a> {
    pub(super) list_vid: ValueId,
    pub(super) elem_kind: RawListElemKind,
    pub(super) all_specs: &'a HashMap<String, RawListSpec>,
}

pub(super) fn raw_list_worker_name(fn_name: &str) -> String {
    format!("__iris_raw_{fn_name}")
}

/// Analyze functions eligible for recursive unboxed-list worker/wrapper
/// specialization (`@{worker}(ptr [noalias] %__raw_data, i64 %__raw_len, ...)`).
pub(super) fn analyze_raw_list_specializable(
    module: &IrModule,
    entry_name: Option<&str>,
) -> HashMap<String, RawListSpec> {
    struct Candidate {
        spec: RawListSpec,
        all_calls: Vec<String>,
        list_calls: Vec<(String, usize)>,
        used_on_list: bool,
    }

    let mut candidates: HashMap<String, Candidate> = HashMap::new();
    for f in module.functions() {
        let is_exported = f
            .attrs
            .iter()
            .any(|a| matches!(a.name.as_str(), "export" | "extern" | "c_export"));
        if Some(f.name.as_str()) == entry_name
            || f.name == "main"
            || is_exported
            || f.capture_count > 0
            || f.name.starts_with("__par_body_")
            || f.name.starts_with("__spawn_")
            || f.name.starts_with("__async_spawn_")
            || f.blocks().is_empty()
            || f.params.len() != f.blocks()[0].params.len()
            || !f
                .params
                .iter()
                .zip(f.blocks()[0].params.iter())
                .all(|(fp, bp)| bp.name.as_deref() == Some(fp.name.as_str()) && bp.ty == fp.ty)
            || llvm_type_complete(&f.return_ty).is_err()
        {
            continue;
        }
        let Some((pi, elem_kind)) = f.params.iter().enumerate().find_map(|(i, p)| {
            if let IrType::List(inner) = &p.ty {
                match **inner {
                    IrType::Scalar(DType::I64) => Some((i, RawListElemKind::I64)),
                    IrType::Scalar(DType::F64) => Some((i, RawListElemKind::F64)),
                    IrType::Scalar(DType::U8) => Some((i, RawListElemKind::U8)),
                    _ => None,
                }
            } else {
                None
            }
        }) else {
            continue;
        };
        let other_ptr_params = f
            .params
            .iter()
            .enumerate()
            .any(|(i, p)| i != pi && llvm_type_complete(&p.ty).is_ok_and(|s| s == "ptr"));
        let list_vid = f.blocks()[0].params[pi].id;
        let mut all_calls: Vec<String> = Vec::new();
        let mut list_calls: Vec<(String, usize)> = Vec::new();
        let mut used_on_list = false;
        let mut ok = true;

        for b in f.blocks() {
            for instr in &b.instrs {
                if matches!(
                    instr,
                    IrInstr::CallClosure { .. }
                        | IrInstr::CallExtern { .. }
                        | IrInstr::BuiltinCall { .. }
                        | IrInstr::ParFor { .. }
                ) {
                    ok = false;
                    break;
                }
                if let IrInstr::Call { callee, .. } = instr {
                    all_calls.push(callee.clone());
                }
                if !instr.operands().contains(&list_vid) {
                    continue;
                }
                match instr {
                    IrInstr::ListLen { list, .. } if *list == list_vid => {
                        used_on_list = true;
                    }
                    IrInstr::ListGet {
                        list,
                        index,
                        elem_ty,
                        ..
                    } if *list == list_vid && *index != list_vid => {
                        let ty_matches = match elem_kind {
                            RawListElemKind::I64 => *elem_ty == IrType::Scalar(DType::I64),
                            RawListElemKind::F64 => *elem_ty == IrType::Scalar(DType::F64),
                            RawListElemKind::U8 => *elem_ty == IrType::Scalar(DType::U8),
                        };
                        if !ty_matches {
                            ok = false;
                            break;
                        }
                        used_on_list = true;
                    }
                    IrInstr::ListSet { list, index, value }
                        if *list == list_vid && *index != list_vid && *value != list_vid =>
                    {
                        used_on_list = true;
                    }
                    IrInstr::Call { callee, args, .. } => {
                        let hits: Vec<usize> = args
                            .iter()
                            .enumerate()
                            .filter_map(|(ai, &a)| (a == list_vid).then_some(ai))
                            .collect();
                        if hits.len() != 1 {
                            ok = false;
                            break;
                        }
                        list_calls.push((callee.clone(), hits[0]));
                    }
                    _ => {
                        ok = false;
                        break;
                    }
                }
            }
            if !ok {
                break;
            }
        }
        if ok && (used_on_list || !list_calls.is_empty()) {
            candidates.insert(
                f.name.clone(),
                Candidate {
                    spec: RawListSpec {
                        param_idx: pi,
                        param_val_id: list_vid,
                        elem_kind,
                        other_ptr_params,
                    },
                    all_calls,
                    list_calls,
                    used_on_list,
                },
            );
        }
    }

    loop {
        let mut to_remove: Vec<String> = Vec::new();
        for (name, cand) in &candidates {
            let calls_ok = cand
                .all_calls
                .iter()
                .all(|callee| candidates.contains_key(callee))
                && cand.list_calls.iter().all(|(callee, arg_pos)| {
                    candidates.get(callee).is_some_and(|cs| {
                        cs.spec.param_idx == *arg_pos && cs.spec.elem_kind == cand.spec.elem_kind
                    })
                });
            let useful = cand.used_on_list
                || cand
                    .list_calls
                    .iter()
                    .any(|(callee, _)| candidates.contains_key(callee));
            if !calls_ok || !useful {
                to_remove.push(name.clone());
            }
        }
        if to_remove.is_empty() {
            break;
        }
        for name in to_remove {
            candidates.remove(&name);
        }
    }

    candidates.into_iter().map(|(k, c)| (k, c.spec)).collect()
}

pub(super) fn emit_versioned_loop(
    plan: &VersionedLoopPlan,
    consts: &HashMap<ValueId, String>,
    func: &IrFunction,
    emitted_types: &HashMap<ValueId, String>,
    raw_list_ctx: Option<&RawListWorkerCtx<'_>>,
    gep_counter: &mut u32,
    out: &mut String,
) -> Result<(), CodegenError> {
    let hid = plan.header_id.0;
    let bound = plan.bound;
    let block_map: HashMap<BlockId, &crate::ir::IrBlock> =
        func.blocks().iter().map(|b| (b.id, b)).collect();
    let hdr_blk = block_map[&plan.header_id];
    let body_blk = block_map[&plan.body_id];
    let pre_blk = block_map[&plan.preheader_id];
    let Some(IrInstr::Br { args: pre_args, .. }) = pre_blk.instrs.last() else {
        return Ok(());
    };
    let Some(IrInstr::CondBr { cond: hdr_cond, .. }) = hdr_blk.instrs.last() else {
        return Ok(());
    };
    let latch_id = plan.diamond.as_ref().map_or(plan.body_id, |dm| dm.merge_id);
    let latch_blk = block_map[&latch_id];
    let Some(IrInstr::Br {
        args: back_args, ..
    }) = latch_blk.instrs.last()
    else {
        return Ok(());
    };

    let hdr_lbl = block_label_by_id(func.blocks(), plan.header_id);
    let slow_lbl = format!("fast_slow_{hid}");
    let exit_lbl = block_label_by_id(func.blocks(), plan.exit_id);
    let val = |v: ValueId| llvm_val(v, consts, func);
    let lin_str = |op: &LinOperand| -> String {
        match op {
            LinOperand::Const(c) => c.to_string(),
            LinOperand::Val(v) => val(*v),
        }
    };
    let mut next_id = || {
        *gep_counter += 1;
        *gep_counter
    };

    // 1. Short-circuit scalar bounds guard in preheader.
    let start_s = val(plan.start_id);
    let limit_s = val(plan.limit_id);
    let g_s0 = format!("%fgs0_{}", next_id());
    let g_sl = format!("%fgsl_{}", next_id());
    let g_lm = format!("%fglm_{}", next_id());
    let g_01 = format!("%fg01_{}", next_id());
    let mut guard = format!("%fguard_{}", next_id());
    let start_limit_cmp = if plan.inclusive { "sle" } else { "slt" };
    writeln!(out, "  {g_s0} = icmp sge i64 {start_s}, 0")?;
    writeln!(
        out,
        "  {g_sl} = icmp {start_limit_cmp} i64 {start_s}, {limit_s}"
    )?;
    writeln!(out, "  {g_lm} = icmp sle i64 {limit_s}, {bound}")?;
    writeln!(out, "  {g_01} = and i1 {g_s0}, {g_sl}")?;
    writeln!(out, "  {guard} = and i1 {g_01}, {g_lm}")?;

    if let LinOperand::Val(sv) = plan.iv_step {
        let sv_s = val(sv);
        let st_lo = format!("%fgstlo_{}", next_id());
        let st_hi = format!("%fgsthi_{}", next_id());
        let st_ok = format!("%fgstok_{}", next_id());
        let nxt = format!("%fg_{}", next_id());
        writeln!(out, "  {st_lo} = icmp sge i64 {sv_s}, 1")?;
        writeln!(out, "  {st_hi} = icmp sle i64 {sv_s}, {bound}")?;
        writeln!(out, "  {st_ok} = and i1 {st_lo}, {st_hi}")?;
        writeln!(out, "  {nxt} = and i1 {guard}, {st_ok}")?;
        guard = nxt;
    }

    if let Some((ai, _, _, _)) = plan.aux_lag {
        let a_init_s = val(pre_args[ai]);
        let a_lo = format!("%fgalo_{}", next_id());
        let a_hi = format!("%fgahi_{}", next_id());
        let a_ok = format!("%fgaok_{}", next_id());
        let nxt = format!("%fg_{}", next_id());
        writeln!(out, "  {a_lo} = icmp sge i64 {a_init_s}, -1")?;
        writeln!(out, "  {a_hi} = icmp slt i64 {a_init_s}, {start_s}")?;
        writeln!(out, "  {a_ok} = and i1 {a_lo}, {a_hi}")?;
        writeln!(out, "  {nxt} = and i1 {guard}, {a_ok}")?;
        guard = nxt;
    }

    for &(pi, _) in &plan.aux_accum {
        let c_init_s = val(pre_args[pi]);
        let c_lo = format!("%fgclo_{}", next_id());
        let c_hi = format!("%fgchi_{}", next_id());
        let c_ok = format!("%fgcok_{}", next_id());
        let nxt = format!("%fg_{}", next_id());
        writeln!(out, "  {c_lo} = icmp sge i64 {c_init_s}, 0")?;
        writeln!(out, "  {c_hi} = icmp sle i64 {c_init_s}, {bound}")?;
        writeln!(out, "  {c_ok} = and i1 {c_lo}, {c_hi}")?;
        writeln!(out, "  {nxt} = and i1 {guard}, {c_ok}")?;
        guard = nxt;
    }

    for &inp in &plan.bounded_inputs {
        let iv = val(inp);
        let lo = format!("%fgil_{}", next_id());
        let hi = format!("%fgih_{}", next_id());
        let both = format!("%fgib_{}", next_id());
        let nxt = format!("%fg_{}", next_id());
        writeln!(out, "  {lo} = icmp sge i64 {iv}, 0")?;
        writeln!(out, "  {hi} = icmp sle i64 {iv}, {bound}")?;
        writeln!(out, "  {both} = and i1 {lo}, {hi}")?;
        writeln!(out, "  {nxt} = and i1 {guard}, {both}")?;
        guard = nxt;
    }

    let all_lists_raw =
        raw_list_ctx.is_some_and(|ctx| plan.lists.iter().all(|&(lp, _)| lp == ctx.list_vid));
    if plan.has_list_set && !all_lists_raw {
        let tx = format!("%fgtx_{}", next_id());
        let notx = format!("%fgnotx_{}", next_id());
        let nxt = format!("%fg_{}", next_id());
        writeln!(
            out,
            "  {tx} = load i64, ptr @iris_tx_global_depth, align 8, !tbaa !90006"
        )?;
        writeln!(out, "  {notx} = icmp eq i64 {tx}, 0")?;
        writeln!(out, "  {nxt} = and i1 {guard}, {notx}")?;
        guard = nxt;
    }

    let step_blk = format!("fchk_s_{hid}_{}", next_id());
    writeln!(
        out,
        "  br i1 {guard}, label %{step_blk}, label %{slow_lbl}, !prof !90008"
    )?;
    writeln!(out, "{step_blk}:")?;

    // 2. Check each list pointer non-null, unboxed elem_kind, and capture length.
    let mut list_slots: HashMap<ValueId, (usize, String)> = HashMap::new();
    for (li, &(lp, ekind)) in plan.lists.iter().enumerate() {
        if raw_list_ctx.is_some_and(|ctx| lp == ctx.list_vid) {
            list_slots.insert(lp, (li, "%__raw_len".to_owned()));
            continue;
        }
        let lptr = val(lp);
        let nn = format!("%fglnn_{}", next_id());
        let nn_blk = format!("fchk_nn_{hid}_{}", next_id());
        let kind_blk = format!("fchk_k_{hid}_{}", next_id());
        writeln!(out, "  {nn} = icmp ne ptr {lptr}, null")?;
        writeln!(
            out,
            "  br i1 {nn}, label %{nn_blk}, label %{slow_lbl}, !prof !90008"
        )?;
        writeln!(out, "{nn_blk}:")?;
        let kp = format!("%fgkp_{}", next_id());
        let kv = format!("%fgkv_{}", next_id());
        let kok = format!("%fgko_{}", next_id());
        let lenp = format!("%fglp_{}", next_id());
        let lenv = format!("%fglv_{}", next_id());
        writeln!(
            out,
            "  {kp} = getelementptr inbounds i8, ptr {lptr}, i64 40"
        )?;
        writeln!(out, "  {kv} = load i8, ptr {kp}, align 1, !tbaa !90004")?;
        writeln!(out, "  {kok} = icmp eq i8 {kv}, {ekind}")?;
        writeln!(
            out,
            "  {lenp} = getelementptr inbounds i8, ptr {lptr}, i64 8"
        )?;
        writeln!(
            out,
            "  {lenv} = load i64, ptr {lenp}, align 8, !tbaa !90004"
        )?;
        writeln!(
            out,
            "  br i1 {kok}, label %{kind_blk}, label %{slow_lbl}, !prof !90008"
        )?;
        writeln!(out, "{kind_blk}:")?;
        list_slots.insert(lp, (li, lenv));
    }

    // 3. Bounds-check every access cleanly before entering loop.
    let last_iv = if plan.inclusive {
        limit_s.clone()
    } else {
        let li_id = format!("%fglast_{}", next_id());
        writeln!(out, "  {li_id} = sub nsw i64 {limit_s}, 1")?;
        li_id
    };
    let mut acc_guard = "true".to_owned();
    let mut lag_checked_lists: HashSet<ValueId> = HashSet::new();
    for acc in &plan.accesses {
        let (_, ref len_s) = list_slots[&acc.list];
        match &acc.index_kind {
            VersionedIndexKind::Affine { stride, offset } => {
                let s_s = lin_str(stride);
                let o_s = lin_str(offset);
                let id = next_id();
                let s_nn = format!("%fgsnn_{id}");
                let o_nn = format!("%fgonn_{id}");
                let so_nn = format!("%fgsonn_{id}");
                let p_pair = format!("%fgpp_{id}");
                let prod = format!("%fgpv_{id}");
                let ov1 = format!("%fgpo_{id}");
                let m_pair = format!("%fgmp_{id}");
                let max_idx = format!("%fgmv_{id}");
                let ov2 = format!("%fgmo_{id}");
                let no_ov1 = format!("%fgno1_{id}");
                let no_ov2 = format!("%fgno2_{id}");
                let no_ov = format!("%fgnov_{id}");
                let inb = format!("%fginb_{id}");
                let c1 = format!("%fgc1_{id}");
                let c2 = format!("%fgc2_{id}");
                let next_g = format!("%fgag_{id}");
                writeln!(out, "  {s_nn} = icmp sge i64 {s_s}, 0")?;
                writeln!(out, "  {o_nn} = icmp sge i64 {o_s}, 0")?;
                writeln!(out, "  {so_nn} = and i1 {s_nn}, {o_nn}")?;
                writeln!(
                    out,
                    "  {p_pair} = call {{ i64, i1 }} @llvm.smul.with.overflow.i64(i64 {s_s}, i64 {last_iv})"
                )?;
                writeln!(out, "  {prod} = extractvalue {{ i64, i1 }} {p_pair}, 0")?;
                writeln!(out, "  {ov1} = extractvalue {{ i64, i1 }} {p_pair}, 1")?;
                writeln!(
                    out,
                    "  {m_pair} = call {{ i64, i1 }} @llvm.sadd.with.overflow.i64(i64 {prod}, i64 {o_s})"
                )?;
                writeln!(out, "  {max_idx} = extractvalue {{ i64, i1 }} {m_pair}, 0")?;
                writeln!(out, "  {ov2} = extractvalue {{ i64, i1 }} {m_pair}, 1")?;
                writeln!(out, "  {no_ov1} = xor i1 {ov1}, true")?;
                writeln!(out, "  {no_ov2} = xor i1 {ov2}, true")?;
                writeln!(out, "  {no_ov} = and i1 {no_ov1}, {no_ov2}")?;
                writeln!(out, "  {inb} = icmp slt i64 {max_idx}, {len_s}")?;
                writeln!(out, "  {c1} = and i1 {so_nn}, {no_ov}")?;
                writeln!(out, "  {c2} = and i1 {c1}, {inb}")?;
                writeln!(out, "  {next_g} = and i1 {acc_guard}, {c2}")?;
                acc_guard = next_g;
            }
            VersionedIndexKind::AuxLagNext => {
                if lag_checked_lists.insert(acc.list) {
                    let id = next_id();
                    let inb = format!("%fginb_{id}");
                    let next_g = format!("%fgag_{id}");
                    writeln!(out, "  {inb} = icmp slt i64 {last_iv}, {len_s}")?;
                    writeln!(out, "  {next_g} = and i1 {acc_guard}, {inb}")?;
                    acc_guard = next_g;
                }
            }
        }
    }

    writeln!(
        out,
        "  br i1 {acc_guard}, label %fast_pre_{hid}, label %{slow_lbl}, !prof !90008"
    )?;
    writeln!(out, "{slow_lbl}:")?;
    writeln!(out, "  br label %{hdr_lbl}")?;

    // 4. fast_pre: hoist raw_data pointers once before the loop.
    writeln!(out, "fast_pre_{hid}:")?;
    for (li, &(lp, _)) in plan.lists.iter().enumerate() {
        let rv = format!("%fast_raw_{hid}_{li}");
        if raw_list_ctx.is_some_and(|ctx| lp == ctx.list_vid) {
            writeln!(
                out,
                "  {rv} = getelementptr inbounds i8, ptr %__raw_data, i64 0"
            )?;
            continue;
        }
        let rp = format!("%frawp_{hid}_{li}");
        writeln!(
            out,
            "  {rp} = getelementptr inbounds i8, ptr {}, i64 32",
            val(lp)
        )?;
        writeln!(out, "  {rv} = load ptr, ptr {rp}, align 8, !tbaa !90004")?;
    }
    writeln!(out, "  br label %fast_hdr_{hid}")?;

    // Collect internal SSA ValueIds defined inside the loop.
    let mut internal_ids: HashSet<ValueId> = HashSet::new();
    let mut loop_blocks: Vec<&crate::ir::IrBlock> = vec![hdr_blk, body_blk];
    if let Some(ref dm) = plan.diamond {
        loop_blocks.push(block_map[&dm.then_id]);
        loop_blocks.extend(dm.else_id.map(|id| block_map[&id]));
        loop_blocks.push(block_map[&dm.merge_id]);
    }
    for lb in &loop_blocks {
        for p in &lb.params {
            internal_ids.insert(p.id);
        }
        for instr in &lb.instrs {
            if let Some(r) = instr.result() {
                if !consts.contains_key(&r) {
                    internal_ids.insert(r);
                }
            }
        }
    }
    let fval = |v: ValueId| -> String {
        if let Some(c) = consts.get(&v) {
            c.clone()
        } else if internal_ids.contains(&v) {
            format!("%fast_v_{hid}_{}", v.0)
        } else {
            val(v)
        }
    };

    // 5. fast_hdr: phis + pure loop condition.
    let latch_lbl = if plan.diamond.is_some() {
        format!("fast_merge_{hid}")
    } else {
        format!("fast_body_{hid}")
    };
    writeln!(out, "fast_hdr_{hid}:")?;
    for (pi, p) in hdr_blk.params.iter().enumerate() {
        let ty_s = llvm_type_complete(&p.ty)?;
        let pname = format!("%fast_v_{hid}_{}", p.id.0);
        let init_s = val(pre_args[pi]);
        let back_s = fval(back_args[pi]);
        writeln!(
            out,
            "  {pname} = phi {ty_s} [ {init_s}, %fast_pre_{hid} ], [ {back_s}, %{latch_lbl} ]"
        )?;
    }

    let emit_fast_scalar_binop = |out: &mut String,
                                  result: ValueId,
                                  op: &BinOp,
                                  lhs: ValueId,
                                  rhs: ValueId,
                                  ty: &IrType,
                                  allow_nsw_wrap: bool|
     -> Result<(), CodegenError> {
        let ty_s = emitted_types
            .get(&lhs)
            .cloned()
            .or_else(|| llvm_type_complete(ty).ok())
            .unwrap_or_else(|| "i64".to_owned());
        let lv = fval(lhs);
        let rv = fval(rhs);
        let is_fp = ty_s == "double" || ty_s == "float";
        let nsw_flag = if allow_nsw_wrap || result == plan.iv_next_id {
            " nsw"
        } else {
            ""
        };
        let expr = match (op, is_fp) {
            (BinOp::Add, false) => format!("add nsw {ty_s} {lv}, {rv}"),
            (BinOp::Sub, false) => format!("sub nsw {ty_s} {lv}, {rv}"),
            (BinOp::Mul, false) => format!("mul nsw {ty_s} {lv}, {rv}"),
            (BinOp::WrapAdd, false) => format!("add{nsw_flag} {ty_s} {lv}, {rv}"),
            (BinOp::WrapSub, false) => format!("sub {ty_s} {lv}, {rv}"),
            (BinOp::WrapMul, false) => format!("mul {ty_s} {lv}, {rv}"),
            (BinOp::Div, false) => format!("sdiv {ty_s} {lv}, {rv}"),
            (BinOp::Mod, false) => format!("srem {ty_s} {lv}, {rv}"),
            (BinOp::Add, true) => format!("fadd {ty_s} {lv}, {rv}"),
            (BinOp::Sub, true) => format!("fsub {ty_s} {lv}, {rv}"),
            (BinOp::Mul, true) => format!("fmul {ty_s} {lv}, {rv}"),
            (BinOp::Div, true) => format!("fdiv {ty_s} {lv}, {rv}"),
            (BinOp::Mod, true) => format!("frem {ty_s} {lv}, {rv}"),
            (BinOp::BitAnd, false) => format!("and {ty_s} {lv}, {rv}"),
            (BinOp::BitOr, false) => format!("or {ty_s} {lv}, {rv}"),
            (BinOp::BitXor, false) => format!("xor {ty_s} {lv}, {rv}"),
            (BinOp::Shl, false) => format!("shl {ty_s} {lv}, {rv}"),
            (BinOp::Shr, false) => format!("ashr {ty_s} {lv}, {rv}"),
            (BinOp::CmpEq, false) => format!("icmp eq {ty_s} {lv}, {rv}"),
            (BinOp::CmpNe, false) => format!("icmp ne {ty_s} {lv}, {rv}"),
            (BinOp::CmpLt, false) => format!("icmp slt {ty_s} {lv}, {rv}"),
            (BinOp::CmpLe, false) => format!("icmp sle {ty_s} {lv}, {rv}"),
            (BinOp::CmpGt, false) => format!("icmp sgt {ty_s} {lv}, {rv}"),
            (BinOp::CmpGe, false) => format!("icmp sge {ty_s} {lv}, {rv}"),
            (BinOp::CmpEq, true) => format!("fcmp oeq {ty_s} {lv}, {rv}"),
            (BinOp::CmpNe, true) => format!("fcmp une {ty_s} {lv}, {rv}"),
            (BinOp::CmpLt, true) => format!("fcmp olt {ty_s} {lv}, {rv}"),
            (BinOp::CmpLe, true) => format!("fcmp ole {ty_s} {lv}, {rv}"),
            (BinOp::CmpGt, true) => format!("fcmp ogt {ty_s} {lv}, {rv}"),
            (BinOp::CmpGe, true) => format!("fcmp oge {ty_s} {lv}, {rv}"),
            _ => {
                return Err(CodegenError::Unsupported {
                    backend: "llvm".into(),
                    detail: format!("unsupported optimized operation {op:?} for {ty_s}"),
                })
            }
        };
        writeln!(out, "  %fast_v_{hid}_{} = {expr}", result.0)?;
        Ok(())
    };

    let emit_fast_block_instrs =
        |out: &mut String, blk: &crate::ir::IrBlock, gep_c: &mut u32| -> Result<(), CodegenError> {
            for (i_idx, instr) in blk.instrs[..blk.instrs.len() - 1].iter().enumerate() {
                match instr {
                    IrInstr::ConstInt { .. }
                    | IrInstr::ConstFloat { .. }
                    | IrInstr::ConstBool { .. } => {}
                    IrInstr::ListGet {
                        result,
                        list,
                        index,
                        ..
                    } => {
                        let acc = plan
                            .accesses
                            .iter()
                            .find(|a| a.block_id == blk.id && a.instr_idx == i_idx && !a.is_set)
                            .expect("versioned ListGet access entry");
                        let (li, _) = list_slots[list];
                        *gep_c += 1;
                        let vp = format!("%fvp_{}", *gep_c);
                        writeln!(
                            out,
                            "  {vp} = getelementptr inbounds {}, ptr %fast_raw_{hid}_{li}, i64 {}",
                            acc.elem_llvm_ty,
                            fval(*index)
                        )?;
                        writeln!(
                            out,
                            "  %fast_v_{hid}_{} = load {}, ptr {vp}, align {}, !tbaa !90005",
                            result.0,
                            acc.elem_llvm_ty,
                            elem_align(acc.elem_llvm_ty)
                        )?;
                    }
                    IrInstr::ListSet {
                        list, index, value, ..
                    } => {
                        let acc = plan
                            .accesses
                            .iter()
                            .find(|a| a.block_id == blk.id && a.instr_idx == i_idx && a.is_set)
                            .expect("versioned ListSet access entry");
                        let (li, _) = list_slots[list];
                        *gep_c += 1;
                        let vp = format!("%fvp_{}", *gep_c);
                        writeln!(
                            out,
                            "  {vp} = getelementptr inbounds {}, ptr %fast_raw_{hid}_{li}, i64 {}",
                            acc.elem_llvm_ty,
                            fval(*index)
                        )?;
                        writeln!(
                            out,
                            "  store {} {}, ptr {vp}, align {}, !tbaa !90005",
                            acc.elem_llvm_ty,
                            fval(acc.value.unwrap_or(*value)),
                            elem_align(acc.elem_llvm_ty)
                        )?;
                    }
                    IrInstr::Cast {
                        result,
                        operand,
                        from_ty,
                        to_ty,
                    } => {
                        let from_s = emitted_types
                            .get(operand)
                            .cloned()
                            .or_else(|| llvm_type_complete(from_ty).ok())
                            .unwrap_or_else(|| "i64".to_owned());
                        let dst = format!("%fast_v_{hid}_{}", result.0);
                        emit_scalar_cast(out, &dst, from_ty, &from_s, to_ty, &fval(*operand))?;
                    }
                    IrInstr::BinOp {
                        result,
                        op,
                        lhs,
                        rhs,
                        ty,
                    } => {
                        emit_fast_scalar_binop(
                            out,
                            *result,
                            op,
                            *lhs,
                            *rhs,
                            ty,
                            plan.wrap_add_iv_next && *result == plan.iv_next_id,
                        )?;
                    }
                    _ => {}
                }
            }
            Ok(())
        };

    for instr in &hdr_blk.instrs[..hdr_blk.instrs.len() - 1] {
        if let IrInstr::BinOp {
            result,
            op,
            lhs,
            rhs,
            ty,
        } = instr
        {
            emit_fast_scalar_binop(out, *result, op, *lhs, *rhs, ty, false)?;
        }
    }
    let hdr_exit_target = if plan.gc_edge_exit.is_some() {
        format!("fast_exit_{hid}")
    } else {
        exit_lbl
    };
    writeln!(
        out,
        "  br i1 {}, label %fast_body_{hid}, label %{hdr_exit_target}, !prof !90008",
        fval(*hdr_cond)
    )?;

    if let Some(ref gce) = plan.gc_edge_exit {
        writeln!(out, "fast_exit_{hid}:")?;
        for &(ptr_id, kind) in &gce.releases {
            writeln!(
                out,
                "  call void @iris_release_kind(ptr {}, i32 {kind})",
                val(ptr_id)
            )?;
        }
        let real_exit_lbl = block_label_by_id(func.blocks(), gce.real_exit_id);
        writeln!(out, "  br label %{real_exit_lbl}")?;
    }

    // 6. fast_body (and fast_then/fast_else/fast_merge for diamond loops).
    writeln!(out, "fast_body_{hid}:")?;
    emit_fast_block_instrs(out, body_blk, gep_counter)?;
    if let Some(ref dm) = plan.diamond {
        let t_blk = block_map[&dm.then_id];
        let m_blk = block_map[&dm.merge_id];
        let Some(IrInstr::Br {
            args: t_br_args, ..
        }) = t_blk.instrs.last()
        else {
            return Ok(());
        };
        writeln!(
            out,
            "  br i1 {}, label %fast_then_{hid}, label %fast_else_{hid}",
            fval(dm.cond)
        )?;
        writeln!(out, "fast_then_{hid}:")?;
        emit_fast_block_instrs(out, t_blk, gep_counter)?;
        writeln!(out, "  br label %fast_merge_{hid}")?;
        writeln!(out, "fast_else_{hid}:")?;
        if let Some(id) = dm.else_id {
            emit_fast_block_instrs(out, block_map[&id], gep_counter)?;
        }
        writeln!(out, "  br label %fast_merge_{hid}")?;
        writeln!(out, "fast_merge_{hid}:")?;
        for (pi, mp) in m_blk.params.iter().enumerate() {
            let ty_s = llvm_type_complete(&mp.ty)?;
            let pname = format!("%fast_v_{hid}_{}", mp.id.0);
            writeln!(
                out,
                "  {pname} = phi {ty_s} [ {}, %fast_then_{hid} ], [ {}, %fast_else_{hid} ]",
                fval(t_br_args[pi]),
                fval(dm.else_args[pi])
            )?;
        }
        emit_fast_block_instrs(out, m_blk, gep_counter)?;
    }
    writeln!(out, "  br label %fast_hdr_{hid}")?;
    Ok(())
}
