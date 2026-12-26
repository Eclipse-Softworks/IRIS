//! Program state (`var` at the top level) that several threads use at once.
//!
//! State has no lock. A list that one thread grows while another one reads it
//! crashes the program, and `n = n + 1` in a `par for` loses counts. So code
//! that can run at the same time must not use one variable if either piece of
//! it changes the variable (E0108). An `atomic`, a `mutex` and a channel may
//! be used from everywhere.
//!
//! What runs at the same time as a thread is all code that can come after its
//! start, in the function that starts it and in those that called this one,
//! up to a `task_group_join`, or a `recv` where the thread sends something. A
//! loop that starts threads comes after itself, and so does a `par for`.
//!
//! Not seen: a change made in a `drop`, and one made by a closure that is
//! neither made nor handed over where the thread starts.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::rc::Rc;

use super::origins::{written_arguments, Flow, Summaries};
use super::{mutating_container_operand, outgoing_edges};
use crate::diagnostics::Diagnostic;
use crate::error::PassError;
use crate::ir::block::BlockId;
use crate::ir::function::IrFunction;
use crate::ir::instr::IrInstr;
use crate::ir::module::{IrModule, STATE_INIT_FN};
use crate::ir::types::IrType;
use crate::ir::value::ValueId;

/// An instruction: its function, its block and its place there.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
struct Site {
    func: usize,
    block: BlockId,
    at: usize,
}

/// What code does with a state variable.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Use {
    /// Reads the variable.
    Read,
    /// Uses the list or record that it held at some time.
    Held,
    /// Gives it a value.
    Set,
    /// Gives it one made from the one it had: `n = n + 1`.
    Update,
    /// Changes the list or record in it.
    Change,
}

/// The first place of each use of each variable.
type Uses = BTreeMap<(usize, Use), Site>;

enum Kind {
    Spawn,
    ParFor,
    /// A value of the state is sent to whoever receives it.
    Send,
}

struct Start {
    site: Site,
    kind: Kind,
    in_group: bool,
    /// The functions that the thread runs.
    runs: Vec<usize>,
    /// What it does with values of the state that it is given.
    given: Uses,
}

struct Function<'m> {
    code: &'m IrFunction,
    flow: Flow,
    /// The constants that name a state variable, with its number.
    names: HashMap<ValueId, usize>,
    /// The uses at each place, those of the functions called there not included.
    uses: HashMap<(BlockId, usize), Vec<(usize, Use)>>,
    /// The functions that may be called at each place.
    calls: HashMap<(BlockId, usize), Vec<usize>>,
    receives: HashSet<(BlockId, usize)>,
    joins: HashSet<(BlockId, usize)>,
    sends: bool,
}

pub(super) fn check(module: &IrModule, summaries: &Summaries) -> Result<(), PassError> {
    use IrInstr::{ParFor, Spawn, TaskGroupSpawn};
    let mut instrs = (module.functions.iter())
        .flat_map(|f| &f.blocks)
        .flat_map(|b| &b.instrs);
    let threads = instrs.any(|i| match i {
        Spawn { .. } | TaskGroupSpawn { .. } | ParFor { .. } => true,
        IrInstr::BuiltinCall { name, .. } => name == "par_map",
        _ => false,
    });
    if module.state_vars().is_empty() || !threads {
        return Ok(());
    }
    Threads::new(module, summaries).check()
}

struct Threads<'m> {
    module: &'m IrModule,
    summaries: &'m Summaries,
    index: HashMap<&'m str, usize>,
    functions: Vec<Function<'m>>,
    starts: Vec<Start>,
    /// `uses_in` of one function, for those asked about so far.
    known: RefCell<HashMap<usize, Rc<(Uses, bool)>>>,
}

/// The values made from each program state, or from each closure.
type Origins = HashMap<ValueId, BTreeSet<usize>>;

