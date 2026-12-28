//! Which value runs `drop`, and where.
//!
//! A value needs dropping when its type implements `Drop` or holds a type that
//! does: in a field, a payload, a tuple, a list, a map, a fixed array or
//! behind `dyn`. Each such value has one owner. Storing it, returning it or
//! passing it by value gives it away; reading an element out of a container
//! only looks at it. A value that is still owned when nothing can use it any
//! more is dropped there, so each is dropped exactly once on every path.
//!
//! Lowering marks the end of a binding's scope with `IrInstr::Drop`, which
//! says when a named value dies, not whether. This step decides that from the
//! SSA values themselves (known-issues #218): before it, only a value bound
//! to a name was ever dropped, and one held in a list, a field, an option or
//! nothing at all never was.
//!
//! It runs inside `CfgBorrowCheckerPass`, after the checks that name the
//! program's variables and while the `Borrow` and `Move` markers are still
//! there. What it cannot give one owner is an error here, never a value
//! dropped twice.

mod glue;
mod holds;

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::diagnostics::Diagnostic;
use crate::error::PassError;
use crate::ir::block::{BlockId, IrBlock};
use crate::ir::function::IrFunction;
use crate::ir::instr::{InstrId, IrInstr};
use crate::ir::module::{IrModule, STATE_INIT_FN};
use crate::ir::types::{DType, IrType};
use crate::ir::value::{ValueDef, ValueId};
use crate::parser::ast::payload_of;

pub(crate) use glue::{Glue, DYN_DROP, DYN_DROP_FN};
use holds::Keeps;

/// One step from a value into a part of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Step {
    Field(usize),
    /// Field `.1` of variant `.0`; `some` is variant 1, `ok` 0 and `err` 1.
    Payload(usize, usize),
}

type Path = Vec<Step>;

/// The step to the part that a rebuilt value has changed: a field or element,
/// or the payload of a variant (`payload_index`).
fn step_to(part: usize) -> Step {
    match payload_of(part) {
        Some((variant, field)) => Step::Payload(variant, field),
        None => Step::Field(part),
    }
}

/// Which operand of the instruction that rebuilds a value is that part.
fn field_in(part: usize) -> usize {
    payload_of(part).map_or(part, |(_, field)| field)
}

/// Reads the part `part`, a `result_ty`, of `base`, an `of`.
fn part_of(result: ValueId, base: ValueId, of: &IrType, part: usize, result_ty: IrType) -> IrInstr {
    let operand = base;
    match (of, payload_of(part)) {
        (IrType::Option(_), Some(_)) => IrInstr::OptionUnwrap {
            result,
            operand,
            result_ty,
        },
        (IrType::ResultType(..), Some((0, _))) => IrInstr::ResultUnwrap {
            result,
            operand,
            result_ty,
        },
        (IrType::ResultType(..), Some(_)) => IrInstr::ResultUnwrapErr {
            result,
            operand,
            result_ty,
        },
        (_, Some((variant_idx, field_idx))) => IrInstr::ExtractVariantField {
            result,
            operand,
            variant_idx,
            field_idx,
            result_ty,
        },
        (IrType::Tuple(_), None) => IrInstr::GetElement {
            result,
            base,
            index: part,
            result_ty,
        },
        _ => IrInstr::GetField {
            result,
            base,
            field_index: part,
            result_ty,
        },
    }
}

/// Whether dropping a `ty` runs code. `own` says whether a record or choice
/// implements `Drop` itself, `behind_dyn` whether a trait has a value that
/// needs dropping.
pub(crate) fn needs_drop(
    ty: &IrType,
    module: &IrModule,
    own: &dyn Fn(&IrType) -> bool,
    behind_dyn: &dyn Fn(&str) -> bool,
    seen: &mut HashSet<String>,
) -> bool {
    let mut part = |t: &IrType| needs_drop(t, module, own, behind_dyn, seen);
    match ty {
        IrType::Struct { name, .. } => {
            own(ty)
                || (seen.insert(name.clone())
                    && fields_of(ty, module)
                        .iter()
                        .any(|(_, t)| needs_drop(t, module, own, behind_dyn, seen)))
        }
        IrType::Enum { name, .. } => {
            own(ty)
                || (seen.insert(name.clone())
                    && module
                        .enum_variant_fields(name)
                        .into_iter()
                        .flatten()
                        .flatten()
                        .any(|t| needs_drop(t, module, own, behind_dyn, seen)))
        }
        IrType::List(e) | IrType::Option(e) | IrType::Array { elem: e, .. } => part(e),
        IrType::Map(a, b) | IrType::ResultType(a, b) => part(a) || part(b),
        IrType::Tuple(ts) => ts.iter().any(part),
        IrType::TraitObject { name, .. } => behind_dyn(name),
        _ => false,
    }
}

pub(crate) fn fields_of(ty: &IrType, module: &IrModule) -> Vec<(String, IrType)> {
    match ty {
        IrType::Struct { name, fields } => module
            .struct_def(name)
            .cloned()
            .unwrap_or_else(|| fields.to_vec()),
        _ => Vec::new(),
    }
}

/// What the whole program says about its functions and `Drop` types.
pub(crate) struct OwnedDrops {
    /// Functions that are a type's `drop`.
    destructors: HashSet<String>,
    /// For each function, which parameters it owns: by value, not `&`.
    owns: HashMap<String, Vec<bool>>,
    param_types: HashMap<String, Vec<IrType>>,
    /// For a parameter of function type, which of its arguments the declared
    /// type takes by value.
    closure_params: HashMap<String, Vec<Option<Vec<bool>>>>,
    /// The types each `dyn` trait was made from.
    behind: BTreeMap<String, BTreeMap<String, IrType>>,
    returns: HashMap<String, IrType>,
    /// What each function does with closures, tasks and borrowed values.
    keeps: HashMap<String, Keeps>,
    known: RefCell<HashMap<IrType, bool>>,
    holding: RefCell<HashMap<IrType, bool>>,
    wanted: RefCell<Vec<Glue>>,
}

impl OwnedDrops {
    /// `None` when no type of the program implements `Drop`.
    pub(crate) fn new(module: &IrModule) -> Option<Self> {
        let destructors: HashSet<String> = module
            .trait_impl_methods()
            .get("Drop")
            .into_iter()
            .flatten()
            .map(|(_, _, mangled)| mangled.clone())
            .collect();
        if destructors.is_empty() {
            return None;
        }
        let mut shared_bodies: HashSet<&str> = HashSet::new();
        let mut behind: BTreeMap<String, BTreeMap<String, IrType>> = BTreeMap::new();
        for func in &module.functions {
            for instr in func.blocks.iter().flat_map(|b| &b.instrs) {
                match instr {
                    // Every iteration gets the same captured values.
                    IrInstr::ParFor { body_fn, .. } => {
                        shared_bodies.insert(body_fn);
                    }
                    IrInstr::MakeTraitObject {
                        value,
                        target_trait,
                        concrete_ty,
                        ..
                    } => {
                        if let Some(ty) = func.value_type(*value) {
                            behind
                                .entry(target_trait.clone())
                                .or_default()
                                .insert(concrete_ty.clone(), ty.clone());
                        }
                    }
                    _ => {}
                }
            }
        }
        let mut owns = HashMap::new();
        let mut param_types = HashMap::new();
        let mut closure_params = HashMap::new();
        for func in &module.functions {
            let Some(entry) = func.blocks.first() else {
                continue;
            };
            let lends = is_derived(&func.name) || shared_bodies.contains(func.name.as_str());
            let meta = &func.place_meta;
            owns.insert(
                func.name.clone(),
                entry
                    .params
                    .iter()
                    .enumerate()
                    .map(|(i, p)| {
                        !lends
                            && i >= func.capture_count
                            && !meta.shared_refs.contains_key(&p.id)
                            && !meta.borrowed_params.contains(&p.id)
                    })
                    .collect(),
            );
            param_types.insert(
                func.name.clone(),
                entry.params.iter().map(|p| p.ty.clone()).collect(),
            );
            if !meta.closure_params.is_empty() {
                closure_params.insert(
                    func.name.clone(),
                    entry
                        .params
                        .iter()
                        .map(|p| meta.closure_params.get(&p.id).cloned())
                        .collect(),
                );
            }
        }
        let mut drops = Self {
            destructors,
            owns,
            param_types,
            closure_params,
            behind,
            returns: module
                .functions
                .iter()
                .map(|f| (f.name.clone(), f.return_ty.clone()))
                .collect(),
            keeps: HashMap::new(),
            known: RefCell::new(HashMap::new()),
            holding: RefCell::new(HashMap::new()),
            wanted: RefCell::new(Vec::new()),
        };
        drops.find_keeps(module);
        Some(drops)
    }

    /// The function that is `ty`'s own `drop`.
    pub(crate) fn destructor(&self, ty: &IrType, module: &IrModule) -> Option<String> {
        match ty {
            IrType::Struct { name, .. } | IrType::Enum { name, .. } => {
                module.find_drop_method(name)
            }
            _ => None,
        }
    }

    pub(crate) fn needs(&self, ty: &IrType, module: &IrModule) -> bool {
        if matches!(ty, IrType::Scalar(_) | IrType::Str) {
            return false;
        }
        if let Some(&known) = self.known.borrow().get(ty) {
            return known;
        }
        let mut traits: BTreeSet<String> = BTreeSet::new();
        let found = self.needs_within(ty, module, &mut traits);
        self.known.borrow_mut().insert(ty.clone(), found);
        found
    }

    fn needs_within(&self, ty: &IrType, module: &IrModule, traits: &mut BTreeSet<String>) -> bool {
        // A trait object may hold a type that holds the same trait object.
        let open = RefCell::new(std::mem::take(traits));
        let own = |t: &IrType| self.destructor(t, module).is_some();
        let behind = |name: &str| {
            if !open.borrow_mut().insert(name.to_string()) {
                return false;
            }
            self.behind.get(name).is_some_and(|types| {
                types.values().any(|t| {
                    let mut inner = open.borrow().clone();
                    self.needs_within(t, module, &mut inner)
                })
            })
        };
        let found = needs_drop(ty, module, &own, &behind, &mut HashSet::new());
        *traits = open.into_inner();
        found
    }

    /// The types behind `dyn name` that need dropping, by concrete name.
    pub(crate) fn droppable_behind(&self, name: &str, module: &IrModule) -> Vec<(String, IrType)> {
        self.behind
            .get(name)
            .into_iter()
            .flatten()
            .filter(|(_, ty)| self.needs(ty, module))
            .map(|(concrete, ty)| (concrete.clone(), ty.clone()))
            .collect()
    }

