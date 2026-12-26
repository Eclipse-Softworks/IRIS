use crate::ir::instr::IrInstr;
use crate::ir::module::IrModule;
use crate::ir::value::ValueId;
use crate::pass::opt::apply_replacements;
use crate::pass::PassError;
/// Phase 84: Function inlining pass.
use std::collections::{HashMap, HashSet};

pub struct InlinePass {
    pub max_instrs: usize,
}

impl Default for InlinePass {
    fn default() -> Self {
        Self { max_instrs: 20 }
    }
}

impl super::Pass for InlinePass {
    fn name(&self) -> &'static str {
        "inline"
    }

    fn run(&mut self, module: &mut IrModule) -> Result<(), PassError> {
        let threshold = self.max_instrs;
        let inlineable: HashMap<String, (usize, bool)> = module
            .functions
            .iter()
            .enumerate()
            .filter(|(_, f)| {
                // A body containing effect-handler machinery is not inlinable.
                //
                // `PushHandler` names a separately lifted handler function and
                // `ResumeCont` resumes through a continuation created by the
                // matching `PushHandler`; copying those instructions into a
                // caller detaches them from that pairing. Inlining a function
                // whose body is a `handle` expression produced IR referencing a
                // value that no longer existed --
                // "[after inline] operand[0] = %0 not defined" -- which only
                // became visible once `verify_uses_defined` was widened past
                // branch arguments. See known-issues #16.
                //
                // Skipping is a missed optimisation; inlining is a wrong answer.
                let has_handler = f.blocks.iter().any(|b| {
                    b.instrs.iter().any(|i| {
                        matches!(
                            i,
                            IrInstr::PushHandler { .. }
                                | IrInstr::PopHandler { .. }
                                | IrInstr::ResumeCont { .. }
                        )
                    })
                });
                let is_drop_dtor = module
                    .trait_impl_methods
                    .get("Drop")
                    .is_some_and(|impls| impls.iter().any(|(_, _, m)| m == &f.name));
                !has_handler && !is_drop_dtor && f.blocks.len() == 1 && {
                    let non_term = f.blocks[0]
                        .instrs
                        .iter()
                        .filter(|i| !i.is_terminator())
                        .count();
                    non_term <= threshold
                }
            })
            .filter_map(|(idx, f)| {
                // Only a return can be replaced by fallthrough in the caller.
                // In particular, dropping a panic would change control flow.
                match f.blocks[0].instrs.last()? {
                    IrInstr::Return { values } => Some((f.name.clone(), (idx, !values.is_empty()))),
                    _ => None,
                }
            })
            .collect();
        if inlineable.is_empty() {
            return Ok(());
        }

        let num_functions = module.functions.len();
        for caller_idx in 0..num_functions {
            let mut used: Option<HashSet<ValueId>> = None;
            let num_blocks = module.functions[caller_idx].blocks.len();
            for block_idx in 0..num_blocks {
                let instrs: Vec<IrInstr> = module.functions[caller_idx].blocks[block_idx]
                    .instrs
                    .clone();
                let mut alias_map: HashMap<ValueId, ValueId> = HashMap::new();
                let mut new_instrs: Vec<IrInstr> = Vec::new();

                for mut instr in instrs {
                    if !alias_map.is_empty() {
                        apply_replacements(&mut instr, &alias_map);
                    }

                    let inlined = if let IrInstr::Call {
                        result: call_result,
                        callee,
                        args,
                        ..
                    } = &instr
                    {
                        if let Some(&(callee_idx, has_value)) = inlineable.get(callee) {
                            // A unit call can still feed a return or a branch in
                            // another block. With no return operand to alias,
                            // keep that call. Discarded calls remain eligible.
                            let needs_result = !has_value
                                && call_result.is_some_and(|id| {
                                    used.get_or_insert_with(|| {
                                        module.functions[caller_idx]
                                            .blocks
                                            .iter()
                                            .flat_map(|b| &b.instrs)
                                            .flat_map(IrInstr::operands)
                                            .collect()
                                    })
                                    .contains(&id)
                                });
                            if callee_idx != caller_idx && !needs_result {
                                Some(inline_call(
                                    module,
                                    caller_idx,
                                    callee_idx,
                                    args,
                                    call_result,
                                    &mut alias_map,
                                ))
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    } else {
                        None
                    };

                    if let Some(mut extra) = inlined {
                        new_instrs.append(&mut extra);
                    } else {
                        new_instrs.push(instr);
                    }
                }
                module.functions[caller_idx].blocks[block_idx].instrs = new_instrs;

                // Propagate alias_map to all other blocks in the function.
                // IRIS IR allows cross-block references (entry-block values used
                // directly in later blocks without block-param threading), so any
                // inlined call result must be globally replaced everywhere.
                if !alias_map.is_empty() {
                    let other_blocks = module.functions[caller_idx].blocks.len();
                    for (other_idx, block) in module.functions[caller_idx]
                        .blocks
                        .iter_mut()
                        .take(other_blocks)
                        .enumerate()
                    {
                        if other_idx == block_idx {
                            continue;
                        }
                        for instr in &mut block.instrs {
                            apply_replacements(instr, &alias_map);
                        }
                        // Also update block params (their args in Br/CondBr are
                        // instructions, but the params themselves are definitions —
                        // no replacement needed there).
                    }
                }
            }
        }
        Ok(())
    }
}

fn inline_call(
    module: &mut IrModule,
    caller_idx: usize,
    callee_idx: usize,
    args: &[ValueId],
    call_result: &Option<ValueId>,
    alias_map: &mut HashMap<ValueId, ValueId>,
) -> Vec<IrInstr> {
    let mut val_map: HashMap<ValueId, ValueId> = HashMap::new();
    let callee_params: Vec<ValueId> = module.functions[callee_idx].blocks[0]
        .params
        .iter()
        .map(|p| p.id)
        .collect();
    for (i, pid) in callee_params.iter().enumerate() {
        if i < args.len() {
            val_map.insert(*pid, args[i]);
        }
    }
    let callee_instrs: Vec<IrInstr> = module.functions[callee_idx].blocks[0]
        .instrs
        .iter()
        .filter(|i| !i.is_terminator())
        .cloned()
        .collect();
    let callee_ret: Vec<ValueId> = module.functions[callee_idx].blocks[0]
        .instrs
        .last()
        .and_then(|i| {
            if let IrInstr::Return { values } = i {
                Some(values.clone())
            } else {
                None
            }
        })
        .unwrap_or_default();

    let callee_vt = module.functions[callee_idx].value_types.clone();
    // Positions for runtime errors: an inlined instruction keeps its own, in
    // the callee's file; one from the standard library, or without one,
    // takes the call's, as a failure in a function that was not inlined does.
    let callee_spans = module.functions[callee_idx].span_table.value_spans.clone();
    let call_site =
        call_result.and_then(|r| module.functions[caller_idx].span_table.get_for_val(r));
    let reported = |byte: &u32| {
        module
            .source
            .as_deref()
            .is_none_or(|src| src.locate(*byte).is_some())
    };
    let positions: Vec<Option<u32>> = callee_instrs
        .iter()
        .map(|ci| {
            ci.result()
                .and_then(|r| callee_spans.get(&r).copied())
                .filter(reported)
                .or(call_site)
        })
        .collect();
    let mut emitted: Vec<IrInstr> = Vec::new();
    for (mut ci, position) in callee_instrs.into_iter().zip(positions) {
        if let Some(old_result) = ci.result() {
            let fresh = module.functions[caller_idx].fresh_value();
            val_map.insert(old_result, fresh);
            set_result(&mut ci, fresh);
            if let Some(ty) = callee_vt.get(&old_result) {
                module.functions[caller_idx]
                    .value_types
                    .insert(fresh, ty.clone());
            }
            if let Some(byte) = position {
                module.functions[caller_idx]
                    .span_table
                    .value_spans
                    .insert(fresh, byte);
            }
        }
        apply_replacements(&mut ci, &val_map);
        emitted.push(ci);
    }

    if let Some(cr) = call_result {
        if let Some(&callee_ret_val) = callee_ret.first() {
            if let Some(&mapped_ret) = val_map.get(&callee_ret_val) {
                alias_map.insert(*cr, mapped_ret);
            }
        }
    }
    emitted
}

pub(crate) fn set_result(instr: &mut IrInstr, v: ValueId) {
    match instr {
        IrInstr::BinOp { result, .. } => *result = v,
        IrInstr::UnaryOp { result, .. } => *result = v,
        IrInstr::ConstFloat { result, .. } => *result = v,
        IrInstr::ConstInt { result, .. } => *result = v,
        IrInstr::ConstBool { result, .. } => *result = v,
        IrInstr::ConstStr { result, .. } => *result = v,
        IrInstr::TensorOp { result, .. } => *result = v,
        IrInstr::Cast { result, .. } => *result = v,
        IrInstr::Load { result, .. } => *result = v,
        IrInstr::Call { result, .. } => *result = Some(v),
        IrInstr::CallExtern { result, .. } => *result = Some(v),
        IrInstr::CallClosure { result, .. } => *result = Some(v),
        IrInstr::MakeStruct { result, .. } => *result = v,
        IrInstr::GetField { result, .. } => *result = v,
        IrInstr::MakeTraitObject { result, .. } => *result = v,
        IrInstr::DynCall { result, .. } => *result = v,
        IrInstr::MakeVariant { result, .. } => *result = v,
        IrInstr::ExtractVariantField { result, .. } => *result = v,
        IrInstr::MakeTuple { result, .. } => *result = v,
        IrInstr::GetElement { result, .. } => *result = v,
        IrInstr::MakeClosure { result, .. } => *result = v,
        IrInstr::AllocArray { result, .. } => *result = v,
        IrInstr::ArrayCopy { result, .. } => *result = v,
        IrInstr::ArrayLoad { result, .. } => *result = v,
        IrInstr::Borrow { result, .. } => *result = v,
        IrInstr::Move { result, .. } => *result = v,
        IrInstr::EnterBlock { .. }
        | IrInstr::ExitBlock { .. }
        | IrInstr::EnterScope { .. }
        | IrInstr::ExitScope { .. }
        | IrInstr::Drop { .. } => {}
        IrInstr::ChanNew { result, .. } => *result = v,
        IrInstr::ChanRecv { result, .. } => *result = v,
        IrInstr::TaskGroupNew { result, .. } => *result = v,
        IrInstr::AtomicNew { result, .. } => *result = v,
        IrInstr::AtomicLoad { result, .. } => *result = v,
        IrInstr::CellNew { result, .. } => *result = v,
        IrInstr::CellLoad { result, .. } => *result = v,
        IrInstr::AtomicAdd { result, .. } => *result = v,
        IrInstr::MutexNew { result, .. } => *result = v,
        IrInstr::MutexLock { result, .. } => *result = v,
        IrInstr::MakeSome { result, .. } => *result = v,
        IrInstr::MakeNone { result, .. } => *result = v,
        IrInstr::IsSome { result, .. } => *result = v,
        IrInstr::OptionUnwrap { result, .. } => *result = v,
        IrInstr::MakeOk { result, .. } => *result = v,
        IrInstr::MakeErr { result, .. } => *result = v,
        IrInstr::IsOk { result, .. } => *result = v,
        IrInstr::ResultUnwrap { result, .. } => *result = v,
        IrInstr::ResultUnwrapErr { result, .. } => *result = v,
        IrInstr::Sparsify { result, .. } => *result = v,
        IrInstr::Densify { result, .. } => *result = v,
        IrInstr::MakeGrad { result, .. } => *result = v,
        IrInstr::GradValue { result, .. } => *result = v,
        IrInstr::GradTangent { result, .. } => *result = v,
        IrInstr::StrLen { result, .. } => *result = v,
        IrInstr::StrConcat { result, .. } => *result = v,
        IrInstr::StrContains { result, .. } => *result = v,
        IrInstr::StrStartsWith { result, .. } => *result = v,
        IrInstr::StrEndsWith { result, .. } => *result = v,
        IrInstr::StrToUpper { result, .. } => *result = v,
        IrInstr::StrToLower { result, .. } => *result = v,
        IrInstr::StrTrim { result, .. } => *result = v,
        IrInstr::StrRepeat { result, .. } => *result = v,
        IrInstr::ValueToStr { result, .. } => *result = v,
        IrInstr::ReadLine { result } => *result = v,
        IrInstr::ReadI64 { result } => *result = v,
        IrInstr::ReadF64 { result } => *result = v,
        IrInstr::ParseI64 { result, .. } => *result = v,
        IrInstr::ParseF64 { result, .. } => *result = v,
        IrInstr::StrIndex { result, .. } => *result = v,
        IrInstr::StrSlice { result, .. } => *result = v,
        IrInstr::StrFind { result, .. } => *result = v,
        IrInstr::StrReplace { result, .. } => *result = v,
        IrInstr::ListNew { result, .. } => *result = v,
        IrInstr::ListLen { result, .. } => *result = v,
        IrInstr::ListGet { result, .. } => *result = v,
        IrInstr::ListPop { result, .. } => *result = v,
        IrInstr::MapNew { result, .. } => *result = v,
        IrInstr::MapGet { result, .. } => *result = v,
        IrInstr::MapContains { result, .. } => *result = v,
        IrInstr::MapLen { result, .. } => *result = v,
        IrInstr::FileReadAll { result, .. } => *result = v,
        IrInstr::FileWriteAll { result, .. } => *result = v,
        IrInstr::FileExists { result, .. } => *result = v,
        IrInstr::FileLines { result, .. } => *result = v,
        IrInstr::ListContains { result, .. } => *result = v,
        IrInstr::MapKeys { result, .. } => *result = v,
        IrInstr::MapValues { result, .. } => *result = v,
        IrInstr::ListConcat { result, .. } => *result = v,
        IrInstr::ListSlice { result, .. } => *result = v,
        IrInstr::ProcessArgs { result } => *result = v,
        IrInstr::EnvVar { result, .. } => *result = v,
        IrInstr::GetVariantTag { result, .. } => *result = v,
        IrInstr::StrEq { result, .. } => *result = v,
        IrInstr::StrSplit { result, .. } => *result = v,
        IrInstr::StrJoin { result, .. } => *result = v,
        IrInstr::NowMs { result } => *result = v,
        IrInstr::SleepMs { result, .. } => *result = v,
        IrInstr::DbOpen { result, .. } => *result = v,
        IrInstr::DbExec { result, .. } => *result = v,
        IrInstr::DbExecParams { result, .. } => *result = v,
        IrInstr::DbQuery { result, .. } => *result = v,
        IrInstr::DbQueryParams { result, .. } => *result = v,
        IrInstr::DbClose { result, .. } => *result = v,
        IrInstr::TcpConnect { result, .. } => *result = v,
        IrInstr::TcpListen { result, .. } => *result = v,
        IrInstr::TcpAccept { result, .. } => *result = v,
        IrInstr::TcpRead { result, .. } => *result = v,
        IrInstr::BuiltinCall { result, .. } => *result = v,

        // These five defined a result but sat in a `_ => {}` catch-all, so a
        // callee containing any of them kept the *callee's* ValueId after being
        // inlined into a caller that numbers its values independently. `nnz` in
        // a one-line helper was enough:
        //
        //   [after inline] main: block0 instr17 operand[0] = %28 not defined
        //
        // Found on 2026-08-16 while building the mutual-recursion trampoline,
        // which needs the same renumbering and would have inherited the hole.
        IrInstr::TapeRecord { result, .. } => *result = v,
        IrInstr::Backward { result, .. } => *result = v,
        IrInstr::TapeGrad { result, .. } => *result = v,
        IrInstr::SparseNnz { result, .. } => *result = v,
        IrInstr::ResumeCont { result, .. } => *result = v,

        // Everything below defines no result. Listed explicitly rather than
        // caught by `_`, so that adding an `IrInstr` variant fails the build
        // here instead of silently doing nothing -- which is exactly how the
        // five above were missed. This is the fifth defect of this shape in the
        // codebase (see known-issues #33, #42); an enumeration a human has to
        // remember to update has now been wrong every time it mattered.
        IrInstr::Store { .. }
        | IrInstr::Br { .. }
        | IrInstr::CondBr { .. }
        | IrInstr::Return { .. }
        | IrInstr::Retain { .. }
        | IrInstr::Release { .. }
        | IrInstr::SwitchVariant { .. }
        | IrInstr::ArrayStore { .. }
        | IrInstr::ChanSend { .. }
        | IrInstr::Spawn { .. }
        | IrInstr::TaskGroupSpawn { .. }
        | IrInstr::TaskGroupJoin { .. }
        | IrInstr::TaskGroupCancel { .. }
        | IrInstr::ParFor { .. }
        | IrInstr::AtomicStore { .. }
        | IrInstr::CellStore { .. }
        | IrInstr::MutexUnlock { .. }
        | IrInstr::Barrier
        | IrInstr::Print { .. }
        | IrInstr::Panic { .. }
        | IrInstr::ListPush { .. }
        | IrInstr::ListSet { .. }
        | IrInstr::MapSet { .. }
        | IrInstr::MapRemove { .. }
        | IrInstr::ListSort { .. }
        | IrInstr::ProcessExit { .. }
        | IrInstr::TcpWrite { .. }
        | IrInstr::TcpClose { .. }
        | IrInstr::PushHandler { .. }
        | IrInstr::PopHandler { .. } => {}
    }
}
