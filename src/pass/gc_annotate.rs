/// Phase 83 (upgraded to uniform +1 SSA ARC): GC Annotation Pass
///
/// Enforces a uniform `+1` ownership invariant across every heap-allocated
/// value (`str`, `list`, `map`, `option`, `result`, `chan`, `atomic`, `mutex`,
/// `grad`, `sparse`, `task_group`, `weak_ref`, `record`, `dyn Trait`, non-unit
/// `tuple`, closures, payload `choice` enums, non-scalar fixed arrays,
/// `tensor`, `task`):
///
/// 1. Every entry parameter of heap type receives a `Retain` on function entry
///    (except `__poll_*` param 0, which borrows the executor's task pointer).
/// 2. Every instruction producing a heap value receives a `Retain` right after
///    the instruction UNLESS that instruction already returns a `+1` owned
///    reference (`Call` to a module function, `CallClosure`, `DynCall`,
///    `ListPop`, `ChanRecv`, `AtomicLoad`, `map_entries`, async constructors, `ConstStr`).
/// 3. Raw-pointer container stores (`MakeStruct`, `MakeTraitObject`) retain
///    each stored heap field (`CellNew`/`CellStore` maintain RC atomically in
///    codegen).
/// 4. Exact per-SSA-value backward liveness determines where each tracked
///    value dies: immediately after its last intra-block use (after any
///    post-instruction `Retain`s on that instruction), at block entry if an
///    unused parameter, or on an outgoing CFG edge (splitting critical
///    conditional/switch edges with a trampoline block). Returning/panicking
///    transfers `+1` to the caller (retaining extra duplicates if the same
///    value appears multiple times in `Return.values`).
use std::collections::{HashMap, HashSet};

use crate::error::PassError;
use crate::ir::block::{BlockId, IrBlock};
use crate::ir::function::IrFunction;
use crate::ir::instr::{InstrId, IrInstr};
use crate::ir::module::IrModule;
use crate::ir::types::IrType;
use crate::ir::value::{ValueDef, ValueId};
use crate::pass::Pass;

pub struct GcAnnotatePass;

/// Source variables remain inspectable through their defining basic block
/// in debug builds. Keep releases on the same control-flow path and before
/// its terminator. Temporary values retain their normal last-use lifetime.
pub(crate) struct DebugLocalLifetimes;

impl Pass for DebugLocalLifetimes {
    fn name(&self) -> &'static str {
        "DebugLocalLifetimes"
    }

    fn run(&mut self, module: &mut IrModule) -> Result<(), PassError> {
        for func in &mut module.functions {
            for block in &mut func.blocks {
                if !block.instrs.last().is_some_and(IrInstr::is_terminator) {
                    continue;
                }
                let mut deferred = Vec::new();
                block.instrs.retain(|instr| {
                    if let IrInstr::Release { ptr, .. } = instr {
                        if func.value_names.contains_key(ptr) {
                            deferred.push(instr.clone());
                            return false;
                        }
                    }
                    true
                });
                let end = block.instrs.len() - 1;
                block.instrs.splice(end..end, deferred);
            }
        }
        Ok(())
    }
}

pub type EnumDefMap = HashMap<String, (Vec<String>, Vec<Vec<IrType>>)>;

/// Returns `true` for heap-allocated IR types, resolving pure tag-only `Enum`
/// types (all variants have 0 fields) to `false` when `enum_defs` is available.
pub(crate) fn is_heap_ty_with_enums(ty: &IrType, enum_defs: Option<&EnumDefMap>) -> bool {
    match ty {
        IrType::Str
        | IrType::List(_)
        | IrType::Map(_, _)
        | IrType::Option(_)
        | IrType::ResultType(_, _)
        | IrType::Chan(_)
        | IrType::Atomic(_)
        | IrType::Mutex(_)
        | IrType::Grad(_)
        | IrType::Sparse(_)
        | IrType::TaskGroup
        | IrType::WeakRef(_)
        | IrType::Struct { .. }
        | IrType::TraitObject { .. }
        | IrType::Fn { .. }
        | IrType::Tensor { .. }
        | IrType::Task(_) => true,
        IrType::Tuple(elems) => !elems.is_empty(),
        IrType::Array { elem, .. } => !matches!(elem.as_ref(), IrType::Scalar(_)),
        IrType::Enum { name, .. } => {
            if let Some(defs) = enum_defs {
                if let Some((_, variants_fields)) = defs.get(name) {
                    return !variants_fields.iter().all(|fs| fs.is_empty());
                }
            }
            true
        }
        _ => false,
    }
}

impl Pass for GcAnnotatePass {
    fn name(&self) -> &'static str {
        "GcAnnotate"
    }

    fn run(&mut self, module: &mut IrModule) -> Result<(), PassError> {
        let enum_defs = module.enum_defs.clone();
        let module_fns: HashSet<String> = module.functions.iter().map(|f| f.name.clone()).collect();
        let borrowed_params = compute_borrowed_params(module, &enum_defs);
        let mut stack_map: HashMap<String, HashSet<ValueId>> = HashMap::new();
        for func in &module.functions {
            let stack_structs = compute_non_escaping_structs(func, &enum_defs, &borrowed_params);
            if !stack_structs.is_empty() {
                stack_map.insert(func.name.clone(), stack_structs);
            }
        }
        module.stack_struct_values = stack_map;
        let empty_borrowed: Vec<bool> = Vec::new();
        let empty_stack: HashSet<ValueId> = HashSet::new();
        for func in &mut module.functions {
            let fn_borrowed = borrowed_params
                .get(&func.name)
                .map(Vec::as_slice)
                .unwrap_or(&empty_borrowed);
            let fn_stack = module
                .stack_struct_values
                .get(&func.name)
                .unwrap_or(&empty_stack);
            annotate_function(
                func,
                &module_fns,
                &enum_defs,
                fn_borrowed,
                &borrowed_params,
                fn_stack,
            );
        }
        Ok(())
    }
}

