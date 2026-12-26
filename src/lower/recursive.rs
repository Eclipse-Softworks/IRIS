//! Records that contain themselves: `record Node { kids: list<Node> }`.
//!
//! A record type holds the types of its fields, so such a type would hold
//! itself without end. Within definitions, a record that contains itself is
//! written with [`Fields::Shared`] instead: a link to the one list of its
//! fields, filled when the definitions are complete.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use crate::diagnostics::Diagnostic;
use crate::error::LowerError;
use crate::ir::module::IrModule;
use crate::ir::types::{Fields, IrType, SharedFields};
use crate::parser::ast::AstStructDef;

type FieldList = Vec<(String, IrType)>;

/// How many instances of a generic record may be in each other
/// (`Tree<Tree<..>>`) before they are taken to be endless.
pub(super) const DEEPEST_INSTANCE: usize = 16;

thread_local! {
    /// The shared fields of this module's records, by record name.
    static SHARED: RefCell<HashMap<String, SharedFields>> = RefCell::new(HashMap::new());
    /// The generic records whose fields are being worked out, by instance.
    static OPEN: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    /// An instance found past [`DEEPEST_INSTANCE`].
    static ENDLESS: RefCell<Option<String>> = const { RefCell::new(None) };
}

pub(super) fn clear() {
    SHARED.with(|s| s.borrow_mut().clear());
    OPEN.with(|o| o.borrow_mut().clear());
    ENDLESS.with(|e| e.borrow_mut().take());
}

fn shared(name: &str) -> SharedFields {
    SHARED.with(|s| s.borrow_mut().entry(name.to_string()).or_default().clone())
}

/// The types inside `ty`, records' fields aside.
pub(super) fn parts_mut(ty: &mut IrType) -> Vec<&mut IrType> {
    match ty {
        IrType::List(t)
        | IrType::Option(t)
        | IrType::Chan(t)
        | IrType::Task(t)
        | IrType::Atomic(t)
        | IrType::Mutex(t)
        | IrType::Grad(t)
        | IrType::Sparse(t)
        | IrType::WeakRef(t)
        | IrType::MutRef(t)
        | IrType::Array { elem: t, .. }
        | IrType::Slice { elem: t, .. } => vec![t],
        IrType::Map(a, b) | IrType::ResultType(a, b) => vec![a, b],
        IrType::Tuple(ts) | IrType::HktApp { args: ts, .. } => ts.iter_mut().collect(),
        IrType::Fn { params, ret } => {
            let mut parts: Vec<&mut IrType> = params.iter_mut().collect();
            parts.push(ret);
            parts
        }
        _ => Vec::new(),
    }
}

/// The records `ty` names. With `held`, only those every value of `ty` has
/// in it: not what an option, a list, a map or a function may lack.
fn records_in(ty: &IrType, held: bool, found: &mut HashSet<String>) {
    let mut each = |ts: &mut dyn Iterator<Item = &IrType>| {
        for t in ts {
            records_in(t, held, found);
        }
    };
    match ty {
        IrType::Struct { name, fields } => {
            each(&mut fields.walk().map(|(_, t)| t));
            found.insert(name.clone());
        }
        IrType::Tuple(ts) => each(&mut ts.iter()),
        IrType::Array { elem, len } if *len > 0 => each(&mut std::iter::once(&**elem)),
        IrType::Mutex(t) | IrType::Atomic(t) | IrType::Grad(t) => each(&mut std::iter::once(&**t)),
        _ if held => {}
        IrType::List(t)
        | IrType::Option(t)
        | IrType::Chan(t)
        | IrType::Task(t)
        | IrType::Sparse(t)
        | IrType::WeakRef(t)
        | IrType::MutRef(t)
        | IrType::Array { elem: t, .. }
        | IrType::Slice { elem: t, .. } => each(&mut std::iter::once(&**t)),
        IrType::Map(a, b) | IrType::ResultType(a, b) => each(&mut [&**a, &**b].into_iter()),
        IrType::HktApp { args, .. } => each(&mut args.iter()),
        IrType::Fn { params, ret } => {
            each(&mut params.iter().chain(std::iter::once(&**ret)));
        }
        _ => {}
    }
}

/// The records that contain themselves, by way of others or not.
fn containing_themselves(module: &IrModule, held: bool) -> HashSet<String> {
    let uses: HashMap<&String, HashSet<String>> = (module.struct_defs.iter())
        .map(|(name, fields)| {
            let mut found = HashSet::new();
            for (_, ty) in fields {
                records_in(ty, held, &mut found);
            }
            (name, found)
        })
        .collect();
    let reaches_itself = |name: &String| {
        let mut seen: HashSet<&String> = HashSet::new();
        let mut next: Vec<&String> = uses[name].iter().collect();
        while let Some(at) = next.pop() {
            if at == name {
                return true;
            }
            if seen.insert(at) {
                next.extend(uses.get(at).into_iter().flatten());
            }
        }
        false
    };
    let names = module.struct_defs.keys();
    names.filter(|n| reaches_itself(n)).cloned().collect()
}