    /// The function to call on a whole `ty` to drop it: its own `drop` when
    /// it holds nothing else that needs dropping, or a generated one.
    pub(crate) fn drop_function(&self, ty: &IrType, module: &IrModule) -> String {
        if let Some(own) = self.destructor(ty, module) {
            if !self.holds_droppable(ty, module) {
                return own;
            }
        }
        self.want(Glue::Whole(ty.clone()))
    }

    /// What `callee` returns; a generated function returns `i64`.
    pub(crate) fn returns(&self, callee: &str) -> IrType {
        self.returns.get(callee).cloned().unwrap_or_else(i64_ty)
    }

    fn holds_droppable(&self, ty: &IrType, module: &IrModule) -> bool {
        match ty {
            IrType::Struct { .. } => fields_of(ty, module)
                .iter()
                .any(|(_, t)| self.needs(t, module)),
            IrType::Enum { name, .. } => module
                .enum_variant_fields(name)
                .into_iter()
                .flatten()
                .flatten()
                .any(|t| self.needs(t, module)),
            _ => true,
        }
    }

    pub(crate) fn want(&self, glue: Glue) -> String {
        let name = glue.name();
        self.wanted.borrow_mut().push(glue);
        name
    }

    /// Writes the drop functions that were asked for into `module`.
    pub(crate) fn add_functions(&self, module: &mut IrModule) {
        let mut made: HashSet<String> = HashSet::new();
        loop {
            let Some(glue) = self.wanted.borrow_mut().pop() else {
                return;
            };
            if !made.insert(glue.name()) {
                continue;
            }
            let func = glue::build(&glue, self, module);
            module
                .add_function(func)
                .expect("each drop function is written once");
        }
    }

    /// Replaces the `Drop` markers of `func` by the drops that have to happen.
    pub(crate) fn elaborate(
        &self,
        func: &mut IrFunction,
        module: &IrModule,
    ) -> Result<(), PassError> {
        if func.blocks.is_empty() || is_derived(&func.name) {
            return Ok(());
        }
        let done = {
            let flow = Flow::new(self, module, func);
            if flow.nothing_to_do() {
                None
            } else {
                Some(flow.run()?)
            }
        };
        match done {
            Some(done) => done.apply(func),
            None => strip_drops(func),
        }
        Ok(())
    }
}

/// Functions the compiler writes, which look at what they are given.
fn is_derived(name: &str) -> bool {
    ["__iris_show__", "__iris_eq__", "__iris_has__", glue::PREFIX]
        .iter()
        .any(|p| name.starts_with(p))
}

fn strip_drops(func: &mut IrFunction) {
    let holds = |b: &IrBlock| b.instrs.iter().any(|i| matches!(i, IrInstr::Drop { .. }));
    if !func.blocks.iter().any(holds) {
        return;
    }
    let mut done = Rewritten::default();
    for block in &func.blocks {
        let mut kept = block.clone();
        let mut at = Vec::with_capacity(block.instrs.len());
        kept.instrs.clear();
        for instr in &block.instrs {
            at.push(kept.instrs.len());
            if !matches!(instr, IrInstr::Drop { .. }) {
                kept.instrs.push(instr.clone());
            }
        }
        done.moved_to.push(at);
        done.blocks.push(kept);
    }
    done.next_value = func.next_value;
    done.apply(func);
}

/// The storage a tracked value lives in.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Root {
    Value(ValueId),
    /// What a cell (`var` captured or lent with `&mut`) holds.
    Cell(ValueId),
    /// A program state variable.
    State(String),
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Place {
    root: Root,
    path: Path,
}

/// What a value is to the function that has it.
#[derive(Clone, Debug, PartialEq)]
enum Kind {
    /// A value of its own.
    Own,
    /// Part of another value.
    Part(ValueId, Step),
    /// The present contents of a cell or of program state.
    Held(Root),
    /// An element, still in the container.
    Element(ValueId),
    /// Looks at these values. It owns nothing.
    View(Vec<ValueId>),
}

/// For each part given away, whether that is so on every path to here.
type Moved = BTreeMap<Path, bool>;

/// The storage that exists at a point, with what has been moved out of it.
type State = BTreeMap<Root, Moved>;

/// What was missing from a value when it was given away, for the place that
/// receives it: `(path, on every path, where the flag of it is)`.
type Missing = Vec<(Path, bool, (Root, Path))>;

struct Flow<'a> {
    d: &'a OwnedDrops,
    m: &'a IrModule,
    f: &'a IrFunction,
    kinds: HashMap<ValueId, Kind>,
    /// What was stored in a container or task, and whether the value itself
    /// was given away.
    stored: HashMap<ValueId, Vec<(ValueId, bool)>>,
    defs: HashMap<ValueId, &'a IrInstr>,
    /// Reachable blocks in reverse postorder.
    order: Vec<usize>,
    /// Blocks that can only end in a panic: nothing is dropped on the way.
    doomed: Vec<bool>,
    live_in: Vec<BTreeSet<Root>>,
    /// Places whose state is only known when the program runs.
    flagged: BTreeSet<(Root, Path)>,
    out: Out,
}

/// Instructions being written.
#[derive(Default)]
struct Out {
    /// Off while the analysis runs.
    on: bool,
    instrs: Vec<IrInstr>,
    next_value: u32,
    types: Vec<(ValueId, IrType)>,
    flags: BTreeMap<(Root, Path), ValueId>,
    extra: Vec<IrBlock>,
    next_block: u32,
}

impl Out {
    fn push(&mut self, instr: IrInstr) {
        if self.on {
            self.instrs.push(instr);
        }
    }

    fn emit(&mut self, ty: IrType, make: impl FnOnce(ValueId) -> IrInstr) -> ValueId {
        let v = ValueId(self.next_value);
        if self.on {
            self.next_value += 1;
            self.types.push((v, ty));
            self.instrs.push(make(v));
        }
        v
    }

    fn boolean(&mut self, value: bool) -> ValueId {
        self.emit(bool_ty(), |result| IrInstr::ConstBool { result, value })
    }
}

/// A function's new blocks, and where each old instruction went.
#[derive(Default)]
struct Rewritten {
    blocks: Vec<IrBlock>,
    moved_to: Vec<Vec<usize>>,
    next_value: u32,
    types: Vec<(ValueId, IrType)>,
}

impl Rewritten {
    fn apply(self, func: &mut IrFunction) {
        for table in [
            &mut func.span_table.entries,
            &mut func.span_table.line_spans,
        ] {
            let old = std::mem::take(table);
            for ((block, i), byte) in old {
                let to = self
                    .moved_to
                    .get(block as usize)
                    .and_then(|at| at.get(i))
                    .copied()
                    .unwrap_or(i);
                table.insert((block, to), byte);
            }
        }
        let calls = std::mem::take(&mut func.mono_calls);
        for ((block, i), call) in calls {
            let to = self
                .moved_to
                .get(block)
                .and_then(|at| at.get(i))
                .copied()
                .unwrap_or(i);
            func.mono_calls.insert((block, to), call);
        }
        func.next_value = self.next_value;
        for (v, ty) in self.types {
            let id = func.type_arena.intern_ref(&ty);
            func.value_type_ids.insert(v, id);
            func.value_types.insert(v, ty);
        }
        func.blocks = self.blocks;
        let mut defs: HashMap<ValueId, ValueDef> = HashMap::new();
        for block in &func.blocks {
            for param in &block.params {
                defs.insert(param.id, ValueDef::BlockParam { block: block.id });
            }
            for (i, instr) in block.instrs.iter().enumerate() {
                if let Some(result) = instr.result() {
                    defs.insert(
                        result,
                        ValueDef::InstrResult {
                            block: block.id,
                            instr: InstrId(i as u32),
                        },
                    );
                }
            }
        }
        func.value_defs = defs;
    }
}

fn bool_ty() -> IrType {
    IrType::Scalar(DType::Bool)
}

fn i64_ty() -> IrType {
    IrType::Scalar(DType::I64)
}

/// The blocks `term` leads to, with the arguments it gives each.
fn edges(term: &IrInstr) -> Vec<(BlockId, &[ValueId])> {
    match term {
        IrInstr::Br { target, args } => vec![(*target, args.as_slice())],
        IrInstr::CondBr {
            then_block,
            then_args,
            else_block,
            else_args,
            ..
        } => vec![
            (*then_block, then_args.as_slice()),
            (*else_block, else_args.as_slice()),
        ],
        IrInstr::SwitchVariant {
            arms,
            default_block,
            ..
        } => arms
            .iter()
            .map(|(_, to)| (*to, &[][..]))
            .chain(default_block.iter().map(|to| (*to, &[][..])))
            .collect(),
        _ => Vec::new(),
    }
}

/// `term` with its `nth` edge going to `to`, without arguments.
fn redirect(term: &mut IrInstr, nth: usize, to: BlockId) {
    match term {
        IrInstr::Br { target, args } => {
            *target = to;
            args.clear();
        }
        IrInstr::CondBr {
            then_block,
            then_args,
            else_block,
            else_args,
            ..
        } => {
            if nth == 0 {
                *then_block = to;
                then_args.clear();
            } else {
                *else_block = to;
                else_args.clear();
            }
        }
        IrInstr::SwitchVariant {
            arms,
            default_block,
            ..
        } => match arms.get_mut(nth) {
            Some((_, target)) => *target = to,
            None => *default_block = Some(to),
        },
        _ => unreachable!("only a branch has edges"),
    }
}

impl<'a> Flow<'a> {
    fn new(d: &'a OwnedDrops, m: &'a IrModule, f: &'a IrFunction) -> Self {
        let mut flow = Self {
            d,
            m,
            f,
            kinds: HashMap::new(),
            stored: HashMap::new(),
            defs: HashMap::new(),
            order: Vec::new(),
            doomed: vec![false; f.blocks.len()],
            live_in: vec![BTreeSet::new(); f.blocks.len()],
            flagged: BTreeSet::new(),
            out: Out {
                next_value: f.next_value,
                next_block: f.blocks.len() as u32,
                ..Out::default()
            },
        };
        flow.find_blocks();
        flow.classify();
        flow.find_stored();
        flow
    }

    fn nothing_to_do(&self) -> bool {
        !self
            .kinds
            .keys()
            .any(|v| self.needs(*v) || self.is_cell(*v))
    }

