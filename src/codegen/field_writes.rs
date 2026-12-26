//! Field assignments that change the record where it is.
//!
//! Records are values. `r.x = v` is lowered to a new record that has the other
//! fields of the old one, and is stored where the old one was:
//!
//! ```text
//! %5 = cell_load %0        %6 = get_field %5[1]      %9 = make_struct {%4, %6}
//! cell_store %0, %9
//! ```
//!
//! Nobody can tell the difference between that and writing `v` into the old
//! record if nothing else refers to it. This module finds these sequences, and
//! code generation replaces them: it asks for a record that belongs to this
//! place alone (the old one, or a copy of it if something else holds it too),
//! writes the fields that changed and releases what was in them. The fields
//! that stay the same are not touched at all.
//!
//! The place is a variable behind a `&mut`, program state, an element of a
//! list, or a value that is used here for the last time, such as a `var` in a
//! loop. In `o.inner.x = v` the inner record is changed in place as well.
//!
//! What has to hold, for a sequence to be replaced:
//!
//! - All of it is in one block, and the new record is used only to be stored.
//! - A field of the old record has been read there, so there is one: program
//!   state is empty until it gets its first value.
//! - Between reading a field that stays the same and storing the record,
//!   nothing can write to the place. A field for which that is not certain
//!   counts as changed: it gets the value read before, as it did.
//! - The reference counts of the instructions left out add up to the one that
//!   the record keeps.
//! - An array that is read from a record is a copy, which can be written to. It
//!   is the same as the field only if nothing does that.

use std::collections::{BTreeSet, HashMap, HashSet};

use crate::ir::block::{BlockId, IrBlock};
use crate::ir::function::IrFunction;
use crate::ir::instr::IrInstr;
use crate::ir::types::IrType;
use crate::ir::value::ValueId;

use super::llvm_ir::runtime_rc_kind_for_type;

mod emit;
pub(super) use emit::{emit_field_write, emit_needed_functions, start_module, Values};

/// Where the record is that a sequence changes.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Place {
    /// What a `&mut` or a variable's cell refers to.
    Cell(ValueId),
    /// The program state variable of this name.
    State(String),
    Element {
        list: ValueId,
        index: ValueId,
    },
    /// The record `from`, which has its last use here, becomes `result`.
    Last {
        from: ValueId,
        result: ValueId,
    },
}

/// A record to change in place: the fields that get a new value.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Changes {
    /// The record's type.
    pub name: String,
    pub fields: Vec<(usize, IrType, Change)>,
}