fn has_async_or_effect_suspend(func: &IrFunction) -> bool {
    func.blocks.iter().any(|b| {
        b.instrs.iter().any(|instr| match instr {
            IrInstr::BuiltinCall { name, .. } => name.starts_with("async_"),
            IrInstr::PushHandler { .. } | IrInstr::ResumeCont { .. } => true,
            _ => false,
        })
    })
}

fn branch_targets_entry_block(func: &IrFunction) -> bool {
    let Some(entry_id) = func.blocks.first().map(|b| b.id) else {
        return false;
    };
    func.blocks.iter().any(|b| {
        b.terminator().is_some_and(|term| match term {
            IrInstr::Br { target, .. } => *target == entry_id,
            IrInstr::CondBr {
                then_block,
                else_block,
                ..
            } => *then_block == entry_id || *else_block == entry_id,
            IrInstr::SwitchVariant {
                arms,
                default_block,
                ..
            } => arms.iter().any(|(_, t)| *t == entry_id) || *default_block == Some(entry_id),
            _ => false,
        })
    })
}

fn is_readonly_borrowed_use(
    instr: &IrInstr,
    val: ValueId,
    borrowed_params: &HashMap<String, Vec<bool>>,
    value_types: &HashMap<ValueId, IrType>,
) -> bool {
    match instr {
        IrInstr::GetField { base, .. } => *base == val,
        IrInstr::GetElement { base, .. } => *base == val,
        IrInstr::ExtractVariantField { operand, .. }
        | IrInstr::GetVariantTag { operand, .. }
        | IrInstr::IsSome { operand, .. }
        | IrInstr::OptionUnwrap { operand, .. }
        | IrInstr::IsOk { operand, .. }
        | IrInstr::ResultUnwrap { operand, .. }
        | IrInstr::ResultUnwrapErr { operand, .. }
        | IrInstr::StrLen { operand, .. }
        | IrInstr::ValueToStr { operand, .. }
        | IrInstr::Print { operand } => *operand == val,
        IrInstr::SwitchVariant { scrutinee, .. } => *scrutinee == val,
        IrInstr::ListLen { list, .. }
        | IrInstr::ListGet { list, .. }
        | IrInstr::ListContains { list, .. } => {
            *list == val || matches!(instr, IrInstr::ListContains { value, .. } if *value == val)
        }
        IrInstr::ListSet { list, value, .. } => {
            *list == val
                && *value != val
                && value_types
                    .get(value)
                    .is_some_and(|ty| matches!(ty, IrType::Scalar(_)))
        }
        IrInstr::MapLen { map, .. }
        | IrInstr::MapGet { map, .. }
        | IrInstr::MapContains { map, .. }
        | IrInstr::MapKeys { map, .. }
        | IrInstr::MapValues { map, .. } => *map == val,
        IrInstr::ArrayLoad { array, .. } => *array == val,
        IrInstr::StrEq { lhs, rhs, .. } | IrInstr::StrConcat { lhs, rhs, .. } => {
            *lhs == val || *rhs == val
        }
        IrInstr::StrContains {
            haystack, needle, ..
        } => *haystack == val || *needle == val,
        IrInstr::StrStartsWith {
            haystack, prefix, ..
        } => *haystack == val || *prefix == val,
        IrInstr::StrEndsWith {
            haystack, suffix, ..
        } => *haystack == val || *suffix == val,
        IrInstr::Call { callee, args, .. } => borrowed_params.get(callee).is_some_and(|mask| {
            args.iter()
                .enumerate()
                .all(|(i, a)| *a != val || mask.get(i).copied().unwrap_or(false))
        }),
        _ => false,
    }
}

