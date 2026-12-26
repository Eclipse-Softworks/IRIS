//! Async lowering: turns every `async def` poll function into a resumable
//! state machine.
//!
//! The lowerer compiles `async def f(params) -> T` into a constructor `f`
//! (create a task, store the arguments in its frame, schedule it) and a poll
//! function `__poll_f(task) -> T` holding the body, in which each `await` on an
//! unfinished task is an `async_await` placeholder. This pass, which runs last
//! so that every optimisation and the retain/release annotation have already
//! seen the straight-line body, rewrites each poll function so that:
//!
//! * every `return v` completes the task with `v` and returns 1 ("done");
//! * every value live across an `await` is stored in a raw slot of the task's
//!   frame right after it is defined and reloaded right before each use, so
//!   nothing depends on the native stack across a suspension (arguments are
//!   re-read from the slots the constructor filled, and constants are
//!   re-created at entry). The slot of a fixed array holds the array itself;
//! * each `await` splits its block: if the awaited task is already done,
//!   execution continues immediately; otherwise the task registers as a
//!   waiter and returns 0 ("pending"), and is re-polled when the awaited task
//!   completes. A variable lent with `&mut` lives in a cell on the stack: its
//!   value is moved into the frame here and into a new cell on the re-poll;
//! * a dispatcher at entry jumps to the continuation for the saved state.
//!
//! Because this is an IR-to-IR transformation, the interpreter and the native
//! backend run the same state machine.

use std::collections::{HashMap, HashSet};

use crate::diagnostics::Diagnostic;
use crate::error::PassError;
use crate::ir::block::{BlockId, IrBlock};
use crate::ir::function::IrFunction;
use crate::ir::instr::{BinOp, InstrId, IrInstr};
use crate::ir::module::IrModule;
use crate::ir::types::{DType, IrType};
use crate::ir::value::{ValueDef, ValueId};
use crate::lower::ASYNC_POLL_PREFIX;
use crate::pass::gc_annotate::is_heap_ty_with_enums;
use crate::pass::Pass;

pub struct AsyncLowerPass;

impl Pass for AsyncLowerPass {
    fn name(&self) -> &'static str {
        "async-lower"
    }

    fn run(&mut self, module: &mut IrModule) -> Result<(), PassError> {
        for function in &mut module.functions {
            if function.name.starts_with(ASYNC_POLL_PREFIX) {
                lower_poll_function(function)?;
            } else if function
                .blocks
                .iter()
                .flat_map(|b| &b.instrs)
                .any(|i| is_builtin(i, "async_await"))
            {
                return Err(error(
                    function,
                    "a suspending `await` appeared outside an async function",
                ));
            }
        }
        Ok(())
    }
}

/// `error` about `value`, where the program has it.
fn cannot_wait(function: &IrFunction, value: ValueId, problem: &str) -> PassError {
    let full = function.place_meta.value_spans.get(&value);
    let first = || function.span_table.get_for_val(value);
    let used = || {
        function.blocks.iter().find_map(|block| {
            let mut uses = block.instrs.iter().enumerate();
            uses.find_map(|(at, instr)| {
                let uses = instr.operands().contains(&value);
                uses.then(|| function.debug_span(block.id.0, at))?
            })
        })
    };
    let at = || first().or_else(used).map(|b| (b, b + 1));
    match full.map(|s| (s.start, s.end)).or_else(at) {
        Some((start, end)) => PassError::Diag {
            code: "E0202",
            diag: Box::new(
                Diagnostic::error(problem)
                    .with_code("E0202")
                    .with_primary_span(start, end, None),
            ),
        },
        None => error(function, problem),
    }
}

fn error(function: &IrFunction, detail: impl Into<String>) -> PassError {
    let name = &function.name;
    PassError::TypeError {
        func: name
            .strip_prefix(ASYNC_POLL_PREFIX)
            .unwrap_or(name)
            .to_owned(),
        detail: detail.into(),
    }
}

fn is_builtin(instr: &IrInstr, wanted: &str) -> bool {
    matches!(instr, IrInstr::BuiltinCall { name, .. } if name == wanted)
}

