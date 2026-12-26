//! Where a function gives back the tape nodes it no longer needs.
//!
//! The runtime keeps the nodes of a thread in two regions, one for `tape(..)`
//! values (leaves) and one for what is computed from them, and frees from the
//! end only. A function therefore reads how full both are when it starts, and
//! goes back to there
//!
//! - after a `backward`: the computed nodes, when no handle of one is used
//!   later. This keeps a training loop bounded.
//! - before a `tape(..)`: both, when no handle at all is used later. This is
//!   the loop that tapes its weights again on every step.
//! - when it returns: both.
//!
//! A function that is given a cell for handles may leave one of its own there,
//! and leaves the nodes to its caller. So does an async function that keeps
//! handles while it waits; it also stops the functions it returns to from
//! taking those nodes back.

use std::collections::{HashMap, HashSet};
use std::fmt::Write;

use crate::ir::block::IrBlock;
use crate::ir::function::IrFunction;
use crate::ir::instr::IrInstr;
use crate::ir::types::IrType;
use crate::ir::value::ValueId;
use crate::pass::tape::LEAF;

/// What goes just before an instruction.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    /// Give back what was computed.
    Computed,
    /// Give back everything.
    All,
    /// Keep what there is for good.
    Pin,
}

#[derive(Default)]
pub(super) struct TapeRegions {
    /// By block index and instruction index.
    steps: HashMap<(usize, usize), Step>,
}

/// What a handle stands for, as far as this function can tell.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Node {
    /// A node that was there when the function started.
    Given,
    Leaf,
    Computed,
}

fn is_handle(func: &IrFunction, value: ValueId) -> bool {
    match func.value_type(value) {
        Some(IrType::TapeRef) => true,
        Some(IrType::MutRef(held)) => **held == IrType::TapeRef,
        _ => false,
    }
}

fn is_leaf(instr: &IrInstr) -> bool {
    matches!(instr, IrInstr::TapeRecord { op, .. } if op == LEAF)
}

/// The handles used by the blocks that come after `block`.
fn live_out(block: &IrBlock, live_in: &[HashSet<ValueId>]) -> HashSet<ValueId> {
    let next = block.successors().into_iter();
    next.flat_map(|to| live_in[to.0 as usize].iter().copied())
        .collect()
}

/// `live` after `instr` becomes what it is before it.
fn pass(instr: &IrInstr, nodes: &HashMap<ValueId, Node>, live: &mut HashSet<ValueId>) {
    if let Some(result) = instr.result() {
        live.remove(&result);
    }
    let used = instr.operands().into_iter();
    live.extend(used.filter(|v| nodes.contains_key(v)));
}

/// The block arguments a jump brings, with the block they go to.
fn jumps(instr: &IrInstr) -> Vec<(usize, &[ValueId])> {
    match instr {
        IrInstr::Br { target, args } => vec![(target.0 as usize, args)],
        IrInstr::CondBr {
            then_block,
            then_args,
            else_block,
            else_args,
            ..
        } => vec![
            (then_block.0 as usize, then_args),
            (else_block.0 as usize, else_args),
        ],
        _ => Vec::new(),
    }
}

/// The handles of `func`.
fn nodes(func: &IrFunction) -> HashMap<ValueId, Node> {
    let mut nodes = HashMap::new();
    for param in func.blocks.iter().flat_map(|b| &b.params) {
        if is_handle(func, param.id) {
            nodes.insert(param.id, Node::Given);
        }
    }
    for instr in func.blocks.iter().flat_map(|b| &b.instrs) {
        if let Some(result) = instr.result().filter(|r| is_handle(func, *r)) {
            let leaf = is_leaf(instr);
            nodes.insert(result, if leaf { Node::Leaf } else { Node::Computed });
        }
    }
    let mut changed = true;
    while std::mem::take(&mut changed) {
        for instr in func.blocks.iter().filter_map(|b| b.instrs.last()) {
            for (to, args) in jumps(instr) {
                for (param, arg) in func.blocks[to].params.iter().zip(args) {
                    let brought = nodes.get(arg).copied().unwrap_or(Node::Given);
                    if let Some(node) = nodes.get_mut(&param.id).filter(|n| **n < brought) {
                        *node = brought;
                        changed = true;
                    }
                }
            }
        }
    }
    nodes
}

