//! Compact nodes for choices that stay on one thread and have one owner.
//!
//! `choice Tree { Leaf, Node(Tree, Tree) }` as an ordinary value takes a block with a
//! header and a count, and one box for each field. A program that only builds, reads and
//! drops such values needs none of that. For them a node is just its fields, and a choice in
//! a field is how far away its node is, in 32 bits: the `Node` above takes 8 bytes. The
//! memory is `iris_node_*` in the runtime, one area for each thread.
//!
//! A choice qualifies when, in everything the program can reach, its values
//! - are only made, taken apart by `when`, passed to and returned from functions that are
//!   called by name, and dropped. In a list, record, closure or channel, or printed, they
//!   have to be ordinary values, and could get to another thread;
//! - are never shared. The code that inserts reference counts (`gc_annotate`) then retains
//!   a value only where it is made, and no count is needed;
//! - hold only numbers, `bool`s, and other choices that qualify.
//!
//! Dropping a tree would still mean a visit to every node. But a call that gets no such
//! value and returns one has made all nodes that are left of it. So where that value is
//! dropped again a few steps later, all of them go at once: new nodes are made again where
//! they were before the call.
//!
//! `IRIS_NO_COMPACT_CHOICES=1` makes every choice an ordinary value. When a fault goes away
//! with it, look here and at `iris_node_*`.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fmt::Write;
use std::rc::Rc;

use crate::error::CodegenError;
use crate::ir::block::{BlockId, IrBlock};
use crate::ir::function::IrFunction;
use crate::ir::instr::IrInstr;
use crate::ir::module::IrModule;
use crate::ir::types::{DType, IrType};
use crate::ir::value::ValueId;

/// Values below are the number of a variant without a payload, not a node.
const FIRST_ADDRESS: u32 = 4096;
/// The same in a field (`NODE_TAGS` in the runtime).
const FIELD_TAGS: u32 = 0x7fff_ff00;
/// `NODE_MOST` in the runtime.
const MOST_BYTES: usize = 256;

#[derive(Clone, PartialEq)]
enum Slot {
    /// Another choice that qualifies.
    Link(String),
    Number(&'static str),
}

struct Variant {
    slots: Vec<Slot>,
    places: Vec<usize>,
}

struct Choice {
    name: String,
    variants: Vec<Variant>,
    size: usize,
    /// The one variant with a payload. Otherwise the first byte of a node has its number.
    only: Option<usize>,
}

#[derive(Default)]
struct Choices {
    all: Vec<Choice>,
    by_name: HashMap<String, usize>,
}

thread_local! {
    static CHOICES: RefCell<Rc<Choices>> = RefCell::default();
}

fn number(ty: &IrType) -> Option<(&'static str, usize)> {
    match ty {
        IrType::Scalar(DType::I64) => Some(("i64", 8)),
        IrType::Scalar(DType::F64) => Some(("double", 8)),
        IrType::Scalar(DType::U8) => Some(("i8", 1)),
        IrType::Scalar(DType::Bool) => Some(("i1", 1)),
        _ => None,
    }
}

fn choice_name(ty: Option<&IrType>) -> Option<&str> {
    match ty {
        Some(IrType::Enum { name, .. }) => Some(name),
        _ => None,
    }
}

/// Finds the choices of `module` that qualify; none unless the module is all of the program.
pub(super) fn start_module(module: &IrModule, whole_program: bool) {
    let wanted = std::env::var_os("IRIS_NO_COMPACT_CHOICES").is_none();
    let found = if whole_program && wanted {
        find(module)
    } else {
        Choices::default()
    };
    CHOICES.set(Rc::new(found));
}

struct Search<'a> {
    module: &'a IrModule,
    functions: HashMap<&'a str, &'a IrFunction>,
    /// Those that still qualify.
    open: HashSet<&'a str>,
}

/// The names in quotes in `text`, as Rust writes a value for debugging, and what is between
/// them: a text with quotes in it cannot hide a name that way.
fn quoted(text: &str) -> impl Iterator<Item = &str> {
    text.split('"')
}

