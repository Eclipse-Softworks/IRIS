//! Reverse-mode differentiation: follows `tape(..)` values to `backward`.
//!
//! Lowering marks only where a taped value starts (`tape_record .. "leaf"`),
//! where a pass runs (`backward %loss`) and where a gradient is read
//! (`tape_grad %x`). This pass finds what is computed from the taped values and
//! records it: each such number gets a second value beside it, the *handle* of
//! its node on the tape. Handles go where the numbers go: through branches and
//! loops as block parameters, through `&mut` as a second cell, and into and out
//! of functions, for which it makes a copy of the function that takes handles
//! (`__taped_n__f`).
//!
//! It was done while lowering, by copying a helper's body to where it is
//! called. Whatever that did not know (a helper with a loop or an early
//! `return`, a method, a closure, `tan`, `min`, `%`, a loop variable that
//! starts as a plain number) dropped out of the gradient without a word
//! (known-issues #263).
//!
//! A gradient is not followed through a list, a record, an option, program
//! state or code outside IRIS. `backward` on a number that took such a way is
//! an error (E0132), not a wrong gradient.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::diagnostics::Diagnostic;
use crate::error::PassError;
use crate::ir::block::{BlockId, IrBlock};
use crate::ir::function::{IrFunction, Param};
use crate::ir::instr::{BinOp, IrInstr, ScalarUnaryOp};
use crate::ir::module::IrModule;
use crate::ir::types::{DType, IrType};
use crate::ir::value::{BlockParam, ValueId};
use crate::pass::Pass;

/// The operation of a node for a `tape(..)` value.
pub(crate) const LEAF: &str = "leaf";
/// The operation of a node for a number that has no gradient to pass on.
const PLAIN: &str = "plain";

pub struct TapePass;

impl Pass for TapePass {
    fn name(&self) -> &'static str {
        "Tape"
    }

    fn run(&mut self, module: &mut IrModule) -> Result<(), PassError> {
        let uses_tape = |i: &IrInstr| {
            matches!(
                i,
                IrInstr::TapeRecord { .. } | IrInstr::Backward { .. } | IrInstr::TapeGrad { .. }
            )
        };
        if !module.functions.iter().any(|f| instrs(f).any(uses_tape)) {
            return Ok(());
        }
        let mut done = Solver::new(module).record()?;
        for (at, func) in done.rewritten.drain(..) {
            module.functions[at] = func;
        }
        for func in done.made {
            module
                .add_function(func)
                .map_err(|detail| PassError::TypeError {
                    func: "tape".to_owned(),
                    detail,
                })?;
        }
        Ok(())
    }
}

/// What is known of the gradient of a value.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Flow {
    /// It has none: nothing taped went into it.
    Plain,
    /// It has a handle.
    Taped,
    /// It was computed from a taped value in a way that is not followed.
    Cut,
}
use Flow::{Cut, Plain, Taped};

/// A function, and what its parameters bring.
type Key = (String, Vec<Flow>);

/// What a call gives.
#[derive(Clone, PartialEq, Debug)]
struct Summary {
    returns: Flow,
    /// For each parameter, what it holds after the call if it is a `&mut`.
    cells: Vec<Flow>,
    /// What stopped the gradient, when `returns` is cut.
    why: Option<String>,
}

/// What a function's values are.
#[derive(Default)]
struct Flows {
    of: HashMap<ValueId, Flow>,
    /// What stopped the gradient, for the values that are cut.
    why: HashMap<ValueId, String>,
    /// What the `&mut` parameters that came without a handle were given.
    given: HashMap<ValueId, Flow>,
    changed: bool,
}

impl Flows {
    fn of(&self, v: ValueId) -> Flow {
        self.of.get(&v).copied().unwrap_or(Plain)
    }

    fn any(&self, vs: &[ValueId]) -> Flow {
        vs.iter().map(|v| self.of(*v)).max().unwrap_or(Plain)
    }

    fn raise(&mut self, v: ValueId, to: Flow, why: impl FnOnce() -> String) {
        if self.of(v) < to {
            self.of.insert(v, to);
            self.changed = true;
            if to == Cut {
                self.why.insert(v, why());
            }
        }
    }

    /// `v` holds what `from` does.
    fn follow(&mut self, v: ValueId, from: ValueId) {
        let to = self.of(from);
        let why = self.why.get(&from).cloned().unwrap_or_default();
        self.raise(v, to, || why);
    }

    fn follow_all(&mut self, v: ValueId, from: &[ValueId]) {
        for &one in from {
            self.follow(v, one);
        }
    }

    /// `v` was made from `from`, some of which are taped or cut, by `how`.
    fn cut(&mut self, v: ValueId, from: &[ValueId], how: impl FnOnce() -> String) {
        if self.any(from) == Plain {
            return;
        }
        let why = from.iter().find_map(|f| self.why.get(f).cloned());
        self.raise(v, Cut, || why.unwrap_or_else(how));
    }
}

fn instrs(func: &IrFunction) -> impl Iterator<Item = &IrInstr> {
    func.blocks.iter().flat_map(|b| &b.instrs)
}

fn is_number(ty: &IrType) -> bool {
    matches!(ty, IrType::Scalar(d) if *d != DType::Bool)
}

fn is_float(ty: &IrType) -> bool {
    matches!(ty, IrType::Scalar(DType::F32 | DType::F64))
}

/// A `&mut` to a number.
fn is_number_cell(ty: &IrType) -> bool {
    matches!(ty, IrType::MutRef(inner) if is_number(inner))
}