/// Where a value that lives across an `await` is kept while the task is
/// suspended.
#[derive(Clone, Copy)]
enum Slot {
    /// A constructor argument: its frame slot is never overwritten before the
    /// task completes, so each use simply reads it again.
    Arg(i64),
    /// A raw spill slot, written right after the value is defined.
    Spill(i64),
}

/// What outlives the awaits of a poll function.
struct Live {
    /// The values used after some await.
    values: Vec<ValueId>,
    /// The cells used after an await, by the result of that await.
    cells: HashMap<ValueId, Vec<ValueId>>,
}

/// Builds the new instructions and values of one poll function.
struct Rewriter<'f> {
    function: &'f mut IrFunction,
    task: ValueId,
    /// Integer constants used by the rewrite, materialised at entry (which
    /// dominates every block) once the rewrite is complete.
    constants: Vec<(ValueId, i64)>,
    constant_ids: HashMap<i64, ValueId>,
}

impl Rewriter<'_> {
    fn fresh(&mut self, ty: IrType) -> ValueId {
        let id = ValueId(self.function.next_value);
        self.function.next_value += 1;
        self.function.value_types.insert(id, ty);
        id
    }

    fn int(&mut self, value: i64) -> ValueId {
        if let Some(&id) = self.constant_ids.get(&value) {
            return id;
        }
        let id = self.fresh(IrType::Scalar(DType::I64));
        self.constants.push((id, value));
        self.constant_ids.insert(value, id);
        id
    }

    fn call(&mut self, name: &str, args: Vec<ValueId>, result_ty: IrType) -> (IrInstr, ValueId) {
        let result = self.fresh(result_ty.clone());
        (
            IrInstr::BuiltinCall {
                result,
                name: name.to_owned(),
                args,
                result_ty,
            },
            result,
        )
    }

    fn frame_get(&mut self, slot: i64, ty: IrType) -> (IrInstr, ValueId) {
        let task = self.task;
        let slot = self.int(slot);
        self.call("async_frame_get", vec![task, slot], ty)
    }

    /// Store `value` in a raw spill slot: the slot holds the value's bits, as
    /// a register would, without taking ownership of anything it points to.
    fn spill_store(&mut self, slot: i64, value: ValueId) -> IrInstr {
        let task = self.task;
        let slot = self.int(slot);
        self.call(
            "async_spill",
            vec![task, slot, value],
            IrType::Scalar(DType::I64),
        )
        .0
    }

    fn spill_load(&mut self, slot: i64, ty: IrType) -> (IrInstr, ValueId) {
        let task = self.task;
        let slot = self.int(slot);
        self.call("async_reload", vec![task, slot], ty)
    }

    /// Re-read a value kept across an await from wherever it lives.
    fn reload(&mut self, slot: Slot, ty: IrType) -> (IrInstr, ValueId) {
        match slot {
            Slot::Arg(slot) => self.frame_get(slot, ty),
            Slot::Spill(slot) => self.spill_load(slot, ty),
        }
    }

    fn push_block(&mut self, instrs: Vec<IrInstr>) -> BlockId {
        let id = BlockId(self.function.blocks.len() as u32);
        let mut block = IrBlock::new(id, None);
        block.instrs = instrs;
        self.function.blocks.push(block);
        id
    }
}