fn find(module: &IrModule) -> Choices {
    let defs = &module.enum_defs;
    let fits = |name: &str| {
        let (variants, fields) = &defs[name];
        variants.len() == fields.len()
            && variants.len() <= 255
            && fields.iter().any(|f| !f.is_empty())
            && module.find_drop_method(name).is_none()
            && fields.iter().flatten().all(|f| {
                number(f).is_some() || choice_name(Some(f)).is_some_and(|n| defs.contains_key(n))
            })
    };
    let mut open: HashSet<&str> = defs.keys().map(String::as_str).collect();
    // A choice without payloads may be in a field, too.
    open.retain(|name| fits(name) || defs[*name].1.iter().all(Vec::is_empty));
    if !open.iter().any(|name| fits(name)) {
        return Choices::default();
    }
    let mut search = Search {
        module,
        functions: module
            .functions()
            .iter()
            .map(|f| (f.name.as_str(), f))
            .collect(),
        open,
    };
    search.close_types_in_records();
    let reached = search.reached();
    loop {
        let before = search.open.len();
        search.open.retain(|name| {
            defs[*name]
                .1
                .iter()
                .flatten()
                .all(|f| number(f).is_some() || choice_name(Some(f)).is_some())
        });
        let still = search.open.clone();
        search.open.retain(|name| {
            (defs[*name].1.iter().flatten())
                .all(|f| choice_name(Some(f)).is_none_or(|n| still.contains(n)))
        });
        for func in &reached {
            search.check(func);
        }
        if search.open.len() == before {
            break;
        }
    }
    let mut names: Vec<&str> = search.open.iter().copied().filter(|n| fits(n)).collect();
    names.sort_unstable();
    // Without a payload there is no node to make, and nothing to gain.
    let mut out = Choices::default();
    let linked: HashSet<&str> = names
        .iter()
        .flat_map(|n| defs[*n].1.iter().flatten())
        .filter_map(|f| choice_name(Some(f)))
        .collect();
    let mut kept: Vec<&str> = linked.into_iter().chain(names).collect();
    kept.sort_unstable();
    kept.dedup();
    for name in kept {
        let Some(choice) = layout(name, &defs[name].1) else {
            return Choices::default();
        };
        out.by_name.insert(name.to_owned(), out.all.len());
        out.all.push(choice);
    }
    out
}

fn layout(name: &str, fields: &[Vec<IrType>]) -> Option<Choice> {
    let full: Vec<usize> = (0..fields.len())
        .filter(|&v| !fields[v].is_empty())
        .collect();
    let only = (full.len() == 1).then(|| full[0]);
    let mut size = 0;
    let mut variants = Vec::new();
    for types in fields {
        let slots: Vec<Slot> = types
            .iter()
            .map(|t| match choice_name(Some(t)) {
                Some(n) => Slot::Link(n.to_owned()),
                None => Slot::Number(number(t).map_or("i64", |n| n.0)),
            })
            .collect();
        let wide = |i: &usize| number(&types[*i]).map_or(4, |n| n.1);
        // Small ones first, next to the number of the variant.
        let mut order: Vec<usize> = (0..types.len()).collect();
        order.sort_by_key(wide);
        let mut end = usize::from(only.is_none());
        let mut places = vec![0; types.len()];
        for i in order {
            // No node starts at a multiple of 8, so nothing needs one.
            end = end.next_multiple_of(wide(&i).min(4));
            places[i] = end;
            end += wide(&i);
        }
        if !types.is_empty() {
            size = size.max(end.next_multiple_of(4));
        }
        variants.push(Variant { slots, places });
    }
    (size <= MOST_BYTES).then(|| Choice {
        name: name.to_owned(),
        variants,
        size,
        only,
    })
}

impl<'a> Search<'a> {
    /// No longer qualifies whatever is named in `ty`.
    fn close(&mut self, ty: Option<&IrType>) {
        let Some(ty) = ty else {
            return;
        };
        match ty {
            IrType::Scalar(_) | IrType::Str | IrType::Tensor { .. } => {}
            IrType::Enum { name, .. } => {
                self.open.remove(name.as_str());
            }
            _ => {
                let text = format!("{ty:?}");
                for name in quoted(&text) {
                    self.open.remove(name);
                }
            }
        }
    }

    /// Records, and choices with anything else in them, need ordinary values.
    fn close_types_in_records(&mut self) {
        let module = self.module;
        for fields in module.struct_defs.values() {
            for (_, ty) in fields {
                self.close(Some(ty));
            }
        }
        for (_, variants) in module.enum_defs.values() {
            for ty in variants.iter().flatten() {
                if choice_name(Some(ty)).is_none() {
                    self.close(Some(ty));
                }
            }
        }
        for (_, ty) in module.state_vars() {
            self.close(Some(ty));
        }
        for ext in &module.extern_fns {
            let text = format!("{ext:?}");
            for name in quoted(&text) {
                self.open.remove(name);
            }
        }
    }