    fn find_blocks(&mut self) {
        let mut seen = vec![false; self.f.blocks.len()];
        let mut post = Vec::new();
        let mut stack = vec![(0usize, 0usize)];
        seen[0] = true;
        while let Some((b, next)) = stack.pop() {
            let to = self.f.blocks[b]
                .instrs
                .last()
                .map(edges)
                .unwrap_or_default();
            match to.get(next) {
                Some((target, _)) => {
                    stack.push((b, next + 1));
                    let t = target.0 as usize;
                    if !std::mem::replace(&mut seen[t], true) {
                        stack.push((t, 0));
                    }
                }
                None => post.push(b),
            }
        }
        post.reverse();
        self.order = post;
        loop {
            let mut changed = false;
            for &b in &self.order {
                if self.doomed[b] {
                    continue;
                }
                let Some(last) = self.f.blocks[b].instrs.last() else {
                    continue;
                };
                let to = edges(last);
                if last.ends_program()
                    || !to.is_empty() && to.iter().all(|(t, _)| self.doomed[t.0 as usize])
                {
                    self.doomed[b] = true;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
    }

    fn ty(&self, v: ValueId) -> Option<&'a IrType> {
        self.f.value_type(v)
    }

    fn needs(&self, v: ValueId) -> bool {
        self.ty(v).is_some_and(|t| self.d.needs(t, self.m))
    }

    fn is_cell(&self, v: ValueId) -> bool {
        matches!(self.ty(v), Some(IrType::MutRef(inner)) if self.d.needs(inner, self.m))
    }

    /// Decide what each value that matters is. A block parameter starts as a
    /// view of what comes in, and owns its value once one edge brings one
    /// that can be given away.
    fn classify(&mut self) {
        let f = self.f;
        for block in &f.blocks {
            for instr in &block.instrs {
                if let Some(result) = instr.result() {
                    self.defs.insert(result, instr);
                }
            }
        }
        let mut incoming: HashMap<ValueId, Vec<ValueId>> = HashMap::new();
        for &b in &self.order {
            for (to, args) in f.blocks[b].instrs.last().map(edges).unwrap_or_default() {
                for (p, a) in f.blocks[to.0 as usize].params.iter().zip(args) {
                    let from = incoming.entry(p.id).or_default();
                    if *a != p.id && !from.contains(a) {
                        from.push(*a);
                    }
                }
            }
        }
        let owned = self.d.owns.get(&f.name);
        let is_destructor = self.d.destructors.contains(&f.name);
        for (i, p) in f.blocks[0].params.iter().enumerate() {
            if self.needs(p.id) {
                let own = owned.is_some_and(|o| o.get(i) == Some(&true)) && !is_destructor;
                let kind = if own { Kind::Own } else { Kind::View(vec![]) };
                self.kinds.insert(p.id, kind);
            } else if self.is_cell(p.id) || self.holds(p.id) {
                self.kinds.insert(p.id, Kind::View(vec![]));
            }
        }
        for &b in &self.order {
            let block = &f.blocks[b];
            if b != 0 {
                for p in &block.params {
                    if self.needs(p.id) || self.is_cell(p.id) || self.holds(p.id) {
                        let from = incoming.get(&p.id).cloned().unwrap_or_default();
                        self.kinds.insert(p.id, Kind::View(from));
                    }
                }
            }
            for instr in &block.instrs {
                if let Some(result) = instr.result() {
                    if let Some(kind) = self.kind_of(instr, result) {
                        self.kinds.insert(result, kind);
                    }
                }
            }
        }
        loop {
            let mut changed = false;
            for &b in self.order.clone().iter().filter(|&&b| b != 0) {
                for p in &f.blocks[b].params {
                    if !self.needs(p.id) {
                        continue;
                    }
                    let Some(Kind::View(from)) = self.kinds.get(&p.id) else {
                        continue;
                    };
                    if from.iter().any(|a| self.ownable(*a)) {
                        self.kinds.insert(p.id, Kind::Own);
                        changed = true;
                    }
                }
                for instr in &f.blocks[b].instrs {
                    changed |= self.settle_wrapper(instr);
                }
            }
            for instr in &f.blocks[0].instrs {
                changed |= self.settle_wrapper(instr);
            }
            if !changed {
                break;
            }
        }
    }

    /// `some(x)`, `ok(x)`, `(a, b)` or a trait object made of values that are
    /// only looked at is a look at them too.
    fn wraps(instr: &IrInstr) -> Option<(ValueId, Vec<ValueId>)> {
        match instr {
            IrInstr::MakeSome { result, value, .. }
            | IrInstr::MakeOk { result, value, .. }
            | IrInstr::MakeErr { result, value, .. }
            | IrInstr::MakeTraitObject { result, value, .. } => Some((*result, vec![*value])),
            IrInstr::MakeTuple {
                result, elements, ..
            } => Some((*result, elements.clone())),
            _ => None,
        }
    }

    fn settle_wrapper(&mut self, instr: &IrInstr) -> bool {
        let Some((result, parts)) = Self::wraps(instr) else {
            return false;
        };
        if !matches!(self.kinds.get(&result), Some(Kind::View(_)))
            || self.f.place_meta.rebuilds.contains_key(&result)
        {
            return false;
        }
        if parts
            .iter()
            .any(|p| self.needs(*p) && self.kinds.contains_key(p) && self.ownable(*p))
        {
            self.kinds.insert(result, Kind::Own);
            return true;
        }
        false
    }

    fn kind_of(&self, instr: &IrInstr, result: ValueId) -> Option<Kind> {
        let meta = &self.f.place_meta;
        if !self.needs(result) {
            if self.is_cell(result) {
                return Some(match instr {
                    IrInstr::CellNew { .. } => Kind::Own,
                    _ => Kind::View(instr.operands()),
                });
            }
            if self.holds(result) {
                return Some(Kind::View(self.passed_on(instr)));
            }
            return match instr {
                IrInstr::Move { place, .. } | IrInstr::Borrow { place, .. } => self
                    .kinds
                    .contains_key(place)
                    .then(|| Kind::View(vec![*place])),
                _ => None,
            };
        }
        Some(match instr {
            IrInstr::GetField {
                base, field_index, ..
            } => Kind::Part(*base, Step::Field(*field_index)),
            IrInstr::GetElement { base, index, .. } => Kind::Part(*base, Step::Field(*index)),
            IrInstr::OptionUnwrap { operand, .. } => Kind::Part(*operand, Step::Payload(1, 0)),
            IrInstr::ResultUnwrap { operand, .. } => Kind::Part(*operand, Step::Payload(0, 0)),
            IrInstr::ResultUnwrapErr { operand, .. } => Kind::Part(*operand, Step::Payload(1, 0)),
            IrInstr::ExtractVariantField {
                operand,
                variant_idx,
                field_idx,
                ..
            } => Kind::Part(*operand, Step::Payload(*variant_idx, *field_idx)),
            IrInstr::CellLoad { cell, .. } => Kind::Held(Root::Cell(self.cell(*cell))),
            IrInstr::ListGet { list, .. } if !meta.taken.contains(&result) => Kind::Element(*list),
            IrInstr::ArrayLoad { array, .. } if !meta.taken.contains(&result) => {
                Kind::Element(*array)
            }
            IrInstr::MapGet { map, .. } => Kind::Element(*map),
            IrInstr::ListNew { .. } if meta.looks.contains_key(&result) => {
                Kind::View(vec![meta.looks[&result]])
            }
            IrInstr::MakeStruct { .. }
            | IrInstr::MakeVariant { .. }
            | IrInstr::MakeNone { .. }
            | IrInstr::Move { .. }
            | IrInstr::ListNew { .. }
            | IrInstr::ListGet { .. }
            | IrInstr::ArrayLoad { .. }
            | IrInstr::ListPop { .. }
            | IrInstr::MapNew { .. }
            | IrInstr::AllocArray { .. }
            | IrInstr::ChanRecv { .. }
            | IrInstr::CallClosure { .. }
            | IrInstr::DynCall { .. }
            | IrInstr::CallExtern { .. }
            | IrInstr::ResumeCont { .. } => Kind::Own,
            IrInstr::MakeTuple { .. }
            | IrInstr::MakeSome { .. }
            | IrInstr::MakeOk { .. }
            | IrInstr::MakeErr { .. }
                if meta.rebuilds.contains_key(&result) =>
            {
                Kind::Own
            }
            // `ok(1)` of a `result<i64, Guard>` holds nothing borrowed.
            _ if Self::wraps(instr)
                .is_some_and(|(_, parts)| !parts.iter().any(|p| self.needs(*p))) =>
            {
                Kind::Own
            }
            IrInstr::Call { callee, .. } if !callee.starts_with("iris_") => Kind::Own,
            IrInstr::BuiltinCall { name, args, .. } => match name.as_str() {
                "state_get" => match self.state_name(args) {
                    Some(root) => Kind::Held(root),
                    None => Kind::View(vec![]),
                },
                "async_frame_get" if meta.borrowed_params.contains(&result) => Kind::View(vec![]),
                "async_frame_get" | "async_recv" | "async_await" | "async_block_on"
                | "chan_try_recv" | "recv_timeout" | "list_remove" | "par_map" => Kind::Own,
                _ => Kind::View(args.clone()),
            },
            _ => Kind::View(instr.operands()),
        })
    }

    fn state_name(&self, args: &[ValueId]) -> Option<Root> {
        match self.defs.get(args.first()?) {
            Some(IrInstr::ConstStr { value, .. }) => Some(Root::State(value.clone())),
            _ => None,
        }
    }

    /// The value a cell reference stands for: `&mut g` passes on `g`'s cell.
    fn cell(&self, mut v: ValueId) -> ValueId {
        while let Some(IrInstr::Borrow { place, .. } | IrInstr::Move { place, .. }) =
            self.defs.get(&v)
        {
            v = *place;
        }
        v
    }

    /// Whether this function keeps the contents of the cell `c`: it made the
    /// cell for a variable, not to lend part of another value.
    fn own_cell(&self, c: ValueId) -> bool {
        matches!(self.defs.get(&c), Some(IrInstr::CellNew { .. }))
            && !self.f.place_meta.lent.contains(&c)
    }

    /// Whether the value at `root` belongs to a container, a caller or the
    /// program, so that this function may change it but not take it.
    fn foreign(&self, root: &Root) -> bool {
        match root {
            Root::Value(v) => !matches!(self.kinds.get(v), Some(Kind::Own)),
            Root::Cell(c) => !self.own_cell(*c),
            Root::State(_) => true,
        }
    }

    fn place(&self, v: ValueId) -> Option<Place> {
        let mut path = Vec::new();
        let mut v = v;
        loop {
            let root = match self.kinds.get(&v)? {
                Kind::Own | Kind::Element(_) => Root::Value(v),
                Kind::Held(root) => root.clone(),
                Kind::Part(of, step) => {
                    path.push(*step);
                    v = *of;
                    continue;
                }
                Kind::View(_) => return None,
            };
            path.reverse();
            return Some(Place { root, path });
        }
    }

    fn ownable(&self, v: ValueId) -> bool {
        self.place(v).is_some_and(|p| !self.foreign(&p.root))
    }

    /// The storage of this function that has to stay while `v` is in use.
    fn uses(&self, v: ValueId) -> BTreeSet<Root> {
        self.held(v).roots
    }

    fn uses_of(&self, instr: &IrInstr) -> BTreeSet<Root> {
        // `base.part = v` replaces all of `base`, whichever parts it reads.
        let replaced = instr
            .result()
            .and_then(|r| self.f.place_meta.rebuilds.get(&r))
            .map(|(from, _)| *from);
        instr
            .operands()
            .into_iter()
            .chain(replaced)
            .flat_map(|v| self.uses(v))
            .collect()
    }

    /// The storage `instr` begins.
    fn begins(&self, instr: &IrInstr) -> Option<Root> {
        let result = instr.result()?;
        match (instr, self.kinds.get(&result)) {
            (IrInstr::CellNew { .. }, Some(Kind::Own)) => {
                self.own_cell(result).then_some(Root::Cell(result))
            }
            (_, Some(Kind::Own)) => Some(Root::Value(result)),
            _ => None,
        }
    }

    fn owned_params(&self, b: usize) -> impl Iterator<Item = ValueId> + '_ {
        self.f.blocks[b]
            .params
            .iter()
            .map(|p| p.id)
            .filter(|p| matches!(self.kinds.get(p), Some(Kind::Own)))
    }

    fn find_live(&mut self) {
        loop {
            let mut changed = false;
            for &b in self.order.clone().iter().rev() {
                let before = self.live_points(b).pop().unwrap_or_default();
                let mut live = before;
                for p in self.owned_params(b) {
                    live.remove(&Root::Value(p));
                }
                if live != self.live_in[b] {
                    self.live_in[b] = live;
                    changed = true;
                }
            }
            if !changed {
                return;
            }
        }
    }

    /// The storage in use after each instruction of block `b`, last first,
    /// and at the end what is in use before the first.
    fn live_points(&self, b: usize) -> Vec<BTreeSet<Root>> {
        let block = &self.f.blocks[b];
        let mut live: BTreeSet<Root> = block
            .instrs
            .last()
            .map(edges)
            .unwrap_or_default()
            .iter()
            .flat_map(|(to, _)| self.live_in[to.0 as usize].iter().cloned())
            .collect();
        let mut points = Vec::with_capacity(block.instrs.len() + 1);
        for instr in block.instrs.iter().rev() {
            points.push(live.clone());
            if let Some(root) = self.begins(instr) {
                live.remove(&root);
            }
            live.extend(self.uses_of(instr));
        }
        points.push(live);
        points
    }

    fn run(mut self) -> Result<Rewritten, PassError> {
        self.check_stores()?;
        self.find_live();
        let n = self.f.blocks.len();
        let mut entry: Vec<Option<State>> = vec![None; n];
        entry[0] = Some(
            self.owned_params(0)
                .map(|p| (Root::Value(p), Moved::new()))
                .collect(),
        );
        // What each edge brings, so that a state is known to come from all.
        let mut brought: BTreeMap<(usize, usize), State> = BTreeMap::new();
        loop {
            let mut changed = false;
            for b in self.order.clone() {
                let Some(state) = entry[b].clone() else {
                    continue;
                };
                let after = self.block(b, state)?;
                for (nth, (to, state)) in after.into_iter().enumerate() {
                    brought.insert((b, nth), state);
                    let to = to.0 as usize;
                    let joined = self.join(to, &brought);
                    if entry[to].as_ref() != Some(&joined) {
                        entry[to] = Some(joined);
                        changed = true;
                    }
                }
            }
            if !changed {
                break;
            }
        }
        self.check_lifetimes(&brought)?;
        loop {
            let known = self.flagged.len();
            for b in self.order.clone() {
                if let Some(state) = entry[b].clone() {
                    self.block(b, state)?;
                }
            }
            if self.flagged.len() == known {
                break;
            }
        }

        self.out.on = true;
        let mut done = Rewritten::default();
        let mut flag_cells = Vec::new();
        for key in &self.flagged {
            let cell = ValueId(self.out.next_value);
            let start = ValueId(self.out.next_value + 1);
            self.out.next_value += 2;
            self.out
                .types
                .push((cell, IrType::MutRef(Box::new(bool_ty()))));
            self.out.types.push((start, bool_ty()));
            self.out.flags.insert(key.clone(), cell);
            flag_cells.push(IrInstr::ConstBool {
                result: start,
                value: false,
            });
            flag_cells.push(IrInstr::CellNew {
                result: cell,
                init: start,
                elem_ty: bool_ty(),
            });
        }
        for (b, block) in self.f.blocks.iter().enumerate() {
            let mut kept = IrBlock {
                id: block.id,
                name: block.name.clone(),
                params: block.params.clone(),
                instrs: Vec::new(),
            };
            let mut at = Vec::with_capacity(block.instrs.len());
            if b == 0 {
                self.out.instrs = std::mem::take(&mut flag_cells);
            }
            match entry[b].clone() {
                Some(state) => {
                    self.rewrite(b, state, &mut at)?;
                }
                None => {
                    for instr in &block.instrs {
                        at.push(self.out.instrs.len());
                        if !matches!(instr, IrInstr::Drop { .. }) {
                            self.out.instrs.push(instr.clone());
                        }
                    }
                }
            }
            kept.instrs = std::mem::take(&mut self.out.instrs);
            done.moved_to.push(at);
            done.blocks.push(kept);
        }
        done.blocks.append(&mut self.out.extra);
        done.next_value = self.out.next_value;
        done.types = std::mem::take(&mut self.out.types);
        Ok(done)
    }

    /// The state in which block `to` starts: what every edge known so far
    /// brings, and as moved whatever one of them moved.
    fn join(&self, to: usize, brought: &BTreeMap<(usize, usize), State>) -> State {
        let mut states = Vec::new();
        for ((b, nth), state) in brought {
            let edge = self.f.blocks[*b]
                .instrs
                .last()
                .map(edges)
                .unwrap_or_default();
            if edge.get(*nth).is_some_and(|(t, _)| t.0 as usize == to) {
                states.push(state);
            }
        }
        let Some((first, rest)) = states.split_first() else {
            return State::new();
        };
        let mut joined = State::new();
        for (root, moved) in *first {
            let Some(others) = rest.iter().map(|s| s.get(root)).collect::<Option<Vec<_>>>() else {
                continue;
            };
            let mut all: Moved = moved.clone();
            for other in others {
                for (path, certain) in &mut all {
                    *certain = *certain && other.get(path) == Some(&true);
                }
                for path in other.keys() {
                    all.entry(path.clone()).or_insert(false);
                }
            }
            joined.insert(root.clone(), all);
        }
        joined
    }

    /// A value that is only looked at must outlive the look. A named one
    /// does; a temporary made in one branch and looked at after the branches
    /// join has nowhere to be dropped.
    fn check_lifetimes(&self, brought: &BTreeMap<(usize, usize), State>) -> Result<(), PassError> {
        let target = |b: usize, nth: usize| {
            let last = self.f.blocks[b].instrs.last();
            let to = last.map(edges).unwrap_or_default();
            to.get(nth).map(|(to, _)| to.0 as usize)
        };
        let reaches: BTreeSet<(usize, &Root)> = brought
            .iter()
            .filter_map(|((b, nth), state)| Some((target(*b, *nth)?, state)))
            .flat_map(|(to, state)| state.keys().map(move |root| (to, root)))
            .collect();
        for ((b, nth), state) in brought {
            let Some(to) = target(*b, *nth) else {
                continue;
            };
            if self.doomed[to] {
                continue;
            }
            for root in &self.live_in[to] {
                // Where no way here has made it yet, it is not borrowed yet.
                if state.contains_key(root) || !reaches.contains(&(to, root)) {
                    continue;
                }
                let made = match root {
                    Root::Value(v) | Root::Cell(v) => *v,
                    Root::State(_) => continue,
                };
                return Err(self.error(
                    "E0597",
                    "a value borrowed here does not live long enough".to_string(),
                    made,
                    "made here, and borrowed past the end of this branch".to_string(),
                    "bind the value to a name before the `if`, `when` or loop, and borrow that"
                        .to_string(),
                ));
            }
        }
        Ok(())
    }

    /// Runs block `b` from `state` without writing anything.
    fn block(&mut self, b: usize, state: State) -> Result<Vec<(BlockId, State)>, PassError> {
        self.rewrite(b, state, &mut Vec::new())
    }

    fn rewrite(
        &mut self,
        b: usize,
        mut state: State,
        at: &mut Vec<usize>,
    ) -> Result<Vec<(BlockId, State)>, PassError> {
        let f = self.f;
        let block = &f.blocks[b];
        let mut points = self.live_points(b);
        let before = points.pop().unwrap_or_default();
        points.reverse();
        for p in &block.params {
            if matches!(self.kinds.get(&p.id), Some(Kind::Own)) {
                state.entry(Root::Value(p.id)).or_default();
            }
        }
        self.drop_dead(&mut state, &before, self.doomed[b]);
        let last = block.instrs.len().saturating_sub(1);
        for (i, instr) in block.instrs.iter().enumerate() {
            if i == last && instr.is_terminator() {
                return self.terminator(b, instr, state, at);
            }
            at.push(self.out.instrs.len());
            self.instruction(instr, &mut state, &points[i])?;
            self.drop_dead(&mut state, &points[i], self.doomed[b]);
        }
        Ok(Vec::new())
    }

    /// Drops what nothing uses from here on, newest first.
    fn drop_dead(&mut self, state: &mut State, live: &BTreeSet<Root>, doomed: bool) {
        let mut dead: Vec<Root> = state
            .keys()
            .filter(|r| !live.contains(*r) && !self.foreign(r))
            .cloned()
            .collect();
        dead.sort_by_key(|r| match r {
            Root::Value(v) | Root::Cell(v) => std::cmp::Reverse(v.0),
            Root::State(_) => std::cmp::Reverse(0),
        });
        for root in dead {
            if !doomed {
                self.drop_place(
                    state,
                    &Place {
                        root: root.clone(),
                        path: vec![],
                    },
                    None,
                );
            }
            state.remove(&root);
        }
    }

    fn terminator(
        &mut self,
        b: usize,
        instr: &'a IrInstr,
        mut state: State,
        at: &mut Vec<usize>,
    ) -> Result<Vec<(BlockId, State)>, PassError> {
        match instr {
            IrInstr::Return { values } => {
                for v in values {
                    self.take(*v, &mut state, false)?;
                    if !self.needs(*v) {
                        self.check_escape(*v, &state)?;
                    }
                }
                self.drop_dead(&mut state, &BTreeSet::new(), false);
                at.push(self.out.instrs.len());
                self.out.push(instr.clone());
                Ok(Vec::new())
            }
            IrInstr::Br { target, args } => {
                let after = self.edge(b, *target, args, state)?;
                at.push(self.out.instrs.len());
                self.out.push(instr.clone());
                Ok(vec![(*target, after)])
            }
            _ => {
                let mut term = instr.clone();
                let mut after = Vec::new();
                for (nth, (target, args)) in edges(instr).into_iter().enumerate() {
                    let written = std::mem::take(&mut self.out.instrs);
                    let reached = self.edge(b, target, args, state.clone())?;
                    let mut on_edge = std::mem::replace(&mut self.out.instrs, written);
                    if !on_edge.is_empty() {
                        let id = BlockId(self.out.next_block);
                        self.out.next_block += 1;
                        on_edge.push(IrInstr::Br {
                            target,
                            args: args.to_vec(),
                        });
                        self.out.extra.push(IrBlock {
                            id,
                            name: Some(format!("drop_edge_{}", id.0)),
                            params: Vec::new(),
                            instrs: on_edge,
                        });
                        redirect(&mut term, nth, id);
                    }
                    after.push((target, reached));
                }
                at.push(self.out.instrs.len());
                self.out.push(term);
                Ok(after)
            }
        }
    }

    /// What happens on the way from block `b` to `to`: the values passed are
    /// given to its parameters, and what it does not use is dropped.
    fn edge(
        &mut self,
        _b: usize,
        to: BlockId,
        args: &[ValueId],
        mut state: State,
    ) -> Result<State, PassError> {
        let f = self.f;
        let target = to.0 as usize;
        let mut given = Vec::new();
        let mut kept: BTreeSet<Root> = BTreeSet::new();
        for (p, a) in f.blocks[target].params.iter().zip(args) {
            if !matches!(self.kinds.get(&p.id), Some(Kind::Own)) {
                continue;
            }
            if p.id == *a {
                // The loop goes round with the variable as it is.
                kept.insert(Root::Value(p.id));
            } else {
                let root = Root::Value(p.id);
                let place = self.place(*a);
                if let Some(place) = place.clone().filter(|p| self.is_spent(p, &state)) {
                    // `if c { g.id = 3 } else { take(g) }`: where the two ways
                    // meet, there is no `g` on this one.
                    given.push((root, vec![(vec![], true, (place.root, place.path))], vec![]));
                    continue;
                }
                // Whether `a` is still there is read before it is given away,
                // which says that it is not: read after that, a value given
                // away in one branch of an `if` in an `if` was never dropped
                // on the others (#258).
                let missing = place.and_then(|place| self.missing(&place, &state));
                let flags = self.load_flags(&root, &missing.unwrap_or_default());
                given.push((root, self.take(*a, &mut state, true)?, flags));
            }
        }
        let mut live = self.live_in[target].clone();
        live.extend(kept.iter().cloned());
        self.drop_dead(&mut state, &live, self.doomed[target]);
        for (root, missing, flags) in given {
            self.begin(root, &missing, &flags, &mut state);
        }
        for p in &f.blocks[target].params {
            if matches!(self.kinds.get(&p.id), Some(Kind::Own)) {
                state.entry(Root::Value(p.id)).or_default();
            }
        }
        Ok(state)
    }

    fn load_flags(&mut self, to: &Root, missing: &Missing) -> Vec<Option<ValueId>> {
        missing
            .iter()
            .map(|(path, certain, from)| {
                if *certain || !self.flagged.contains(&(to.clone(), path.clone())) {
                    return None;
                }
                self.flagged.insert(from.clone());
                let cell = self.out.flags.get(from).copied()?;
                Some(self.out.emit(bool_ty(), |result| IrInstr::CellLoad {
                    result,
                    cell,
                    result_ty: bool_ty(),
                }))
            })
            .collect()
    }

    /// `root` holds a value from here on, without the parts `missing`.
    fn begin(
        &mut self,
        root: Root,
        missing: &Missing,
        flags: &[Option<ValueId>],
        state: &mut State,
    ) {
        let paths: Vec<Path> = self
            .flagged
            .iter()
            .filter(|(r, _)| *r == root)
            .map(|(_, p)| p.clone())
            .collect();
        for path in paths {
            let Some(&cell) = self.out.flags.get(&(root.clone(), path.clone())) else {
                continue;
            };
            let known = missing.iter().position(|(p, ..)| *p == path);
            let value = match known {
                Some(i) if missing[i].1 => self.out.boolean(true),
                Some(i) => match flags.get(i).copied().flatten() {
                    Some(v) => v,
                    None => self.out.boolean(true),
                },
                None => self.out.boolean(false),
            };
            self.out.push(IrInstr::CellStore { cell, value });
        }
        let moved = missing.iter().map(|(p, c, _)| (p.clone(), *c)).collect();
        state.insert(root, moved);
    }

    /// Records that `place` was given away.
    fn mark_moved(&mut self, place: &Place, state: &mut State) {
        let moved = state.entry(place.root.clone()).or_default();
        moved.retain(|p, _| !p.starts_with(&place.path));
        moved.insert(place.path.clone(), true);
        let key = (place.root.clone(), place.path.clone());
        if let Some(&cell) = self.out.flags.get(&key) {
            let value = self.out.boolean(true);
            self.out.push(IrInstr::CellStore { cell, value });
        }
    }

    /// The parts of `place` already given away, as paths from it; `[]` when
    /// the place itself, or what it is part of, may be gone. `None` when it
    /// is gone for certain.
    fn missing(&self, place: &Place, state: &State) -> Option<Missing> {
        let mut out: Missing = Vec::new();
        for (path, certain) in state.get(&place.root).into_iter().flatten() {
            let from = (place.root.clone(), path.clone());
            if place.path.starts_with(path) {
                if *certain {
                    return None;
                }
                out.push((vec![], false, from));
            } else if path.starts_with(&place.path) {
                out.push((path[place.path.len()..].to_vec(), *certain, from));
            }
        }
        Some(out)
    }

    /// Runs `drop` on what is left at `place`, which `value` is when it has
    /// been read already, and records that it is gone.
    fn drop_place(&mut self, state: &mut State, place: &Place, value: Option<ValueId>) {
        let Some(missing) = self.missing(place, state) else {
            return;
        };
        for (_, certain, from) in &missing {
            if !certain {
                self.flagged.insert(from.clone());
            }
        }
        if self.out.on {
            let value = value.unwrap_or_else(|| match &place.root {
                Root::Value(v) => *v,
                Root::Cell(c) => {
                    let ty = match self.ty(*c) {
                        Some(IrType::MutRef(inner)) => (**inner).clone(),
                        _ => unreachable!("a cell is a `&mut`"),
                    };
                    let cell = *c;
                    self.out.emit(ty.clone(), |result| IrInstr::CellLoad {
                        result,
                        cell,
                        result_ty: ty,
                    })
                }
                Root::State(_) => unreachable!("state is read before it is dropped"),
            });
            let ty = self
                .ty(value)
                .cloned()
                .or_else(|| {
                    self.out
                        .types
                        .iter()
                        .rev()
                        .find(|(v, _)| *v == value)
                        .map(|(_, t)| t.clone())
                })
                .expect("a dropped value has a type");
            self.call_drop(value, &ty, &missing);
        }
        self.mark_moved(place, state);
    }

    fn call_drop(&mut self, value: ValueId, ty: &IrType, missing: &Missing) {
        if !self.out.on {
            return;
        }
        let (callee, args) = if missing.is_empty() {
            (self.d.drop_function(ty, self.m), vec![value])
        } else {
            let mut args = vec![value];
            let mut paths = Vec::new();
            for (path, certain, from) in missing {
                let flag = match self.out.flags.get(from).copied() {
                    Some(cell) if !certain => {
                        self.out.emit(bool_ty(), |result| IrInstr::CellLoad {
                            result,
                            cell,
                            result_ty: bool_ty(),
                        })
                    }
                    _ => self.out.boolean(true),
                };
                args.push(flag);
                paths.push(path.clone());
            }
            (self.d.want(Glue::Parts(ty.clone(), paths)), args)
        };
        self.call(callee, args);
    }

    fn call(&mut self, callee: String, args: Vec<ValueId>) {
        let ty = self.d.returns(&callee);
        self.out.emit(ty.clone(), |result| IrInstr::Call {
            result: Some(result),
            callee,
            args,
            result_ty: Some(ty),
        });
    }

    /// Gives `v` away. `in_part` when the receiver takes over what is missing
    /// from it: the next version of the same variable.
    fn take(&mut self, v: ValueId, state: &mut State, in_part: bool) -> Result<Missing, PassError> {
        if !self.needs(v) {
            return Ok(vec![]);
        }
        let place = match self.place(v) {
            Some(place) if !self.foreign(&place.root) => place,
            _ => return Err(self.not_owned(v)),
        };
        if let Some(owner) = self.held_by_drop_type(&place) {
            return Err(self.moved_out_of_drop(v, &owner));
        }
        let Some(missing) = self.missing(&place, state) else {
            return Err(self.moved_twice(v));
        };
        if !missing.is_empty() && !in_part {
            return Err(self.moved_twice(v));
        }
        self.mark_moved(&place, state);
        Ok(missing)
    }

    /// The type with a `drop` of its own that `place` is part of: that `drop`
    /// is given the whole value, so no part may be missing.
    fn held_by_drop_type(&self, place: &Place) -> Option<IrType> {
        let mut ty = match &place.root {
            Root::Value(v) => self.ty(*v)?.clone(),
            Root::Cell(c) => match self.ty(*c)? {
                IrType::MutRef(inner) => (**inner).clone(),
                _ => return None,
            },
            Root::State(name) => self.m.state_slot(name)?.1.clone(),
        };
        for step in &place.path {
            if self.d.destructor(&ty, self.m).is_some() {
                return Some(ty);
            }
            ty = glue::step_type(&ty, *step, self.m)?;
        }
        None
    }

    /// Whether each parameter of a closure is taken by value, if known: from
    /// the closure itself, or the function type a parameter was declared
    /// with.
    fn closure_modes(&self, v: ValueId) -> Option<(Vec<bool>, Option<Vec<IrType>>)> {
        let v = self.cell(v);
        if let Some(IrInstr::MakeClosure {
            fn_name, captures, ..
        }) = self.defs.get(&v)
        {
            let skip = captures.len();
            let owns = self.d.owns.get(fn_name)?.iter().skip(skip).copied();
            let types = self.d.param_types.get(fn_name)?.iter().skip(skip).cloned();
            return Some((owns.collect(), Some(types.collect())));
        }
        self.f
            .place_meta
            .closure_params
            .get(&v)
            .map(|m| (m.clone(), None))
    }

    /// Whether a closure takes by value something that needs dropping.
    fn closure_keeps(&self, v: ValueId) -> bool {
        matches!(self.closure_modes(v), Some((modes, Some(types)))
            if modes.iter().zip(&types).any(|(own, t)| *own && self.d.needs(t, self.m)))
    }

    /// The operands `instr` takes over.
    fn takes(&self, instr: &IrInstr) -> Vec<ValueId> {
        let by_mode = |callee: &str, args: &[ValueId]| -> Option<Vec<ValueId>> {
            let modes = self.d.owns.get(callee)?;
            Some(
                args.iter()
                    .enumerate()
                    .filter(|(i, _)| modes.get(*i) == Some(&true))
                    .map(|(_, v)| *v)
                    .collect(),
            )
        };
        let unless_look = |args: &[ValueId]| -> Vec<ValueId> {
            args.iter()
                .copied()
                .filter(|a| !matches!(self.kinds.get(a), Some(Kind::View(_)) | None))
                .collect()
        };
        match instr {
            IrInstr::MakeStruct { fields, .. } | IrInstr::MakeVariant { fields, .. } => {
                fields.clone()
            }
            IrInstr::MakeTuple { .. }
            | IrInstr::MakeSome { .. }
            | IrInstr::MakeOk { .. }
            | IrInstr::MakeErr { .. }
            | IrInstr::MakeTraitObject { .. } => {
                let (result, parts) = Self::wraps(instr).expect("one of the wrappers");
                match self.kinds.get(&result) {
                    Some(Kind::Own) => parts,
                    _ => vec![],
                }
            }
            IrInstr::ListPush { list, .. } if self.f.place_meta.looks.contains_key(list) => vec![],
            IrInstr::ListPush { value, .. }
            | IrInstr::ListSet { value, .. }
            | IrInstr::ArrayStore { value, .. }
            | IrInstr::ChanSend { value, .. }
            | IrInstr::MutexNew { value, .. }
            | IrInstr::AtomicNew { value, .. } => vec![*value],
            IrInstr::MapSet { key, value, .. } => vec![*key, *value],
            IrInstr::AllocArray { init, .. } => init.clone(),
            IrInstr::Move { place, .. } => vec![*place],
            IrInstr::ResumeCont { value, .. } => vec![*value],
            IrInstr::Spawn { body_fn, args } | IrInstr::TaskGroupSpawn { body_fn, args, .. } => {
                by_mode(body_fn, args).unwrap_or_default()
            }
            IrInstr::Call { callee, args, .. } => by_mode(callee, args).unwrap_or_else(|| {
                if callee.starts_with("iris_") {
                    vec![]
                } else {
                    unless_look(args)
                }
            }),
            IrInstr::CallClosure { closure, args, .. } => match self.closure_modes(*closure) {
                Some((modes, _)) => args
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| modes.get(*i) == Some(&true))
                    .map(|(_, v)| *v)
                    .collect(),
                None => unless_look(args),
            },
            IrInstr::DynCall {
                obj,
                method_name,
                args,
                ..
            } => {
                let Some(IrType::TraitObject { name, .. }) = self.ty(*obj) else {
                    return vec![];
                };
                let all: Vec<ValueId> = std::iter::once(*obj).chain(args.iter().copied()).collect();
                let of_method = self.m.trait_impl_methods().get(name).into_iter().flatten();
                let taken = of_method
                    .filter(|(_, method, _)| method == method_name)
                    .find_map(|(_, _, full)| Some((full, by_mode(full, &all)?)));
                let Some((full, mut taken)) = taken else {
                    return vec![];
                };
                // A method with `self: &mut Self` changes what is in the
                // object, and leaves the object where it is.
                let receiver = self.d.param_types.get(full).and_then(|types| types.first());
                if matches!(receiver, Some(IrType::MutRef(_))) {
                    taken.retain(|v| v != obj);
                }
                taken
            }
            IrInstr::BuiltinCall { name, args, .. } => match (name.as_str(), args.as_slice()) {
                ("list_insert", [_, _, value]) => vec![*value],
                ("async_frame_set", [_, _, value]) => unless_look(&[*value]),
                _ => vec![],
            },
            _ => vec![],
        }
    }

