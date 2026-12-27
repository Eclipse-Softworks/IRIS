//! Four neighbours in a small array, worked out the same way, as one operation.
//!
//! `for c in 0..4 { speed[c] = speed[c] - pull[c] * mass }` is unrolled before code is
//! generated: four loads, four products, four differences, four stores. LLVM can put such
//! code back together, but in long blocks it often settles for pairs. Here the four stores
//! become one store of a `<4 x double>`, and what they store is worked out as vectors.
//!
//! The first three stores wait for the fourth, so nothing between them may notice: only
//! arithmetic and loads that provably read other elements. Every index is still checked at
//! its place. Element by element the operations are the same, and so are the results.

use std::collections::{HashMap, HashSet};
use std::fmt::Write;

use crate::error::CodegenError;
use crate::ir::block::BlockId;
use crate::ir::function::IrFunction;
use crate::ir::instr::{BinOp, IrInstr, ScalarUnaryOp};
use crate::ir::types::{DType, IrType};
use crate::ir::value::ValueId;

const LANES: usize = 4;
const F64: IrType = IrType::Scalar(DType::F64);
/// How deep an expression is followed.
const MOST_DEPTH: usize = 12;

/// What to do at an `ArrayStore`.
pub(super) enum Role {
    /// Check the index only: the last store of the four writes for it.
    Waits,
    Writes(Box<LaneStore>),
}

pub(super) struct LaneStore {
    array: ValueId,
    size: usize,
    first: ValueId,
    value: Lanes,
}

enum Lanes {
    /// The same number four times.
    Same(ValueId),
    /// Four neighbours of an array, from this index on.
    Load {
        array: ValueId,
        size: usize,
        first: ValueId,
    },
    /// Every fourth number of an array: `column` of the four rows from place `row` on.
    Column {
        array: ValueId,
        size: usize,
        row: usize,
        column: usize,
    },
    Binary(BinOp, Box<Lanes>, Box<Lanes>),
    Sqrt(Box<Lanes>),
    /// Four numbers that have nothing in common.
    Each([ValueId; LANES]),
}

struct Finder<'a> {
    defs: HashMap<ValueId, (BlockId, usize, &'a IrInstr)>,
    sizes: HashMap<ValueId, usize>,
}

/// The stores of `func` that can be joined, by block and position. `plain` are the arrays
/// that are kept as plain numbers.
pub(super) fn find(func: &IrFunction, plain: &HashSet<ValueId>) -> HashMap<(BlockId, usize), Role> {
    let mut roles = HashMap::new();
    let mut finder = Finder {
        defs: HashMap::new(),
        sizes: HashMap::new(),
    };
    for block in func.blocks() {
        for (at, instr) in block.instrs.iter().enumerate() {
            if let Some(result) = instr.result() {
                finder.defs.insert(result, (block.id, at, instr));
            }
            if let IrInstr::AllocArray {
                result,
                elem_ty,
                size,
                ..
            } = instr
            {
                if *elem_ty == F64 && *size >= LANES && plain.contains(result) {
                    finder.sizes.insert(*result, *size);
                }
            }
        }
    }
    if finder.sizes.is_empty() {
        return roles;
    }
    for block in func.blocks() {
        // Since `quiet` nothing has happened but arithmetic, loads and the stores in
        // `waiting`.
        let mut quiet = 0;
        let mut waiting: Vec<usize> = Vec::new();
        for (at, instr) in block.instrs.iter().enumerate() {
            match instr {
                IrInstr::ConstInt { .. }
                | IrInstr::ConstFloat { .. }
                | IrInstr::ConstBool { .. }
                | IrInstr::BinOp { .. }
                | IrInstr::UnaryOp { .. }
                | IrInstr::Cast { .. } => {}
                IrInstr::ArrayLoad { array, index, .. } => {
                    if !finder.unnoticed(block, &waiting, *array, *index) {
                        waiting.clear();
                        quiet = at;
                    }
                }
                IrInstr::ArrayStore { array, index, .. } => {
                    if !finder.continues(block, &waiting, *array, *index) {
                        if !waiting.is_empty() {
                            quiet = at;
                        }
                        waiting.clear();
                    }
                    if finder.sizes.contains_key(array) {
                        waiting.push(at);
                    } else {
                        quiet = at + 1;
                    }
                    if waiting.len() == LANES {
                        if let Some(store) = finder.joined(block, &waiting, quiet) {
                            for &early in &waiting[..LANES - 1] {
                                roles.insert((block.id, early), Role::Waits);
                            }
                            roles.insert((block.id, at), Role::Writes(Box::new(store)));
                        }
                        waiting.clear();
                        quiet = at + 1;
                    }
                }
                _ => {
                    waiting.clear();
                    quiet = at + 1;
                }
            }
        }
    }
    roles
}

