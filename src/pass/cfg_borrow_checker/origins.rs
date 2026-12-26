//! Reference flow before the compiler removes Borrow and Move markers.
//! Edges mean that the destination may contain a reference derived from the
//! source. A scalar load copies the payload and deliberately ends this path.
use super::{mutating_container_operand, outgoing_edges, place_name, resolve_root};
use crate::diagnostics::Diagnostic;
use crate::error::PassError;
use crate::ir::{
    function::IrFunction, instr::IrInstr, module::IrModule, types::IrType, value::ValueId,
};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

#[derive(Default)]
pub(super) struct Flow {
    pub(super) edges: HashMap<ValueId, Vec<ValueId>>,
    locals: BTreeSet<ValueId>,
    // A returned mutable reference temporarily suspends use of its parent.
    pub(super) reborrows: HashMap<ValueId, Vec<ValueId>>,
    mutating_closures: BTreeSet<ValueId>,
    writes: HashSet<ValueId>,
    returns: HashSet<ValueId>,
    escapes: HashSet<ValueId>,
}

#[derive(Default, PartialEq, Eq)]
pub(super) struct Summary {
    returned: BTreeSet<usize>,
    written: BTreeSet<usize>,
    escaped: BTreeSet<usize>,
}

pub(super) type Summaries = HashMap<String, Summary>;

pub(super) fn written_arguments<'a>(
    summaries: &'a Summaries,
    callee: &str,
    args: &'a [ValueId],
    implicit_params: usize,
) -> impl Iterator<Item = ValueId> + 'a {
    summaries
        .get(callee)
        .into_iter()
        .flat_map(|s| &s.written)
        .filter_map(move |&i| args.get(i.checked_sub(implicit_params)?).copied())
}

fn reference(ty: Option<&IrType>) -> bool {
    matches!(ty, Some(IrType::MutRef(_) | IrType::Slice { .. }))
}

// Copy records can contain immutable slices. Only end provenance when the
// entire copied value is plain data, including any nested records.
fn plain_copy(ty: &IrType, module: &IrModule) -> bool {
    match ty {
        IrType::Scalar(_) | IrType::ConstInt(_) => true,
        IrType::Struct { name, fields } => {
            module.copy_structs.contains(name)
                && fields.walk().all(|(_, ty)| plain_copy(ty, module))
        }
        IrType::Tuple(fields) => fields.iter().all(|ty| plain_copy(ty, module)),
        IrType::Array { elem, .. } => plain_copy(elem, module),
        // A choice whose variants carry nothing is a plain tag (Copy, as in
        // `is_copy_type_with_defs`): reading one out of a borrow, or building
        // a variant around it, does not carry the borrow along.
        IrType::Enum { name, .. } => module
            .enum_defs
            .get(name)
            .is_some_and(|(_, fields)| fields.iter().all(|fs| fs.is_empty())),
        _ => false,
    }
}

fn may_alias(ty: Option<&IrType>, module: &IrModule) -> bool {
    if ty.is_some_and(|ty| plain_copy(ty, module)) {
        return false;
    }
    matches!(
        ty,
        Some(
            IrType::MutRef(_)
                | IrType::Slice { .. }
                | IrType::Fn { .. }
                | IrType::Struct { .. }
                | IrType::Tuple(_)
                | IrType::Enum { .. }
                | IrType::List(_)
                | IrType::Map(_, _)
                | IrType::Option(_)
                | IrType::ResultType(_, _)
                | IrType::Array { .. }
                | IrType::TraitObject { .. }
                | IrType::Tensor { .. }
        )
    )
}

fn escaping_values(instr: &IrInstr, func: &IrFunction, summaries: &Summaries) -> Vec<ValueId> {
    use IrInstr::*;
    match instr {
        Spawn { args, .. } | TaskGroupSpawn { args, .. } => args.to_vec(),
        ChanSend { value, .. }
        | AtomicStore { value, .. }
        | AtomicNew { value, .. }
        | MutexNew { value, .. }
        | ListPush { value, .. }
        | ListSet { value, .. }
        | MapSet { value, .. }
        | ArrayStore { value, .. } => vec![*value],
        Call {
            callee,
            result,
            args,
            ..
        } => {
            if result.is_some_and(|id| matches!(func.value_type(id), Some(IrType::Task(_)))) {
                return args.to_vec();
            }
            summaries
                .get(callee)
                .into_iter()
                .flat_map(|s| &s.escaped)
                .filter_map(|&i| args.get(i).copied())
                .collect()
        }
        _ => Vec::new(),
    }
}