/// Whether a value of type `ty` could hold a number with a gradient. Whole
/// numbers read back from somewhere (a length, a count) do not count.
fn may_hold(ty: &IrType) -> bool {
    match ty {
        IrType::Scalar(_) => is_float(ty),
        IrType::Str | IrType::TapeRef => false,
        _ => true,
    }
}

fn has_gradient(op: BinOp) -> bool {
    use BinOp::*;
    matches!(op, Add | Sub | Mul | Div | Mod | Pow | Min | Max)
}

/// What a taped value was put in, in the words of an error.
fn holder(instr: &IrInstr) -> String {
    use IrInstr as I;
    match instr {
        I::MakeTuple { .. } | I::GetElement { .. } => "a tuple",
        I::MakeStruct { .. } | I::GetField { .. } => "a record",
        I::MakeVariant { .. } | I::ExtractVariantField { .. } => "a choice",
        I::MakeSome { .. } | I::OptionUnwrap { .. } => "an option",
        I::MakeOk { .. } | I::MakeErr { .. } | I::ResultUnwrap { .. } => "a result",
        I::AllocArray { .. } | I::ArrayStore { .. } | I::ArrayLoad { .. } => "an array or a list",
        I::ListPush { .. } | I::ListSet { .. } | I::ListGet { .. } => "a list",
        I::MapSet { .. } | I::MapGet { .. } => "a map",
        I::AtomicNew { .. } | I::AtomicStore { .. } | I::AtomicAdd { .. } => "an atomic",
        I::MutexNew { .. } => "a mutex",
        I::ChanSend { .. } => "a channel",
        I::MakeClosure { .. } | I::CallClosure { .. } => "a closure",
        I::MakeTraitObject { .. } | I::DynCall { .. } => "a `dyn` value",
        I::MakeGrad { .. } => "a dual number",
        I::CallExtern { name, .. } => return format!("`{name}`, which is not IRIS code"),
        I::BuiltinCall { name, .. } => return format!("`{name}`"),
        I::TensorOp { .. } | I::Store { .. } | I::Load { .. } => "a tensor",
        _ => "this operation",
    }
    .to_owned()
}

struct Recorded {
    /// Functions changed in place, with where they are in the module.
    rewritten: Vec<(usize, IrFunction)>,
    made: Vec<IrFunction>,
}

struct Solver<'m> {
    module: &'m IrModule,
    at: HashMap<&'m str, usize>,
    /// Functions that make a taped value, or call one that does.
    starts: HashSet<&'m str>,
    /// Functions that run a pass or read a gradient, or call one that does.
    reads: HashSet<&'m str>,
    /// Program state that is given a taped value.
    state: HashSet<String>,
    found: BTreeMap<Key, Summary>,
    changed: bool,
}

/// `callee(args)`, or a closure made in this function that is called there.
struct Called<'a> {
    name: &'a str,
    args: Vec<ValueId>,
    result: Option<ValueId>,
}

impl<'m> Solver<'m> {
    fn new(module: &'m IrModule) -> Self {
        let at: HashMap<&str, usize> = module
            .functions
            .iter()
            .enumerate()
            .map(|(i, f)| (f.name.as_str(), i))
            .collect();
        let reaching = |has: fn(&IrInstr) -> bool| {
            let mut found: HashSet<&'m str> = module
                .functions
                .iter()
                .filter(|f| instrs(f).any(has))
                .map(|f| f.name.as_str())
                .collect();
            loop {
                let more: Vec<&'m str> = module
                    .functions
                    .iter()
                    .filter(|f| !found.contains(f.name.as_str()))
                    .filter(|f| {
                        instrs(f).any(|i| match i {
                            IrInstr::Call { callee: name, .. }
                            | IrInstr::MakeClosure { fn_name: name, .. } => {
                                found.contains(name.as_str())
                            }
                            _ => false,
                        })
                    })
                    .map(|f| f.name.as_str())
                    .collect();
                if more.is_empty() {
                    return found;
                }
                found.extend(more);
            }
        };
        Self {
            starts: reaching(|i| matches!(i, IrInstr::TapeRecord { .. })),
            reads: reaching(|i| matches!(i, IrInstr::Backward { .. } | IrInstr::TapeGrad { .. })),
            module,
            at,
            state: HashSet::new(),
            found: BTreeMap::new(),
            changed: false,
        }
    }