/// Computes which heap-typed entry parameters of each function are pure `+0`
/// read-only borrows that never escape, so callers and callees can elide RC ops.
pub(crate) fn compute_borrowed_params(
    module: &IrModule,
    enum_defs: &EnumDefMap,
) -> HashMap<String, Vec<bool>> {
    let mut indirectly_called: HashSet<String> = HashSet::new();
    for func in &module.functions {
        for block in &func.blocks {
            for instr in &block.instrs {
                if let IrInstr::MakeClosure { fn_name, .. } = instr {
                    indirectly_called.insert(fn_name.clone());
                }
            }
        }
    }
    for entries in module.trait_impl_methods.values() {
        for (_, _, mangled) in entries {
            indirectly_called.insert(mangled.clone());
        }
    }

    let mut borrowed: HashMap<String, Vec<bool>> = HashMap::with_capacity(module.functions.len());
    for func in &module.functions {
        let eligible = !func.blocks.is_empty()
            && !func.name.starts_with("__poll_")
            && func.capture_count == 0
            && !indirectly_called.contains(&func.name)
            && !branch_targets_entry_block(func)
            && !has_async_or_effect_suspend(func);
        let mask = if eligible {
            func.blocks[0]
                .params
                .iter()
                .map(|p| is_heap_ty_with_enums(&p.ty, Some(enum_defs)))
                .collect()
        } else {
            vec![false; func.blocks.first().map_or(0, |b| b.params.len())]
        };
        borrowed.insert(func.name.clone(), mask);
    }

    let mut changed = true;
    while changed {
        changed = false;
        for func in &module.functions {
            let Some(cur_mask) = borrowed.get(&func.name).cloned() else {
                continue;
            };
            if !cur_mask.iter().any(|&b| b) {
                continue;
            }
            let mut next_mask = cur_mask.clone();
            for (pi, param) in func.blocks[0].params.iter().enumerate() {
                if !next_mask[pi] {
                    continue;
                }
                let p_id = param.id;
                let still_borrowed = func.blocks.iter().all(|b| {
                    b.instrs.iter().all(|instr| {
                        let ops = instr.operands();
                        !ops.contains(&p_id)
                            || is_readonly_borrowed_use(instr, p_id, &borrowed, &func.value_types)
                    })
                });
                if !still_borrowed {
                    next_mask[pi] = false;
                }
            }
            if next_mask != cur_mask {
                borrowed.insert(func.name.clone(), next_mask);
                changed = true;
            }
        }
    }
    borrowed
}

/// Identifies local scalar-field-only `MakeStruct` values whose address never
/// escapes (only read via `GetField` or `+0` borrowed calls) for stack `alloca`.
pub(crate) fn compute_non_escaping_structs(
    func: &IrFunction,
    enum_defs: &EnumDefMap,
    borrowed_params: &HashMap<String, Vec<bool>>,
) -> HashSet<ValueId> {
    if func.name.starts_with("__poll_") || has_async_or_effect_suspend(func) {
        return HashSet::new();
    }
    let mut candidates: Vec<ValueId> = Vec::new();
    for block in &func.blocks {
        for instr in &block.instrs {
            if let IrInstr::MakeStruct {
                result,
                result_ty: IrType::Struct { fields, .. },
                ..
            } = instr
            {
                let scalar_only = fields
                    .iter()
                    .all(|(_, fty)| !is_heap_ty_with_enums(fty, Some(enum_defs)));
                if scalar_only {
                    candidates.push(*result);
                }
            }
        }
    }
    if candidates.is_empty() {
        return HashSet::new();
    }

    let mut out = HashSet::new();
    for r in candidates {
        let non_escaping = func.blocks.iter().all(|b| {
            b.instrs.iter().all(|instr| {
                let ops = instr.operands();
                if !ops.contains(&r) {
                    return true;
                }
                match instr {
                    IrInstr::GetField { base, .. } => *base == r,
                    IrInstr::Call { callee, args, .. } => {
                        borrowed_params.get(callee).is_some_and(|mask| {
                            args.iter()
                                .enumerate()
                                .all(|(k, a)| *a != r || mask.get(k).copied().unwrap_or(false))
                        })
                    }
                    _ => false,
                }
            })
        });
        if non_escaping {
            out.insert(r);
        }
    }
    out
}

fn returns_owned_ref(instr: &IrInstr, module_fns: &HashSet<String>) -> bool {
    match instr {
        IrInstr::Call { callee, .. } => module_fns.contains(callee),
        IrInstr::CallClosure { .. }
        | IrInstr::DynCall { .. }
        | IrInstr::ListPop { .. }
        | IrInstr::AtomicLoad { .. }
        | IrInstr::ChanRecv { .. } => true,
        IrInstr::BuiltinCall { name, .. } => {
            name == "map_entries"
                || matches!(
                    name.as_str(),
                    "async_task_new"
                        | "async_sleep"
                        | "async_yield"
                        | "async_recv"
                        | "async_any"
                        | "async_readable"
                        | "async_writable"
                        | "tcp_connect_async"
                        | "tcp_write_async"
                        | "http_get_async"
                )
        }
        _ => false,
    }
}

fn post_instr_retains(
    instr: &IrInstr,
    tracked: &HashSet<ValueId>,
    module_fns: &HashSet<String>,
) -> Vec<ValueId> {
    let mut retains = Vec::new();
    if let Some(r) = instr.result() {
        if tracked.contains(&r) && !returns_owned_ref(instr, module_fns) {
            retains.push(r);
        }
    }
    match instr {
        IrInstr::MakeStruct { fields, .. } => {
            for field in fields {
                if tracked.contains(field) {
                    retains.push(*field);
                }
            }
        }
        IrInstr::MakeTraitObject { value, .. } => {
            if tracked.contains(value) {
                retains.push(*value);
            }
        }
        _ => {}
    }
    retains
}

fn block_successors(block: &IrBlock) -> Vec<BlockId> {
    match block.terminator() {
        Some(IrInstr::Br { target, .. }) => vec![*target],
        Some(IrInstr::CondBr {
            then_block,
            else_block,
            ..
        }) => vec![*then_block, *else_block],
        Some(IrInstr::SwitchVariant {
            arms,
            default_block,
            ..
        }) => {
            let mut succs: Vec<BlockId> = arms.iter().map(|(_, b)| *b).collect();
            if let Some(d) = default_block {
                succs.push(*d);
            }
            succs
        }
        _ => vec![],
    }
}