fn lower_poll_function(function: &mut IrFunction) -> Result<(), PassError> {
    if function.blocks.is_empty() {
        return Ok(());
    }
    if function
        .blocks
        .iter()
        .enumerate()
        .any(|(index, block)| block.id.0 as usize != index)
    {
        return Err(error(function, "internal error: block ids are not dense"));
    }
    let entry = function.blocks[0].id;
    let task = match function.blocks[0].params.as_slice() {
        [param] => param.id,
        _ => {
            return Err(error(
                function,
                "internal error: malformed async poll function",
            ))
        }
    };
    if function
        .blocks
        .iter()
        .any(|b| b.successors().contains(&entry))
    {
        return Err(error(
            function,
            "internal error: a branch re-enters an async function's entry block",
        ));
    }

    // Slots 0..n hold the constructor's arguments, read by the prologue the
    // lowerer emits; spills go after them.
    let constants: HashMap<ValueId, i64> = function
        .blocks
        .iter()
        .flat_map(|b| &b.instrs)
        .filter_map(|instr| match instr {
            IrInstr::ConstInt { result, value, .. } => Some((*result, *value)),
            _ => None,
        })
        .collect();
    let arg_slots: HashMap<ValueId, i64> = function
        .blocks
        .iter()
        .flat_map(|b| &b.instrs)
        .filter_map(|instr| match instr {
            IrInstr::BuiltinCall {
                result, name, args, ..
            } if name == "async_frame_get" => args
                .get(1)
                .and_then(|slot| constants.get(slot))
                .map(|&slot| (*result, slot)),
            _ => None,
        })
        .collect();
    let first_spill_slot = arg_slots.values().max().map_or(0, |max| max + 1);

    let mut rw = Rewriter {
        function,
        task,
        constants: Vec::new(),
        constant_ids: HashMap::new(),
    };

    // Constants are re-created at entry on every poll instead of being kept
    // in the frame.
    let hoisted = hoist_constants(rw.function);
    complete_on_return(&mut rw);
    let mut kept_in_registers: HashSet<ValueId> = hoisted
        .iter()
        .filter_map(IrInstr::result)
        .chain(rw.constant_ids.values().copied())
        .collect();
    kept_in_registers.insert(task);
    let live = live_across_awaits(rw.function, &kept_in_registers)?;
    let mut next_slot = first_spill_slot;
    let mut slots: HashMap<ValueId, Slot> = HashMap::new();
    for value in live.values {
        let slot = match arg_slots.get(&value) {
            Some(&arg) => Slot::Arg(arg),
            None => {
                next_slot += 1;
                Slot::Spill(next_slot - 1)
            }
        };
        slots.insert(value, slot);
    }
    spill(&mut rw, entry, &slots);
    let resume_points = split_at_awaits(&mut rw, next_slot, &live.cells);
    dispatch(&mut rw, entry, &resume_points, hoisted);

    let function = rw.function;
    function.return_ty = IrType::Scalar(DType::I64);
    rebuild_value_defs(function);
    Ok(())
}

/// Remove every constant from the body; `dispatch` re-creates them at entry,
/// which dominates every block and runs on every poll.
fn hoist_constants(function: &mut IrFunction) -> Vec<IrInstr> {
    let mut hoisted = Vec::new();
    for block in &mut function.blocks {
        let (constants, rest): (Vec<IrInstr>, Vec<IrInstr>) = std::mem::take(&mut block.instrs)
            .into_iter()
            .partition(|instr| {
                matches!(
                    instr,
                    IrInstr::ConstInt { .. }
                        | IrInstr::ConstFloat { .. }
                        | IrInstr::ConstBool { .. }
                        | IrInstr::ConstStr { .. }
                )
            });
        hoisted.extend(constants);
        block.instrs = rest;
    }
    hoisted
}

/// `return v` → `async_complete(task, v); return 1`.
fn complete_on_return(rw: &mut Rewriter) {
    for index in 0..rw.function.blocks.len() {
        let Some(IrInstr::Return { values }) = rw.function.blocks[index].instrs.last().cloned()
        else {
            continue;
        };
        let value = match values.first() {
            Some(&value) => value,
            None => rw.int(0),
        };
        let task = rw.task;
        let (complete, _) = rw.call(
            "async_complete",
            vec![task, value],
            IrType::Scalar(DType::I64),
        );
        let done = rw.int(1);
        let instrs = &mut rw.function.blocks[index].instrs;
        instrs.pop();
        instrs.push(complete);
        instrs.push(IrInstr::Return { values: vec![done] });
    }
}