    /// The functions that can run. Those that the compiler made for a choice, to show or
    /// to compare it, are there even when nothing calls them.
    fn reached(&mut self) -> Vec<&'a IrFunction> {
        let module = self.module;
        let entry = crate::eval_entry(module).map(|f| f.name.as_str());
        let methods: HashSet<&str> = module
            .trait_impl_methods()
            .values()
            .flatten()
            .map(|(_, _, name)| name.as_str())
            .collect();
        let mut stack: Vec<&str> = module
            .functions()
            .iter()
            .filter(|f| {
                let name = f.name.as_str();
                name == "main"
                    || Some(name) == entry
                    || name == crate::pass::derive_ops::RESULT_TEXT
                    || name == crate::ir::module::STATE_INIT_FN
                    || name.starts_with(crate::pass::owned_drops::DYN_DROP_FN)
                    || methods.contains(name)
                    || !f.attrs.is_empty()
            })
            .map(|f| f.name.as_str())
            .collect();
        let mut seen: HashSet<&str> = stack.iter().copied().collect();
        let mut out = Vec::new();
        while let Some(name) = stack.pop() {
            let func = self.functions[name];
            out.push(func);
            for instr in func.blocks().iter().flat_map(|b| &b.instrs) {
                let mut names: Vec<&'a str> = Vec::new();
                match instr {
                    IrInstr::Call { callee, .. } => {
                        names.extend(self.functions.get_key_value(callee.as_str()).map(|f| *f.0));
                    }
                    _ if no_function_in(instr) => {}
                    // Whatever has a name in it may be a function that something else
                    // calls, with ordinary values.
                    _ => {
                        let text = format!("{instr:?}");
                        for name in quoted(&text) {
                            if let Some((&name, &func)) = self.functions.get_key_value(name) {
                                self.close_signature(func);
                                names.push(name);
                            }
                        }
                    }
                }
                stack.extend(names.into_iter().filter(|name| seen.insert(*name)));
            }
        }
        for name in methods {
            if let Some(func) = self.functions.get(name).copied() {
                self.close_signature(func);
            }
        }
        if let Some(func) = entry.and_then(|name| self.functions.get(name).copied()) {
            self.close_signature(func);
        }
        out
    }

    fn close_signature(&mut self, func: &IrFunction) {
        self.close(Some(&func.return_ty));
        for p in &func.params {
            self.close(Some(&p.ty));
        }
    }

    /// Whether `ty` is a choice in which no variant has a payload.
    fn is_number(&self, ty: Option<&IrType>) -> bool {
        choice_name(ty)
            .and_then(|n| self.module.enum_defs.get(n))
            .is_some_and(|(_, fields)| fields.iter().all(Vec::is_empty))
    }

    fn named(&self, ty: Option<&IrType>) -> Option<&'a str> {
        choice_name(ty).and_then(|n| self.open.get(n).copied())
    }

    /// A value of type `from` goes where `to` is expected.
    fn flows(&mut self, from: Option<&IrType>, to: Option<&IrType>) {
        if self.named(from) != self.named(to) {
            self.close(from);
            self.close(to);
        } else if self.named(from).is_none() {
            // Both may have it inside.
            self.close(from.filter(|t| choice_name(Some(t)).is_none()));
            self.close(to.filter(|t| choice_name(Some(t)).is_none()));
        }
    }

    fn check(&mut self, func: &IrFunction) {
        if func.capture_count > 0 {
            self.close_signature(func);
        }
        let ty = |v: ValueId| func.value_type(v);
        let units = units(func);
        let blocks: HashMap<BlockId, &IrBlock> = func.blocks().iter().map(|b| (b.id, b)).collect();
        for block in func.blocks() {
            for (at, instr) in block.instrs.iter().enumerate() {
                match instr {
                    IrInstr::MakeVariant {
                        result,
                        variant_idx,
                        fields,
                        result_ty,
                    } => {
                        self.flows(Some(result_ty), ty(*result));
                        let Some(name) = self.named(Some(result_ty)) else {
                            fields.iter().for_each(|f| self.close(ty(*f)));
                            continue;
                        };
                        let module = self.module;
                        let wanted = &module.enum_defs[name].1[*variant_idx];
                        let same = wanted.len() == fields.len();
                        let nobodys = |v: ValueId| {
                            units.contains(&v)
                                || choice_name(ty(v)).is_some_and(|n| {
                                    module.enum_defs[n].1.iter().all(Vec::is_empty)
                                })
                        };
                        let owned = fields.is_empty() || moved(func, block, at, &nobodys).is_some();
                        if !same || !owned {
                            self.close(Some(result_ty));
                            fields.iter().for_each(|f| self.close(ty(*f)));
                            continue;
                        }
                        for (f, w) in fields.iter().zip(wanted) {
                            self.flows(ty(*f), Some(w));
                            if number(w).is_some() && ty(*f) != Some(w) {
                                self.close(Some(result_ty));
                            }
                        }
                    }
                    IrInstr::ExtractVariantField {
                        result,
                        operand,
                        variant_idx,
                        field_idx,
                        result_ty,
                    } => {
                        self.flows(Some(result_ty), ty(*result));
                        if let Some(name) = self.named(ty(*operand)) {
                            let module = self.module;
                            let fields = &module.enum_defs[name].1;
                            if fields.get(*variant_idx).and_then(|f| f.get(*field_idx))
                                != Some(result_ty)
                            {
                                self.close(ty(*operand));
                                self.close(Some(result_ty));
                            }
                        } else {
                            self.close(Some(result_ty));
                        }
                    }
                    IrInstr::SwitchVariant { .. }
                    | IrInstr::GetVariantTag { .. }
                    | IrInstr::Release { .. } => {}
                    IrInstr::Retain { ptr } => {
                        let new = at.checked_sub(1).map(|i| &block.instrs[i]);
                        let is_new = matches!(new, Some(IrInstr::MakeVariant { result, .. }) if result == ptr);
                        if !is_new && !self.is_number(ty(*ptr)) {
                            self.close(ty(*ptr).filter(|t| choice_name(Some(t)).is_some()));
                        }
                    }
                    // Comparing two numbers changes nothing about them.
                    IrInstr::BinOp { lhs, rhs, .. }
                        if self.is_number(ty(*lhs)) && self.is_number(ty(*rhs)) => {}
                    IrInstr::Br { target, args } => {
                        for (a, p) in args.iter().zip(&blocks[target].params) {
                            self.flows(ty(*a), Some(&p.ty));
                        }
                    }
                    IrInstr::CondBr {
                        then_block,
                        then_args,
                        else_block,
                        else_args,
                        ..
                    } => {
                        for (to, args) in [(then_block, then_args), (else_block, else_args)] {
                            for (a, p) in args.iter().zip(&blocks[to].params) {
                                self.flows(ty(*a), Some(&p.ty));
                            }
                        }
                    }
                    IrInstr::Return { values } => {
                        for v in values {
                            self.flows(ty(*v), Some(&func.return_ty));
                        }
                    }
                    IrInstr::Call {
                        result,
                        callee,
                        args,
                        result_ty,
                    } => {
                        let to = self.functions.get(callee.as_str()).copied();
                        let to = to.filter(|f| f.params.len() == args.len());
                        for (i, a) in args.iter().enumerate() {
                            match to {
                                Some(f) => self.flows(ty(*a), Some(&f.params[i].ty)),
                                None => self.close(ty(*a)),
                            }
                        }
                        let given = result.and_then(ty).or(result_ty.as_ref());
                        match to {
                            Some(f) if given.is_some() => self.flows(Some(&f.return_ty), given),
                            // Nobody drops it.
                            Some(f) => self.close(Some(&f.return_ty)),
                            None => self.close(given),
                        }
                    }
                    _ => {
                        for v in instr.operands().into_iter().chain(instr.result()) {
                            self.close(ty(v));
                        }
                    }
                }
            }
        }
    }
}

