//! Writes out loops that run a small, known number of times.
//!
//! A loop is written out when all of this holds; any other is left alone:
//!
//! - one block enters the header, one block is the body, and the body does
//!   nothing at its end but go back to the header;
//! - the header goes on while `i < end`, where `i` is one of its parameters
//!   and `end` a constant;
//! - `i` starts at a constant and the body adds a positive constant to it;
//! - nothing outside uses a value of the loop, other than through the
//!   arguments the header passes to the block after it.
//!
//! The header's other work is part of the loop and runs once more than the
//! body's.

use std::collections::{HashMap, HashSet};

use crate::ir::block::BlockId;
use crate::ir::function::IrFunction;
use crate::ir::instr::{BinOp, IrInstr};
use crate::ir::module::IrModule;
use crate::ir::types::{DType, IrType};
use crate::ir::value::ValueId;
use crate::pass::inline::set_result;
use crate::pass::opt::apply_replacements;
use crate::pass::PassError;

/// The most instructions a loop may become.
const MOST_INSTRS: usize = 256;

const I64: IrType = IrType::Scalar(DType::I64);

pub struct LoopUnrollPass {
    pub max_unroll: usize,
}

impl Default for LoopUnrollPass {
    fn default() -> Self {
        Self { max_unroll: 8 }
    }
}

impl super::Pass for LoopUnrollPass {
    fn name(&self) -> &'static str {
        "loop-unroll"
    }

    fn run(&mut self, module: &mut IrModule) -> Result<(), PassError> {
        for func in &mut module.functions {
            for header in 0..func.blocks.len() {
                if let Some(counted) = counted_loop(func, header, self.max_unroll) {
                    unroll(func, &counted);
                }
            }
        }
        Ok(())
    }
}

struct Counted {
    entry: usize,
    header: usize,
    body: usize,
    /// How often the body runs.
    trips: usize,
    /// Where the counter starts, by how much it grows, and the addition in the
    /// body that moves it on.
    start: i64,
    step: i64,
    increment: ValueId,
}

fn counted_loop(func: &IrFunction, header: usize, most: usize) -> Option<Counted> {
    let index = |id: BlockId| func.blocks.iter().position(|b| b.id == id);
    let block = &func.blocks[header];
    let Some(IrInstr::CondBr {
        cond,
        then_block,
        else_block,
        ..
    }) = block.instrs.last()
    else {
        return None;
    };
    let (body, exit) = (index(*then_block)?, index(*else_block)?);
    if body == header || exit == header || exit == body {
        return None;
    }

    let into = |target: BlockId| -> Vec<usize> {
        let sources = func.blocks.iter().enumerate();
        sources
            .flat_map(|(i, b)| {
                let times = b.successors().into_iter().filter(|s| *s == target).count();
                std::iter::repeat_n(i, times)
            })
            .collect()
    };
    if into(func.blocks[body].id) != [header] {
        return None;
    }
    let entry = match into(block.id)[..] {
        [a, b] if a == body && b != body => b,
        [a, b] if b == body && a != body => a,
        _ => return None,
    };
    let passed = |from: usize| match func.blocks[from].instrs.last() {
        Some(IrInstr::Br { args, .. }) if args.len() == block.params.len() => Some(args),
        _ => None,
    };
    let (first, again) = (passed(entry)?, passed(body)?);

    let limit = block.instrs.iter().find_map(|instr| match instr {
        IrInstr::BinOp {
            result,
            op: BinOp::CmpLt,
            lhs,
            rhs,
            ..
        } if result == cond => Some((*lhs, *rhs)),
        _ => None,
    });
    let (compared, end) = limit?;
    let counter = block.params.iter().position(|p| p.id == compared)?;
    if block.params[counter].ty != I64 {
        return None;
    }
    let (start, end) = (constant(func, first[counter])?, constant(func, end)?);
    let step = func.blocks[body].instrs.iter().find_map(|instr| {
        let IrInstr::BinOp {
            result,
            op: BinOp::Add,
            lhs,
            rhs,
            ..
        } = instr
        else {
            return None;
        };
        let added = match (*lhs == compared, *rhs == compared) {
            (true, false) => *rhs,
            (false, true) => *lhs,
            _ => return None,
        };
        (*result == again[counter]).then(|| constant(func, added))?
    })?;
    if step <= 0 || start >= end {
        return None;
    }
    let distance = i128::from(end) - i128::from(start);
    let trips = usize::try_from((distance + i128::from(step) - 1) / i128::from(step)).ok()?;
    let size = block.instrs.len() + func.blocks[body].instrs.len();
    // The last value of the counter must be a number the loop could reach.
    let last = i128::from(start) + trips as i128 * i128::from(step);
    if trips > most || size.checked_mul(trips)? > MOST_INSTRS || last > i128::from(i64::MAX) {
        return None;
    }

    let mut inside: HashSet<ValueId> = HashSet::new();
    for b in [block, &func.blocks[body]] {
        inside.extend(b.params.iter().map(|p| p.id));
        inside.extend(b.instrs.iter().filter_map(IrInstr::result));
    }
    let used_outside = func.blocks.iter().enumerate().any(|(i, b)| {
        i != header
            && i != body
            && b.instrs
                .iter()
                .any(|instr| instr.operands().iter().any(|v| inside.contains(v)))
    });
    (!used_outside).then_some(Counted {
        entry,
        header,
        body,
        trips,
        start,
        step,
        increment: again[counter],
    })
}