/// The values that a pass of the `par for` with the body `body` may write to
/// because no other pass uses them, where these are the capture at `position`
/// or parts of it: `out[i] = ..` for the loop's own `i`.
pub(super) fn own_parts(body: &IrFunction, position: usize) -> HashSet<ValueId> {
    let param = body.blocks.first().and_then(|b| b.params.get(position));
    let Some(param) = param.map(|p| p.id) else {
        return HashSet::new();
    };
    match body.value_type(param) {
        Some(IrType::List(elem)) => own_elements(body, param, elem),
        _ if partitioned_tensor(body, position) => HashSet::from([param]),
        _ => HashSet::new(),
    }
}

/// `own_parts` of the list `list`: numbers, which are written in place, or
/// rows of them. Every use in `body` has to be of the pass's own element.
fn own_elements(body: &IrFunction, list: ValueId, elem: &IrType) -> HashSet<ValueId> {
    use IrInstr::*;
    let row_of_numbers = matches!(elem, IrType::List(e) if matches!(**e, IrType::Scalar(_)));
    if !row_of_numbers && !matches!(elem, IrType::Scalar(_)) {
        return HashSet::new();
    }
    let own = body.blocks[0].params[0].id;
    let instrs = || body.blocks.iter().flat_map(|b| &b.instrs);
    let mut rows = HashSet::new();
    for instr in instrs() {
        match instr {
            ListGet {
                list: l,
                index,
                result,
                ..
            } if *l == list && *index == own => {
                if row_of_numbers {
                    rows.insert(*result);
                }
            }
            ListSet {
                list: l,
                index,
                value,
            } if *l == list && *index == own && *value != list && !row_of_numbers => {}
            ListLen { list: l, .. } if *l == list => {}
            Retain { .. } | Release { .. } => {}
            _ if instr.operands().contains(&list) => return HashSet::new(),
            _ => {}
        }
    }
    let kept = |row: &ValueId| {
        instrs().all(|instr| match instr {
            ListGet { list, index, .. } | ListSet { list, index, .. } if list == row => {
                index != row
            }
            ListLen { .. } | Retain { .. } | Release { .. } => true,
            _ => !instr.operands().contains(row),
        }) && !body
            .blocks
            .iter()
            .any(|b| outgoing_edges(b).iter().any(|(_, args)| args.contains(row)))
    };
    if !rows.iter().all(kept) {
        return HashSet::new();
    }
    rows.insert(list);
    rows
}

/// Different iterations own different rows (or different flat elements).
/// Require every access to this capture to use the same rank and the exact
/// induction value in the first dimension. Reject indirect/whole-tensor uses.
fn partitioned_tensor(body: &IrFunction, position: usize) -> bool {
    use IrInstr::*;
    let Some(entry) = body.blocks.first() else {
        return false;
    };
    let Some(param) = entry.params.get(position) else {
        return false;
    };
    let index = entry.params[0].id;
    let mut rank = None;
    for instr in body.blocks.iter().flat_map(|b| &b.instrs) {
        match instr {
            Load {
                tensor, indices, ..
            }
            | Store {
                tensor, indices, ..
            } if *tensor == param.id => {
                if indices.first() != Some(&index)
                    || *rank.get_or_insert(indices.len()) != indices.len()
                {
                    return false;
                }
            }
            _ if instr.operands().contains(&param.id) => return false,
            _ => {}
        }
    }
    rank.is_some()
}

impl Flow {
    pub(super) fn link(&mut self, source: ValueId, dest: ValueId) {
        self.edges.entry(source).or_default().push(dest);
    }