    fn instruction(
        &mut self,
        instr: &'a IrInstr,
        state: &mut State,
        live: &BTreeSet<Root>,
    ) -> Result<(), PassError> {
        let meta = &self.f.place_meta;
        let mut missing: Missing = Vec::new();
        match instr {
            IrInstr::Drop { value, .. } => {
                return self.scope_end(*value, state, live);
            }
            IrInstr::MakeStruct { result, fields, .. }
            | IrInstr::MakeVariant { result, fields, .. }
            | IrInstr::MakeTuple {
                result,
                elements: fields,
                ..
            } if meta.rebuilds.contains_key(result) => {
                missing = self.rebuild(*result, fields, state)?;
            }
            IrInstr::MakeSome { result, value, .. }
            | IrInstr::MakeOk { result, value, .. }
            | IrInstr::MakeErr { result, value, .. }
                if meta.rebuilds.contains_key(result) =>
            {
                missing = self.rebuild(*result, &[*value], state)?;
            }
            IrInstr::CellNew { result, init, .. } => {
                if self.own_cell(*result) {
                    missing = self.take(*init, state, true)?;
                }
            }
            IrInstr::CellStore { cell, value } => {
                let root = Root::Cell(self.cell(*cell));
                if self.is_cell(*cell) {
                    self.store(root, *value, None, state)?;
                }
            }
            IrInstr::BuiltinCall { name, args, .. } if name == "state_set" => {
                if let (Some(root), Some(value)) = (self.state_name(args), args.get(1)) {
                    if self.needs(*value) {
                        self.store(root, *value, Some(args[0]), state)?;
                    }
                }
            }
            IrInstr::ListSet { list, index, value } => {
                self.replace(*list, *index, *value, state)?;
            }
            IrInstr::ArrayStore {
                array,
                index,
                value,
            } => {
                self.replace(*array, *index, *value, state)?;
            }
            IrInstr::MapSet { map, key, value } => {
                if self.needs(*key) {
                    return Err(self.unsupported(*key, "used as a map key"));
                }
                if self.needs(*value) && !self.puts_back(*value, *map, *key) {
                    self.take(*value, state, false)?;
                    self.check_container(*map, *value)?;
                    self.drop_entry(*map, *key);
                }
            }
            // All the elements of an array leave it one after the other: the
            // first takes the array apart.
            IrInstr::ArrayLoad { result, array, .. } if meta.taken.contains(result) => {
                let gone = self
                    .place(*array)
                    .is_some_and(|p| self.missing(&p, state).is_none());
                if !gone {
                    self.take(*array, state, false)?;
                }
            }
            IrInstr::MapRemove { map, key } => {
                if self.needs(*map) {
                    self.drop_entry(*map, *key);
                }
            }
            _ => {
                let taken = self.takes(instr);
                self.check_uses(instr, &taken, state)?;
                for v in taken {
                    if let IrInstr::CallClosure { closure, .. } = instr {
                        // `xs.map(|g: Guard| ..)`: the list keeps its elements.
                        if self.needs(v) && matches!(self.kinds.get(&v), Some(Kind::Element(_))) {
                            return Err(self.closure_takes_element(*closure, v));
                        }
                    }
                    self.take(v, state, false)?;
                }
                match instr {
                    IrInstr::ListPush { list, value }
                        if self.needs(*value) && !meta.looks.contains_key(list) =>
                    {
                        self.check_container(*list, *value)?;
                    }
                    IrInstr::ListPop { list, result, .. } => {
                        self.check_removal(*list, *result)?;
                    }
                    IrInstr::Call { callee, args, .. } => self.check_closures(callee, args)?,
                    IrInstr::BuiltinCall {
                        result, name, args, ..
                    } => {
                        match (name.as_str(), args.as_slice()) {
                            ("list_insert", [list, _, value]) if self.needs(*value) => {
                                self.check_container(*list, *value)?;
                            }
                            ("list_remove", [list, _]) => self.check_removal(*list, *result)?,
                            _ => {}
                        }
                        // The runtime calls these with elements of the list.
                        if let Some(f) = args.iter().find(|a| self.closure_keeps(**a)) {
                            return Err(self.closure_mismatch(*f, name));
                        }
                    }
                    _ => {}
                }
            }
        }
        self.out.push(instr.clone());
        // A type's own `drop` called by name: what it holds goes as well.
        if let IrInstr::Call { callee, args, .. } = instr {
            if self.out.on && self.d.destructors.contains(callee) {
                if let Some(ty) = args.first().and_then(|v| self.ty(*v)).cloned() {
                    if self.d.holds_droppable(&ty, self.m) {
                        let held = self.d.want(Glue::Held(ty));
                        self.call(held, vec![args[0]]);
                    }
                }
            }
        }
        if let Some(root) = self.begins(instr) {
            let flags = self.load_flags(&root, &missing);
            self.begin(root, &missing, &flags, state);
        } else if let Some(result) = instr.result() {
            // An element read again in the next round of a loop.
            state.remove(&Root::Value(result));
        }
        Ok(())
    }