impl Changes {
    /// The values that are written.
    fn values(&self) -> Vec<ValueId> {
        let mut all = Vec::new();
        for (_, _, change) in &self.fields {
            match change {
                Change::Value(v) => all.push(*v),
                Change::Inside(inner) => all.extend(inner.values()),
            }
        }
        all
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(super) enum Change {
    Value(ValueId),
    /// A record in the record, changed in place too.
    Inside(Changes),
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct FieldWrite {
    pub place: Place,
    pub changes: Changes,
}

#[derive(Default)]
pub(super) struct FieldWrites {
    /// Instructions to leave out, by block and index.
    pub skip: HashMap<BlockId, HashSet<usize>>,
    /// What to do instead of the instruction there.
    pub writes: HashMap<(BlockId, usize), FieldWrite>,
}

/// The place that a record read earlier in the block came from.
#[derive(Debug, Clone, PartialEq)]
enum Root {
    Cell(ValueId),
    State(String),
    /// An element of the list in a cell.
    CellElement(ValueId, ValueId),
    /// An element of the list with this value.
    ListElement(ValueId, ValueId),
    Value(ValueId),
}

/// Finds the sequences of `func`. `on_stack` are its records that are not on
/// the heap, and are cheap to make as they are.
pub(super) fn field_writes(func: &IrFunction, on_stack: &HashSet<ValueId>) -> FieldWrites {
    let mut found = FieldWrites::default();
    let makes_records = |b: &IrBlock| {
        b.instrs
            .iter()
            .any(|i| matches!(i, IrInstr::MakeStruct { .. }))
    };
    if !func.blocks().iter().any(makes_records) {
        return found;
    }
    let uses = Uses::of(func);
    for block in func.blocks().iter().filter(|b| makes_records(b)) {
        let mut finder = Finder {
            func,
            block,
            uses: &uses,
            on_stack,
            defined: block
                .instrs
                .iter()
                .enumerate()
                .filter_map(|(at, i)| Some((i.result()?, at)))
                .collect(),
            left_out: BTreeSet::new(),
        };
        // Stores first: the record that one stores is not a last use as well.
        // Backwards, because a record is made before the one it is put into,
        // and belongs to that one's sequence.
        for find in [Finder::stored, Finder::last_use] {
            for at in (0..block.instrs.len()).rev() {
                if finder.left_out.contains(&at) {
                    continue;
                }
                if let Some(write) = find(&mut finder, at) {
                    found.writes.insert((block.id, at), write);
                }
            }
        }
        if !finder.left_out.is_empty() {
            found
                .skip
                .insert(block.id, finder.left_out.into_iter().collect());
        }
    }
    found
}

/// How a function uses its values.
struct Uses {
    /// Uses other than reference counting.
    real: HashMap<ValueId, usize>,
    retains: HashMap<ValueId, Vec<(BlockId, usize)>>,
    releases: HashMap<ValueId, Vec<(BlockId, usize)>>,
    /// Arrays that something may write to.
    written: HashSet<ValueId>,
}

impl Uses {
    fn of(func: &IrFunction) -> Self {
        let mut uses = Uses {
            real: HashMap::new(),
            retains: HashMap::new(),
            releases: HashMap::new(),
            written: func.written_arrays(),
        };
        for block in func.blocks() {
            for (at, instr) in block.instrs.iter().enumerate() {
                match instr {
                    IrInstr::Retain { ptr } => {
                        uses.retains.entry(*ptr).or_default().push((block.id, at));
                    }
                    IrInstr::Release { ptr, .. } => {
                        uses.releases.entry(*ptr).or_default().push((block.id, at));
                    }
                    other => {
                        for v in other.operands() {
                            *uses.real.entry(v).or_default() += 1;
                        }
                    }
                }
            }
        }
        uses
    }

    fn real(&self, v: ValueId) -> usize {
        self.real.get(&v).copied().unwrap_or(0)
    }
}

struct Finder<'f> {
    func: &'f IrFunction,
    block: &'f IrBlock,
    uses: &'f Uses,
    on_stack: &'f HashSet<ValueId>,
    /// Where in the block a value is made.
    defined: HashMap<ValueId, usize>,
    left_out: BTreeSet<usize>,
}

/// A sequence being looked at.
struct Sequence {
    root: Root,
    /// Where the record is stored: nothing before may have changed the place.
    end: usize,
    skip: BTreeSet<usize>,
}

impl<'f> Finder<'f> {
    /// The write that ends with a store at `at`.
    fn stored(&mut self, at: usize) -> Option<FieldWrite> {
        let instrs = &self.block.instrs;
        let (record, root, place) = match &instrs[at] {
            IrInstr::CellStore { cell, value } => (*value, Root::Cell(*cell), Place::Cell(*cell)),
            IrInstr::ListSet { list, index, value } => {
                let root = match self.instr_of(*list) {
                    Some(IrInstr::CellLoad { cell, .. }) => Root::CellElement(*cell, *index),
                    _ => Root::ListElement(*list, *index),
                };
                let place = Place::Element {
                    list: *list,
                    index: *index,
                };
                (*value, root, place)
            }
            IrInstr::BuiltinCall {
                name, args, result, ..
            } if name == "state_set" && self.uses.real(*result) == 0 => {
                let (var, value) = (args.first()?, args.get(1)?);
                let var = self.text_of(*var)?;
                (*value, Root::State(var.clone()), Place::State(var))
            }
            _ => return None,
        };
        let made = *self.defined.get(&record).filter(|made| **made < at)?;
        // The record goes nowhere else, and its reference counts cancel out.
        if self.uses.real(record) != 1 || self.balance(record)? != 0 {
            return None;
        }
        if !self.holds_a_record(&root, at) {
            return None;
        }
        let mut seq = Sequence {
            root,
            end: at,
            skip: self.counts(record),
        };
        seq.skip.insert(made);
        let changes = self.changes(&mut seq, made, &[])?;
        self.drop_unused_reads(&mut seq, &changes.values());
        self.left_out.extend(seq.skip);
        Some(FieldWrite { place, changes })
    }

    /// Whether a field of the record at `root` is read before `at`.
    fn holds_a_record(&self, root: &Root, at: usize) -> bool {
        self.block.instrs[..at].iter().any(|i| match i {
            IrInstr::GetField { base, .. } => {
                matches!(self.read_from(*base), Some((from, _, _)) if from == *root)
            }
            _ => false,
        })
    }

    /// The write of a `make_struct` at `at` from a record released just before.
    fn last_use(&mut self, at: usize) -> Option<FieldWrite> {
        let IrInstr::MakeStruct { result, fields, .. } = &self.block.instrs[at] else {
            return None;
        };
        let result = *result;
        if self.on_stack.contains(&result) {
            return None;
        }
        let ty = self.func.value_type(result)?;
        // The new record's own reference is the one the old record had.
        if !matches!(self.block.instrs.get(at + 1), Some(IrInstr::Retain { ptr }) if *ptr == result)
        {
            return None;
        }
        let from = fields.iter().enumerate().find_map(|(i, f)| {
            self.origin(*f, i)
                .filter(|base| self.func.value_type(*base) == Some(ty))
        })?;
        // A record read from a place is still in that place.
        let own = matches!(self.read_from(from)?, (Root::Value(v), path, _) if v == from && path.is_empty());
        if !own || self.on_stack.contains(&from) {
            return None;
        }
        let released = self
            .uses
            .releases
            .get(&from)?
            .iter()
            .filter(|(b, _)| *b == self.block.id)
            .map(|(_, i)| *i)
            .find(|i| *i < at && !self.left_out.contains(i))?;
        let later = &self.block.instrs[released + 1..at];
        if later.iter().any(|i| i.operands().contains(&from)) {
            return None;
        }
        let mut seq = Sequence {
            root: Root::Value(from),
            end: at,
            skip: BTreeSet::from([released, at + 1]),
        };
        let changes = self.changes(&mut seq, at, &[])?;
        // The instruction itself is replaced, not left out.
        seq.skip.remove(&at);
        self.left_out.extend(seq.skip);
        let place = Place::Last { from, result };
        Some(FieldWrite { place, changes })
    }

    /// The record that `field` was read from as its field `i`, at any depth of
    /// records that are remade with it.
    fn origin(&self, field: ValueId, i: usize) -> Option<ValueId> {
        match self.instr_of(field)? {
            IrInstr::GetField {
                base, field_index, ..
            } if *field_index == i => Some(*base),
            IrInstr::MakeStruct { fields, .. } => fields.iter().enumerate().find_map(|(k, f)| {
                let inner = self.origin(*f, k)?;
                self.origin(inner, i)
            }),
            _ => None,
        }
    }

    /// What the `make_struct` at `made` changes in the record at `path` in the
    /// sequence's place.
    fn changes(&self, seq: &mut Sequence, made: usize, path: &[usize]) -> Option<Changes> {
        let IrInstr::MakeStruct {
            fields,
            result_ty:
                IrType::Struct {
                    name,
                    fields: types,
                },
            ..
        } = &self.block.instrs[made]
        else {
            return None;
        };
        let mut changed = Vec::new();
        for (i, (field, (_, ty))) in fields.iter().zip(types).enumerate() {
            let mut inside = path.to_vec();
            inside.push(i);
            if self.stays(seq, *field, &inside) {
                self.leave_out_carried(seq, *field, made)?;
                continue;
            }
            if let Some(made) = self.made_for_this(seq, *field) {
                let counts = self.counts(*field);
                let before = seq.skip.clone();
                seq.skip.extend(counts);
                seq.skip.insert(made);
                if let Some(inner) = self.changes(seq, made, &inside) {
                    changed.push((i, ty.clone(), Change::Inside(inner)));
                    continue;
                }
                seq.skip = before;
            }
            if matches!(ty, IrType::Array { .. }) && !self.array_is_apart(*field, made, seq.end) {
                return None;
            }
            changed.push((i, ty.clone(), Change::Value(*field)));
        }
        Some(Changes {
            name: name.clone(),
            fields: changed,
        })
    }

    /// Whether the array can be copied into the record at `end` as well as when
    /// the record was made at `made`: it is not the record's own, and stays the
    /// same in between.
    fn array_is_apart(&self, array: ValueId, made: usize, end: usize) -> bool {
        let own = match self.instr_of(array) {
            Some(IrInstr::AllocArray { .. } | IrInstr::ArrayCopy { .. } | IrInstr::Call { .. }) => {
                true
            }
            // Read without making a copy, unless it is written to.
            Some(IrInstr::GetField { .. }) => self.uses.written.contains(&array),
            _ => false,
        };
        let between = self.block.instrs.get(made + 1..end).unwrap_or_default();
        own && between
            .iter()
            .all(|i| matches!(i, IrInstr::ArrayLoad { .. }) || !i.operands().contains(&array))
    }

    /// Whether `value` is what the place holds at `path`, still.
    fn stays(&self, seq: &Sequence, value: ValueId, path: &[usize]) -> bool {
        if self.uses.written.contains(&value) {
            return false;
        }
        match self.read_from(value) {
            Some((root, read_path, since)) => {
                root == seq.root && read_path == path && self.unchanged(seq, since)
            }
            None => false,
        }
    }

    /// Where `value` was read, and since when it is known.
    fn read_from(&self, value: ValueId) -> Option<(Root, Vec<usize>, usize)> {
        let Some(instr) = self.instr_of(value) else {
            return Some((Root::Value(value), Vec::new(), 0));
        };
        let at = self.defined[&value];
        Some(match instr {
            IrInstr::GetField {
                base, field_index, ..
            } => {
                let (root, mut path, since) = self.read_from(*base)?;
                path.push(*field_index);
                (root, path, since)
            }
            IrInstr::CellLoad { cell, .. } => match self.func.value_type(value) {
                Some(IrType::Struct { .. }) => (Root::Cell(*cell), Vec::new(), at),
                _ => (Root::Value(value), Vec::new(), at),
            },
            IrInstr::ListGet { list, index, .. } => match self.instr_of(*list) {
                Some(IrInstr::CellLoad { cell, .. }) => (
                    Root::CellElement(*cell, *index),
                    Vec::new(),
                    self.defined[list],
                ),
                _ => (Root::ListElement(*list, *index), Vec::new(), at),
            },
            IrInstr::BuiltinCall { name, args, .. } if name == "state_get" => {
                (Root::State(self.text_of(*args.first()?)?), Vec::new(), at)
            }
            _ => (Root::Value(value), Vec::new(), at),
        })
    }

    /// Whether nothing between `since` and the store can write to the place.
    /// The record of a [`Root::Value`] is held until then, and a record that
    /// is held is never changed.
    fn unchanged(&self, seq: &Sequence, since: usize) -> bool {
        matches!(seq.root, Root::Value(_))
            || self.block.instrs[since..seq.end]
                .iter()
                .all(|i| writes_nothing(self.func, i))
    }

    /// Where `value` is made, if it is a record made only to be put into the
    /// sequence's record.
    fn made_for_this(&self, seq: &Sequence, value: ValueId) -> Option<usize> {
        let at = *self.defined.get(&value)?;
        (matches!(self.block.instrs[at], IrInstr::MakeStruct { .. })
            && at < seq.end
            && !self.left_out.contains(&at)
            && !self.on_stack.contains(&value)
            && self.uses.real(value) == 1
            && self.balance(value) == Some(1))
        .then_some(at)
    }

    /// Leaves out the reference that the record made at `made` takes to a field
    /// that stays, and the read of it if the new record is all it was for.
    fn leave_out_carried(&self, seq: &mut Sequence, value: ValueId, made: usize) -> Option<()> {
        let at = self.defined.get(&value)?;
        let counted = self
            .func
            .value_type(value)
            .and_then(runtime_rc_kind_for_type)
            .is_some();
        let kept = if counted { 1 } else { 0 };
        if self.uses.real(value) == 1 && self.balance(value) == Some(kept) {
            seq.skip.extend(self.counts(value));
            seq.skip.insert(*at);
        } else if counted {
            let taken = self.block.instrs[made + 1..]
                .iter()
                .take_while(|i| matches!(i, IrInstr::Retain { .. }))
                .enumerate()
                .find(|(k, i)| {
                    matches!(i, IrInstr::Retain { ptr } if *ptr == value)
                        && !seq.skip.contains(&(made + 1 + k))
                });
            seq.skip.insert(made + 1 + taken?.0);
        }
        Some(())
    }

    /// Leaves out the reads of records of which every field is left out, but not
    /// of those in `needed`.
    fn drop_unused_reads(&self, seq: &mut Sequence, needed: &[ValueId]) {
        loop {
            let unused = seq.skip.iter().find_map(|at| {
                let IrInstr::GetField { base, .. } = &self.block.instrs[*at] else {
                    return None;
                };
                let read = *self.defined.get(base)?;
                let instr = &self.block.instrs[read];
                let is_read = matches!(instr, IrInstr::CellLoad { .. } | IrInstr::GetField { .. });
                let others = self
                    .block
                    .instrs
                    .iter()
                    .enumerate()
                    .filter(|(i, instr)| {
                        !seq.skip.contains(i)
                            && !matches!(instr, IrInstr::Retain { .. } | IrInstr::Release { .. })
                    })
                    .map(|(_, instr)| instr.operands().iter().filter(|v| *v == base).count())
                    .sum::<usize>();
                let here = self
                    .block
                    .instrs
                    .iter()
                    .map(|i| match i {
                        IrInstr::Retain { .. } | IrInstr::Release { .. } => 0,
                        i => i.operands().iter().filter(|v| *v == base).count(),
                    })
                    .sum::<usize>();
                (is_read
                    && !needed.contains(base)
                    && !seq.skip.contains(&read)
                    && others == 0
                    && here == self.uses.real(*base)
                    && self.balance(*base) == Some(0))
                .then_some((*base, read))
            });
            let Some((base, read)) = unused else {
                return;
            };
            seq.skip.insert(read);
            seq.skip.extend(self.counts(base));
        }
    }

    /// Retains less releases of `value`, if all of them are in this block.
    fn balance(&self, value: ValueId) -> Option<isize> {
        let count = |map: &HashMap<ValueId, Vec<(BlockId, usize)>>| {
            let all = map.get(&value).map(Vec::as_slice).unwrap_or_default();
            all.iter()
                .all(|(b, _)| *b == self.block.id)
                .then_some(all.len() as isize)
        };
        Some(count(&self.uses.retains)? - count(&self.uses.releases)?)
    }

    /// The instructions that count references to `value`.
    fn counts(&self, value: ValueId) -> BTreeSet<usize> {
        [&self.uses.retains, &self.uses.releases]
            .into_iter()
            .filter_map(|map| map.get(&value))
            .flatten()
            .filter(|(b, _)| *b == self.block.id)
            .map(|(_, at)| *at)
            .collect()
    }

    fn instr_of(&self, value: ValueId) -> Option<&'f IrInstr> {
        self.defined.get(&value).map(|at| &self.block.instrs[*at])
    }

    fn text_of(&self, value: ValueId) -> Option<String> {
        let all = self.func.blocks().iter().flat_map(|b| &b.instrs);
        all.into_iter().find_map(|i| match i {
            IrInstr::ConstStr {
                result,
                value: text,
            } if *result == value => Some(text.clone()),
            _ => None,
        })
    }
}

/// Whether `instr` cannot write to a variable, a list or a record, nor call
/// code that might. A destructor only frees memory: a `Drop` of the program is
/// a call of its own.
fn writes_nothing(func: &IrFunction, instr: &IrInstr) -> bool {
    let scalar = |v: &ValueId| matches!(func.value_type(*v), Some(IrType::Scalar(_)));
    match instr {
        IrInstr::ConstInt { .. }
        | IrInstr::ConstFloat { .. }
        | IrInstr::ConstBool { .. }
        | IrInstr::ConstStr { .. }
        | IrInstr::CellLoad { .. }
        | IrInstr::GetField { .. }
        | IrInstr::MakeStruct { .. }
        | IrInstr::ListLen { .. }
        | IrInstr::ListGet { .. }
        | IrInstr::Retain { .. }
        | IrInstr::Release { .. } => true,
        IrInstr::BinOp { .. } | IrInstr::UnaryOp { .. } | IrInstr::Cast { .. } => {
            instr.operands().iter().all(scalar)
        }
        IrInstr::BuiltinCall { name, .. } => name == "state_get",
        _ => false,
    }
}

#[cfg(test)]
mod tests;