fn store_at(block: &crate::ir::IrBlock, at: usize) -> (ValueId, ValueId, ValueId) {
    match &block.instrs[at] {
        IrInstr::ArrayStore {
            array,
            index,
            value,
        } => (*array, *index, *value),
        _ => unreachable!("only stores wait"),
    }
}

impl Finder<'_> {
    fn constant(&self, id: ValueId) -> Option<i64> {
        match self.defs.get(&id)?.2 {
            IrInstr::ConstInt { value, .. } => Some(*value),
            _ => None,
        }
    }

    /// An index as a value and a distance from it.
    fn place(&self, mut id: ValueId) -> (Option<ValueId>, i64) {
        let mut distance = 0i64;
        for _ in 0..MOST_DEPTH {
            if let Some(value) = self.constant(id) {
                return (None, distance.saturating_add(value));
            }
            let Some((
                _,
                _,
                IrInstr::BinOp {
                    op: BinOp::Add,
                    lhs,
                    rhs,
                    ..
                },
            )) = self.defs.get(&id)
            else {
                break;
            };
            let (next, by) = match (self.constant(*lhs), self.constant(*rhs)) {
                (_, Some(by)) => (*lhs, by),
                (Some(by), _) => (*rhs, by),
                _ => break,
            };
            id = next;
            distance = distance.saturating_add(by);
        }
        (Some(id), distance)
    }

    /// Whether a load does not see that the stores in `waiting` have not happened.
    fn unnoticed(
        &self,
        block: &crate::ir::IrBlock,
        waiting: &[usize],
        array: ValueId,
        index: ValueId,
    ) -> bool {
        let Some(&first) = waiting.first() else {
            return true;
        };
        let stored = store_at(block, first).0;
        if array != stored {
            // Another name could stand for the same array.
            return self.sizes.contains_key(&array);
        }
        let (base, distance) = self.place(index);
        waiting.iter().all(|&at| {
            let (other, there) = self.place(store_at(block, at).1);
            other == base && there != distance
        })
    }

    /// Whether a store is the neighbour of the last one that waits.
    fn continues(
        &self,
        block: &crate::ir::IrBlock,
        waiting: &[usize],
        array: ValueId,
        index: ValueId,
    ) -> bool {
        let Some(&last) = waiting.last() else {
            return true;
        };
        let (stored, before, _) = store_at(block, last);
        let (base, distance) = self.place(before);
        stored == array && self.place(index) == (base, distance + 1)
    }

    fn joined(
        &self,
        block: &crate::ir::IrBlock,
        waiting: &[usize],
        quiet: usize,
    ) -> Option<LaneStore> {
        let stores: Vec<_> = waiting.iter().map(|&at| store_at(block, at)).collect();
        let values = [stores[0].2, stores[1].2, stores[2].2, stores[3].2];
        let value = self.lanes(values, block.id, quiet, 0);
        if matches!(value, Lanes::Each(_)) {
            return None;
        }
        Some(LaneStore {
            array: stores[0].0,
            size: self.sizes[&stores[0].0],
            first: stores[0].1,
            value,
        })
    }

    fn lanes(&self, ids: [ValueId; LANES], block: BlockId, quiet: usize, depth: usize) -> Lanes {
        if ids.iter().all(|id| *id == ids[0]) {
            return Lanes::Same(ids[0]);
        }
        let mut defs = Vec::with_capacity(LANES);
        for id in &ids {
            match self.defs.get(id) {
                Some(def) => defs.push(*def),
                None => return Lanes::Each(ids),
            }
        }
        if depth == MOST_DEPTH {
            return Lanes::Each(ids);
        }
        let each = |get: &dyn Fn(&IrInstr) -> Option<ValueId>| -> Option<[ValueId; LANES]> {
            let mut out = ids;
            for (slot, def) in out.iter_mut().zip(&defs) {
                *slot = get(def.2)?;
            }
            Some(out)
        };
        match defs[0].2 {
            IrInstr::ConstFloat { value, .. } => {
                let same = defs.iter().all(|def| {
                    matches!(def.2, IrInstr::ConstFloat { value: other, .. } if other.to_bits() == value.to_bits())
                });
                if same {
                    return Lanes::Same(ids[0]);
                }
            }
            IrInstr::BinOp {
                op: op @ (BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div),
                ty: F64,
                ..
            } => {
                let side = |right: bool| {
                    each(&|instr| match instr {
                        IrInstr::BinOp {
                            op: other,
                            lhs,
                            rhs,
                            ty: F64,
                            ..
                        } if other == op => Some(if right { *rhs } else { *lhs }),
                        _ => None,
                    })
                };
                if let (Some(lhs), Some(rhs)) = (side(false), side(true)) {
                    return Lanes::Binary(
                        *op,
                        Box::new(self.lanes(lhs, block, quiet, depth + 1)),
                        Box::new(self.lanes(rhs, block, quiet, depth + 1)),
                    );
                }
            }
            IrInstr::UnaryOp {
                op: ScalarUnaryOp::Sqrt,
                ty: F64,
                ..
            } => {
                let inner = each(&|instr| match instr {
                    IrInstr::UnaryOp {
                        op: ScalarUnaryOp::Sqrt,
                        operand,
                        ty: F64,
                        ..
                    } => Some(*operand),
                    _ => None,
                });
                if let Some(inner) = inner {
                    return Lanes::Sqrt(Box::new(self.lanes(inner, block, quiet, depth + 1)));
                }
            }
            IrInstr::ArrayLoad { array, index, .. } => {
                let (base, distance) = self.place(*index);
                let neighbours = self.sizes.contains_key(array)
                    && defs.iter().enumerate().all(|(lane, (home, at, instr))| {
                        // An earlier load may be of a value that is there no longer.
                        *home == block
                            && *at >= quiet
                            && matches!(instr, IrInstr::ArrayLoad { array: other, index, .. }
                                if other == array && self.place(*index) == (base, distance + lane as i64))
                    });
                if neighbours {
                    return Lanes::Load {
                        array: *array,
                        size: self.sizes[array],
                        first: *index,
                    };
                }
                if let Some(column) = self.column(&defs, block, quiet) {
                    return column;
                }
            }
            _ => {}
        }
        Lanes::Each(ids)
    }
}