    fn func(&self, name: &str) -> &'m IrFunction {
        &self.module.functions[self.at[name]]
    }

    /// The function's own version, which every other use of it gets.
    fn own_key(&self, name: &str) -> Key {
        (name.to_owned(), vec![Plain; self.func(name).params.len()])
    }

    /// What is known so far of a call of `key`.
    fn summary(&mut self, key: Key) -> Summary {
        if let Some(known) = self.found.get(&key) {
            return known.clone();
        }
        let new = Summary {
            returns: Plain,
            cells: key.1.clone(),
            why: None,
        };
        self.found.insert(key, new.clone());
        self.changed = true;
        new
    }

    /// The function a call goes to, when it is known and part of the program.
    fn called<'a>(&self, func: &'a IrFunction, instr: &'a IrInstr) -> Option<Called<'a>> {
        let called = match instr {
            IrInstr::Call {
                result,
                callee,
                args,
                ..
            } => Called {
                name: callee,
                args: args.clone(),
                result: *result,
            },
            IrInstr::CallClosure {
                result,
                closure,
                args,
                ..
            } => {
                let mut made = *closure;
                let (name, captures) = loop {
                    match instrs(func).find(|i| i.result() == Some(made))? {
                        IrInstr::MakeClosure {
                            fn_name, captures, ..
                        } => break (fn_name, captures),
                        IrInstr::Move { place, .. } | IrInstr::Borrow { place, .. } => {
                            made = *place
                        }
                        _ => return None,
                    }
                };
                Called {
                    name,
                    args: captures.iter().chain(args).copied().collect(),
                    result: *result,
                }
            }
            _ => return None,
        };
        let to = self.module.functions.get(*self.at.get(called.name)?)?;
        // An async function starts a task, which keeps its arguments.
        let starts_task = matches!(to.return_ty, IrType::Task(_))
            || to
                .params
                .first()
                .is_some_and(|p| matches!(p.ty, IrType::Task(_)));
        (to.params.len() == called.args.len() && !starts_task && !to.blocks.is_empty())
            .then_some(called)
    }

    /// What `func`'s values are when its parameters bring `params`.
    fn flows(&mut self, func: &IrFunction, params: &[Flow]) -> Flows {
        let mut flows = Flows::default();
        let entry: Vec<ValueId> = func.blocks[0].params.iter().map(|p| p.id).collect();
        for (param, flow) in entry.iter().zip(params) {
            flows.raise(*param, *flow, || "what it was called with".to_owned());
        }
        let leaves: HashSet<ValueId> = instrs(func)
            .filter_map(|i| match i {
                IrInstr::TapeRecord { value, op, .. } if op == LEAF => Some(*value),
                _ => None,
            })
            .collect();
        for leaf in &leaves {
            flows.of.insert(*leaf, Taped);
        }
        // A `&mut` that came without a handle has nowhere to keep one.
        let bare: HashSet<ValueId> = entry
            .iter()
            .zip(params)
            .filter(|(p, flow)| **flow != Taped && func.value_type(**p).is_some_and(is_number_cell))
            .map(|(p, _)| *p)
            .collect();
        loop {
            flows.changed = false;
            for block in &func.blocks {
                for instr in &block.instrs {
                    if instr.result().is_some_and(|r| leaves.contains(&r)) {
                        continue;
                    }
                    self.step(func, instr, &bare, &mut flows);
                }
            }
            if !flows.changed {
                return flows;
            }
        }
    }

    fn step(
        &mut self,
        func: &IrFunction,
        instr: &IrInstr,
        bare: &HashSet<ValueId>,
        flows: &mut Flows,
    ) {
        use IrInstr as I;
        let ty = |v: ValueId| func.value_type(v);
        let store = |flows: &mut Flows, cell: ValueId, value: ValueId| {
            if bare.contains(&cell) {
                let given = flows
                    .of(value)
                    .max(flows.given.get(&cell).copied().unwrap_or(Plain));
                if flows.given.insert(cell, given) != Some(given) {
                    flows.changed = true;
                }
                flows.cut(cell, &[value], || "a `&mut` parameter".to_owned());
            } else {
                flows.follow(cell, value);
            }
        };
        match instr {
            I::BinOp {
                result,
                op,
                lhs,
                rhs,
                ty,
            } => {
                if has_gradient(*op) && is_number(ty) {
                    flows.follow_all(*result, &[*lhs, *rhs]);
                } else if !matches!(ty, IrType::Scalar(_)) {
                    flows.cut(*result, &[*lhs, *rhs], || holder(instr));
                }
            }
            I::UnaryOp {
                result,
                op,
                operand,
                ty,
            } => {
                use ScalarUnaryOp::*;
                let smooth = matches!(op, Neg | Sqrt | Abs | Sin | Cos | Tan | Exp | Log | Log2);
                if smooth && is_number(ty) {
                    flows.follow(*result, *operand);
                } else if !matches!(ty, IrType::Scalar(_)) {
                    flows.cut(*result, &[*operand], || holder(instr));
                }
            }
            // A whole number made from a float does not change with it.
            I::Cast {
                result,
                operand,
                from_ty,
                to_ty,
            } => {
                if is_number(to_ty) && (is_float(to_ty) || !is_float(from_ty)) {
                    flows.follow(*result, *operand);
                }
            }
            I::Move { result, place } | I::Borrow { result, place, .. } => {
                flows.follow(*result, *place);
            }
            I::CellNew {
                result,
                init: value,
                elem_ty,
            } => {
                if is_number(elem_ty) {
                    flows.follow(*result, *value);
                } else {
                    flows.cut(*result, &[*value], || holder(instr));
                }
            }
            I::CellStore { cell, value } => {
                if ty(*cell).is_some_and(is_number_cell) {
                    store(flows, *cell, *value);
                } else {
                    flows.cut(*cell, &[*value], || holder(instr));
                }
            }
            I::CellLoad { result, cell, .. } => flows.follow(*result, *cell),
            I::Br { target, args } => self.pass_on(func, *target, args, flows),
            I::CondBr {
                then_block,
                then_args,
                else_block,
                else_args,
                ..
            } => {
                self.pass_on(func, *then_block, then_args, flows);
                self.pass_on(func, *else_block, else_args, flows);
            }
            I::ListPush { list: into, value }
            | I::ListSet {
                list: into, value, ..
            }
            | I::ArrayStore {
                array: into, value, ..
            }
            | I::MapSet {
                map: into, value, ..
            }
            | I::AtomicStore {
                atomic: into,
                value,
            }
            | I::Store {
                tensor: into,
                value,
                ..
            }
            | I::ChanSend { chan: into, value } => {
                if ty(*value).is_some_and(may_hold) {
                    flows.cut(*into, &[*value], || holder(instr));
                }
            }
            I::BuiltinCall { name, args, .. } if name == "state_set" => {
                // The variable's name is not a value: see `state_name`.
                if let (Some(slot), Some(value)) = (state_name(func, args), args.last()) {
                    if flows.of(*value) != Plain
                        && ty(*value).is_some_and(may_hold)
                        && self.state.insert(slot)
                    {
                        self.changed = true;
                    }
                }
            }
            I::BuiltinCall {
                result, name, args, ..
            } if name == "state_get" => {
                let given = state_name(func, args).is_some_and(|slot| self.state.contains(&slot));
                if given && ty(*result).is_some_and(may_hold) {
                    flows.raise(*result, Cut, || "program state".to_owned());
                }
            }
            I::TapeRecord { .. } | I::Backward { .. } | I::TapeGrad { .. } => {}
            I::Call { .. } | I::CallClosure { .. } => {
                let Some(call) = self.called(func, instr) else {
                    return self.unknown_call(func, instr, flows);
                };
                let given: Vec<Flow> = call.args.iter().map(|a| flows.of(*a)).collect();
                let plain = given.iter().all(|f| *f == Plain);
                if plain && !self.starts.contains(call.name) {
                    return;
                }
                let done = self.summary((call.name.to_owned(), given));
                for (arg, after) in call.args.iter().zip(&done.cells) {
                    if ty(*arg).is_some_and(is_number_cell) {
                        if bare.contains(arg) && *after != Plain {
                            let was = flows.given.insert(*arg, *after);
                            flows.changed |= was != Some(*after);
                            flows.raise(*arg, Cut, || "a `&mut` parameter".to_owned());
                        } else {
                            flows.raise(*arg, *after, || format!("`{}`", shown(call.name)));
                        }
                    }
                }
                if let Some(result) = call.result.filter(|r| ty(*r).is_some_and(may_hold)) {
                    let why = done.why;
                    flows.raise(result, done.returns, || {
                        why.unwrap_or_else(|| format!("`{}`", shown(call.name)))
                    });
                }
            }
            _ => self.unknown_call(func, instr, flows),
        }
    }

    /// `instr` is not followed: what it gives is cut when what goes in has a
    /// gradient, and so is a container it could put that in.
    fn unknown_call(&self, func: &IrFunction, instr: &IrInstr, flows: &mut Flows) {
        let operands = instr.operands();
        if flows.any(&operands) == Plain {
            return;
        }
        let ty = |v: ValueId| func.value_type(v);
        if let Some(result) = instr.result().filter(|r| ty(*r).is_some_and(may_hold)) {
            flows.cut(result, &operands, || holder(instr));
        }
        for into in &operands {
            let takes = matches!(ty(*into), Some(IrType::MutRef(_)))
                || matches!(instr, IrInstr::BuiltinCall { .. })
                    && matches!(ty(*into), Some(IrType::List(_) | IrType::Map(..)));
            if takes {
                flows.cut(*into, &operands, || holder(instr));
            }
        }
    }

    fn pass_on(&self, func: &IrFunction, to: BlockId, args: &[ValueId], flows: &mut Flows) {
        for (param, arg) in func.blocks[to.0 as usize].params.iter().zip(args) {
            flows.follow(param.id, *arg);
            // Two names for one variable.
            if matches!(param.ty, IrType::MutRef(_)) {
                flows.follow(*arg, param.id);
            }
        }
    }

    fn summarize(&mut self, key: &Key) -> Summary {
        let func = self.func(&key.0);
        let flows = self.flows(func, &key.1);
        let mut done = Summary {
            returns: Plain,
            cells: Vec::new(),
            why: None,
        };
        for instr in instrs(func) {
            if let IrInstr::Return { values } = instr {
                for value in values {
                    done.returns = done.returns.max(flows.of(*value));
                    done.why = done.why.or_else(|| flows.why.get(value).cloned());
                }
            }
        }
        // A caller gets a `Taped` number, or nothing it can use.
        if done.returns == Taped && !is_number(&func.return_ty) {
            done.returns = Cut;
        }
        for param in &func.blocks[0].params {
            let now = flows.given.get(&param.id).copied();
            done.cells.push(now.unwrap_or_else(|| flows.of(param.id)));
        }
        done
    }

    fn solve(&mut self) {
        let names: Vec<&str> = self.module.functions.iter().map(|f| &*f.name).collect();
        for name in names {
            if !self.func(name).blocks.is_empty()
                && (self.starts.contains(name) || self.reads.contains(name))
            {
                let key = self.own_key(name);
                self.summary(key);
            }
        }
        self.changed = true;
        while std::mem::take(&mut self.changed) {
            let keys: Vec<Key> = self.found.keys().cloned().collect();
            for key in keys {
                let now = self.summarize(&key);
                if self.found.get(&key) != Some(&now) {
                    self.found.insert(key, now);
                    self.changed = true;
                }
            }
        }
    }

    /// Whether a call that brings `key` needs a version of the function that
    /// takes handles, and whether that gives one back.
    fn needs_copy(&self, key: &Key) -> Option<bool> {
        let done = self.found.get(key)?;
        let returns = done.returns == Taped;
        let func = self.func(&key.0);
        let cells = func.params.iter().zip(&key.1);
        let into_cell = cells
            .clone()
            .any(|(p, f)| *f == Taped && is_number_cell(&p.ty));
        let reads = key.1.contains(&Taped) && self.reads.contains(&*key.0);
        (returns || into_cell || reads).then_some(returns)
    }

    fn record(mut self) -> Result<Recorded, PassError> {
        self.solve();
        let mut copies = Copies::default();
        let mut rewritten = Vec::new();
        let mut failed: Vec<(usize, PassError)> = Vec::new();
        let own: Vec<Key> = self
            .found
            .keys()
            .filter(|key| key.1.iter().all(|f| *f == Plain))
            .cloned()
            .collect();
        for key in own {
            let at = self.at[&*key.0];
            match Recorder::new(&mut self, &key, None, &mut copies).run() {
                Ok(func) => rewritten.push((at, func)),
                Err(e) => failed.push((at, e)),
            }
        }
        let mut made = Vec::new();
        while let Some((key, name)) = copies.todo.pop() {
            made.push(Recorder::new(&mut self, &key, Some(name), &mut copies).run()?);
        }
        // `def step(w: f64) { backward(w * w) }` can be called with a taped
        // number only. Its own version, for plain ones, is then not used.
        failed.sort_by_key(|(at, _)| *at);
        for (at, error) in failed {
            let func = &self.module.functions[at];
            let name = &func.name;
            let copied = copies.names.keys().any(|(of, _)| of == name);
            let changed: HashMap<usize, &IrFunction> =
                rewritten.iter().map(|(i, f)| (*i, f)).collect();
            let rest = self.module.functions.iter().enumerate();
            let used = rest
                .filter(|(i, _)| *i != at)
                .map(|(i, f)| changed.get(&i).copied().unwrap_or(f))
                .chain(&made)
                .any(|f| instrs(f).any(|i| names(i, name)))
                || self
                    .module
                    .trait_impl_methods()
                    .values()
                    .flatten()
                    .any(|(_, _, full)| full == name);
            if used || !copied {
                return Err(error);
            }
            rewritten.push((at, without_passes(func)));
        }
        Ok(Recorded { rewritten, made })
    }
}