    pub(super) fn build(func: &IrFunction, summaries: &Summaries, module: &IrModule) -> Self {
        use IrInstr::*;
        let mut flow = Self::default();
        for block in &func.blocks {
            for instr in &block.instrs {
                if let Some(target) = mutating_container_operand(instr) {
                    if !matches!(instr, AtomicAdd { .. } | AtomicStore { .. }) {
                        flow.writes.insert(target);
                    }
                }
                flow.escapes.extend(escaping_values(instr, func, summaries));
                match instr {
                    CellNew { result, .. } => {
                        flow.locals.insert(*result);
                    }
                    Borrow { place, result, .. } | Move { place, result } => {
                        flow.link(*place, *result)
                    }
                    CellLoad { cell, result, .. } if reference(func.value_type(*result)) => {
                        flow.link(*cell, *result)
                    }
                    MakeClosure {
                        result,
                        captures,
                        fn_name,
                        ..
                    } => {
                        if summaries
                            .get(fn_name)
                            .is_some_and(|info| info.written.iter().any(|&i| i < captures.len()))
                        {
                            flow.mutating_closures.insert(*result);
                        }
                        for &value in captures {
                            flow.link(value, *result);
                        }
                    }
                    MakeStruct { result, fields, .. }
                    | MakeVariant { result, fields, .. }
                    | MakeTuple {
                        result,
                        elements: fields,
                        ..
                    } => {
                        for &value in fields {
                            flow.link(value, *result);
                        }
                    }
                    MakeTraitObject { value, result, .. }
                    | MakeSome { value, result, .. }
                    | MakeOk { value, result, .. }
                    | MakeErr { value, result, .. } => flow.link(*value, *result),
                    GetField { base, result, .. }
                    | GetElement { base, result, .. }
                    | ExtractVariantField {
                        operand: base,
                        result,
                        ..
                    }
                    | OptionUnwrap {
                        operand: base,
                        result,
                        ..
                    }
                    | ResultUnwrap {
                        operand: base,
                        result,
                        ..
                    }
                    | ResultUnwrapErr {
                        operand: base,
                        result,
                        ..
                    }
                    | ListGet {
                        list: base, result, ..
                    }
                    | MapGet {
                        map: base, result, ..
                    }
                    | ArrayLoad {
                        array: base,
                        result,
                        ..
                    } if may_alias(func.value_type(*result), module) => flow.link(*base, *result),
                    ParFor { body_fn, args, .. } => {
                        flow.writes
                            .extend(written_arguments(summaries, body_fn, args, 1));
                    }
                    Call {
                        callee,
                        args,
                        result,
                        ..
                    } => {
                        flow.writes
                            .extend(written_arguments(summaries, callee, args, 0));
                        if let Some(info) = summaries.get(callee) {
                            if let Some(dest) =
                                result.filter(|id| may_alias(func.value_type(*id), module))
                            {
                                for &i in &info.returned {
                                    if let Some(&arg) = args.get(i) {
                                        flow.link(arg, dest);
                                        if matches!(func.value_type(dest), Some(IrType::MutRef(_)))
                                            && matches!(
                                                func.value_type(arg),
                                                Some(IrType::MutRef(_))
                                            )
                                        {
                                            flow.reborrows.entry(dest).or_default().push(arg);
                                        }
                                    }
                                }
                            }
                        }
                    }
                    CallClosure {
                        result: Some(dest),
                        closure,
                        args,
                        ..
                    } if reference(func.value_type(*dest)) => {
                        flow.link(*closure, *dest);
                        for &arg in args {
                            flow.link(arg, *dest);
                        }
                    }
                    Return { values } => flow.returns.extend(values),
                    _ => {}
                }
            }
            for (id, args) in outgoing_edges(block) {
                if let Some(succ) = func.block(id) {
                    for (param, &arg) in succ.params.iter().zip(args) {
                        flow.link(arg, param.id);
                    }
                }
            }
        }
        flow
    }

    pub(super) fn propagate<T: Copy + Ord>(
        &self,
        seeds: impl IntoIterator<Item = (ValueId, T)>,
    ) -> HashMap<ValueId, BTreeSet<T>> {
        let mut result = HashMap::<_, BTreeSet<_>>::new();
        let mut work: VecDeque<_> = seeds.into_iter().collect();
        while let Some((value, origin)) = work.pop_front() {
            if result.entry(value).or_default().insert(origin) {
                if let Some(next) = self.edges.get(&value) {
                    work.extend(next.iter().map(|&v| (v, origin)));
                }
            }
        }
        result
    }

    fn summary(&self, func: &IrFunction, module: &IrModule) -> Summary {
        let Some(entry) = func.blocks.first() else {
            return Summary::default();
        };
        let sources = self.propagate(
            entry
                .params
                .iter()
                .enumerate()
                .filter(|(_, p)| may_alias(func.value_type(p.id), module))
                .map(|(i, p)| (p.id, i)),
        );
        let incoming = |ids: &HashSet<ValueId>| {
            ids.iter()
                .filter_map(|v| sources.get(v))
                .flatten()
                .copied()
                .collect()
        };
        Summary {
            returned: incoming(&self.returns),
            written: incoming(&self.writes),
            escaped: incoming(&self.escapes),
        }
    }