impl Finder<'_> {
    /// The loads of a column. Whole rows are read for it, so they have to be in the array:
    /// that is known when the places are.
    fn column(
        &self,
        defs: &[(BlockId, usize, &IrInstr)],
        block: BlockId,
        quiet: usize,
    ) -> Option<Lanes> {
        let mut found: Option<(ValueId, usize)> = None;
        for (lane, (home, at, instr)) in defs.iter().enumerate() {
            let IrInstr::ArrayLoad { array, index, .. } = instr else {
                return None;
            };
            let (None, place) = self.place(*index) else {
                return None;
            };
            let place = usize::try_from(place).ok()?;
            let (first_array, first) = *found.get_or_insert((*array, place));
            if *home != block
                || *at < quiet
                || *array != first_array
                || place != first + lane * LANES
            {
                return None;
            }
        }
        let (array, first) = found?;
        let size = *self.sizes.get(&array)?;
        let column = first % LANES;
        let row = first - column;
        (row + LANES * LANES <= size).then_some(Lanes::Column {
            array,
            size,
            row,
            column,
        })
    }
}

/// Writes what is left of a store: the check of its index, and for the last of four all
/// that they store.
pub(super) fn emit(
    role: &Role,
    instr: &IrInstr,
    loc: i64,
    func: &IrFunction,
    out: &mut String,
    value: &dyn Fn(ValueId) -> String,
    counter: &mut u32,
) -> Result<(), CodegenError> {
    let IrInstr::ArrayStore { array, index, .. } = instr else {
        unreachable!("only stores have a role");
    };
    let size = func
        .blocks()
        .iter()
        .flat_map(|block| &block.instrs)
        .find_map(|instr| match instr {
            IrInstr::AllocArray { result, size, .. } if result == array => Some(*size),
            _ => None,
        })
        .unwrap_or(0);
    writeln!(
        out,
        "  call void @__iris_chk_index(i64 {}, i64 {size}, i64 {loc})",
        value(*index)
    )?;
    match role {
        Role::Waits => Ok(()),
        Role::Writes(store) => store.emit(out, value, counter),
    }
}