/// The functions made so far, by what they are called with.
#[derive(Default)]
struct Copies {
    names: BTreeMap<Key, String>,
    todo: Vec<(Key, String)>,
}

impl Copies {
    fn name(&mut self, key: &Key) -> String {
        if let Some(name) = self.names.get(key) {
            return name.clone();
        }
        let name = format!("__taped_{}__{}", self.names.len(), key.0);
        self.names.insert(key.clone(), name.clone());
        self.todo.push((key.clone(), name.clone()));
        name
    }
}

/// Whether `instr` names the function `name`.
fn names(instr: &IrInstr, name: &str) -> bool {
    match instr {
        IrInstr::Call { callee: f, .. }
        | IrInstr::MakeClosure { fn_name: f, .. }
        | IrInstr::Spawn { body_fn: f, .. }
        | IrInstr::TaskGroupSpawn { body_fn: f, .. }
        | IrInstr::ParFor { body_fn: f, .. }
        | IrInstr::Drop { drop_fn: f, .. } => f == name,
        IrInstr::PushHandler { .. } | IrInstr::ConstStr { .. } => {
            format!("{instr:?}").contains(name)
        }
        _ => false,
    }
}

/// `func`, which nothing calls, without what only a taped number can do.
fn without_passes(func: &IrFunction) -> IrFunction {
    let mut func = func.clone();
    for instr in func.blocks.iter_mut().flat_map(|b| &mut b.instrs) {
        match instr {
            IrInstr::Backward { result, .. } => {
                *instr = IrInstr::ConstBool {
                    result: *result,
                    value: false,
                }
            }
            IrInstr::TapeGrad { result, .. } => {
                *instr = IrInstr::ConstFloat {
                    result: *result,
                    value: 0.0,
                    ty: IrType::Scalar(DType::F64),
                }
            }
            _ => {}
        }
    }
    func
}