/// Values and cells live immediately after some `await` (other than those in
/// `kept_in_registers` and that await's own result), in a stable order.
fn live_across_awaits(
    function: &IrFunction,
    kept_in_registers: &HashSet<ValueId>,
) -> Result<Live, PassError> {
    let new_cells: HashSet<ValueId> = function
        .blocks
        .iter()
        .flat_map(|b| &b.instrs)
        .filter(|instr| matches!(instr, IrInstr::CellNew { .. }))
        .filter_map(IrInstr::result)
        .collect();
    let block_count = function.blocks.len();
    let index_of: HashMap<BlockId, usize> = function
        .blocks
        .iter()
        .enumerate()
        .map(|(i, b)| (b.id, i))
        .collect();
    let succ: Vec<Vec<usize>> = function
        .blocks
        .iter()
        .map(|b| {
            b.successors()
                .iter()
                .filter_map(|s| index_of.get(s).copied())
                .collect()
        })
        .collect();

    // Backward dataflow: live_in(B) = uses(B) ∪ (live_out(B) − defs(B)),
    // with block parameters defined at block entry.
    let mut live_in: Vec<HashSet<ValueId>> = vec![HashSet::new(); block_count];
    let mut changed = true;
    while changed {
        changed = false;
        for b in (0..block_count).rev() {
            let mut live: HashSet<ValueId> = succ[b]
                .iter()
                .flat_map(|&s| live_in[s].iter().copied())
                .collect();
            for instr in function.blocks[b].instrs.iter().rev() {
                if let Some(result) = instr.result() {
                    live.remove(&result);
                }
                live.extend(instr.operands());
            }
            for param in &function.blocks[b].params {
                live.remove(&param.id);
            }
            if live != live_in[b] {
                live_in[b] = live;
                changed = true;
            }
        }
    }

    let mut spills: HashSet<ValueId> = HashSet::new();
    let mut cells: HashMap<ValueId, Vec<ValueId>> = HashMap::new();
    for (b, block) in function.blocks.iter().enumerate() {
        let mut live: HashSet<ValueId> = succ[b]
            .iter()
            .flat_map(|&s| live_in[s].iter().copied())
            .collect();
        for instr in block.instrs.iter().rev() {
            if is_builtin(instr, "async_await") {
                let own = instr.result();
                let (mut held, values): (Vec<_>, Vec<_>) = live
                    .iter()
                    .copied()
                    .filter(|v| !kept_in_registers.contains(v) && Some(*v) != own)
                    .partition(|v| new_cells.contains(v));
                spills.extend(values);
                held.sort_by_key(|v| v.0);
                cells.extend(own.map(|own| (own, held)));
            }
            if let Some(result) = instr.result() {
                live.remove(&result);
            }
            live.extend(instr.operands());
        }
    }

    let mut ordered: Vec<ValueId> = spills.into_iter().collect();
    ordered.sort_by_key(|v| v.0);
    let type_of = |value: &ValueId| Some((*value, function.value_types.get(value)?));
    let held = |cell: &ValueId| match type_of(cell)? {
        (cell, IrType::MutRef(held)) => Some((cell, held.as_ref())),
        _ => None,
    };
    let spilled = ordered.iter().filter_map(type_of);
    for (value, ty) in spilled.chain(cells.values().flatten().filter_map(held)) {
        let problem = match ty {
            IrType::Slice { .. } | IrType::MutRef(_) => {
                "a `&mut` borrow cannot be used after an `await`: what it points to moves \
when the task is suspended; borrow it again after the `await`"
            }
            _ => continue,
        };
        return Err(cannot_wait(function, value, problem));
    }
    Ok(Live {
        values: ordered,
        cells,
    })
}

/// Store each spilled value to its slot right after its definition, and
/// reload it right before each use.
fn spill(rw: &mut Rewriter, entry: BlockId, slots: &HashMap<ValueId, Slot>) {
    if slots.is_empty() {
        return;
    }
    for index in 0..rw.function.blocks.len() {
        let old = std::mem::take(&mut rw.function.blocks[index].instrs);
        let mut new: Vec<IrInstr> = Vec::with_capacity(old.len() * 2);
        if rw.function.blocks[index].id != entry {
            let params: Vec<(ValueId, i64)> = rw.function.blocks[index]
                .params
                .iter()
                .filter_map(|p| match slots.get(&p.id) {
                    Some(&Slot::Spill(slot)) => Some((p.id, slot)),
                    _ => None,
                })
                .collect();
            for (param, slot) in params {
                new.push(rw.spill_store(slot, param));
            }
        }
        for mut instr in old {
            let mut replacements: HashMap<ValueId, ValueId> = HashMap::new();
            for operand in instr.operands() {
                if replacements.contains_key(&operand) {
                    continue;
                }
                if let Some(&slot) = slots.get(&operand) {
                    let ty = rw
                        .function
                        .value_types
                        .get(&operand)
                        .cloned()
                        .unwrap_or(IrType::Scalar(DType::I64));
                    let (load, loaded) = rw.reload(slot, ty);
                    new.push(load);
                    replacements.insert(operand, loaded);
                }
            }
            if !replacements.is_empty() {
                crate::pass::opt::apply_replacements(&mut instr, &replacements);
            }
            // A fixed array is kept as a value: what is written to the copy
            // that was read back goes to the frame too.
            let written = match instr {
                IrInstr::ArrayStore { array, .. } => replacements
                    .iter()
                    .find(|(_, loaded)| **loaded == array)
                    .and_then(|(value, loaded)| match slots.get(value) {
                        Some(Slot::Spill(slot)) => Some((*slot, *loaded)),
                        _ => None,
                    }),
                _ => None,
            };
            let result = instr.result();
            new.push(instr);
            if let Some((slot, loaded)) = written {
                let store = rw.spill_store(slot, loaded);
                new.push(store);
            }
            if let Some((result, Slot::Spill(slot))) =
                result.and_then(|r| slots.get(&r).map(|&slot| (r, slot)))
            {
                let store = rw.spill_store(slot, result);
                new.push(store);
            }
        }
        rw.function.blocks[index].instrs = new;
    }
}