/// Frequent instructions that name no function.
fn no_function_in(instr: &IrInstr) -> bool {
    matches!(
        instr,
        IrInstr::BinOp { .. }
            | IrInstr::ConstInt { .. }
            | IrInstr::ConstFloat { .. }
            | IrInstr::ConstBool { .. }
            | IrInstr::ConstStr { .. }
            | IrInstr::Cast { .. }
            | IrInstr::Br { .. }
            | IrInstr::CondBr { .. }
            | IrInstr::Return { .. }
            | IrInstr::Retain { .. }
            | IrInstr::Release { .. }
            | IrInstr::GetField { .. }
            | IrInstr::ListGet { .. }
            | IrInstr::ListSet { .. }
            | IrInstr::ListLen { .. }
            | IrInstr::ListPush { .. }
            | IrInstr::StrConcat { .. }
            | IrInstr::CellLoad { .. }
            | IrInstr::CellStore { .. }
            | IrInstr::MakeVariant { .. }
            | IrInstr::SwitchVariant { .. }
            | IrInstr::ExtractVariantField { .. }
            | IrInstr::GetVariantTag { .. }
    )
}

/// The values of `func` that are certainly a variant without a payload, which nobody owns.
fn units(func: &IrFunction) -> HashSet<ValueId> {
    let mut units = HashSet::new();
    let mut given: HashMap<(BlockId, usize), Vec<ValueId>> = HashMap::new();
    for instr in func.blocks().iter().flat_map(|b| &b.instrs) {
        let mut give = |to: BlockId, args: &[ValueId]| {
            for (i, a) in args.iter().enumerate() {
                given.entry((to, i)).or_default().push(*a);
            }
        };
        match instr {
            IrInstr::MakeVariant { result, fields, .. } if fields.is_empty() => {
                units.insert(*result);
            }
            IrInstr::Br { target, args } => give(*target, args),
            IrInstr::CondBr {
                then_block,
                then_args,
                else_block,
                else_args,
                ..
            } => {
                give(*then_block, then_args);
                give(*else_block, else_args);
            }
            _ => {}
        }
    }
    loop {
        let before = units.len();
        for ((block, i), values) in &given {
            if values.iter().all(|v| units.contains(v)) {
                let block = func.blocks().iter().find(|b| b.id == *block);
                units.extend(block.and_then(|b| b.params.get(*i)).map(|p| p.id));
            }
        }
        if units.len() == before {
            return units;
        }
    }
}

/// For the `MakeVariant` with a payload at `at`: the instructions after it that give the new
/// value its owner and take its fields from theirs. `None` when a field keeps another one.
fn moved(
    func: &IrFunction,
    block: &IrBlock,
    at: usize,
    nobodys: &dyn Fn(ValueId) -> bool,
) -> Option<Vec<usize>> {
    let IrInstr::MakeVariant { result, fields, .. } = &block.instrs[at] else {
        return None;
    };
    if !matches!(block.instrs.get(at + 1), Some(IrInstr::Retain { ptr }) if ptr == result) {
        return None;
    }
    let mut after = vec![at + 1];
    let mut owners: Vec<ValueId> = fields
        .iter()
        .copied()
        .filter(|f| choice_name(func.value_type(*f)).is_some())
        .collect();
    let mut next = at + 2;
    while let Some(IrInstr::Release { ptr, .. }) = block.instrs.get(next) {
        if let Some(i) = owners.iter().position(|w| w == ptr) {
            owners.swap_remove(i);
            after.push(next);
        }
        next += 1;
    }
    owners.iter().all(|w| nobodys(*w)).then_some(after)
}

/// What to do at an instruction, besides what its own kind tells.
enum Role {
    /// `MakeVariant` did it.
    Done,
    /// The value is dropped where nodes are made again from this mark on.
    BackTo(usize),
}