    pub(super) fn check(
        &self,
        func: &IrFunction,
        summaries: &Summaries,
        module: &IrModule,
    ) -> Result<(), PassError> {
        use IrInstr::*;
        let Some(entry) = func.blocks.first() else {
            return Ok(());
        };
        let mutating_closures = self.propagate(self.mutating_closures.iter().map(|&v| (v, v)));
        let roots = self.propagate(
            self.locals
                .iter()
                .copied()
                .chain(
                    entry
                        .params
                        .iter()
                        .map(|p| p.id)
                        .filter(|&id| reference(func.value_type(id))),
                )
                .map(|id| (id, id)),
        );
        for block in &func.blocks {
            for (ii, instr) in block.instrs.iter().enumerate() {
                let error = |code, message: String, help: &str| {
                    let mut diag = Diagnostic::error(message).with_help(help);
                    if let Some(start) = func
                        .get_instr_span(block.id.0, ii)
                        .or_else(|| func.debug_span(block.id.0, ii))
                    {
                        diag = diag.with_primary_span(start, start + 1, None);
                    }
                    PassError::rich(code, diag)
                };
                if let Return { values } = instr {
                    // Mixed shared/mutable branches can pass a cell into
                    // a scalar join. Marker erasure loads the payload there.
                    if let Some(local) = values
                        .iter()
                        .filter(|&&id| may_alias(func.value_type(id), module))
                        .filter_map(|v| roots.get(v))
                        .flatten()
                        .find(|v| self.locals.contains(v))
                    {
                        let name = place_name(func, resolve_root(func, *local));
                        return Err(error(
                            "E0515",
                            format!("cannot return a reference to local storage `{name}`"),
                            "return an owned value or a reference supplied by the caller",
                        ));
                    }
                }
                if let MakeStruct {
                    result_ty: IrType::Struct { fields, .. },
                    ..
                } = instr
                {
                    if fields.iter().any(|(_, ty)| matches!(ty, IrType::MutRef(_))) {
                        return Err(error(
                            "E0515",
                            "a record cannot store a mutable reference without a lifetime".into(),
                            "store an owned field and borrow it during the operation",
                        ));
                    }
                }
                if let ParFor { body_fn, args, .. } = instr {
                    for (i, &arg) in args.iter().enumerate() {
                        if roots.contains_key(&arg)
                            || mutating_closures.contains_key(&arg)
                            || (summaries
                                .get(body_fn)
                                .is_some_and(|s| s.written.contains(&(i + 1)))
                                && (args.iter().filter(|&&a| a == arg).count() > 1
                                    || !module
                                        .function_by_name(body_fn)
                                        .is_some_and(|body| !own_parts(body, i + 1).is_empty())))
                        {
                            let name = place_name(func, resolve_root(func, arg));
                            return Err(error(
                                "E0108",
                                format!("parallel iterations may alias captured storage `{name}`"),
                                "keep mutable values local to each iteration or use a synchronized handle",
                            ));
                        }
                    }
                }
                if let Call { args, .. } | CallClosure { args, .. } | DynCall { args, .. } = instr {
                    for (i, &arg) in args.iter().enumerate().skip(1) {
                        if !reference(func.value_type(arg)) {
                            continue;
                        }
                        for &prior in &args[..i] {
                            if !reference(func.value_type(prior)) {
                                continue;
                            }
                            if !matches!(
                                func.value_type(prior),
                                Some(IrType::MutRef(_) | IrType::Slice { is_mut: true, .. })
                            ) && !matches!(
                                func.value_type(arg),
                                Some(IrType::MutRef(_) | IrType::Slice { is_mut: true, .. })
                            ) {
                                continue;
                            }
                            if prior == arg
                                || roots
                                    .get(&prior)
                                    .zip(roots.get(&arg))
                                    .is_some_and(|(a, b)| !a.is_disjoint(b))
                            {
                                let name = place_name(func, resolve_root(func, arg));
                                return Err(error(
                                    "E0382",
                                    format!("cannot pass overlapping mutable references in the same call (`{name}`)"),
                                    "pass disjoint references or split the call",
                                ));
                            }
                        }
                    }
                }
                if !roots.is_empty() && !self.escapes.is_empty() {
                    if let Some(origin) = escaping_values(instr, func, summaries)
                        .iter()
                        .filter(|&&id| may_alias(func.value_type(id), module))
                        .filter_map(|v| roots.get(v))
                        .flatten()
                        .next()
                    {
                        let name = place_name(func, resolve_root(func, *origin));
                        return Err(error(
                            "E0373",
                            format!("borrowed storage `{name}` may outlive its owner"),
                            "transfer an owned value or use a synchronized handle",
                        ));
                    }
                }
            }
        }
        Ok(())
    }
}

// A recursive call may forward a reference through any number of helpers.
// Each set only grows, with at most three facts per parameter.
pub(super) fn summaries(module: &IrModule) -> Summaries {
    let mut result = Summaries::new();
    loop {
        let mut changed = false;
        for func in &module.functions {
            if !func.params.iter().any(|p| may_alias(Some(&p.ty), module)) {
                continue;
            }
            let next = Flow::build(func, &result, module).summary(func, module);
            if result.get(&func.name) != Some(&next) {
                result.insert(func.name.clone(), next);
                changed = true;
            }
        }
        if !changed {
            return result;
        }
    }
}
