//! Closures and tasks hold on to values they do not own: a closure to what it
//! captured, a task to what it was given with `&`. While one of them can still
//! be used, whether it is in a variable, a list or a field, the values it
//! holds on to must not be dropped.

use super::*;

/// What a function does with the borrowed values, closures and tasks it is
/// given, by the number of the parameter.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Keeps {
    /// Those its result holds on to.
    returned: BTreeSet<usize>,
    /// `(what, where)`: those it stores in another parameter, or with `None`
    /// somewhere that may outlive every value of the caller.
    stored: BTreeSet<(usize, Option<usize>)>,
}

/// What a value holds on to.
#[derive(Default)]
pub(super) struct Held {
    /// Storage of this function.
    pub(super) roots: BTreeSet<Root>,
    /// Parameters it borrows or was given.
    params: BTreeSet<usize>,
}

/// A value put somewhere it stays: where, unless that is out of sight.
struct Store {
    into: Option<ValueId>,
    value: ValueId,
    /// Whether the value itself was given away, not lent.
    given: bool,
}

impl OwnedDrops {
    /// Whether a `ty` is, or can contain, a closure or a task.
    pub(super) fn holds(&self, ty: &IrType, module: &IrModule) -> bool {
        if matches!(ty, IrType::Scalar(_) | IrType::Str) {
            return false;
        }
        if let Some(&known) = self.holding.borrow().get(ty) {
            return known;
        }
        let found = self.holds_within(ty, module, &mut HashSet::new());
        self.holding.borrow_mut().insert(ty.clone(), found);
        found
    }

    fn holds_within(&self, ty: &IrType, module: &IrModule, seen: &mut HashSet<String>) -> bool {
        let mut part = |t: &IrType| self.holds_within(t, module, seen);
        match ty {
            IrType::Fn { .. } | IrType::Task(_) => true,
            IrType::List(e) | IrType::Option(e) | IrType::MutRef(e) => part(e),
            IrType::Array { elem, .. } => part(elem),
            IrType::Map(a, b) | IrType::ResultType(a, b) => part(a) || part(b),
            IrType::Tuple(ts) => ts.iter().any(part),
            IrType::Struct { name, .. } => {
                seen.insert(name.clone())
                    && fields_of(ty, module)
                        .iter()
                        .any(|(_, t)| self.holds_within(t, module, seen))
            }
            IrType::Enum { name, .. } => {
                seen.insert(name.clone())
                    && module
                        .enum_variant_fields(name)
                        .into_iter()
                        .flatten()
                        .flatten()
                        .any(|t| self.holds_within(t, module, seen))
            }
            IrType::TraitObject { name, .. } => {
                seen.insert(format!("dyn {name}"))
                    && self
                        .behind
                        .get(name)
                        .into_iter()
                        .flat_map(|types| types.values())
                        .any(|t| self.holds_within(t, module, seen))
            }
            _ => false,
        }
    }

    /// Finds what every function keeps. One that calls another keeps what
    /// that one does, so this goes on until nothing changes.
    pub(super) fn find_keeps(&mut self, module: &IrModule) {
        let candidates: Vec<&IrFunction> = module
            .functions
            .iter()
            .filter(|f| {
                let owns = self.owns.get(&f.name);
                f.blocks.first().is_some_and(|entry| {
                    entry.params.iter().enumerate().any(|(i, p)| {
                        let ty = match &p.ty {
                            IrType::MutRef(inner) => inner,
                            ty => ty,
                        };
                        let lent = owns.is_some_and(|o| o.get(i) != Some(&true));
                        self.holds(ty, module) || lent && self.needs(ty, module)
                    })
                })
            })
            .collect();
        loop {
            let mut changed = false;
            for f in &candidates {
                let keeps = Flow::new(self, module, f).keeps();
                if keeps != Keeps::default() && self.keeps.get(&f.name) != Some(&keeps) {
                    self.keeps.insert(f.name.clone(), keeps);
                    changed = true;
                }
            }
            if !changed {
                return;
            }
        }
    }
}

impl<'a> Flow<'a> {
    pub(super) fn holds(&self, v: ValueId) -> bool {
        self.ty(v).is_some_and(|t| self.d.holds(t, self.m))
    }

    /// The operands whose closures and tasks the result of `instr` has.
    pub(super) fn passed_on(&self, instr: &IrInstr) -> Vec<ValueId> {
        match instr {
            IrInstr::Call { callee, args, .. } => self
                .d
                .keeps
                .get(callee)
                .into_iter()
                .flat_map(|k| &k.returned)
                .filter_map(|i| args.get(*i).copied())
                .collect(),
            _ => instr.operands(),
        }
    }