    /// The end of the scope of a binding that holds `value`. When the scope
    /// gives away a part of it (`{ val h = make(); h.g }`), what is left is
    /// dropped once that part is gone: `live` still has it until then.
    fn scope_end(
        &mut self,
        value: ValueId,
        state: &mut State,
        live: &BTreeSet<Root>,
    ) -> Result<(), PassError> {
        if !self.needs(value) {
            return Ok(());
        }
        if let Some(of) = self.taken_from_container(value, false, &mut HashSet::new()) {
            return Err(self.not_owned(of));
        }
        if let Some(place) = self.place(value) {
            if !self.foreign(&place.root)
                && state.contains_key(&place.root)
                && !live.contains(&place.root)
                && self.held_by_drop_type(&place).is_none()
            {
                self.drop_place(state, &place, Some(value));
            }
        }
        Ok(())
    }

    /// What `val g = xs[0]` names is still the list's. Bound as if it were
    /// its own, it could outlive the element: `&xs[0]` says it only looks.
    /// `named` is whether a variable owns what `v` is part of.
    fn taken_from_container(
        &self,
        v: ValueId,
        named: bool,
        seen: &mut HashSet<ValueId>,
    ) -> Option<ValueId> {
        if !seen.insert(v) {
            return None;
        }
        let named = named || self.f.place_meta.owned_bindings.contains(&v);
        match self.kinds.get(&v)? {
            Kind::Element(_) => named.then_some(v),
            Kind::Held(root) if self.foreign(root) => named.then_some(v),
            Kind::Part(of, _) => self.taken_from_container(*of, named, seen).map(|_| v),
            Kind::View(of) if !self.defs.contains_key(&v) || self.is_wrapper(v) => of
                .iter()
                .find_map(|x| self.taken_from_container(*x, named, seen)),
            _ => None,
        }
    }