fn outgoing_edges<'a>(
    term: Option<&'a IrInstr>,
    block_by_id: &HashMap<BlockId, usize>,
) -> Vec<(usize, &'a [ValueId])> {
    match term {
        Some(IrInstr::Br { target, args }) => block_by_id
            .get(target)
            .map(|&idx| vec![(idx, args.as_slice())])
            .unwrap_or_default(),
        Some(IrInstr::CondBr {
            then_block,
            then_args,
            else_block,
            else_args,
            ..
        }) => {
            let mut out = Vec::with_capacity(2);
            if let Some(&t_idx) = block_by_id.get(then_block) {
                out.push((t_idx, then_args.as_slice()));
            }
            if let Some(&e_idx) = block_by_id.get(else_block) {
                out.push((e_idx, else_args.as_slice()));
            }
            out
        }
        Some(IrInstr::SwitchVariant {
            arms,
            default_block,
            ..
        }) => {
            let mut out = Vec::with_capacity(arms.len() + 1);
            for (_, target) in arms {
                if let Some(&t_idx) = block_by_id.get(target) {
                    out.push((t_idx, &[][..]));
                }
            }
            if let Some(def) = default_block {
                if let Some(&d_idx) = block_by_id.get(def) {
                    out.push((d_idx, &[][..]));
                }
            }
            out
        }
        _ => Vec::new(),
    }
}

fn compute_edge_actions(
    alive: &HashSet<ValueId>,
    target_live_in: &HashSet<ValueId>,
    target_params: &[crate::ir::value::BlockParam],
    edge_args: &[ValueId],
    tracked: &HashSet<ValueId>,
    val_ty: &HashMap<ValueId, IrType>,
) -> Vec<IrInstr> {
    let mut vals: Vec<ValueId> = alive.iter().copied().collect();
    vals.sort_by_key(|v| v.0);
    let mut retains = Vec::new();
    let mut releases = Vec::new();

    for v in vals {
        let param_uses = edge_args
            .iter()
            .enumerate()
            .filter(|(pi, a)| {
                **a == v
                    && target_params
                        .get(*pi)
                        .is_some_and(|p| tracked.contains(&p.id))
            })
            .count();
        let needed = usize::from(target_live_in.contains(&v)) + param_uses;
        if needed > 1 {
            for _ in 0..(needed - 1) {
                retains.push(IrInstr::Retain { ptr: v });
            }
        } else if needed == 0 {
            releases.push(IrInstr::Release {
                ptr: v,
                ty: val_ty[&v].clone(),
            });
        }
    }

    retains.extend(releases);
    retains
}

fn compute_borrowed_extracted(
    func: &IrFunction,
    reachable: &[bool],
    enum_defs: &EnumDefMap,
    borrowed_params: &[bool],
    all_borrowed_params: &HashMap<String, Vec<bool>>,
) -> HashSet<ValueId> {
    if func.name.starts_with("__poll_") || has_async_or_effect_suspend(func) {
        return HashSet::new();
    }
    let mut borrowed_roots: HashSet<ValueId> = HashSet::new();
    for (pi, param) in func.blocks[0].params.iter().enumerate() {
        if borrowed_params.get(pi).copied().unwrap_or(false)
            && is_heap_ty_with_enums(&param.ty, Some(enum_defs))
        {
            borrowed_roots.insert(param.id);
        }
    }
    if borrowed_roots.is_empty() {
        return HashSet::new();
    }

    let mut extracted_candidates: Vec<(ValueId, ValueId)> = Vec::new();
    for (bi, block) in func.blocks.iter().enumerate() {
        if !reachable[bi] {
            continue;
        }
        for instr in &block.instrs {
            if let IrInstr::ExtractVariantField {
                result, operand, ..
            } = instr
            {
                if func
                    .value_types
                    .get(result)
                    .is_some_and(|ty| is_heap_ty_with_enums(ty, Some(enum_defs)))
                {
                    extracted_candidates.push((*result, *operand));
                }
            }
        }
    }
    if extracted_candidates.is_empty() {
        return HashSet::new();
    }

    let mut candidate_readonly: HashSet<ValueId> = HashSet::new();
    for &(res, _) in &extracted_candidates {
        let ok = func.blocks.iter().enumerate().all(|(bi, b)| {
            !reachable[bi]
                || b.instrs.iter().all(|instr| {
                    let ops = instr.operands();
                    !ops.contains(&res)
                        || is_readonly_borrowed_use(
                            instr,
                            res,
                            all_borrowed_params,
                            &func.value_types,
                        )
                })
        });
        if ok {
            candidate_readonly.insert(res);
        }
    }

    let mut borrowed_extracted: HashSet<ValueId> = HashSet::new();
    let mut changed = true;
    while changed {
        changed = false;
        for &(res, op) in &extracted_candidates {
            if candidate_readonly.contains(&res)
                && !borrowed_extracted.contains(&res)
                && (borrowed_roots.contains(&op) || borrowed_extracted.contains(&op))
            {
                borrowed_extracted.insert(res);
                changed = true;
            }
        }
    }
    borrowed_extracted
}