/// The name of the program state that a `state_get` or `state_set` is about.
fn state_name(func: &IrFunction, args: &[ValueId]) -> Option<String> {
    let slot = args.first()?;
    instrs(func).find_map(|i| match i {
        IrInstr::ConstStr { result, value } if result == slot => Some(value.clone()),
        IrInstr::ConstInt { result, value, .. } if result == slot => Some(value.to_string()),
        _ => None,
    })
}

/// A function's name as the program wrote it.
fn shown(name: &str) -> &str {
    if name.starts_with("__lambda_") {
        return "a closure";
    }
    name.rsplit("__").next().unwrap_or(name)
}

/// Writes one version of a function.
struct Recorder<'s, 'm> {
    solver: &'s mut Solver<'m>,
    copies: &'s mut Copies,
    func: IrFunction,
    flows: Flows,
    /// The handles of the numbers that have one, and the cells of handles
    /// that go with a `&mut` or a lent variable.
    handles: HashMap<ValueId, ValueId>,
    /// Where the function puts the handle of what it returns.
    out: Option<ValueId>,
    code: Vec<IrInstr>,
}

impl<'s, 'm> Recorder<'s, 'm> {
    fn new(
        solver: &'s mut Solver<'m>,
        key: &Key,
        name: Option<String>,
        copies: &'s mut Copies,
    ) -> Self {
        let original = solver.func(&key.0);
        let flows = solver.flows(original, &key.1);
        let mut this = Self {
            func: original.clone(),
            solver,
            copies,
            flows,
            handles: HashMap::new(),
            out: None,
            code: Vec::new(),
        };
        if let Some(name) = name {
            this.func.name = name;
            this.func.capture_count = 0;
            let given: Vec<BlockParam> = this.func.blocks[0].params.clone();
            for (param, _) in given.iter().zip(&key.1).filter(|(_, f)| **f == Taped) {
                let handle = this.add_param(param.name.as_deref(), handle_type(&param.ty));
                this.handles.insert(param.id, handle);
            }
            if this.solver.needs_copy(key) == Some(true) {
                let ty = IrType::MutRef(Box::new(IrType::TapeRef));
                this.out = Some(this.add_param(None, ty));
            }
        }
        this
    }