    fn is_wrapper(&self, v: ValueId) -> bool {
        self.defs.get(&v).is_some_and(|i| Self::wraps(i).is_some())
    }

    /// `base.part = v` builds `base` again around the new part. The other
    /// parts move over as they are, what the part held before is dropped, and
    /// `base` itself does not end: its own `drop` must not run.
    fn rebuild(
        &mut self,
        result: ValueId,
        fields: &[ValueId],
        state: &mut State,
    ) -> Result<Missing, PassError> {
        let (from, part) = self.f.place_meta.rebuilds[&result];
        let Some(&value) = fields.get(field_in(part)) else {
            return Ok(vec![]);
        };
        let step = step_to(part);
        if !self.needs(result) {
            return Ok(vec![]);
        }
        let Some(old) = self.place(from) else {
            return Err(self.not_owned(from));
        };
        if self.is_element(&old.root) && !self.is_stored(result) {
            return Err(self.changed_element(result));
        }
        let mut old_part = old.clone();
        old_part.path.push(step);
        let same = self.place(value).as_ref() == Some(&old_part);
        if !same && self.needs(value) {
            let new = if self.is_lent(value) {
                // The callee changed the part where it was.
                vec![]
            } else {
                let new = self.take(value, state, true)?;
                if self.is_change_of(value, &old_part) {
                    // The old part went into it.
                } else if self.missing(&old_part, state).is_some() && self.out.on {
                    let ty = self.ty(value).cloned().expect("a new part has a type");
                    let of = self.ty(from).cloned().expect("what is rebuilt has a type");
                    let held =
                        (self.out).emit(ty.clone(), |result| part_of(result, from, &of, part, ty));
                    self.drop_place(state, &old_part, Some(held));
                } else {
                    self.drop_place(state, &old_part, None);
                }
                new
            };
            let mut missing = self.missing(&old, state).unwrap_or_default();
            missing.retain(|(p, ..)| p.first() != Some(&step));
            missing.extend(new.into_iter().map(|(mut p, c, from)| {
                p.insert(0, step);
                (p, c, from)
            }));
            self.mark_moved(&old, state);
            return Ok(missing);
        }
        let missing = self.missing(&old, state).unwrap_or_default();
        self.mark_moved(&old, state);
        Ok(missing)
    }