impl<'m> Threads<'m> {
    fn new(module: &'m IrModule, summaries: &'m Summaries) -> Self {
        let functions: Vec<_> = module
            .functions
            .iter()
            .map(|code| Function {
                code,
                flow: flow_of(code, summaries, module),
                names: state_names(code, module),
                uses: HashMap::new(),
                calls: HashMap::new(),
                receives: HashSet::new(),
                joins: HashSet::new(),
                sends: false,
            })
            .collect();
        let names = module.functions.iter().enumerate();
        let mut threads = Self {
            module,
            summaries,
            index: names.map(|(i, f)| (f.name.as_str(), i)).collect(),
            functions,
            starts: Vec::new(),
            known: RefCell::default(),
        };
        let state = threads.values_of_state();
        let closures = threads.closures();
        let into_threads = threads.parameters_into_threads(&closures);
        for (func, origins) in state.iter().enumerate() {
            if threads.functions[func].code.name != STATE_INIT_FN {
                threads.look_at(func, origins, &closures[func], &into_threads);
            }
        }
        threads
    }

    /// Whether the variable is a plain number, read and written as a whole.
    fn is_number(&self, var: usize) -> bool {
        matches!(self.module.state_vars()[var].1, IrType::Scalar(_))
    }

    /// For each function, its values that are what a state variable holds, or
    /// a part of that.
    fn values_of_state(&self) -> Vec<Origins> {
        let mut returned: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); self.functions.len()];
        loop {
            let mut all = Vec::with_capacity(self.functions.len());
            let mut grown = false;
            for (func, f) in self.functions.iter().enumerate() {
                let mut seeds: Vec<(ValueId, usize)> = Vec::new();
                for instr in f.code.blocks.iter().flat_map(|b| &b.instrs) {
                    match instr {
                        IrInstr::BuiltinCall {
                            result, name, args, ..
                        } if name == "state_get" => {
                            let var = args.first().and_then(|name| f.names.get(name));
                            let var = var.filter(|v| !self.is_number(**v));
                            seeds.extend(var.map(|v| (*result, *v)));
                        }
                        IrInstr::Call {
                            result: Some(result),
                            callee,
                            ..
                        } => {
                            if let Some(&callee) = self.index.get(callee.as_str()) {
                                seeds.extend(returned[callee].iter().map(|v| (*result, *v)));
                            }
                        }
                        _ => {}
                    }
                }
                let origins = f.flow.propagate(seeds);
                let before = returned[func].len();
                for instr in f.code.blocks.iter().flat_map(|b| &b.instrs) {
                    if let IrInstr::Return { values } = instr {
                        for of in values.iter().filter_map(|v| origins.get(v)) {
                            returned[func].extend(of);
                        }
                    }
                }
                grown |= returned[func].len() > before;
                all.push(origins);
            }
            if !grown {
                return all;
            }
        }
    }

    /// For each function, its values that hold a closure made in it, with the
    /// function that the closure runs.
    fn closures(&self) -> Vec<Origins> {
        let closures = self.functions.iter().map(|f| {
            let instrs = f.code.blocks.iter().flat_map(|b| &b.instrs);
            let made = instrs.filter_map(|i| match i {
                IrInstr::MakeClosure {
                    result, fn_name, ..
                } => Some((*result, *self.index.get(fn_name.as_str())?)),
                _ => None,
            });
            f.flow.propagate(made)
        });
        closures.collect()
    }

    /// For each function, the parameters that it hands over to a thread.
    fn parameters_into_threads(&self, closures: &[Origins]) -> Vec<BTreeSet<usize>> {
        let mut into: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); closures.len()];
        loop {
            let mut grown = false;
            for (func, f) in self.functions.iter().enumerate() {
                let Some(entry) = f.code.blocks.first() else {
                    continue;
                };
                let params = entry.params.iter().enumerate().map(|(i, p)| (p.id, i));
                let from = f.flow.propagate(params);
                for instr in f.code.blocks.iter().flat_map(|b| &b.instrs) {
                    for arg in self.handed_over(instr, &into) {
                        let before = into[func].len();
                        into[func].extend(from.get(&arg).into_iter().flatten());
                        grown |= into[func].len() > before;
                    }
                }
            }
            if !grown {
                return into;
            }
        }
    }

    /// The operands of `instr` that a thread is given.
    fn handed_over(&self, instr: &IrInstr, into: &[BTreeSet<usize>]) -> Vec<ValueId> {
        match instr {
            IrInstr::Spawn { args, .. }
            | IrInstr::TaskGroupSpawn { args, .. }
            | IrInstr::ParFor { args, .. } => args.to_vec(),
            IrInstr::BuiltinCall { name, args, .. } if name == "par_map" => args.to_vec(),
            IrInstr::Call { callee, args, .. } => {
                let callee = self.index.get(callee.as_str()).map(|c| &into[*c]);
                let given = callee.into_iter().flatten();
                given.filter_map(|i| args.get(*i).copied()).collect()
            }
            _ => Vec::new(),
        }
    }

    /// Notes what the function `func` does.
    fn look_at(
        &mut self,
        func: usize,
        state: &Origins,
        closures: &Origins,
        into: &[BTreeSet<usize>],
    ) {
        let code = self.functions[func].code;
        for block in &code.blocks {
            for (at, instr) in block.instrs.iter().enumerate() {
                let site = Site {
                    func,
                    block: block.id,
                    at,
                };
                let mut uses = self.uses_at(func, instr, state);
                uses.sort_unstable();
                uses.dedup();
                let calls = self.called_at(instr);
                let runs_closures: Vec<usize> = (self.handed_over(instr, into).iter())
                    .filter_map(|v| closures.get(v))
                    .flatten()
                    .copied()
                    .collect();
                self.starts
                    .extend(self.start_at(instr, site, &calls, runs_closures, state));
                let f = &mut self.functions[func];
                match instr {
                    IrInstr::ChanSend { .. } => f.sends = true,
                    IrInstr::ChanRecv { .. } => {
                        f.receives.insert((block.id, at));
                    }
                    IrInstr::BuiltinCall { name, .. } if name == "recv_timeout" => {
                        f.receives.insert((block.id, at));
                    }
                    IrInstr::TaskGroupJoin { .. } => {
                        f.joins.insert((block.id, at));
                    }
                    _ => {}
                }
                if !uses.is_empty() {
                    f.uses.insert((block.id, at), uses);
                }
                if !calls.is_empty() {
                    f.calls.insert((block.id, at), calls);
                }
            }
        }
    }

    fn uses_at(&self, func: usize, instr: &IrInstr, state: &Origins) -> Vec<(usize, Use)> {
        let mut uses = Vec::new();
        let named = |args: &[ValueId]| self.functions[func].names.get(args.first()?).copied();
        let of = |v: &ValueId| state.get(v).into_iter().flatten().copied();
        let mut changed: Vec<ValueId> = Vec::new();
        match instr {
            IrInstr::BuiltinCall { name, args, .. } if name == "state_get" => {
                uses.extend(named(args).map(|v| (v, Use::Read)));
                return uses;
            }
            IrInstr::BuiltinCall { name, args, .. } if name == "state_set" => {
                if let Some(var) = named(args) {
                    let value = args.get(1).filter(|_| self.is_number(var));
                    let from_itself = value.is_some_and(|v| self.made_from(func, *v, var));
                    let how = if from_itself { Use::Update } else { Use::Set };
                    uses.push((var, how));
                }
                return uses;
            }
            IrInstr::Retain { .. } | IrInstr::Borrow { .. } | IrInstr::Move { .. } => return uses,
            IrInstr::AtomicAdd { .. } | IrInstr::AtomicStore { .. } => return uses,
            IrInstr::Call { callee, args, .. } => {
                changed.extend(written_arguments(self.summaries, callee, args, 0));
            }
            IrInstr::MakeClosure {
                fn_name, captures, ..
            } => changed.extend(written_arguments(self.summaries, fn_name, captures, 0)),
            IrInstr::CellStore { .. } => {}
            _ => changed.extend(mutating_container_operand(instr)),
        }
        for value in &changed {
            uses.extend(of(value).map(|var| (var, Use::Change)));
        }
        for value in instr.operands() {
            uses.extend(of(&value).map(|var| (var, Use::Held)));
        }
        uses
    }

    /// Whether the number `value` was worked out from the state variable `var`.
    fn made_from(&self, func: usize, value: ValueId, var: usize) -> bool {
        let Function { code, names, .. } = &self.functions[func];
        let mut seen = HashSet::from([value]);
        let mut left = vec![value];
        while let Some(value) = left.pop() {
            let mut parts: Vec<ValueId> = Vec::new();
            for block in &code.blocks {
                for instr in &block.instrs {
                    if instr.result() != Some(value) {
                        continue;
                    }
                    if let IrInstr::BuiltinCall { name, args, .. } = instr {
                        if name == "state_get" && names.get(&args[0]) == Some(&var) {
                            return true;
                        }
                    }
                    parts.extend(instr.operands());
                }
                for (to, args) in outgoing_edges(block) {
                    let params = code
                        .block(to)
                        .map(|b| b.params.as_slice())
                        .unwrap_or_default();
                    let given = params.iter().zip(args).filter(|(p, _)| p.id == value);
                    parts.extend(given.map(|(_, arg)| *arg));
                }
            }
            left.extend(parts.into_iter().filter(|p| seen.insert(*p)));
        }
        false
    }

    /// The functions that `instr` may run. A closure counts where it is made,
    /// and a method of a `dyn` value as that of every type.
    fn called_at(&self, instr: &IrInstr) -> Vec<usize> {
        let named = |name: &String| self.index.get(name.as_str()).copied();
        match instr {
            IrInstr::Call { callee: name, .. }
            | IrInstr::MakeClosure { fn_name: name, .. }
            | IrInstr::Spawn { body_fn: name, .. }
            | IrInstr::TaskGroupSpawn { body_fn: name, .. }
            | IrInstr::ParFor { body_fn: name, .. } => named(name).into_iter().collect(),
            IrInstr::DynCall { method_name, .. } => {
                let methods = self.module.trait_impl_methods().values().flatten();
                let same = methods.filter(|(_, method, _)| method == method_name);
                same.filter_map(|(_, _, full)| named(full)).collect()
            }
            IrInstr::PushHandler { arms } => {
                arms.iter().filter_map(|a| named(&a.func_name)).collect()
            }
            _ => Vec::new(),
        }
    }

    fn start_at(
        &self,
        instr: &IrInstr,
        site: Site,
        calls: &[usize],
        closures: Vec<usize>,
        state: &Origins,
    ) -> Option<Start> {
        let mut given = Uses::new();
        let mut give = |value: &ValueId, how: Use| {
            for var in state.get(value).into_iter().flatten() {
                given.insert((*var, how), site);
            }
        };
        let (kind, in_group) = match instr {
            IrInstr::Spawn { body_fn, args } => {
                args.iter().for_each(|a| give(a, Use::Held));
                written_arguments(self.summaries, body_fn, args, 0)
                    .for_each(|a| give(&a, Use::Change));
                (Kind::Spawn, false)
            }
            IrInstr::TaskGroupSpawn { body_fn, args, .. } => {
                args.iter().for_each(|a| give(a, Use::Held));
                written_arguments(self.summaries, body_fn, args, 0)
                    .for_each(|a| give(&a, Use::Change));
                (Kind::Spawn, true)
            }
            IrInstr::ParFor { body_fn, args, .. } => {
                args.iter().for_each(|a| give(a, Use::Held));
                written_arguments(self.summaries, body_fn, args, 1)
                    .for_each(|a| give(&a, Use::Change));
                (Kind::ParFor, false)
            }
            IrInstr::BuiltinCall { name, .. } if name == "par_map" => (Kind::ParFor, false),
            IrInstr::ChanSend { value, .. } => {
                give(value, Use::Held);
                if given.is_empty() {
                    return None;
                }
                (Kind::Send, false)
            }
            // A thread that a function called here starts with a closure.
            IrInstr::Call { .. } if !closures.is_empty() => (Kind::Spawn, true),
            _ => return None,
        };
        let mut runs = closures;
        if !matches!(instr, IrInstr::Call { .. }) {
            runs.extend(calls);
        }
        Some(Start {
            site,
            kind,
            in_group,
            runs,
            given,
        })
    }

    /// Every use in the functions `from`, and in those that they call, and
    /// whether they send something.
    fn uses_in(&self, from: &[usize]) -> (Uses, bool) {
        let (mut uses, mut sends) = (Uses::new(), false);
        for func in from {
            let known = self.known.borrow().get(func).cloned();
            let of_one = known.unwrap_or_else(|| {
                let found = Rc::new(self.uses_from(*func));
                self.known.borrow_mut().insert(*func, found.clone());
                found
            });
            uses.extend(of_one.0.iter().map(|(k, v)| (*k, *v)));
            sends |= of_one.1;
        }
        (uses, sends)
    }

    fn uses_from(&self, func: usize) -> (Uses, bool) {
        let mut uses = Uses::new();
        let mut sends = false;
        let mut seen = HashSet::from([func]);
        let mut left = vec![func];
        while let Some(func) = left.pop() {
            let f = &self.functions[func];
            sends |= f.sends;
            for ((block, at), used) in &f.uses {
                let site = Site {
                    func,
                    block: *block,
                    at: *at,
                };
                for one in used {
                    let first = uses.entry(*one).or_insert(site);
                    *first = site.min(*first);
                }
            }
            left.extend(f.calls.values().flatten().filter(|c| seen.insert(**c)));
        }
        (uses, sends)
    }

    fn check(&self) -> Result<(), PassError> {
        for start in &self.starts {
            let (mut uses, sends) = self.uses_in(&start.runs);
            uses.extend(start.given.iter().map(|(k, v)| (*k, *v)));
            if uses.is_empty() {
                continue;
            }
            // Its passes run at the same time as each other, and nothing else
            // of this thread does.
            if matches!(start.kind, Kind::ParFor) {
                self.compare(start, &uses, &uses)?;
                continue;
            }
            self.check_what_follows(start, &uses, sends)?;
        }
        Ok(())
    }

    /// Compares the thread of `start` with all that can run while it does.
    fn check_what_follows(&self, start: &Start, uses: &Uses, sends: bool) -> Result<(), PassError> {
        let mut seen: HashSet<(usize, BlockId, usize)> = HashSet::new();
        let mut returned: HashSet<usize> = HashSet::new();
        let mut left = vec![(start.site.func, start.site.block, start.site.at + 1)];
        while let Some((func, block, from)) = left.pop() {
            if !seen.insert((func, block, from)) {
                continue;
            }
            let f = &self.functions[func];
            let Some(code) = f.code.block(block) else {
                continue;
            };
            let mut waits = false;
            for at in from..code.instrs.len() {
                let here = (block, at);
                waits = f.joins.contains(&here) && start.in_group
                    || f.receives.contains(&here) && (sends || matches!(start.kind, Kind::Send));
                if waits {
                    break;
                }
                let site = Site { func, block, at };
                let own = f.uses.get(&here).into_iter().flatten();
                let mut others: Uses = own.map(|one| (*one, site)).collect();
                if let Some(calls) = f.calls.get(&here) {
                    others.extend(self.uses_in(calls).0);
                }
                self.compare(start, uses, &others)?;
            }
            if waits {
                continue;
            }
            left.extend(
                outgoing_edges(code)
                    .into_iter()
                    .map(|(to, _)| (func, to, 0)),
            );
            let ends = matches!(code.instrs.last(), Some(IrInstr::Return { .. }));
            if ends && returned.insert(func) {
                for (caller, g) in self.functions.iter().enumerate() {
                    for ((block, at), calls) in &g.calls {
                        let thread = g.code.block(*block).is_some_and(|b| {
                            use IrInstr::{ParFor, Spawn, TaskGroupSpawn};
                            matches!(
                                b.instrs[*at],
                                Spawn { .. } | TaskGroupSpawn { .. } | ParFor { .. }
                            )
                        });
                        if calls.contains(&func) && !thread {
                            left.push((caller, *block, at + 1));
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// An error if the thread's `uses` and the `others` of code that runs at
    /// the same time do not go together.
    fn compare(&self, start: &Start, uses: &Uses, others: &Uses) -> Result<(), PassError> {
        for ((var, mine), my_site) in uses {
            for ((_, other), other_site) in others.range((*var, Use::Read)..=(*var, Use::Change)) {
                if !self.at_odds(*var, *mine, *other) {
                    continue;
                }
                let writes = |u: &Use| matches!(u, Use::Set | Use::Update | Use::Change);
                let (changed, used) = match writes(mine) {
                    true => (*my_site, *other_site),
                    false => (*other_site, *my_site),
                };
                return Err(self.error(start, *var, changed, used));
            }
        }
        Ok(())
    }

    fn at_odds(&self, var: usize, a: Use, b: Use) -> bool {
        use Use::{Held, Read, Set, Update};
        if self.is_number(var) {
            return matches!((a, b), (Update, Update | Set) | (Set, Update));
        }
        match (a, b) {
            (Read | Held, Read | Held) => false,
            // The value stays what it is for those that have it already.
            (Held, Set | Update) | (Set | Update, Held) => false,
            // `atomic` and the like cannot be changed but by being replaced.
            _ => true,
        }
    }

    fn error(&self, start: &Start, var: usize, changed: Site, used: Site) -> PassError {
        let name = &self.module.state_vars()[var].0;
        let mut diag = Diagnostic::error(format!(
            "`{name}` is changed while another thread may be using it"
        ));
        if let Some((from, to)) = self.place(changed) {
            diag = diag.with_primary_span(from, to, Some("changed here".into()));
        }
        let what = match start.kind {
            Kind::Spawn => "the thread is started here",
            Kind::ParFor => "the passes of this loop run at the same time",
            Kind::Send => "it is given to another thread here",
        };
        let mut shown = vec![changed];
        for (site, label) in [(used, "also used here"), (start.site, what)] {
            let same_function = site.func == changed.func && !shown.contains(&site);
            match self.place(site) {
                Some((from, to)) if same_function => {
                    diag = diag.with_secondary_span(from, to, Some(label.into()));
                }
                _ if site.func != changed.func => {
                    let of = &self.functions[site.func].code.name;
                    // The body of a loop, a thread or a closure has no name.
                    if !of.starts_with("__") {
                        let own = of.rsplit("__").next().unwrap_or(of);
                        diag = diag.with_note(format!("{label}, in `{own}`"));
                    }
                }
                _ => {}
            }
            shown.push(site);
        }
        let help = match self.is_number(var) {
            true => format!("`{name}` is program state, which has no lock: make it an `atomic`, or change it in one thread"),
            false => format!("`{name}` is program state, which has no lock: keep it in a `mutex`, send what is new over a channel, or wait for the threads first"),
        };
        PassError::rich("E0108", diag.with_help(help))
    }

    fn place(&self, site: Site) -> Option<(u32, u32)> {
        let code = self.functions[site.func].code;
        let start = code
            .get_instr_span(site.block.0, site.at)
            .or_else(|| code.debug_span(site.block.0, site.at))?;
        Some((start, start + 1))
    }
}

fn state_names(code: &IrFunction, module: &IrModule) -> HashMap<ValueId, usize> {
    let instrs = code.blocks.iter().flat_map(|b| &b.instrs);
    let names = instrs.filter_map(|i| match i {
        IrInstr::ConstStr { result, value } => Some((*result, module.state_slot(value)?.0)),
        _ => None,
    });
    names.collect()
}

/// How values move in `code`. A variable passes on what it holds, too.
fn flow_of(code: &IrFunction, summaries: &Summaries, module: &IrModule) -> Flow {
    let mut flow = Flow::build(code, summaries, module);
    for instr in code.blocks.iter().flat_map(|b| &b.instrs) {
        match instr {
            IrInstr::CellNew { result, init, .. } => flow.link(*init, *result),
            IrInstr::CellStore { cell, value } => flow.link(*value, *cell),
            IrInstr::CellLoad { cell, result, .. } => flow.link(*cell, *result),
            _ => {}
        }
    }
    flow
}