/// Writes out the fields of every record named in a record's fields, which
/// may have been declared after it, with links for those that contain
/// themselves.
pub(super) fn fill_definitions(
    module: &mut IrModule,
    declared: &[AstStructDef],
) -> Result<(), LowerError> {
    fn fill(ty: &mut IrType, module: &IrModule, linked: &HashSet<String>) {
        if let IrType::Struct { name, fields } = ty {
            if linked.contains(name) {
                *fields = Fields::Shared(shared(name));
            } else {
                if fields.is_empty() {
                    if let Some(known) = module.struct_def(name) {
                        *fields = known.clone().into();
                    }
                }
                if let Fields::Held(fields) = fields {
                    for (_, ty) in std::sync::Arc::make_mut(fields) {
                        fill(ty, module, linked);
                    }
                }
            }
        }
        for part in parts_mut(ty) {
            fill(part, module, linked);
        }
    }
    let endless = containing_themselves(module, true);
    let of_instance = |s: &&AstStructDef| {
        let instance = format!("{}__", s.name.name);
        !s.type_params.is_empty() && endless.iter().any(|n| n.starts_with(&instance))
    };
    let plain = declared.iter().find(|s| endless.contains(&s.name.name));
    if let Some(s) = plain.or_else(|| declared.iter().find(of_instance)) {
        return Err(holds_itself(s));
    }
    clear();
    let linked = containing_themselves(module, false);
    let mut filled = module.struct_defs.clone();
    for (_, ty) in filled.values_mut().flatten() {
        fill(ty, module, &linked);
    }
    module.struct_defs = filled;
    Ok(())
}

/// Sets what the links of [`fill_definitions`] lead to, once nothing in the
/// definitions changes any more.
pub(super) fn link_definitions(module: &IrModule) {
    let links = SHARED.with(|s| s.borrow().clone());
    for (name, link) in links {
        if let Some(fields) = module.struct_def(&name) {
            let _ = link.set(fields.clone());
        }
    }
}

/// The fields of `instance`, a generic record with its type arguments, as
/// `work_out` finds them; a link where they contain `instance` again.
pub(super) fn instance_fields(
    instance: &str,
    work_out: impl FnOnce() -> Option<FieldList>,
) -> Option<Fields> {
    let known = SHARED.with(|s| s.borrow().get(instance).cloned());
    if known.as_ref().is_some_and(|link| link.get().is_some()) {
        return known.map(Fields::Shared);
    }
    let (again, deep) = OPEN.with(|o| {
        let open = o.borrow();
        (open.iter().any(|n| n == instance), open.len())
    });
    if deep > DEEPEST_INSTANCE {
        ENDLESS.with(|e| *e.borrow_mut() = Some(instance.to_string()));
    }
    if again || deep > DEEPEST_INSTANCE {
        return Some(Fields::Shared(shared(instance)));
    }
    OPEN.with(|o| o.borrow_mut().push(instance.to_string()));
    let fields = work_out();
    OPEN.with(|o| o.borrow_mut().pop());
    let fields = fields?;
    if let Some(link) = SHARED.with(|s| s.borrow().get(instance).cloned()) {
        let _ = link.set(fields.clone());
    }
    Some(fields.into())
}

/// An error if [`instance_fields`] met instances without end.
pub(super) fn ended(declared: &[AstStructDef]) -> Result<(), LowerError> {
    let Some(instance) = ENDLESS.with(|e| e.borrow_mut().take()) else {
        return Ok(());
    };
    let of = |s: &&AstStructDef| instance.starts_with(&format!("{}__", s.name.name));
    declared.iter().find(of).map_or(Ok(()), |s| Err(endless(s)))
}

/// E0131: every value of the record would need another one inside it.
fn holds_itself(s: &AstStructDef) -> LowerError {
    let name = short(s);
    never_made(
        s,
        format!("record `{name}` holds another `{name}` in every value, so none can be made"),
        format!("let it be absent: `option<{name}>`, or `list<{name}>` for any number of them"),
    )
}

/// E0131: `record N[T] { kids: list<N<list<T>>> }` needs `N<list<T>>`, which
/// needs `N<list<list<T>>>`, and so on.
pub(super) fn endless(s: &AstStructDef) -> LowerError {
    let name = short(s);
    never_made(
        s,
        format!("record `{name}` contains itself with other type arguments each time, which takes endlessly many types"),
        format!("use `{name}` with its own type parameters inside `{name}`"),
    )
}

fn short(s: &AstStructDef) -> &str {
    s.name.name.rsplit("__").next().unwrap_or(&s.name.name)
}

fn never_made(s: &AstStructDef, message: String, help: String) -> LowerError {
    let found = Diagnostic::error(message)
        .with_code("E0131")
        .with_primary_span(s.name.span.start.0, s.name.span.end.0, None)
        .with_help(help);
    LowerError::rich("E0131", found)
}