    fn add_param(&mut self, of: Option<&str>, ty: IrType) -> ValueId {
        let name = format!("{}$tape", of.unwrap_or("result"));
        let id = self.fresh(ty.clone());
        self.func.params.push(Param {
            name: name.clone(),
            ty: ty.clone(),
        });
        self.func.blocks[0].params.push(BlockParam {
            id,
            ty,
            name: Some(name),
        });
        id
    }

    fn fresh(&mut self, ty: IrType) -> ValueId {
        let id = self.func.fresh_value();
        let type_id = self.func.type_arena.intern_ref(&ty);
        self.func.value_type_ids.insert(id, type_id);
        self.func.value_types.insert(id, ty);
        id
    }

    fn type_of(&self, v: ValueId) -> IrType {
        let ty = self.func.value_type(v).cloned();
        ty.unwrap_or(IrType::Scalar(DType::F64))
    }

    fn is_taped(&self, v: ValueId) -> bool {
        self.flows.of(v) == Taped
    }

    fn run(mut self) -> Result<IrFunction, PassError> {
        let blocks = std::mem::take(&mut self.func.blocks);
        // Every handle has its value first: a loop uses one before the place
        // that makes it is reached here.
        let mut blocks: Vec<IrBlock> = blocks;
        for (at, block) in blocks.iter_mut().enumerate() {
            if at > 0 {
                for param in block.params.clone() {
                    if self.is_taped(param.id) {
                        let ty = handle_type(&param.ty);
                        let handle = self.fresh(ty.clone());
                        self.handles.insert(param.id, handle);
                        block.params.push(BlockParam {
                            id: handle,
                            ty,
                            name: param.name.map(|n| format!("{n}$tape")),
                        });
                    }
                }
            }
        }
        let made: HashMap<ValueId, &IrInstr> = blocks
            .iter()
            .flat_map(|b| &b.instrs)
            .filter_map(|i| Some((i.result()?, i)))
            .collect();
        let leaves: HashMap<ValueId, ValueId> = blocks
            .iter()
            .flat_map(|b| &b.instrs)
            .filter_map(|i| match i {
                IrInstr::TapeRecord {
                    result, value, op, ..
                } if op == LEAF => Some((*value, *result)),
                _ => None,
            })
            .collect();
        for (value, leaf) in &leaves {
            self.handles.insert(*value, *leaf);
        }
        let mut results: Vec<ValueId> = made.keys().copied().collect();
        results.sort();
        for value in &results {
            let same = matches!(made[value], IrInstr::Move { .. } | IrInstr::Borrow { .. });
            if self.is_taped(*value) && !same && !self.handles.contains_key(value) {
                let handle = self.fresh(handle_type(&self.type_of(*value)));
                self.handles.insert(*value, handle);
            }
        }
        for value in &results {
            let mut from = *value;
            while let Some(IrInstr::Move { place, .. } | IrInstr::Borrow { place, .. }) =
                made.get(&from)
            {
                from = *place;
            }
            if let (true, Some(handle)) = (from != *value, self.handles.get(&from).copied()) {
                self.handles.insert(*value, handle);
            }
        }
        // `run` gives the blocks back as it goes: calls look closures up.
        self.func.blocks = blocks.clone();
        for (at, block) in blocks.into_iter().enumerate() {
            let mut starts = Vec::with_capacity(block.instrs.len());
            for instr in &block.instrs {
                starts.push(self.code.len());
                self.instr(instr.clone(), &leaves)?;
            }
            self.func.blocks[at].instrs = std::mem::take(&mut self.code);
            self.move_spans(at as u32, &starts);
        }
        Ok(self.func)
    }

    /// The code of instruction `i` of `block` now begins at `starts[i]`.
    fn move_spans(&mut self, block: u32, starts: &[usize]) {
        let end = self.func.blocks[block as usize].instrs.len();
        let spans = &mut self.func.span_table;
        for table in [&mut spans.entries, &mut spans.line_spans] {
            let was: Vec<Option<u32>> = (0..starts.len())
                .map(|i| table.remove(&(block, i)))
                .collect();
            for (i, byte) in was.into_iter().enumerate() {
                let next = starts.get(i + 1).copied().unwrap_or(end);
                for at in starts[i]..next.max(starts[i] + 1) {
                    if let Some(byte) = byte {
                        table.insert((block, at), byte);
                    }
                }
            }
        }
    }

    fn push(&mut self, instr: IrInstr) {
        self.code.push(instr);
    }

    fn node(&mut self, result: ValueId, value: ValueId, op: &str, parents: Vec<ValueId>) {
        self.push(IrInstr::TapeRecord {
            result,
            value,
            op: op.to_owned(),
            parents,
        });
    }

    fn new_node(&mut self, value: ValueId, op: &str, parents: Vec<ValueId>) -> ValueId {
        let handle = self.fresh(IrType::TapeRef);
        self.node(handle, value, op, parents);
        handle
    }

    /// The handle of `value`, or the number itself where it has none: a node's
    /// parents are either.
    fn parent(&self, value: ValueId) -> ValueId {
        self.handles.get(&value).copied().unwrap_or(value)
    }

    /// A handle of `value`, for a place where the other ways have one.
    fn handle(&mut self, value: ValueId) -> ValueId {
        match self.handles.get(&value) {
            Some(handle) => *handle,
            None => self.new_node(value, PLAIN, vec![]),
        }
    }

    fn binary(&mut self, op: BinOp, lhs: ValueId, rhs: ValueId, ty: &IrType) -> ValueId {
        let result = self.fresh(ty.clone());
        self.push(IrInstr::BinOp {
            result,
            op,
            lhs,
            rhs,
            ty: ty.clone(),
        });
        result
    }