impl TapeRegions {
    pub(super) fn of(func: &IrFunction) -> Self {
        let records = |i: &IrInstr| matches!(i, IrInstr::TapeRecord { .. });
        let nodes = nodes(func);
        if nodes.is_empty() && !func.blocks.iter().flat_map(|b| &b.instrs).any(records) {
            return Self::default();
        }
        let mut steps = HashMap::new();
        let returns = |steps: &mut HashMap<(usize, usize), Step>, step| {
            for (b, block) in func.blocks.iter().enumerate() {
                if let Some(IrInstr::Return { .. }) = block.instrs.last() {
                    steps.insert((b, block.instrs.len() - 1), step);
                }
            }
        };
        let waits = |i: &IrInstr| {
            matches!(i, IrInstr::BuiltinCall { name, args, .. }
                if name == "async_spill" && args.iter().any(|a| is_handle(func, *a)))
        };
        if func.blocks.iter().flat_map(|b| &b.instrs).any(waits) {
            returns(&mut steps, Step::Pin);
            return Self { steps };
        }
        let params = func.blocks.first().map_or(&[][..], |b| &b.params);
        let is_cell = |v: ValueId| matches!(func.value_type(v), Some(IrType::MutRef(_)));
        if params
            .iter()
            .any(|p| is_handle(func, p.id) && is_cell(p.id))
        {
            return Self::default();
        }
        returns(&mut steps, Step::All);

        // The handles that each block uses, or a block after it does.
        let mut live_in: Vec<HashSet<ValueId>> = vec![HashSet::new(); func.blocks.len()];
        let mut changed = true;
        while std::mem::take(&mut changed) {
            for (b, block) in func.blocks.iter().enumerate().rev() {
                let mut live = live_out(block, &live_in);
                for instr in block.instrs.iter().rev() {
                    pass(instr, &nodes, &mut live);
                }
                for param in &block.params {
                    live.remove(&param.id);
                }
                if live != live_in[b] {
                    live_in[b] = live;
                    changed = true;
                }
            }
        }
        for (b, block) in func.blocks.iter().enumerate() {
            let mut live = live_out(block, &live_in);
            for (i, instr) in block.instrs.iter().enumerate().rev() {
                let lives = |node| live.iter().any(|v| nodes[v] >= node);
                if matches!(instr, IrInstr::Backward { .. }) && !lives(Node::Computed) {
                    steps.entry((b, i + 1)).or_insert(Step::Computed);
                }
                pass(instr, &nodes, &mut live);
                let lives = |node| live.iter().any(|v| nodes[v] >= node);
                if is_leaf(instr) && !lives(Node::Leaf) {
                    steps.insert((b, i), Step::All);
                }
            }
        }
        Self { steps }
    }

    /// At the function's start.
    pub(super) fn begin(&self, out: &mut String) -> std::fmt::Result {
        if self.steps.values().any(|s| *s != Step::Pin) {
            writeln!(out, "  %tape_mark0 = call i64 @iris_tape_mark(i64 0)")?;
            writeln!(out, "  %tape_mark1 = call i64 @iris_tape_mark(i64 1)")?;
        }
        Ok(())
    }

    /// Before instruction `at` of block `block`.
    pub(super) fn before(&self, block: usize, at: usize, out: &mut String) -> std::fmt::Result {
        let release = |out: &mut String, region: usize| {
            writeln!(
                out,
                "  call void @iris_tape_release(i64 {region}, i64 %tape_mark{region})"
            )
        };
        match self.steps.get(&(block, at)) {
            Some(Step::Computed) => release(out, 0),
            Some(Step::All) => release(out, 0).and_then(|()| release(out, 1)),
            Some(Step::Pin) => writeln!(out, "  call void @iris_tape_pin()"),
            None => Ok(()),
        }
    }
}