    fn stores(&self) -> Vec<Store> {
        let mut found = Vec::new();
        for instr in self.order.iter().flat_map(|&b| &self.f.blocks[b].instrs) {
            let (into, value) = match instr {
                IrInstr::ListPush { list, value } | IrInstr::ListSet { list, value, .. } => {
                    (Some(*list), *value)
                }
                IrInstr::ArrayStore { array, value, .. } => (Some(*array), *value),
                IrInstr::MapSet { map, value, .. } => (Some(*map), *value),
                IrInstr::CellStore { cell, value } => (Some(*cell), *value),
                IrInstr::ChanSend { value, .. }
                | IrInstr::MutexNew { value, .. }
                | IrInstr::AtomicNew { value, .. } => (None, *value),
                IrInstr::BuiltinCall { name, args, .. } => match (name.as_str(), args.as_slice()) {
                    ("list_insert", [list, _, value]) => (Some(*list), *value),
                    // A borrowed argument stays in the frame of the task.
                    ("async_frame_set", [task, _, value]) => {
                        let given = !matches!(self.kinds.get(value), Some(Kind::View(_)));
                        if !given || self.holds(*value) {
                            found.push(Store {
                                into: Some(*task),
                                value: *value,
                                given,
                            });
                        }
                        continue;
                    }
                    ("state_set", [_, value]) => (None, *value),
                    _ => continue,
                },
                IrInstr::Call { callee, args, .. } => {
                    let stored = self.d.keeps.get(callee).into_iter().flat_map(|k| &k.stored);
                    for (what, place) in stored {
                        if let Some(value) = args.get(*what) {
                            found.push(Store {
                                into: place.and_then(|p| args.get(p).copied()),
                                value: *value,
                                given: false,
                            });
                        }
                    }
                    continue;
                }
                _ => continue,
            };
            if self.holds(value) {
                found.push(Store {
                    into,
                    value,
                    given: self.needs(value),
                });
            }
        }
        for store in &mut found {
            store.into = store.into.filter(|into| !self.in_program_state(*into));
        }
        found
    }

    /// Whether the container `v` is, or is inside, a program state variable.
    fn in_program_state(&self, v: ValueId) -> bool {
        self.same_storage(v).iter().any(|v| {
            matches!(self.kinds.get(v), Some(Kind::Held(Root::State(_))))
                || matches!(self.defs.get(v), Some(IrInstr::BuiltinCall { name, .. })
                    if name == "state_get")
        })
    }

    /// Notes what is stored in each list, map, array, cell and task.
    pub(super) fn find_stored(&mut self) {
        for store in self.stores() {
            let Some(into) = store.into else { continue };
            for place in self.same_storage(into) {
                self.stored
                    .entry(place)
                    .or_default()
                    .push((store.value, store.given));
            }
        }
    }

    /// The values that may be the container `v` or have it inside them.
    fn same_storage(&self, v: ValueId) -> BTreeSet<ValueId> {
        let mut seen = BTreeSet::new();
        let mut todo = vec![v];
        while let Some(v) = todo.pop() {
            if !seen.insert(v) {
                continue;
            }
            match self.kinds.get(&v) {
                Some(Kind::View(of)) => todo.extend(of.iter().filter(|o| self.holds(**o))),
                Some(Kind::Part(of, _) | Kind::Element(of)) => todo.push(*of),
                Some(Kind::Held(Root::Cell(c))) => todo.push(*c),
                _ => {}
            }
        }
        seen
    }