    fn number(&mut self, value: f64, ty: &IrType) -> ValueId {
        let result = self.fresh(ty.clone());
        self.push(IrInstr::ConstFloat {
            result,
            value,
            ty: ty.clone(),
        });
        result
    }

    fn instr(
        &mut self,
        instr: IrInstr,
        leaves: &HashMap<ValueId, ValueId>,
    ) -> Result<(), PassError> {
        use IrInstr as I;
        match instr {
            // The handle of a leaf is the one `tape(..)` made.
            ref i if i.result().is_some_and(|r| leaves.contains_key(&r)) => self.push(instr),
            I::BinOp {
                result,
                op,
                lhs,
                rhs,
                ref ty,
            } if self.is_taped(result) => {
                let ty = ty.clone();
                self.push(instr);
                self.binary_node(result, op, lhs, rhs, &ty);
            }
            I::UnaryOp {
                result,
                op,
                operand,
                ref ty,
            } if self.is_taped(result) => {
                let ty = ty.clone();
                self.push(instr);
                self.unary_node(result, op, operand, &ty);
            }
            I::Cast {
                result, operand, ..
            } if self.is_taped(result) => {
                self.push(instr);
                let (handle, from) = (self.handles[&result], self.parent(operand));
                self.node(handle, result, "add", vec![from]);
            }
            I::CellNew { result, init, .. } if self.is_taped(result) => {
                self.push(instr);
                let init = self.handle(init);
                self.push(I::CellNew {
                    result: self.handles[&result],
                    init,
                    elem_ty: IrType::TapeRef,
                });
            }
            I::CellStore { cell, value } => {
                self.push(instr);
                if let Some(cell) = self.handles.get(&cell).copied() {
                    let value = self.handle(value);
                    self.push(I::CellStore { cell, value });
                }
            }
            I::CellLoad { result, cell, .. } if self.is_taped(result) => {
                self.push(instr);
                self.push(I::CellLoad {
                    result: self.handles[&result],
                    cell: self.handles[&cell],
                    result_ty: IrType::TapeRef,
                });
            }
            I::Br { target, mut args } => {
                self.hand_on(target, &mut args);
                self.push(I::Br { target, args });
            }
            I::CondBr {
                cond,
                then_block,
                mut then_args,
                else_block,
                mut else_args,
            } => {
                self.hand_on(then_block, &mut then_args);
                self.hand_on(else_block, &mut else_args);
                self.push(I::CondBr {
                    cond,
                    then_block,
                    then_args,
                    else_block,
                    else_args,
                });
            }
            I::Return { ref values } => {
                if let (Some(cell), Some(value)) = (self.out, values.first()) {
                    let value = self.handle(*value);
                    self.push(I::CellStore { cell, value });
                }
                self.push(instr);
            }
            I::Backward { result, loss } => {
                self.check(result, loss, "backward")?;
                let loss = self.handles[&loss];
                self.push(I::Backward { result, loss });
            }
            I::TapeGrad { result, tape_node } => {
                self.check(result, tape_node, "grad")?;
                let tape_node = self.handles[&tape_node];
                self.push(I::TapeGrad { result, tape_node });
            }
            I::Call { .. } | I::CallClosure { .. } => self.call(instr),
            _ => self.push(instr),
        }
        Ok(())
    }

    /// Hands the handles of `args` to the parameters of `to` that have one.
    fn hand_on(&mut self, to: BlockId, args: &mut Vec<ValueId>) {
        let params = self.func.blocks[to.0 as usize].params.clone();
        for (param, arg) in params.iter().zip(args.clone()) {
            if self.is_taped(param.id) {
                let handle = self.handle(arg);
                args.push(handle);
            }
        }
    }

    fn call(&mut self, instr: IrInstr) {
        let Some(call) = self.solver.called(&self.func, &instr) else {
            return self.push(instr);
        };
        let given: Vec<Flow> = call.args.iter().map(|a| self.flows.of(*a)).collect();
        let key: Key = (call.name.to_owned(), given);
        let Some(returns) = self.solver.needs_copy(&key) else {
            return self.push(instr);
        };
        let (mut args, result) = (call.args, call.result);
        let result_ty = Some(self.solver.func(&key.0).return_ty.clone());
        let callee = self.copies.name(&key);
        let handles: Vec<ValueId> = args
            .iter()
            .filter(|a| self.is_taped(**a))
            .map(|a| self.handles[a])
            .collect();
        args.extend(&handles);
        let out = returns.then(|| {
            let zero = self.number(0.0, &IrType::Scalar(DType::F64));
            let init = self.new_node(zero, PLAIN, vec![]);
            let cell = self.fresh(IrType::MutRef(Box::new(IrType::TapeRef)));
            self.push(IrInstr::CellNew {
                result: cell,
                init,
                elem_ty: IrType::TapeRef,
            });
            args.push(cell);
            cell
        });
        self.push(IrInstr::Call {
            result,
            callee,
            args,
            result_ty,
        });
        if let (Some(cell), Some(result)) = (out, result) {
            if let Some(handle) = self.handles.get(&result).copied() {
                self.push(IrInstr::CellLoad {
                    result: handle,
                    cell,
                    result_ty: IrType::TapeRef,
                });
            }
        }
    }