impl LaneStore {
    /// `value` gives the name of a number or an array.
    fn emit(
        &self,
        out: &mut String,
        value: &dyn Fn(ValueId) -> String,
        counter: &mut u32,
    ) -> Result<(), CodegenError> {
        let lanes = emit_lanes(&self.value, out, value, counter)?;
        let place = emit_place(self.array, self.size, self.first, out, value, counter)?;
        writeln!(
            out,
            "  store <{LANES} x double> {lanes}, ptr {place}, align 8"
        )?;
        Ok(())
    }
}

fn fresh(counter: &mut u32) -> String {
    *counter += 1;
    format!("%lanes{counter}")
}

fn emit_place(
    array: ValueId,
    size: usize,
    first: ValueId,
    out: &mut String,
    value: &dyn Fn(ValueId) -> String,
    counter: &mut u32,
) -> Result<String, CodegenError> {
    let place = fresh(counter);
    writeln!(
        out,
        "  {place} = getelementptr [{size} x double], ptr {}, i64 0, i64 {}",
        value(array),
        value(first)
    )?;
    Ok(place)
}

fn emit_lanes(
    lanes: &Lanes,
    out: &mut String,
    value: &dyn Fn(ValueId) -> String,
    counter: &mut u32,
) -> Result<String, CodegenError> {
    let ty = format!("<{LANES} x double>");
    Ok(match lanes {
        Lanes::Same(id) => {
            let (one, all) = (fresh(counter), fresh(counter));
            writeln!(
                out,
                "  {one} = insertelement {ty} poison, double {}, i64 0",
                value(*id)
            )?;
            writeln!(
                out,
                "  {all} = shufflevector {ty} {one}, {ty} poison, <{LANES} x i32> zeroinitializer"
            )?;
            all
        }
        Lanes::Load { array, size, first } => {
            let place = emit_place(*array, *size, *first, out, value, counter)?;
            let all = fresh(counter);
            writeln!(out, "  {all} = load {ty}, ptr {place}, align 8")?;
            all
        }
        Lanes::Column {
            array,
            size,
            row,
            column,
        } => {
            let mut rows = Vec::new();
            for lane in 0..LANES {
                let (place, all) = (fresh(counter), fresh(counter));
                writeln!(
                    out,
                    "  {place} = getelementptr [{size} x double], ptr {}, i64 0, i64 {}",
                    value(*array),
                    row + lane * LANES
                )?;
                writeln!(out, "  {all} = load {ty}, ptr {place}, align 8")?;
                rows.push(all);
            }
            // First two numbers of each two rows, then the halves of these.
            let mask = |m: [usize; LANES]| m.map(|i| format!("i32 {i}")).join(", ");
            let odd = column % 2;
            let mut twos = Vec::new();
            for two in rows.chunks(2) {
                let next = fresh(counter);
                writeln!(
                    out,
                    "  {next} = shufflevector {ty} {}, {ty} {}, <{LANES} x i32> <{}>",
                    two[0],
                    two[1],
                    mask([odd, 4 + odd, 2 + odd, 6 + odd])
                )?;
                twos.push(next);
            }
            let half = column / 2 * 2;
            let all = fresh(counter);
            writeln!(
                out,
                "  {all} = shufflevector {ty} {}, {ty} {}, <{LANES} x i32> <{}>",
                twos[0],
                twos[1],
                mask([half, 1 + half, 4 + half, 5 + half])
            )?;
            all
        }
        Lanes::Binary(op, lhs, rhs) => {
            let lhs = emit_lanes(lhs, out, value, counter)?;
            let rhs = emit_lanes(rhs, out, value, counter)?;
            let name = match op {
                BinOp::Add => "fadd",
                BinOp::Sub => "fsub",
                BinOp::Mul => "fmul",
                _ => "fdiv",
            };
            let all = fresh(counter);
            writeln!(out, "  {all} = {name} {ty} {lhs}, {rhs}")?;
            all
        }
        Lanes::Sqrt(inner) => {
            let inner = emit_lanes(inner, out, value, counter)?;
            let all = fresh(counter);
            writeln!(
                out,
                "  {all} = call {ty} @llvm.sqrt.v{LANES}f64({ty} {inner})"
            )?;
            all
        }
        Lanes::Each(ids) => {
            let mut all = "poison".to_owned();
            for (lane, id) in ids.iter().enumerate() {
                let next = fresh(counter);
                writeln!(
                    out,
                    "  {next} = insertelement {ty} {all}, double {}, i64 {lane}",
                    value(*id)
                )?;
                all = next;
            }
            all
        }
    })
}
