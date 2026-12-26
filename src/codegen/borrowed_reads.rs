//! Reads through a `&mut` that need no reference of their own.
//!
//! `list_get(xs, i)` with `xs: &mut list<i64>` loads the list from the cell
//! behind `xs`, retains it, reads the element and releases it again. The cell
//! holds the list all the while, so the pair changes nothing; but it is two
//! calls into the runtime for every element. Code generation leaves out the
//! pairs found here.
//!
//! A pair is left out only if, between the two,
//!
//! - nothing can store to a cell, run a destructor or call other code, and
//! - every value released was retained there as well,
//!
//! and if the value is not used anywhere else. Whatever is not known to be
//! harmless ends the search.

use std::collections::{HashMap, HashSet};

use crate::ir::block::BlockId;
use crate::ir::function::IrFunction;
use crate::ir::instr::IrInstr;
use crate::ir::types::IrType;
use crate::ir::value::ValueId;

/// The `Retain` and `Release` instructions to leave out, by block and index.
pub(super) fn borrowed_reads(func: &IrFunction) -> HashMap<BlockId, HashSet<usize>> {
    let mut uses: HashMap<ValueId, usize> = HashMap::new();
    for instr in func.blocks().iter().flat_map(|b| &b.instrs) {
        for used in instr.operands() {
            *uses.entry(used).or_default() += 1;
        }
    }
    let mut found: HashMap<BlockId, HashSet<usize>> = HashMap::new();
    for block in func.blocks() {
        for (at, instr) in block.instrs.iter().enumerate() {
            let IrInstr::CellLoad { result, .. } = instr else {
                continue;
            };
            let after = block.instrs.get(at + 1..).unwrap_or_default();
            if !matches!(after.first(), Some(IrInstr::Retain { ptr }) if ptr == result) {
                continue;
            }
            if let Some(length) = harmless_until_release(func, *result, after, &uses) {
                found
                    .entry(block.id)
                    .or_default()
                    .extend([at + 1, at + 1 + length]);
            }
        }
    }
    found
}

/// Where in `instrs`, which starts with the `Retain` of `value`, its `Release`
/// is, if everything up to there is harmless and nothing else uses `value`.
fn harmless_until_release(
    func: &IrFunction,
    value: ValueId,
    instrs: &[IrInstr],
    uses: &HashMap<ValueId, usize>,
) -> Option<usize> {
    let mut held: HashMap<ValueId, usize> = HashMap::new();
    let mut seen = 0;
    for (at, instr) in instrs.iter().enumerate() {
        seen += instr.operands().iter().filter(|v| **v == value).count();
        match instr {
            IrInstr::Retain { ptr } => *held.entry(*ptr).or_default() += 1,
            IrInstr::Release { ptr, .. } => {
                let count = held.get_mut(ptr).filter(|n| **n > 0)?;
                *count -= 1;
                if *ptr == value {
                    return (uses.get(&value) == Some(&seen)).then_some(at);
                }
            }
            _ if is_harmless(func, instr) => {}
            _ => return None,
        }
    }
    None
}

fn is_harmless(func: &IrFunction, instr: &IrInstr) -> bool {
    let scalar = |ty: &IrType| matches!(ty, IrType::Scalar(_));
    match instr {
        IrInstr::ConstInt { .. }
        | IrInstr::ConstFloat { .. }
        | IrInstr::ConstBool { .. }
        | IrInstr::CellLoad { .. }
        | IrInstr::ListLen { .. } => true,
        IrInstr::BinOp { .. } | IrInstr::UnaryOp { .. } => instr
            .operands()
            .iter()
            .all(|v| func.value_type(*v).is_some_and(scalar)),
        IrInstr::Cast { from_ty, to_ty, .. } => scalar(from_ty) && scalar(to_ty),
        IrInstr::ListGet { elem_ty, .. } => scalar(elem_ty),
        IrInstr::GetField { result_ty, .. } => scalar(result_ty),
        IrInstr::ListSet { value, .. } => func.value_type(*value).is_some_and(scalar),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// How many pairs `name` leaves out, and how many of its loads keep theirs.
    fn pairs(source: &str, name: &str) -> (usize, usize) {
        let module = crate::compile_to_module(source, "reads").expect("the program compiles");
        let func = module
            .functions()
            .iter()
            .find(|f| f.name == name)
            .expect("the function is in the module");
        let skipped = borrowed_reads(func);
        let mut left = 0;
        for block in func.blocks() {
            for (at, instr) in block.instrs.iter().enumerate() {
                let retained = matches!(
                    (instr, block.instrs.get(at + 1)),
                    (IrInstr::CellLoad { result, .. }, Some(IrInstr::Retain { ptr })) if ptr == result
                );
                if retained
                    && !skipped
                        .get(&block.id)
                        .is_some_and(|s| s.contains(&(at + 1)))
                {
                    left += 1;
                }
            }
        }
        (skipped.values().map(HashSet::len).sum::<usize>() / 2, left)
    }

    const MAIN: &str = "def main() -> i64 { return 0 }\n";

    #[test]
    fn reading_and_writing_numbers_needs_no_reference() {
        let source = format!(
            "pub def swap(xs: &mut list<i64>, a: i64, b: i64) -> i64 {{\n    val t = list_get(xs, a)\n    list_set(xs, a, list_get(xs, b))\n    list_set(xs, b, t)\n    return t\n}}\n{MAIN}"
        );
        assert_eq!(pairs(&source, "swap"), (4, 0));
    }

    #[test]
    fn a_call_or_a_stored_string_keeps_the_reference() {
        let source = format!(
            "pub def put(xs: &mut list<str>, s: str) -> i64 {{\n    list_set(xs, 0, s)\n    return 0\n}}\n{MAIN}"
        );
        let (skipped, left) = pairs(&source, "put");
        assert_eq!(skipped, 0);
        assert!(left > 0, "the write must hold the list");
    }
}