fn annotate_function(
    func: &mut IrFunction,
    module_fns: &HashSet<String>,
    enum_defs: &EnumDefMap,
    borrowed_params: &[bool],
    all_borrowed_params: &HashMap<String, Vec<bool>>,
    stack_structs: &HashSet<ValueId>,
) {
    let n = func.blocks.len();
    if n == 0 {
        return;
    }

    let mut block_by_id: HashMap<BlockId, usize> = HashMap::with_capacity(n);
    for (i, b) in func.blocks.iter().enumerate() {
        block_by_id.insert(b.id, i);
    }

    // 1. Reachability from entry block 0.
    let mut reachable = vec![false; n];
    {
        let mut stack = vec![0usize];
        reachable[0] = true;
        while let Some(bi) = stack.pop() {
            for succ in block_successors(&func.blocks[bi]) {
                if let Some(&s) = block_by_id.get(&succ) {
                    if !reachable[s] {
                        reachable[s] = true;
                        stack.push(s);
                    }
                }
            }
        }
    }

    // 2. Collect tracked heap SSA values H, their types, and their unique def blocks.
    let is_poll = func.name.starts_with("__poll_");
    let borrowed_extracted = compute_borrowed_extracted(
        func,
        &reachable,
        enum_defs,
        borrowed_params,
        all_borrowed_params,
    );
    let mut tracked: HashSet<ValueId> = HashSet::new();
    let mut val_ty: HashMap<ValueId, IrType> = HashMap::new();
    let mut def_block: HashMap<ValueId, usize> = HashMap::new();
    let mut entry_retain_params: Vec<ValueId> = Vec::new();

    for (bi, block) in func.blocks.iter().enumerate() {
        if !reachable[bi] {
            continue;
        }
        for (pi, param) in block.params.iter().enumerate() {
            if bi == 0
                && ((is_poll && pi == 0) || borrowed_params.get(pi).copied().unwrap_or(false))
            {
                continue;
            }
            if is_heap_ty_with_enums(&param.ty, Some(enum_defs)) {
                tracked.insert(param.id);
                val_ty.insert(param.id, param.ty.clone());
                def_block.insert(param.id, bi);
                if bi == 0 {
                    entry_retain_params.push(param.id);
                }
            }
        }
        for instr in &block.instrs {
            if let Some(r) = instr.result() {
                if matches!(instr, IrInstr::ConstStr { .. })
                    || stack_structs.contains(&r)
                    || borrowed_extracted.contains(&r)
                {
                    continue;
                }
                if let Some(ty) = func.value_types.get(&r) {
                    if is_heap_ty_with_enums(ty, Some(enum_defs)) {
                        tracked.insert(r);
                        val_ty.insert(r, ty.clone());
                        def_block.insert(r, bi);
                    }
                }
            }
        }
    }

    if tracked.is_empty() {
        return;
    }

    // 3. Dominator sets across reachable blocks.
    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (i, block) in func.blocks.iter().enumerate() {
        if !reachable[i] {
            continue;
        }
        for succ in block_successors(block) {
            if let Some(&s) = block_by_id.get(&succ) {
                if reachable[s] {
                    preds[s].push(i);
                }
            }
        }
    }

    let all_reachable: HashSet<usize> = (0..n).filter(|&i| reachable[i]).collect();
    let mut dom: Vec<HashSet<usize>> = vec![HashSet::new(); n];
    dom[0].insert(0);
    for i in 1..n {
        if reachable[i] {
            dom[i] = all_reachable.clone();
        }
    }
    let mut dom_changed = true;
    while dom_changed {
        dom_changed = false;
        for i in 1..n {
            if !reachable[i] || preds[i].is_empty() {
                continue;
            }
            let mut new_dom = all_reachable.clone();
            for &p in &preds[i] {
                new_dom = new_dom.intersection(&dom[p]).copied().collect();
            }
            new_dom.insert(i);
            if new_dom != dom[i] {
                dom[i] = new_dom;
                dom_changed = true;
            }
        }
    }

    // 4. Split blocks into body vs terminator, collect defs and uses.
    let mut body_ends: Vec<usize> = vec![0; n];
    let mut defs: Vec<HashSet<ValueId>> = vec![HashSet::new(); n];
    let mut body_uses: Vec<HashSet<ValueId>> = vec![HashSet::new(); n];
    let mut term_direct_uses: Vec<HashSet<ValueId>> = vec![HashSet::new(); n];

    for (bi, block) in func.blocks.iter().enumerate() {
        if !reachable[bi] {
            continue;
        }
        let body_end = if block.instrs.last().is_some_and(|i| i.is_terminator()) {
            block.instrs.len() - 1
        } else {
            block.instrs.len()
        };
        body_ends[bi] = body_end;

        for (pi, param) in block.params.iter().enumerate() {
            if bi == 0 && is_poll && pi == 0 {
                continue;
            }
            if tracked.contains(&param.id) {
                defs[bi].insert(param.id);
            }
        }
        for instr in &block.instrs[..body_end] {
            for op in instr.operands() {
                if tracked.contains(&op) {
                    body_uses[bi].insert(op);
                }
            }
            if let Some(r) = instr.result() {
                if tracked.contains(&r) {
                    defs[bi].insert(r);
                }
            }
        }
        if body_end < block.instrs.len() {
            match &block.instrs[body_end] {
                IrInstr::Return { values } => {
                    for v in values {
                        if tracked.contains(v) {
                            term_direct_uses[bi].insert(*v);
                        }
                    }
                }
                IrInstr::Panic { msg, .. } => {
                    if tracked.contains(msg) {
                        term_direct_uses[bi].insert(*msg);
                    }
                }
                IrInstr::SwitchVariant { scrutinee, .. } => {
                    if tracked.contains(scrutinee) {
                        term_direct_uses[bi].insert(*scrutinee);
                    }
                }
                _ => {}
            }
        }
    }

    // 5. Exact backward liveness fixed point over reachable blocks.
    let mut live_in: Vec<HashSet<ValueId>> = vec![HashSet::new(); n];
    let mut live_out: Vec<HashSet<ValueId>> = vec![HashSet::new(); n];
    let mut changed = true;
    while changed {
        changed = false;
        for bi in (0..n).rev() {
            if !reachable[bi] {
                continue;
            }
            let body_end = body_ends[bi];
            let term = func.blocks[bi].instrs.get(body_end);
            let mut new_out: HashSet<ValueId> = HashSet::new();
            for (s_idx, args_s) in outgoing_edges(term, &block_by_id) {
                if !reachable[s_idx] {
                    continue;
                }
                for &v in &live_in[s_idx] {
                    if dom[bi].contains(&def_block[&v]) {
                        new_out.insert(v);
                    }
                }
                for (pi, &arg) in args_s.iter().enumerate() {
                    if tracked.contains(&arg)
                        && dom[bi].contains(&def_block[&arg])
                        && func.blocks[s_idx]
                            .params
                            .get(pi)
                            .is_some_and(|p| tracked.contains(&p.id))
                    {
                        new_out.insert(arg);
                    }
                }
            }

            let mut new_in: HashSet<ValueId> = new_out.clone();
            new_in.extend(body_uses[bi].iter().copied());
            new_in.extend(term_direct_uses[bi].iter().copied());
            new_in.retain(|v| !defs[bi].contains(v) && dom[bi].contains(&def_block[v]));

            if new_out != live_out[bi] {
                live_out[bi] = new_out;
                changed = true;
            }
            if new_in != live_in[bi] {
                live_in[bi] = new_in;
                changed = true;
            }
        }
    }

    // 6. Rewrite reachable blocks with entry Retains, post-instruction Retains,
    //    exact last-use Releases, and edge Retain/Release trampolines.
    let mut new_trampolines: Vec<IrBlock> = Vec::new();
    let mut next_block_id = func.blocks.len() as u32;

    for bi in 0..n {
        if !reachable[bi] {
            continue;
        }
        let body_end = body_ends[bi];
        let orig_instrs = std::mem::take(&mut func.blocks[bi].instrs);
        let has_term = body_end < orig_instrs.len();
        let mut alive_at_term = live_out[bi].clone();
        if has_term {
            alive_at_term.extend(term_direct_uses[bi].iter().copied());
        }

        let mut last_body_use: HashMap<ValueId, usize> = HashMap::new();
        for (i, instr) in orig_instrs[..body_end].iter().enumerate() {
            for op in instr.operands() {
                if tracked.contains(&op) {
                    last_body_use.insert(op, i);
                }
            }
        }

        let mut new_instrs: Vec<IrInstr> = Vec::with_capacity(orig_instrs.len() + 8);
        if bi == 0 {
            for p in &entry_retain_params {
                new_instrs.push(IrInstr::Retain { ptr: *p });
            }
        }

        // Unused block params die immediately at block entry (after entry Retains).
        for (pi, param) in func.blocks[bi].params.iter().enumerate() {
            if bi == 0 && is_poll && pi == 0 {
                continue;
            }
            let pid = param.id;
            if tracked.contains(&pid)
                && !body_uses[bi].contains(&pid)
                && !alive_at_term.contains(&pid)
            {
                new_instrs.push(IrInstr::Release {
                    ptr: pid,
                    ty: val_ty[&pid].clone(),
                });
            }
        }

        let mut instrs_iter = orig_instrs.into_iter();
        for i in 0..body_end {
            let instr = instrs_iter.next().expect("body instruction exists");
            let retains = post_instr_retains(&instr, &tracked, module_fns);
            let res_opt = instr.result();
            let ops = instr.operands();
            new_instrs.push(instr);
            for r in retains {
                new_instrs.push(IrInstr::Retain { ptr: r });
            }

            if let Some(r) = res_opt {
                if tracked.contains(&r)
                    && !last_body_use.contains_key(&r)
                    && !alive_at_term.contains(&r)
                {
                    new_instrs.push(IrInstr::Release {
                        ptr: r,
                        ty: val_ty[&r].clone(),
                    });
                }
            }

            let mut dead_ops: Vec<ValueId> = Vec::new();
            for op in ops {
                if tracked.contains(&op)
                    && last_body_use.get(&op) == Some(&i)
                    && !alive_at_term.contains(&op)
                    && !dead_ops.contains(&op)
                {
                    dead_ops.push(op);
                }
            }
            dead_ops.sort_by_key(|v| v.0);
            for op in dead_ops {
                new_instrs.push(IrInstr::Release {
                    ptr: op,
                    ty: val_ty[&op].clone(),
                });
            }
        }

        if let Some(mut term) = instrs_iter.next() {
            match &mut term {
                IrInstr::Return { values } => {
                    let mut vals: Vec<ValueId> = alive_at_term.iter().copied().collect();
                    vals.sort_by_key(|v| v.0);
                    for v in vals {
                        let needed = values.iter().filter(|&&x| x == v).count();
                        if needed > 1 {
                            for _ in 0..(needed - 1) {
                                new_instrs.push(IrInstr::Retain { ptr: v });
                            }
                        }
                    }
                    new_instrs.push(term);
                }
                IrInstr::Panic { .. } | IrInstr::ProcessExit { .. } => {
                    new_instrs.push(term);
                }
                IrInstr::Br { target, args } => {
                    if let Some(&s_idx) = block_by_id.get(target) {
                        if reachable[s_idx] {
                            let actions = compute_edge_actions(
                                &alive_at_term,
                                &live_in[s_idx],
                                &func.blocks[s_idx].params,
                                args,
                                &tracked,
                                &val_ty,
                            );
                            new_instrs.extend(actions);
                        }
                    }
                    new_instrs.push(term);
                }
                IrInstr::CondBr {
                    then_block,
                    then_args,
                    else_block,
                    else_args,
                    ..
                } => {
                    let mut edge_cache: HashMap<(BlockId, Vec<ValueId>), BlockId> = HashMap::new();
                    let mut rewrite_branch = |target: &mut BlockId, args: &mut Vec<ValueId>| {
                        let Some(&s_idx) = block_by_id.get(target) else {
                            return;
                        };
                        if !reachable[s_idx] {
                            return;
                        }
                        let actions = compute_edge_actions(
                            &alive_at_term,
                            &live_in[s_idx],
                            &func.blocks[s_idx].params,
                            args,
                            &tracked,
                            &val_ty,
                        );
                        if actions.is_empty() {
                            return;
                        }
                        let key = (*target, args.clone());
                        let tramp_id = if let Some(&existing) = edge_cache.get(&key) {
                            existing
                        } else {
                            let id = BlockId(next_block_id);
                            next_block_id += 1;
                            let mut t_instrs = actions;
                            t_instrs.push(IrInstr::Br {
                                target: *target,
                                args: std::mem::take(args),
                            });
                            new_trampolines.push(IrBlock {
                                id,
                                name: Some(format!("gc_edge_{}", id.0)),
                                params: Vec::new(),
                                instrs: t_instrs,
                            });
                            edge_cache.insert(key, id);
                            id
                        };
                        *target = tramp_id;
                        args.clear();
                    };
                    rewrite_branch(then_block, then_args);
                    rewrite_branch(else_block, else_args);
                    new_instrs.push(term);
                }
                IrInstr::SwitchVariant {
                    arms,
                    default_block,
                    ..
                } => {
                    let mut edge_cache: HashMap<BlockId, BlockId> = HashMap::new();
                    let mut rewrite_switch = |target: &mut BlockId| {
                        let Some(&s_idx) = block_by_id.get(target) else {
                            return;
                        };
                        if !reachable[s_idx] {
                            return;
                        }
                        let actions = compute_edge_actions(
                            &alive_at_term,
                            &live_in[s_idx],
                            &func.blocks[s_idx].params,
                            &[],
                            &tracked,
                            &val_ty,
                        );
                        if actions.is_empty() {
                            return;
                        }
                        let tramp_id = if let Some(&existing) = edge_cache.get(target) {
                            existing
                        } else {
                            let id = BlockId(next_block_id);
                            next_block_id += 1;
                            let mut t_instrs = actions;
                            t_instrs.push(IrInstr::Br {
                                target: *target,
                                args: Vec::new(),
                            });
                            new_trampolines.push(IrBlock {
                                id,
                                name: Some(format!("gc_edge_{}", id.0)),
                                params: Vec::new(),
                                instrs: t_instrs,
                            });
                            edge_cache.insert(*target, id);
                            id
                        };
                        *target = tramp_id;
                    };
                    for (_, target) in arms.iter_mut() {
                        rewrite_switch(target);
                    }
                    if let Some(def) = default_block.as_mut() {
                        rewrite_switch(def);
                    }
                    new_instrs.push(term);
                }
                _ => {
                    new_instrs.push(term);
                }
            }
        }

        func.blocks[bi].instrs = new_instrs;
    }

    func.blocks.extend(new_trampolines);
    rebuild_value_defs(func);
}