    /// Whether `value` is what an element has at `part`, with a change further
    /// in: `xs[0].at.x = 1` reads `xs[0]` once for `at` and once for all of
    /// it. A changed record is only ever used by the assignment that makes it,
    /// so both are the same element.
    fn is_change_of(&self, value: ValueId, part: &Place) -> bool {
        let from = self.f.place_meta.rebuilds.get(&value);
        from.and_then(|(from, _)| self.place(*from))
            .is_some_and(|from| {
                from.path == part.path && self.is_element(&from.root) && self.is_element(&part.root)
            })
    }

    fn is_element(&self, root: &Root) -> bool {
        matches!(root, Root::Value(v) if matches!(self.kinds.get(v), Some(Kind::Element(_))))
    }

    /// Whether the changed record `v` goes into a container, by itself or as
    /// a part: `xs[0].at.x = 1` puts back the element it changes.
    fn is_stored(&self, v: ValueId) -> bool {
        self.f
            .blocks
            .iter()
            .flat_map(|b| &b.instrs)
            .any(|i| match i {
                IrInstr::ListSet { value, .. }
                | IrInstr::ArrayStore { value, .. }
                | IrInstr::MapSet { value, .. } => *value == v,
                IrInstr::MakeStruct { result, fields, .. }
                | IrInstr::MakeVariant { result, fields, .. }
                | IrInstr::MakeTuple {
                    result,
                    elements: fields,
                    ..
                } => {
                    let rebuilt = self.f.place_meta.rebuilds.get(result);
                    rebuilt.is_some_and(|(_, part)| fields.get(field_in(*part)) == Some(&v))
                        && self.is_stored(*result)
                }
                IrInstr::MakeSome { result, value, .. }
                | IrInstr::MakeOk { result, value, .. }
                | IrInstr::MakeErr { result, value, .. } => {
                    *value == v
                        && self.f.place_meta.rebuilds.contains_key(result)
                        && self.is_stored(*result)
                }
                _ => false,
            })
    }

    /// E0507 for `for g in xs { g.id = 1 }`: `g` would be a second value, and
    /// both would be dropped.
    fn changed_element(&self, changed: ValueId) -> PassError {
        let ty = self.type_name(changed);
        self.error(
            "E0507",
            format!("cannot change this `{ty}` here: the container it is in still owns it"),
            changed,
            "changed here".to_string(),
            "change it where it is, `xs[i].part = ..`, or take it out first with `list_pop` or `list_remove`"
                .to_string(),
        )
    }

    /// Whether `v` was read back from a cell that lent out a part of another
    /// value: storing it puts the part back.
    fn is_lent(&self, v: ValueId) -> bool {
        matches!(self.kinds.get(&v), Some(Kind::Held(Root::Cell(c)))
            if self.f.place_meta.lent.contains(c))
    }

    /// Whether storing `value` at `index` of `of` puts back what is there:
    /// the element itself, one whose part was changed, or one that was lent.
    fn puts_back(&self, value: ValueId, of: ValueId, index: ValueId) -> bool {
        if self.is_lent(value) {
            return true;
        }
        if let Some((from, _)) = self.f.place_meta.rebuilds.get(&value) {
            return self.place(*from).is_some_and(|p| self.is_element(&p.root));
        }
        match self.defs.get(&value) {
            Some(
                IrInstr::ListGet {
                    list: c, index: i, ..
                }
                | IrInstr::ArrayLoad {
                    array: c, index: i, ..
                },
            ) => *c == of && *i == index,
            _ => false,
        }
    }

    /// `of[index] = value`: what was there is dropped first.
    fn replace(
        &mut self,
        of: ValueId,
        index: ValueId,
        value: ValueId,
        state: &mut State,
    ) -> Result<(), PassError> {
        if !self.needs(value) {
            return Ok(());
        }
        let back = self.puts_back(value, of, index);
        if back {
            if matches!(self.kinds.get(&value), Some(Kind::Own)) {
                self.take(value, state, false)?;
            }
            return Ok(());
        }
        self.take(value, state, false)?;
        self.check_container(of, value)?;
        if self.out.on {
            let elem_ty = self.ty(value).cloned().expect("an element has a type");
            let list = matches!(self.ty(of), Some(IrType::List(_)));
            let ty = elem_ty.clone();
            let old = self.out.emit(elem_ty, |result| {
                if list {
                    IrInstr::ListGet {
                        result,
                        list: of,
                        index,
                        elem_ty: ty,
                    }
                } else {
                    IrInstr::ArrayLoad {
                        result,
                        array: of,
                        index,
                        elem_ty: ty,
                    }
                }
            });
            let ty = self.ty(value).cloned().expect("an element has a type");
            self.call_drop(old, &ty, &vec![]);
        }
        Ok(())
    }

    /// Drops the value a map has at `key`, if it has one.
    fn drop_entry(&mut self, map: ValueId, key: ValueId) {
        if !self.out.on {
            return;
        }
        if let Some(ty) = self.ty(map).cloned() {
            let callee = self.d.want(Glue::Entry(ty));
            self.call(callee, vec![map, key]);
        }
    }

    /// `value` replaces what `root` holds.
    fn store(
        &mut self,
        root: Root,
        value: ValueId,
        state_name: Option<ValueId>,
        state: &mut State,
    ) -> Result<(), PassError> {
        let whole = Place {
            root: root.clone(),
            path: vec![],
        };
        if self.is_lent(value) || self.place(value).as_ref() == Some(&whole) {
            return Ok(());
        }
        let missing = self.take(value, state, true)?;
        let gone = self.missing(&whole, state).is_none();
        if !gone && self.f.name != STATE_INIT_FN {
            let held = match state_name {
                Some(name) if self.out.on => {
                    let ty = self.ty(value).cloned().expect("state has a type");
                    Some(self.out.emit(ty.clone(), |result| IrInstr::BuiltinCall {
                        result,
                        name: "state_get".to_string(),
                        args: vec![name],
                        result_ty: ty,
                    }))
                }
                _ => None,
            };
            self.drop_place(state, &whole, held);
        }
        let flags = self.load_flags(&root, &missing);
        self.begin(root, &missing, &flags, state);
        Ok(())
    }

    /// A shallow copy has separate list storage but the original container
    /// still drops its elements. Follow views across joins, including loops.
    fn shares_elements(&self, list: ValueId) -> bool {
        if !matches!(self.kinds.get(&list), Some(Kind::View(_) | Kind::Part(..))) {
            return false;
        }
        let mut seen = HashSet::new();
        let mut todo = vec![list];
        while let Some(v) = todo.pop() {
            if !seen.insert(v) {
                continue;
            }
            let from = match self.kinds.get(&v) {
                Some(Kind::View(from)) if !from.is_empty() => from,
                // Wrapping a view in some/ok or a tuple and then extracting
                // it cannot turn its elements into owned values.
                Some(Kind::Part(base, step)) => {
                    match (step, self.defs.get(base)) {
                        (Step::Field(i), Some(IrInstr::MakeTuple { elements, .. })) => {
                            todo.extend(elements.get(*i).copied());
                        }
                        _ => todo.push(*base),
                    }
                    continue;
                }
                _ => continue,
            };
            if self.f.place_meta.looks.contains_key(&v)
                || matches!(
                    self.defs.get(&v),
                    Some(
                        IrInstr::ListSlice { .. }
                            | IrInstr::ListConcat { .. }
                            | IrInstr::MapValues { .. }
                            | IrInstr::BuiltinCall { .. }
                    )
                )
            {
                return true;
            }
            todo.extend(from.iter().copied());
        }
        false
    }