fn constant(func: &IrFunction, wanted: ValueId) -> Option<i64> {
    let mut instrs = func.blocks.iter().flat_map(|b| &b.instrs);
    instrs.find_map(|instr| match instr {
        IrInstr::ConstInt { result, value, .. } if *result == wanted => Some(*value),
        _ => None,
    })
}

/// The header becomes the loop written out, and the body a block that nothing
/// reaches.
fn unroll(func: &mut IrFunction, counted: &Counted) {
    let (header, body) = (counted.header, counted.body);
    let params =
        |i: usize| -> Vec<ValueId> { func.blocks[i].params.iter().map(|p| p.id).collect() };
    let (header_params, body_params) = (params(header), params(body));
    let mut arriving = match func.blocks[counted.entry].instrs.last_mut() {
        Some(IrInstr::Br { args, .. }) => std::mem::take(args),
        _ => unreachable!("the entry of a counted loop ends in a branch"),
    };

    let mut out = Copies {
        func,
        instrs: Vec::new(),
        spans: Vec::new(),
        lines: Vec::new(),
        now: HashMap::new(),
    };
    for round in 0..=counted.trips {
        out.now.extend(header_params.iter().copied().zip(arriving));
        let Some(IrInstr::CondBr {
            then_args,
            else_block,
            else_args,
            ..
        }) = out.copy(header, |_| None)
        else {
            unreachable!("the header of a counted loop ends in a condition")
        };
        if round == counted.trips {
            out.instrs.push(IrInstr::Br {
                target: else_block,
                args: else_args,
            });
            break;
        }
        out.now.extend(body_params.iter().copied().zip(then_args));
        let next = counted.start + (round as i64 + 1) * counted.step;
        let known = |value| (value == counted.increment).then_some(next);
        let Some(IrInstr::Br { args, .. }) = out.copy(body, known) else {
            unreachable!("the body of a counted loop ends in a branch")
        };
        arriving = args;
    }

    let Copies {
        func,
        instrs,
        spans,
        lines,
        ..
    } = out;
    let (id, unused) = (func.blocks[header].id, func.blocks[body].id);
    func.blocks[header].params.clear();
    func.blocks[header].instrs = instrs;
    func.blocks[body].params.clear();
    func.blocks[body].instrs = vec![IrInstr::Br {
        target: unused,
        args: vec![],
    }];
    for (table, found) in [
        (&mut func.span_table.entries, spans),
        (&mut func.span_table.line_spans, lines),
    ] {
        table.retain(|&(block, _), _| block != id.0 && block != unused.0);
        table.extend(found.into_iter().map(|(i, byte)| ((id.0, i), byte)));
    }
}

/// The loop's instructions, copied one after another.
struct Copies<'a> {
    func: &'a mut IrFunction,
    instrs: Vec<IrInstr>,
    /// Where the copies stand in the source, by their place in `instrs`.
    spans: Vec<(usize, u32)>,
    lines: Vec<(usize, u32)>,
    /// What each value of the loop is at this point.
    now: HashMap<ValueId, ValueId>,
}

impl Copies<'_> {
    /// Copies a block, and returns its last instruction instead of copying it.
    /// A whole number that is `known` becomes a constant.
    fn copy(&mut self, block: usize, known: impl Fn(ValueId) -> Option<i64>) -> Option<IrInstr> {
        let id = self.func.blocks[block].id.0;
        let mut instrs = self.func.blocks[block].instrs.clone();
        let mut last = instrs.pop()?;
        for (i, mut instr) in instrs.into_iter().enumerate() {
            let old = instr.result();
            if let Some(byte) = self.func.span_table.entries.get(&(id, i)) {
                self.spans.push((self.instrs.len(), *byte));
            }
            if let Some(byte) = self.func.span_table.line_spans.get(&(id, i)) {
                self.lines.push((self.instrs.len(), *byte));
            }
            apply_replacements(&mut instr, &self.now);
            if let Some(old) = old {
                let new = self.func.fresh_value();
                if let Some(ty) = self.func.value_types.get(&old).cloned() {
                    self.func.value_types.insert(new, ty);
                }
                if let Some(byte) = self.func.span_table.value_spans.get(&old).copied() {
                    self.func.span_table.value_spans.insert(new, byte);
                }
                if let Some(value) = known(old) {
                    instr = IrInstr::ConstInt {
                        result: new,
                        value,
                        ty: I64,
                    };
                }
                set_result(&mut instr, new);
                self.now.insert(old, new);
            }
            self.instrs.push(instr);
        }
        apply_replacements(&mut last, &self.now);
        Some(last)
    }
}