/// Split every block at each `await`; returns (state, where it resumes) pairs.
fn split_at_awaits(
    rw: &mut Rewriter,
    mut next_slot: i64,
    cells: &HashMap<ValueId, Vec<ValueId>>,
) -> Vec<(i64, BlockId)> {
    let mut resume_points: Vec<(i64, BlockId)> = Vec::new();
    let mut work: Vec<usize> = (0..rw.function.blocks.len()).collect();
    while let Some(index) = work.pop() {
        let Some(at) = rw.function.blocks[index]
            .instrs
            .iter()
            .position(|i| is_builtin(i, "async_await"))
        else {
            continue;
        };
        let mut instrs = std::mem::take(&mut rw.function.blocks[index].instrs);
        let after = instrs.split_off(at + 1);
        let IrInstr::BuiltinCall {
            result,
            args,
            result_ty,
            ..
        } = instrs.pop().expect("the await itself")
        else {
            unreachable!("position() found an await builtin")
        };
        let future = args[0];
        let future_ty = rw
            .function
            .value_types
            .get(&future)
            .cloned()
            .unwrap_or(IrType::Task(Box::new(result_ty.clone())));
        let state = resume_points.len() as i64 + 1;
        // A future that lives across this await (to be released after it)
        // already has a spill slot: it was just reloaded from it. Otherwise
        // it gets a slot of its own here.
        let spilled_at = instrs.iter().rev().find_map(|instr| match instr {
            IrInstr::BuiltinCall {
                result, name, args, ..
            } if *result == future && name == "async_reload" => args
                .get(1)
                .and_then(|slot| rw.constants.iter().find(|(id, _)| id == slot))
                .map(|&(_, slot)| slot),
            _ => None,
        });
        let (slot, save) = match spilled_at {
            Some(slot) => (slot, None),
            None => {
                let slot = next_slot;
                next_slot += 1;
                (slot, Some(rw.spill_store(slot, future)))
            }
        };
        let task = rw.task;

        // Continuation: reload the future, take its result, carry on.
        let (reload, reloaded) = rw.spill_load(slot, future_ty);
        let mut continuation = vec![
            reload,
            IrInstr::BuiltinCall {
                result,
                name: "async_result".to_owned(),
                args: vec![reloaded],
                result_ty,
            },
        ];
        continuation.extend(after);
        let continue_block = rw.push_block(continuation);
        work.push(continue_block.0 as usize);

        // Suspend: wait on the future and report "pending". Returning drops
        // the references that cells hold, so the frame takes its own; the
        // new cell takes it over.
        let mut suspend = Vec::new();
        let mut restore = Vec::new();
        for &cell in cells.get(&result).into_iter().flatten() {
            let Some(IrType::MutRef(ty)) = rw.function.value_types.get(&cell).cloned() else {
                continue;
            };
            let held = rw.fresh((*ty).clone());
            suspend.push(IrInstr::CellLoad {
                result: held,
                cell,
                result_ty: (*ty).clone(),
            });
            let (reload, reloaded) = rw.spill_load(next_slot, (*ty).clone());
            restore.push(reload);
            restore.push(IrInstr::CellNew {
                result: cell,
                init: reloaded,
                elem_ty: (*ty).clone(),
            });
            if is_heap_ty_with_enums(&ty, None) {
                suspend.push(IrInstr::Retain { ptr: held });
                restore.push(IrInstr::Release {
                    ptr: reloaded,
                    ty: *ty,
                });
            }
            suspend.push(rw.spill_store(next_slot, held));
            next_slot += 1;
        }
        let (wait, _) = rw.call("async_wait", vec![task, future], IrType::Scalar(DType::I64));
        let pending = rw.int(0);
        suspend.push(wait);
        suspend.push(IrInstr::Return {
            values: vec![pending],
        });
        let suspend_block = rw.push_block(suspend);
        let resume_block = if restore.is_empty() {
            continue_block
        } else {
            restore.push(IrInstr::Br {
                target: continue_block,
                args: Vec::new(),
            });
            rw.push_block(restore)
        };

        // Before the await: save the future and the state, then take the fast
        // path when the future is already done.
        let state_value = rw.int(state);
        let (set_state, _) = rw.call(
            "async_set_state",
            vec![task, state_value],
            IrType::Scalar(DType::I64),
        );
        let (is_done, done) = rw.call("async_is_done", vec![future], IrType::Scalar(DType::Bool));
        instrs.extend(save);
        instrs.push(set_state);
        instrs.push(is_done);
        instrs.push(IrInstr::CondBr {
            cond: done,
            then_block: continue_block,
            then_args: Vec::new(),
            else_block: suspend_block,
            else_args: Vec::new(),
        });
        rw.function.blocks[index].instrs = instrs;
        resume_points.push((state, resume_block));
    }
    resume_points.sort_by_key(|(state, _)| *state);
    resume_points
}