    /// Everything that has to stay while `v` is in use.
    pub(super) fn held(&self, v: ValueId) -> Held {
        let mut held = Held::default();
        let mut seen = HashSet::new();
        // `true` for a value that was moved into the one looked at: it is
        // part of that now, but what it holds on to is not.
        let mut todo = vec![(v, false)];
        while let Some((v, moved_in)) = todo.pop() {
            if !seen.insert((v, moved_in)) {
                continue;
            }
            if let Some(stored) = self.stored.get(&v) {
                todo.extend(stored);
            }
            if self.is_cell(v) {
                let c = self.cell(v);
                if self.own_cell(c) {
                    held.roots.insert(Root::Cell(c));
                } else if let Some(IrInstr::CellNew { init, .. }) = self.defs.get(&c) {
                    todo.push((*init, false));
                } else if let Some(Kind::View(of)) = self.kinds.get(&c) {
                    todo.extend(of.iter().map(|v| (*v, false)));
                    self.note_param(c, &mut held);
                }
                continue;
            }
            match self.kinds.get(&v) {
                Some(Kind::Own) => {
                    if !moved_in {
                        held.roots.insert(Root::Value(v));
                    }
                    if let Some(instr) = self.defs.get(&v).filter(|_| self.holds(v)) {
                        let parts = self.passed_on(instr);
                        todo.extend(parts.iter().filter(|p| self.holds(**p)).map(|p| (*p, true)));
                    }
                }
                Some(Kind::Part(of, _) | Kind::Element(of)) => todo.push((*of, moved_in)),
                Some(Kind::Held(Root::Cell(c))) => todo.push((*c, moved_in)),
                Some(Kind::View(of)) => {
                    todo.extend(of.iter().map(|v| (*v, false)));
                    self.note_param(v, &mut held);
                }
                Some(Kind::Held(_)) | None => {}
            }
        }
        held
    }

    fn param(&self, v: ValueId) -> Option<usize> {
        self.f.blocks[0].params.iter().position(|p| p.id == v)
    }

    fn note_param(&self, v: ValueId, held: &mut Held) {
        held.params.extend(self.param(v));
    }

    fn keeps(&self) -> Keeps {
        let mut keeps = Keeps::default();
        for block in self.order.iter().map(|&b| &self.f.blocks[b]) {
            if let Some(IrInstr::Return { values }) = block.instrs.last() {
                for v in values.iter().filter(|v| self.holds(**v)) {
                    keeps.returned.extend(self.held(*v).params);
                }
            }
        }
        for store in self.stores() {
            let what = self.held(store.value).params;
            let places: Vec<Option<usize>> = match store.into {
                None => vec![None],
                Some(into) => self
                    .same_storage(into)
                    .into_iter()
                    .filter_map(|v| self.param(v))
                    .map(Some)
                    .collect(),
            };
            for place in places {
                let new = what.iter().filter(|w| Some(**w) != place);
                keeps.stored.extend(new.map(|w| (*w, place)));
            }
        }
        keeps
    }

    /// Refuses a closure or task that is put where it outlives a value of
    /// this function it holds on to, and a task that borrows a value though
    /// nothing waits for it to finish.
    pub(super) fn check_stores(&self) -> Result<(), PassError> {
        for store in self.stores() {
            let outlives = match store.into {
                None => true,
                Some(into) => self
                    .same_storage(into)
                    .into_iter()
                    .any(|v| self.param(v).is_some()),
            };
            if outlives && !self.held(store.value).roots.is_empty() {
                let what = self.holder(store.value);
                return Err(self.error(
                    "E0597",
                    format!(
                        "{what} is kept where it outlives a value it uses, which is dropped \
                         when the function returns"
                    ),
                    store.value,
                    "kept here".to_string(),
                    format!(
                        "give {what} only the parts it needs, or make the value where it is kept"
                    ),
                ));
            }
        }
        for instr in self.order.iter().flat_map(|&b| &self.f.blocks[b].instrs) {
            let IrInstr::Call {
                result: Some(task), ..
            } = instr
            else {
                continue;
            };
            if !matches!(self.ty(*task), Some(IrType::Task(_))) || self.is_used(*task) {
                continue;
            }
            let held = self.held(*task);
            if !held.roots.is_empty() || !held.params.is_empty() {
                return Err(self.error(
                    "E0597",
                    "nothing waits for this task, so it may still run when the value it borrows is dropped"
                        .to_string(),
                    *task,
                    "started here".to_string(),
                    "`await` the task, or give it the value itself instead of `&`".to_string(),
                ));
            }
        }
        Ok(())
    }

    /// Whether anything is done with `v`, other than giving it a name.
    fn is_used(&self, v: ValueId) -> bool {
        let instrs = || self.order.iter().flat_map(|&b| &self.f.blocks[b].instrs);
        instrs().any(|instr| {
            instr.operands().contains(&v)
                && match instr {
                    IrInstr::Drop { .. } => false,
                    IrInstr::Move { result, .. } | IrInstr::Borrow { result, .. } => {
                        self.is_used(*result)
                    }
                    _ => true,
                }
        })
    }

    pub(super) fn holder(&self, v: ValueId) -> &'static str {
        match self.ty(v) {
            Some(IrType::Task(_)) => "this task",
            Some(IrType::Fn { .. }) => "this closure",
            _ => "a closure or task in this value",
        }
    }
}