#[derive(Default)]
pub(super) struct Plan {
    choices: Rc<Choices>,
    roles: HashMap<(BlockId, usize), Role>,
    /// Marks to set before an instruction.
    marks: HashMap<(BlockId, usize), Vec<usize>>,
    /// Whether the function needs to know where nodes are made.
    makes: bool,
}

/// Where the nodes of what `Release` at `end` drops began: from there on nothing else was
/// made that is still there. `None` when that is not certain.
fn began(
    plan: &Plan,
    func: &IrFunction,
    block: &IrBlock,
    end: usize,
    nobodys: &dyn Fn(ValueId) -> bool,
) -> Option<usize> {
    let IrInstr::Release { ptr, .. } = &block.instrs[end] else {
        return None;
    };
    let made_at = |v: ValueId| {
        block.instrs[..end]
            .iter()
            .position(|i| i.result() == Some(v))
    };
    let packed = |v: ValueId| plan.choice(func.value_type(v)).is_some();
    // The value and the parts that it was put together from here.
    let mut parts = vec![*ptr];
    let mut next = 0;
    let mut start = end;
    while next < parts.len() {
        if nobodys(parts[next]) {
            next += 1;
            continue;
        }
        let at = made_at(parts[next])?;
        start = start.min(at);
        match &block.instrs[at] {
            IrInstr::MakeVariant { fields, .. } => {
                parts.extend(fields.iter().filter(|f| packed(**f)));
            }
            IrInstr::Call { .. } => {}
            _ => return None,
        }
        next += 1;
    }
    let made_here = |v: ValueId| made_at(v).is_some_and(|at| at >= start);
    for (at, instr) in block.instrs[start..end].iter().enumerate() {
        match instr {
            // One from before must not be forgotten with the rest.
            IrInstr::Release { ptr, .. } if packed(*ptr) && !made_here(*ptr) => return None,
            IrInstr::MakeVariant { .. } | IrInstr::Call { .. } => {
                let Some(v) = instr.result().filter(|v| packed(*v)) else {
                    continue;
                };
                let gone = block.instrs[start + at..end]
                    .iter()
                    .any(|i| matches!(i, IrInstr::Release { ptr, .. } if *ptr == v));
                if !gone && !parts.contains(&v) && !nobodys(v) {
                    return None;
                }
            }
            _ => {}
        }
    }
    Some(start)
}

pub(super) fn plan(func: &IrFunction) -> Plan {
    let mut plan = Plan {
        choices: CHOICES.with(|c| c.borrow().clone()),
        ..Plan::default()
    };
    if plan.choices.all.is_empty() {
        return plan;
    }
    let mut marks = 0;
    let units = units(func);
    let choices = plan.choices.clone();
    let nobodys = |v: ValueId| {
        let numbers_only = |n: &str| {
            let choice = choices.by_name.get(n).map(|c| &choices.all[*c]);
            choice.is_some_and(|c| c.variants.iter().all(|v| v.slots.is_empty()))
        };
        units.contains(&v) || choice_name(func.value_type(v)).is_some_and(numbers_only)
    };
    for block in func.blocks() {
        for (at, instr) in block.instrs.iter().enumerate() {
            match instr {
                IrInstr::MakeVariant {
                    fields, result_ty, ..
                } if !fields.is_empty() && plan.choice(Some(result_ty)).is_some() => {
                    plan.makes = true;
                    for i in moved(func, block, at, &nobodys).unwrap_or_default() {
                        plan.roles.insert((block.id, i), Role::Done);
                    }
                }
                IrInstr::Release { ptr, .. }
                    if plan.choice(func.value_type(*ptr)).is_some()
                        && !plan.roles.contains_key(&(block.id, at)) =>
                {
                    if let Some(start) = began(&plan, func, block, at, &nobodys) {
                        plan.makes = true;
                        plan.marks.entry((block.id, start)).or_default().push(marks);
                        plan.roles.insert((block.id, at), Role::BackTo(marks));
                        marks += 1;
                    }
                }
                _ => {}
            }
        }
    }
    plan
}

/// Gives a value the LLVM type that is asked for.
pub(super) type Coerce<'a> =
    dyn FnMut(ValueId, &str, &mut String) -> Result<String, CodegenError> + 'a;

impl Plan {
    fn choice(&self, ty: Option<&IrType>) -> Option<usize> {
        choice_name(ty).and_then(|n| self.choices.by_name.get(n).copied())
    }

    /// The first thing in the function: where this thread makes its nodes.
    pub(super) fn enter(&self, out: &mut String) -> Result<(), CodegenError> {
        if self.makes {
            writeln!(out, "  %__iris_nodes = call ptr @iris_node_pool()")?;
        }
        Ok(())
    }