/// Move the entry block's code to a new block and make entry a dispatcher on
/// the task's saved state; materialise the body's and the rewrite's constants
/// there.
fn dispatch(
    rw: &mut Rewriter,
    entry: BlockId,
    resume_points: &[(i64, BlockId)],
    hoisted: Vec<IrInstr>,
) {
    let entry_index = entry.0 as usize;
    let mut head: Vec<IrInstr> = Vec::new();
    if !resume_points.is_empty() {
        let body = std::mem::take(&mut rw.function.blocks[entry_index].instrs);
        let start = rw.push_block(body);
        let task = rw.task;
        let (load_state, state) = rw.call("async_state", vec![task], IrType::Scalar(DType::I64));
        head.push(load_state);
        // entry: if state == 1 -> C1 else D2; D2: if state == 2 -> C2 else ...
        let mut current: Option<usize> = None;
        for (i, &(state_number, target)) in resume_points.iter().enumerate() {
            let expected = rw.int(state_number);
            let matches = rw.fresh(IrType::Scalar(DType::Bool));
            let compare = IrInstr::BinOp {
                result: matches,
                op: BinOp::CmpEq,
                lhs: state,
                rhs: expected,
                ty: IrType::Scalar(DType::I64),
            };
            let otherwise = if i + 1 == resume_points.len() {
                start
            } else {
                rw.push_block(Vec::new())
            };
            let branch = IrInstr::CondBr {
                cond: matches,
                then_block: target,
                then_args: Vec::new(),
                else_block: otherwise,
                else_args: Vec::new(),
            };
            match current {
                None => {
                    head.push(compare);
                    head.push(branch);
                }
                Some(block) => {
                    rw.function.blocks[block].instrs = vec![compare, branch];
                }
            }
            current = Some(otherwise.0 as usize);
        }
    }
    let mut constants = hoisted;
    constants.extend(
        rw.constants
            .iter()
            .map(|&(result, value)| IrInstr::ConstInt {
                result,
                value,
                ty: IrType::Scalar(DType::I64),
            }),
    );
    let block = &mut rw.function.blocks[entry_index];
    let rest = std::mem::take(&mut block.instrs);
    block.instrs = constants;
    if head.is_empty() {
        block.instrs.extend(rest);
    } else {
        block.instrs.extend(head);
    }
}

fn rebuild_value_defs(function: &mut IrFunction) {
    let mut defs: HashMap<ValueId, ValueDef> = HashMap::new();
    for block in &function.blocks {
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
    function.value_defs = defs;
}