    fn binary_node(&mut self, r: ValueId, op: BinOp, a: ValueId, b: ValueId, ty: &IrType) {
        let handle = self.handles[&r];
        let (pa, pb) = (self.parent(a), self.parent(b));
        let simple = match op {
            BinOp::Add => Some("add"),
            BinOp::Sub => Some("sub"),
            BinOp::Mul => Some("mul"),
            BinOp::Div => Some("div"),
            BinOp::Pow => Some("pow"),
            _ => None,
        };
        if let Some(op) = simple {
            return self.node(handle, r, op, vec![pa, pb]);
        }
        if op == BinOp::Mod {
            if !self.is_taped(b) {
                return self.node(handle, r, "add", vec![pa]);
            }
            // r = a - b * times, where `times` is a whole number.
            let part = self.binary(BinOp::Sub, a, r, ty);
            let times = self.binary(BinOp::Div, part, b, ty);
            let part = self.new_node(part, "mul", vec![pb, times]);
            return self.node(handle, r, "sub", vec![pa, part]);
        }
        // `min` and `max` give one of the two, and pass the gradient to it.
        let is_a = self.fresh(IrType::Scalar(DType::Bool));
        self.push(IrInstr::BinOp {
            result: is_a,
            op: BinOp::CmpEq,
            lhs: r,
            rhs: a,
            ty: IrType::Scalar(DType::Bool),
        });
        let f64_ty = IrType::Scalar(DType::F64);
        let to_a = self.fresh(f64_ty.clone());
        self.push(IrInstr::Cast {
            result: to_a,
            operand: is_a,
            from_ty: IrType::Scalar(DType::Bool),
            to_ty: f64_ty.clone(),
        });
        let one = self.number(1.0, &f64_ty);
        let to_b = self.binary(BinOp::Sub, one, to_a, &f64_ty);
        match (self.is_taped(a), self.is_taped(b)) {
            (true, false) => self.node(handle, r, "mul", vec![pa, to_a]),
            (false, true) => self.node(handle, r, "mul", vec![pb, to_b]),
            _ => {
                let from_a = self.new_node(a, "mul", vec![pa, to_a]);
                let from_b = self.new_node(b, "mul", vec![pb, to_b]);
                self.node(handle, r, "add", vec![from_a, from_b]);
            }
        }
    }

    fn unary_node(&mut self, r: ValueId, op: ScalarUnaryOp, x: ValueId, ty: &IrType) {
        let handle = self.handles[&r];
        let from = self.parent(x);
        let name = match op {
            ScalarUnaryOp::Neg => "neg",
            ScalarUnaryOp::Sqrt => "sqrt",
            ScalarUnaryOp::Abs => "abs",
            ScalarUnaryOp::Sin => "sin",
            ScalarUnaryOp::Cos => "cos",
            ScalarUnaryOp::Exp => "exp",
            ScalarUnaryOp::Log => "log",
            ScalarUnaryOp::Log2 => {
                let ln2 = self.number(std::f64::consts::LN_2, ty);
                let natural = self.binary(BinOp::Mul, r, ln2, ty);
                let natural = self.new_node(natural, "log", vec![from]);
                return self.node(handle, r, "div", vec![natural, ln2]);
            }
            // tan' = 1 + tan^2
            _ => {
                let one = self.number(1.0, ty);
                let square = self.binary(BinOp::Mul, r, r, ty);
                let slope = self.binary(BinOp::Add, one, square, ty);
                return self.node(handle, r, "mul", vec![from, slope]);
            }
        };
        self.node(handle, r, name, vec![from]);
    }

    /// E0132 unless `value` has a handle, for `backward(value)` or
    /// `grad(value)` with the result `at`.
    /// Whether `value` is a taped number without its fraction.
    fn is_rounded(&self, value: ValueId) -> bool {
        use ScalarUnaryOp::{Ceil, Floor, Round, Sign};
        instrs(&self.func).any(|i| match i {
            IrInstr::UnaryOp {
                result,
                op: Floor | Ceil | Round | Sign,
                operand,
                ..
            }
            | IrInstr::Cast {
                result, operand, ..
            } => *result == value && (self.is_taped(*operand) || self.is_rounded(*operand)),
            _ => false,
        })
    }

    fn check(&self, at: ValueId, value: ValueId, what: &str) -> Result<(), PassError> {
        let flow = self.flows.of(value);
        if flow == Taped {
            return Ok(());
        }
        let message = match (flow, self.flows.why.get(&value)) {
            (Cut, Some(why)) => format!(
                "`{what}` cannot follow the gradient of this number: it went through {why}"
            ),
            _ if self.is_rounded(value) => format!(
                "`{what}` needs a number that changes with the `tape(..)` values, and a rounded one does not"
            ),
            _ => format!("`{what}` needs a number computed from `tape(..)`, and this one is not"),
        };
        let help = if flow == Cut {
            "compute with the taped number itself, not with one read back from there; where the gradient should stop, start again with `tape(..)`"
        } else if self.is_rounded(value) {
            "leave out the rounding here, and round what is shown or stored"
        } else {
            "wrap the inputs first, `val x = tape(x0)`, and compute from `x`"
        };
        let mut diag = Diagnostic::error(message).with_help(help);
        let place = &self.func.place_meta.value_spans;
        if let Some(span) = place.get(&at).or_else(|| place.get(&value)) {
            diag = diag.with_primary_span(span.start, span.end, None);
        } else if let Some(byte) = self.func.span_table.get_for_val(at) {
            diag = diag.with_primary_span(byte, byte + 1, None);
        }
        Err(PassError::Diag {
            code: "E0132",
            diag: Box::new(diag.with_code("E0132")),
        })
    }
}

fn handle_type(of: &IrType) -> IrType {
    match of {
        IrType::MutRef(_) => IrType::MutRef(Box::new(IrType::TapeRef)),
        _ => IrType::TapeRef,
    }
}