    fn check_removal(&self, list: ValueId, result: ValueId) -> Result<(), PassError> {
        if self.needs(list) && self.shares_elements(list) {
            let mut diag = Diagnostic::error(
                "cannot take ownership of an element from a list that shares its elements",
            )
            .with_code("E0507")
            .with_help("read the element by index, or remove it from the original owning list");
            // The full place span can be a later read of the popped value.
            // Diagnose the operation even when its result is discarded.
            if let Some(byte) = self.f.span_table.get_for_val(result) {
                diag = diag.with_primary_span(
                    byte,
                    byte + 1,
                    Some("the original container still owns this element".into()),
                );
            }
            return Err(PassError::rich("E0507", diag));
        }
        Ok(())
    }

    fn check_container(&self, of: ValueId, value: ValueId) -> Result<(), PassError> {
        if self.shares_elements(of) {
            return Err(self.error(
                "E0507",
                "this list shares its elements with another, so it cannot own a new one"
                    .to_string(),
                value,
                "added to a list that only looks at its elements".to_string(),
                "build a list of its own with `list()` and `list_push`".to_string(),
            ));
        }
        Ok(())
    }

    /// Each closure given to `callee` must take its arguments the way the
    /// function type there says: `|&G|` lends, `|G|` gives.
    fn check_closures(&self, callee: &str, args: &[ValueId]) -> Result<(), PassError> {
        let Some(declared) = self.d.closure_params.get(callee) else {
            return Ok(());
        };
        for (arg, want) in args.iter().zip(declared) {
            let (Some(want), Some((have, Some(types)))) = (want, self.closure_modes(*arg)) else {
                continue;
            };
            for ((w, h), t) in want.iter().zip(&have).zip(&types) {
                if w != h && self.d.needs(t, self.m) {
                    return Err(self.closure_mismatch(*arg, callee));
                }
            }
        }
        Ok(())
    }

    /// E0382 for a value `instr` looks at after it was given away. The
    /// borrow checker reports named ones; this is for the rest.
    fn check_uses(
        &self,
        instr: &IrInstr,
        taken: &[ValueId],
        state: &State,
    ) -> Result<(), PassError> {
        let reads_part = matches!(
            instr,
            IrInstr::GetField { .. }
                | IrInstr::GetElement { .. }
                | IrInstr::OptionUnwrap { .. }
                | IrInstr::ResultUnwrap { .. }
                | IrInstr::ResultUnwrapErr { .. }
                | IrInstr::ExtractVariantField { .. }
                | IrInstr::CellLoad { .. }
                | IrInstr::IsSome { .. }
                | IrInstr::IsOk { .. }
                | IrInstr::GetVariantTag { .. }
        );
        if reads_part {
            // A part that has no `drop` is read here and now: what it is in
            // has to be there. Matched a second time, a choice whose payload
            // was given away gave that payload again (#257).
            let (Some(read), Some(from)) = (instr.result(), instr.operands().first().copied())
            else {
                return Ok(());
            };
            return match self.place(from) {
                Some(place)
                    if !self.needs(read)
                        && !self.foreign(&place.root)
                        && self.is_gone(&place, state) =>
                {
                    Err(self.used_when_gone(from, read))
                }
                _ => Ok(()),
            };
        }
        for v in instr.operands() {
            if taken.contains(&v) {
                continue;
            }
            let gone = if self.needs(v) {
                match self.place(v) {
                    Some(place) => {
                        !self.foreign(&place.root)
                            && self.missing(&place, state).is_none_or(|m| !m.is_empty())
                    }
                    None => self.view_gone(v, state),
                }
            } else if self.holds(v) {
                self.view_gone(v, state)
            } else {
                false
            };
            if gone {
                return Err(self.moved_twice(v));
            }
        }
        Ok(())
    }

    /// Whether this function had what is at `place` and gave it away.
    fn is_spent(&self, place: &Place, state: &State) -> bool {
        !self.foreign(&place.root) && self.missing(place, state).is_none()
    }

    /// Whether `place`, or what it is part of, may have been given away.
    fn is_gone(&self, place: &Place, state: &State) -> bool {
        let missing = self.missing(place, state);
        missing.is_none_or(|parts| parts.iter().any(|(path, ..)| path.is_empty()))
    }

    fn view_gone(&self, v: ValueId, state: &State) -> bool {
        self.uses(v).iter().any(|root| {
            state
                .get(root)
                .is_some_and(|moved| moved.get(&vec![]) == Some(&true))
        })
    }

    /// A closure that outlives this function must not hold on to one of its
    /// values.
    fn check_escape(&self, v: ValueId, state: &State) -> Result<(), PassError> {
        if !self.kinds.contains_key(&v) || self.is_cell(v) {
            return Ok(());
        }
        if self.uses(v).iter().any(|r| state.contains_key(r)) {
            return Err(self.error(
                "E0597",
                format!(
                    "{} outlives a value it uses, which is dropped when the function returns",
                    self.holder(v)
                ),
                v,
                "returned here".to_string(),
                "return the value itself, or give away only the parts of it that are needed"
                    .to_string(),
            ));
        }
        Ok(())
    }

    fn not_owned(&self, v: ValueId) -> PassError {
        let ty = self.type_name(v);
        let mut at = v;
        while let Some(Kind::Part(of, _)) = self.kinds.get(&at) {
            at = *of;
        }
        let (what, help) = match self.kinds.get(&at) {
            Some(Kind::Element(of)) => {
                let container = match self.ty(*of) {
                    Some(IrType::Map(..)) => "map",
                    Some(IrType::Array { .. }) => "array",
                    _ => "list",
                };
                let help = match container {
                    "list" => format!(
                        "borrow it with `&`, or take it out of the list with `list_pop` or `list_remove`; `{ty}` implements `Drop` or holds a type that does, so it can have only one owner"
                    ),
                    _ => format!(
                        "borrow it with `&`: `{ty}` implements `Drop` or holds a type that does, so it can have only one owner"
                    ),
                };
                let article = if container == "array" { "an" } else { "a" };
                (
                    format!("cannot move `{ty}` out of {article} {container}, which still owns it"),
                    help,
                )
            }
            Some(Kind::Held(Root::State(name))) => (
                format!("cannot move `{ty}` out of the program state `{name}`"),
                format!("borrow it with `&{name}`"),
            ),
            Some(Kind::Held(_)) => (
                format!("cannot move `{ty}` out of a `&mut` borrow"),
                "borrow it with `&`, or assign a new value to the whole".to_string(),
            ),
            _ => (
                format!("cannot move a borrowed `{ty}`: its owner still has to drop it"),
                "pass it on with `&`, or take the value itself instead of a borrow".to_string(),
            ),
        };
        self.error("E0507", what, v, "moved here".to_string(), help)
    }

    fn moved_out_of_drop(&self, v: ValueId, owner: &IrType) -> PassError {
        let owner = crate::lower::hints::type_name(owner);
        self.error(
            "E0509",
            format!("cannot move a part out of `{owner}`, which implements `Drop`"),
            v,
            "moved out here".to_string(),
            format!(
                "`drop` of `{owner}` is given the whole value: borrow the part with `&`, or move all of it"
            ),
        )
    }

    fn moved_twice(&self, v: ValueId) -> PassError {
        self.used_when_gone(v, v)
    }

    /// E0382 for `v`, which was given away before it is used for `at`.
    fn used_when_gone(&self, v: ValueId, at: ValueId) -> PassError {
        let name = self.name(v);
        let what = match &name {
            Some(name) => format!("use of moved value `{name}`"),
            None => "use of a value that was moved".to_string(),
        };
        self.error(
            "E0382",
            what,
            at,
            "it, or a part of it, was given away before this".to_string(),
            "borrow it with `&` where it is only read".to_string(),
        )
    }

    fn closure_mismatch(&self, v: ValueId, callee: &str) -> PassError {
        let callee = callee.rsplit("__").next().unwrap_or(callee);
        self.error(
            "E0507",
            format!("this closure and `{callee}` disagree on who owns the closure's argument"),
            v,
            "takes its parameter by value".to_string(),
            "write the parameter with `&` in both or in neither: `|x: &T| ..` looks at the value, `|x: T| ..` takes it".to_string(),
        )
    }

    fn closure_takes_element(&self, closure: ValueId, v: ValueId) -> PassError {
        let ty = self.type_name(v);
        self.error(
            "E0507",
            format!("this closure takes a `{ty}` by value, but the element it is given stays in its container"),
            closure,
            format!("takes a `{ty}`"),
            format!("write the parameter as `&{ty}`"),
        )
    }

    fn unsupported(&self, v: ValueId, how: &str) -> PassError {
        let ty = self.type_name(v);
        self.error(
            "E0509",
            format!("a `{ty}` cannot be {how}: it implements `Drop` or holds a type that does"),
            v,
            "used here".to_string(),
            "use a plain value, such as an id, instead".to_string(),
        )
    }

    fn type_name(&self, v: ValueId) -> String {
        self.ty(v)
            .map(crate::lower::hints::type_name)
            .unwrap_or_else(|| "value".to_string())
    }

    fn name(&self, v: ValueId) -> Option<String> {
        let meta = &self.f.place_meta;
        let mut at = v;
        loop {
            if let Some(name) = meta
                .value_slots
                .get(&at)
                .and_then(|slot| meta.slot_names.get(slot))
            {
                return Some(name.clone());
            }
            at = match self.kinds.get(&at)? {
                Kind::Part(of, _) => *of,
                Kind::Held(Root::Cell(c)) => *c,
                _ => return None,
            };
        }
    }

    fn error(
        &self,
        code: &'static str,
        what: String,
        v: ValueId,
        label: String,
        help: String,
    ) -> PassError {
        let mut diag = Diagnostic::error(what).with_code(code).with_help(help);
        let mut at = Some(v);
        while let Some(v) = at {
            let full = self.f.place_meta.value_spans.get(&v);
            let byte = self.f.span_table.get_for_val(v);
            if let Some((start, end)) = full
                .map(|s| (s.start, s.end))
                .or_else(|| byte.map(|b| (b, b + 1)))
            {
                diag = diag.with_primary_span(start, end, Some(label));
                break;
            }
            at = match self.defs.get(&v) {
                Some(IrInstr::Move { place, .. } | IrInstr::Borrow { place, .. }) => Some(*place),
                Some(other) => other.operands().first().copied(),
                None => None,
            };
        }
        PassError::Diag {
            code,
            diag: Box::new(diag),
        }
    }
}