fn rebuild_value_defs(func: &mut IrFunction) {
    let mut defs: HashMap<ValueId, ValueDef> = HashMap::new();
    for block in &func.blocks {
        for param in &block.params {
            defs.insert(param.id, ValueDef::BlockParam { block: block.id });
        }
        for (index, instr) in block.instrs.iter().enumerate() {
            if let Some(result) = instr.result() {
                defs.insert(
                    result,
                    ValueDef::InstrResult {
                        block: block.id,
                        instr: InstrId(index as u32),
                    },
                );
            }
        }
    }
    func.value_defs = defs;
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use crate::compile;
    use crate::EmitKind;

    #[test]
    fn branching_heap_alloc_compiles() {
        let src = r#"
            def pick(flag: bool) -> i64 {
                if flag {
                    val xs: list<i64> = list()
                    val _ = list_push(xs, 42)
                    list_get(xs, 0)
                } else {
                    0
                }
            }
        "#;
        let result = compile(src, "test", EmitKind::Ir);
        assert!(
            result.is_ok(),
            "branching heap alloc should compile: {:?}",
            result.err()
        );
    }

    #[test]
    fn linear_heap_alloc_retain_release_present() {
        let src = r#"
            def build() -> i64 {
                val xs: list<i64> = list()
                val _ = list_push(xs, 1)
                val _ = list_push(xs, 2)
                list_len(xs)
            }
        "#;
        let ir = compile(src, "test", EmitKind::Ir).expect("should compile");
        assert!(ir.contains("retain"), "IR should contain retain: {}", ir);
        assert!(ir.contains("release"), "IR should contain release: {}", ir);
    }

    #[test]
    fn module_call_returns_plus_one_without_duplicate_retain() {
        // Callees return +1 owned references; callers take ownership directly
        // without re-retaining and release at last use.
        let src = r#"
            def build(n: i64) -> list<i64> {
                val xs: list<i64> = list()
                var i = 0
                while i < n {
                    push(xs, i)
                    i = i + 1
                }
                xs
            }
            def count(n: i64) -> i64 {
                val xs = build(n)
                list_len(xs)
            }
        "#;
        let ir = compile(src, "test", EmitKind::Ir).expect("should compile");
        let lines: Vec<&str> = ir.lines().collect();
        let dup_retain = lines.windows(2).any(|w| {
            let call = w[0].trim();
            call.starts_with('%')
                && call.contains("= call @build")
                && w[1].trim().starts_with("retain ")
        });
        assert!(
            !dup_retain,
            "module call already returns +1 and must not double-retain: {}",
            ir
        );
        assert!(
            ir.contains("release"),
            "caller must release returned +1 reference at last use: {}",
            ir
        );
    }

    #[test]
    fn no_heap_no_gc_annotations() {
        let src = r#"
            def add(a: i64, b: i64) -> i64 { a + b }
        "#;
        let ir = compile(src, "test", EmitKind::Ir).expect("should compile");
        assert!(
            !ir.contains("retain"),
            "scalar fn should not have retain: {}",
            ir
        );
        assert!(
            !ir.contains("release"),
            "scalar fn should not have release: {}",
            ir
        );
    }

    #[test]
    fn returned_heap_alias_is_not_released() {
        let src = r#"
            def keep(flag: bool) -> list<i64> {
                val xs: list<i64> = list()
                val _ = list_push(xs, 1)
                val alias = if flag { xs } else { xs }
                alias
            }
        "#;
        let ir = compile(src, "test", EmitKind::Ir).expect("should compile");
        assert!(
            !ir.contains("release %"),
            "returned heap alias should not be released before return:\n{}",
            ir
        );
    }

    #[test]
    fn returned_struct_owns_its_heap_field_cleanly() {
        let src = r#"
            record Boxed { xs: list<i64>, }
            def build(n: i64) -> Boxed {
                val xs: list<i64> = list()
                val _ = list_push(xs, n)
                Boxed { xs: xs }
            }
        "#;
        let ir = compile(src, "test", EmitKind::Ir).expect("should compile");
        let retain_count = ir
            .lines()
            .filter(|l| l.trim().starts_with("retain "))
            .count();
        let release_count = ir
            .lines()
            .filter(|l| l.trim().starts_with("release "))
            .count();
        assert_eq!(
            retain_count, 3,
            "expected retains for xs, field store into Boxed, and Boxed result:\n{}",
            ir
        );
        assert_eq!(
            release_count, 1,
            "expected exactly one release of local xs after Boxed retains its field:\n{}",
            ir
        );
    }

    #[test]
    fn discarded_heap_alloc_is_released_in_branch() {
        let src = r#"
            def drop_it(flag: bool) -> i64 {
                if flag {
                    val xs: list<i64> = list()
                    val _ = list_push(xs, 1)
                    val _n = list_len(xs)
                    1
                } else {
                    2
                }
            }
        "#;
        let ir = compile(src, "test", EmitKind::Ir).expect("should compile");
        assert!(
            ir.contains("release"),
            "a discarded branch-local list should be released: {}",
            ir
        );
    }

    #[test]
    fn borrowed_list_element_survives_caller() {
        let src = r#"
            def first(xs: &list<i64>) -> i64 {
                list_get(xs, 0)
            }
            def main() -> i64 {
                val xs = list()
                val _ = list_push(xs, 42)
                val n = first(xs)
                list_len(xs) + n
            }
        "#;
        let ir = compile(src, "test", EmitKind::Ir).expect("should compile");
        assert!(ir.contains("retain"), "IR should contain retain: {}", ir);
        assert!(ir.contains("release"), "IR should contain release: {}", ir);
    }

    #[test]
    fn diamond_branch_dead_value_releases_on_edge() {
        let src = r#"
            def maybe_use(flag: bool) -> i64 {
                val xs: list<i64> = list()
                val _ = list_push(xs, 7)
                if flag {
                    list_len(xs)
                } else {
                    0
                }
            }
        "#;
        let ir = compile(src, "test", EmitKind::Ir).expect("should compile");
        assert!(ir.contains("retain"), "IR should retain xs: {}", ir);
        assert!(
            ir.contains("release"),
            "IR should release xs on both branches (last-use and else edge): {}",
            ir
        );
    }

    #[test]
    fn panic_message_is_not_released_before_panic() {
        let src = "def main() -> i64 {\n    val n = 3;\n    assert(n > 5, \"n is \" + to_str(n));\n    return 0\n}\n";
        let ir = compile(src, "test", EmitKind::Ir).expect("should compile");
        let panic_val = ir
            .lines()
            .filter_map(|line| line.trim().strip_prefix("panic "))
            .next()
            .expect("expected a panic instruction in IR")
            .trim()
            .to_owned();
        let release_needle = format!("release {panic_val},");
        assert!(
            !ir.contains(&release_needle),
            "panic message {panic_val} must not be released before panic:\n{ir}"
        );
    }
}