    /// Writes the instruction, if it is one on such a choice.
    pub(super) fn emit(
        &self,
        func: &IrFunction,
        block: &IrBlock,
        at: usize,
        coerce: &mut Coerce<'_>,
        out: &mut String,
    ) -> Result<bool, CodegenError> {
        if self.choices.all.is_empty() {
            return Ok(false);
        }
        for mark in self.marks.get(&(block.id, at)).into_iter().flatten() {
            for (name, place, ty) in [("at", 0, "ptr"), ("moves", 16, "i64"), ("drops", 24, "i64")]
            {
                writeln!(
                    out,
                    "  %nm{name}p_{mark} = getelementptr inbounds i8, ptr %__iris_nodes, i64 {place}"
                )?;
                writeln!(
                    out,
                    "  %nm{name}_{mark} = load {ty}, ptr %nm{name}p_{mark}, align 8, !tbaa !90011"
                )?;
            }
        }
        let instr = &block.instrs[at];
        let role = self.roles.get(&(block.id, at));
        if matches!(role, Some(Role::Done)) {
            return Ok(true);
        }
        match instr {
            IrInstr::MakeVariant {
                result,
                variant_idx,
                fields,
                result_ty,
            } if !fields.is_empty() => {
                let Some(c) = self.choice(Some(result_ty)) else {
                    return Ok(false);
                };
                let slots = &self.choices.all[c].variants[*variant_idx].slots;
                let mut args = Vec::new();
                for (f, slot) in fields.iter().zip(slots) {
                    let ty = match slot {
                        Slot::Link(_) => "ptr",
                        Slot::Number(ty) => ty,
                    };
                    args.push(format!("{ty} {}", coerce(*f, ty, out)?));
                }
                writeln!(
                    out,
                    "  %v{} = call ptr @__iris_node_new_{c}_{variant_idx}(ptr %__iris_nodes, {})",
                    result.0,
                    args.join(", ")
                )?;
            }
            IrInstr::SwitchVariant {
                scrutinee,
                arms,
                default_block,
            } => {
                let Some(c) = self.choice(func.value_type(*scrutinee)) else {
                    return Ok(false);
                };
                let label = |b: BlockId| super::llvm_ir::block_label_by_id(func.blocks(), b);
                let id = format!("{}_{at}", block.id.0);
                let v = coerce(*scrutinee, "ptr", out)?;
                writeln!(out, "  %ntag_{id} = call i64 @__iris_node_tag_{c}(ptr {v})")?;
                let to = default_block.or_else(|| arms.first().map(|a| a.1));
                let to = to.map_or_else(|| "unreachable".to_owned(), label);
                write!(out, "  switch i64 %ntag_{id}, label %{to} [")?;
                for (tag, b) in arms {
                    write!(out, " i64 {tag}, label %{}", label(*b))?;
                }
                writeln!(out, " ]")?;
            }
            IrInstr::GetVariantTag { result, operand } => {
                let Some(c) = self.choice(func.value_type(*operand)) else {
                    return Ok(false);
                };
                let v = coerce(*operand, "ptr", out)?;
                writeln!(
                    out,
                    "  %v{} = call i64 @__iris_node_tag_{c}(ptr {v})",
                    result.0
                )?;
            }
            IrInstr::ExtractVariantField {
                result,
                operand,
                variant_idx,
                field_idx,
                ..
            } => {
                let Some(c) = self.choice(func.value_type(*operand)) else {
                    return Ok(false);
                };
                let variant = &self.choices.all[c].variants[*variant_idx];
                let place = variant.places[*field_idx];
                let v = coerce(*operand, "ptr", out)?;
                match &variant.slots[*field_idx] {
                    Slot::Link(_) => writeln!(
                        out,
                        "  %v{} = call ptr @__iris_node_at(ptr {v}, i64 {place})",
                        result.0
                    )?,
                    Slot::Number(ty) => {
                        let r = result.0;
                        writeln!(
                            out,
                            "  %nfp_{r} = getelementptr inbounds i8, ptr {v}, i64 {place}"
                        )?;
                        writeln!(
                            out,
                            "  %v{r} = load {ty}, ptr %nfp_{r}, align {}, !tbaa !90012",
                            alignment(ty)
                        )?;
                    }
                }
            }
            IrInstr::Retain { ptr } => return Ok(self.choice(func.value_type(*ptr)).is_some()),
            IrInstr::Release { ptr, .. } => {
                let Some(c) = self.choice(func.value_type(*ptr)) else {
                    return Ok(false);
                };
                let v = coerce(*ptr, "ptr", out)?;
                if let Some(Role::BackTo(mark)) = role {
                    writeln!(
                        out,
                        "  call void @__iris_node_back(ptr %__iris_nodes, ptr %nmat_{mark}, i64 %nmmoves_{mark}, i64 %nmdrops_{mark}, ptr {v}, ptr @__iris_node_type_{c})"
                    )?;
                } else {
                    writeln!(
                        out,
                        "  call void @iris_node_drop(ptr {v}, ptr @__iris_node_type_{c})"
                    )?;
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}

/// How many times a function may be in itself, and how many lines that may give.
const MOST_COPIES: usize = 8;
const MOST_LINES: usize = 600;

/// A small function that calls itself, and makes or reads such choices, spends much of its
/// time on the calls. The text of `func`, from `start` on, becomes one that has the function
/// in itself, a few levels deep: each level is a copy that LLVM puts where it is called.
pub(super) fn unroll_recursion(func: &IrFunction, name: &str, start: usize, out: &mut String) {
    let choices = CHOICES.with(|c| c.borrow().clone());
    let has = |ty: &IrType| choice_name(Some(ty)).is_some_and(|n| choices.by_name.contains_key(n));
    if !(has(&func.return_ty) || func.params.iter().any(|p| has(&p.ty))) {
        return;
    }
    let text = out[start..].to_owned();
    let itself = format!(" @{name}(");
    let calls = text.lines().skip(1).filter(|l| l.contains(&itself)).count();
    let lines = text.lines().count();
    // With two calls: 1 + 2 + 4 copies for two levels.
    let copies = |levels: u32| (0..=levels).map(|l| calls.pow(l)).sum::<usize>();
    let levels = (1..=3)
        .rev()
        .find(|&l| copies(l) <= MOST_COPIES && copies(l) * lines <= MOST_LINES);
    let (Some(levels), true) = (levels, calls > 0) else {
        return;
    };
    let Some((header, body)) = text.split_once('\n') else {
        return;
    };
    let (Some(at), Some(end)) = (header.find(&itself), header.rfind(')')) else {
        return;
    };
    let Some((_, ty)) = header[..at].rsplit_once(' ') else {
        return;
    };
    let level = |l: u32| match l {
        0 => itself.clone(),
        l if l > levels => itself.clone(),
        l => format!(" @{name}..{l}("),
    };
    out.truncate(start);
    out.push_str(header);
    out.push('\n');
    out.push_str(&body.replace(&itself, &level(1)));
    for l in 1..=levels {
        let params = &header[at + itself.len()..end];
        out.push_str(&format!(
            "define internal {ty}{}{params}) alwaysinline nounwind {{\n",
            level(l)
        ));
        for line in body.lines() {
            // The function around it has looked how much of the stack is left.
            if !line.contains("@__iris_chk_call_loc(") {
                out.push_str(&line.replace(&itself, &level(l + 1)));
                out.push('\n');
            }
        }
    }
}

fn alignment(ty: &str) -> usize {
    match ty {
        "i1" | "i8" => 1,
        _ => 4,
    }
}

const HELPERS: &str = r#"declare ptr @iris_node_pool() nounwind willreturn memory(none)
declare ptr @iris_node_more(ptr, i64) cold nounwind
declare void @iris_node_drop(ptr, ptr) nounwind
define internal i32 @__iris_node_link(ptr %n, ptr %x) alwaysinline nounwind {
entry:
  %xi = ptrtoint ptr %x to i64
  %ni = ptrtoint ptr %n to i64
  %unit = icmp ult i64 %xi, FIRST_ADDRESS
  %tag = or i64 %xi, FIELD_TAGS
  %far = sub i64 %xi, %ni
  %steps = ashr exact i64 %far, 2
  %field = select i1 %unit, i64 %tag, i64 %steps
  %short = trunc i64 %field to i32
  ret i32 %short
}
define internal ptr @__iris_node_at(ptr %n, i64 %place) alwaysinline nounwind {
entry:
  %p = getelementptr inbounds i8, ptr %n, i64 %place
  %field = load i32, ptr %p, align 4, !tbaa !90012
  %unit = icmp sge i32 %field, FIELD_TAGS
  br i1 %unit, label %alone, label %other
alone:
  %tag32 = and i32 %field, 255
  %tag = zext i32 %tag32 to i64
  %tagp = inttoptr i64 %tag to ptr
  br label %have
other:
  %steps = sext i32 %field to i64
  %far = shl nsw i64 %steps, 2
  %node = getelementptr i8, ptr %n, i64 %far
  %nodei = ptrtoint ptr %node to i64
  %is_node = icmp uge i64 %nodei, FIRST_ADDRESS
  call void @llvm.assume(i1 %is_node)
  br label %have
have:
  %x = phi ptr [ %tagp, %alone ], [ %node, %other ]
  ret ptr %x
}
define internal void @__iris_node_back(ptr %pool, ptr %at, i64 %moves, i64 %drops, ptr %x, ptr %type) alwaysinline nounwind {
entry:
  %movesp = getelementptr inbounds i8, ptr %pool, i64 16
  %now = load i64, ptr %movesp, align 8, !tbaa !90011
  %same = icmp eq i64 %now, %moves
  br i1 %same, label %back, label %other, !prof !90008
back:
  store ptr %at, ptr %pool, align 8, !tbaa !90011
  %dropsp = getelementptr inbounds i8, ptr %pool, i64 24
  store i64 %drops, ptr %dropsp, align 8, !tbaa !90011
  ret void
other:
  call void @iris_node_drop(ptr %x, ptr %type)
  ret void
}
"#;

/// The descriptions of the nodes for the runtime, and the helpers that `Plan::emit` calls.
pub(super) fn write_helpers(out: &mut String) -> Result<(), CodegenError> {
    let choices = CHOICES.with(|c| c.borrow().clone());
    if choices.all.is_empty() {
        return Ok(());
    }
    out.push_str(
        &HELPERS
            .replace("FIRST_ADDRESS", &FIRST_ADDRESS.to_string())
            .replace("FIELD_TAGS", &FIELD_TAGS.to_string()),
    );
    for (c, choice) in choices.all.iter().enumerate() {
        writeln!(out, "; nodes of `{}`", choice.name)?;
        let only = choice.only.map_or(-1, |v| v as i64);
        let mut links = Vec::new();
        for (v, variant) in choice.variants.iter().enumerate() {
            for (slot, place) in variant.slots.iter().zip(&variant.places) {
                if let Slot::Link(name) = slot {
                    links.push(format!(
                        "{{ i32, i32, ptr }} {{ i32 {v}, i32 {place}, ptr @__iris_node_type_{} }}",
                        choices.by_name[name]
                    ));
                }
            }
        }
        links.push("{ i32, i32, ptr } { i32 -1, i32 0, ptr null }".to_owned());
        writeln!(
            out,
            "@__iris_node_links_{c} = internal constant [{} x {{ i32, i32, ptr }}] [{}], align 8",
            links.len(),
            links.join(", ")
        )?;
        writeln!(
            out,
            "@__iris_node_type_{c} = internal constant {{ i32, i32, ptr }} {{ i32 {}, i32 {only}, ptr @__iris_node_links_{c} }}, align 8",
            choice.size
        )?;
        write_tag(out, c, choice)?;
        for (v, variant) in choice.variants.iter().enumerate() {
            if !variant.slots.is_empty() {
                write_new(out, c, choice, v, variant)?;
            }
        }
    }
    Ok(())
}

fn write_tag(out: &mut String, c: usize, choice: &Choice) -> Result<(), CodegenError> {
    writeln!(
        out,
        "define internal i64 @__iris_node_tag_{c}(ptr %x) alwaysinline nounwind {{\nentry:\n  %i = ptrtoint ptr %x to i64"
    )?;
    // No variant with a payload is only a number.
    for (v, variant) in choice.variants.iter().enumerate() {
        if !variant.slots.is_empty() {
            writeln!(out, "  %not_{v} = icmp ne i64 %i, {v}")?;
            writeln!(out, "  call void @llvm.assume(i1 %not_{v})")?;
        }
    }
    writeln!(out, "  %unit = icmp ult i64 %i, {FIRST_ADDRESS}")?;
    if let Some(only) = choice.only {
        writeln!(out, "  %tag = select i1 %unit, i64 %i, i64 {only}")?;
        writeln!(out, "  ret i64 %tag\n}}")?;
    } else {
        writeln!(out, "  br i1 %unit, label %have, label %node\nnode:")?;
        writeln!(out, "  %byte = load i8, ptr %x, align 1, !tbaa !90012")?;
        writeln!(out, "  %number = zext i8 %byte to i64")?;
        writeln!(out, "  br label %have\nhave:")?;
        writeln!(
            out,
            "  %tag = phi i64 [ %i, %entry ], [ %number, %node ]\n  ret i64 %tag\n}}"
        )?;
    }
    Ok(())
}

fn write_new(
    out: &mut String,
    c: usize,
    choice: &Choice,
    v: usize,
    variant: &Variant,
) -> Result<(), CodegenError> {
    let params: Vec<String> = variant
        .slots
        .iter()
        .enumerate()
        .map(|(i, slot)| match slot {
            Slot::Link(_) => format!("ptr %f{i}"),
            Slot::Number(ty) => format!("{ty} %f{i}"),
        })
        .collect();
    let size = choice.size;
    writeln!(
        out,
        "define internal ptr @__iris_node_new_{c}_{v}(ptr %pool, {}) alwaysinline nounwind {{
entry:
  %at = load ptr, ptr %pool, align 8, !tbaa !90011
  %endp = getelementptr inbounds i8, ptr %pool, i64 8
  %end = load ptr, ptr %endp, align 8, !tbaa !90011
  %next = getelementptr i8, ptr %at, i64 {size}
  %room = icmp ule ptr %next, %end
  br i1 %room, label %here, label %more, !prof !90008
here:
  store ptr %next, ptr %pool, align 8, !tbaa !90011
  br label %have
more:
  %new = call ptr @iris_node_more(ptr %pool, i64 {size})
  br label %have
have:
  %n = phi ptr [ %at, %here ], [ %new, %more ]",
        params.join(", ")
    )?;
    if choice.only.is_none() {
        writeln!(
            out,
            "  store i8 {}, ptr %n, align 1, !tbaa !90012",
            v as u8 as i8
        )?;
    }
    for (i, (slot, place)) in variant.slots.iter().zip(&variant.places).enumerate() {
        writeln!(
            out,
            "  %p{i} = getelementptr inbounds i8, ptr %n, i64 {place}"
        )?;
        let (ty, value) = match slot {
            Slot::Link(_) => {
                writeln!(
                    out,
                    "  %l{i} = call i32 @__iris_node_link(ptr %n, ptr %f{i})"
                )?;
                ("i32", format!("%l{i}"))
            }
            Slot::Number(ty) => (*ty, format!("%f{i}")),
        };
        writeln!(
            out,
            "  store {ty} {value}, ptr %p{i}, align {}, !tbaa !90012",
            alignment(ty)
        )?;
    }
    writeln!(out, "  ret ptr %n\n}}")?;
    Ok(())
}
