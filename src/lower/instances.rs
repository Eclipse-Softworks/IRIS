//! Methods of an impl for a generic type: `impl[T] Show for list<T>`,
//! `impl[T] Shape for Box<T>`, `impl Box[T]`.
//!
//! Such a method is made once for each type it is called on, as a generic
//! function is. It was compiled once for all of them, `T` standing for an
//! empty record: native code did not build where a value of type `T` was
//! copied, a `Box<i64>` had no method at all, and as a `dyn Shape` it crashed.
//!
//! A call needs only the name and the signature of its instance. The body is
//! lowered after the program's functions, when the module can take it.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

use super::generics::{extract_from_ast_type, mangle_param_list, split_generic_param_names};
use super::types::{resolve_ast_type_with_subs, substitute_ast_type};
use super::{is_shared_ref_ast_ty, CURRENT_METHOD_ASTS, CURRENT_SHARED_REF_PARAMS, DYN_UNCALLABLE};
use crate::error::LowerError;
use crate::ir::module::IrModule;
use crate::ir::types::IrType;
use crate::parser::ast::{AstFunction, AstGenericParam, AstImplDef, AstType};

/// An impl for a generic type.
pub(super) struct GenericImpl {
    /// Empty for one of the type's own, `impl Box[T]`.
    pub(super) trait_name: String,
    pub(super) params: Vec<AstGenericParam>,
    pub(super) target: AstType,
    /// Each method's own name and its declaration, which has the full name
    /// and the type of `self`.
    pub(super) methods: Vec<(String, AstFunction)>,
}

/// An instance to lower.
pub(super) struct Wanted {
    pub(super) function: AstFunction,
    pub(super) subs: HashMap<String, IrType>,
    pub(super) trait_name: String,
    /// The record or choice it is a method of, by its name in the module.
    pub(super) concrete: Option<String>,
    pub(super) method: String,
}

/// The types of a method's parameters, and of its result.
pub(super) type Signature = (Vec<IrType>, IrType);

thread_local! {
    static IMPLS: RefCell<Vec<Rc<GenericImpl>>> = const { RefCell::new(Vec::new()) };
    static MADE: RefCell<HashMap<String, Signature>> = RefCell::new(HashMap::new());
    static WANTED: RefCell<Vec<Wanted>> = const { RefCell::new(Vec::new()) };
    /// Methods with type parameters of their own, each in an impl of its own.
    static GENERIC: RefCell<Vec<Rc<GenericImpl>>> = const { RefCell::new(Vec::new()) };
}

pub(super) fn clear() {
    IMPLS.with(|i| i.borrow_mut().clear());
    MADE.with(|m| m.borrow_mut().clear());
    WANTED.with(|w| w.borrow_mut().clear());
    GENERIC.with(|g| g.borrow_mut().clear());
}

/// Whether `method` of `imp` is a generic function, made for the types of its
/// arguments: it has type parameters of its own, or its impl has some and it
/// takes no receiver to know them by.
pub(super) fn is_generic_function(imp: &AstImplDef, method: &AstFunction) -> bool {
    let free = !matches!(method.params.first(), Some(p) if p.name.name == "self");
    imp.trait_name.is_empty()
        && (!method.type_params.is_empty() || free && !imp.generic_params.is_empty())
}

/// The methods of the program that are generic functions, `def map[U](self:
/// &Box<T>, f: |T| -> U) -> Box<U>` of `impl Box[T]`: the receiver is the
/// first parameter, and the parameters of the impl come before their own.
pub(super) fn generic_methods(impls: &[AstImplDef]) -> Vec<AstFunction> {
    let mut functions = Vec::new();
    for imp in impls.iter().filter(|i| i.trait_name.is_empty()) {
        let target = imp
            .target_ty
            .clone()
            .unwrap_or_else(|| AstType::Named(imp.type_name.clone(), imp.span));
        // `impl Box[str]` and `impl Box[i64]` can both have a `tag`.
        let of = match &imp.target_ty {
            Some(of) if imp.generic_params.is_empty() => written_as_name(of),
            _ => imp.type_name.clone(),
        };
        for method in imp.methods.iter().filter(|m| is_generic_function(imp, m)) {
            let mut function = method.clone();
            function.name.name = format!("{of}__{}", method.name.name);
            function.type_params = imp.generic_params.clone();
            function.type_params.extend(method.type_params.clone());
            let itself = ["Self", "self"].map(|name| (name.to_owned(), target.clone()));
            let itself = HashMap::from(itself);
            let types = function.params.iter_mut().map(|p| &mut p.ty);
            for ty in types.chain([&mut function.return_ty]) {
                *ty = substitute_ast_type(ty, &itself, &HashMap::new());
            }
            GENERIC.with(|g| {
                g.borrow_mut().push(Rc::new(GenericImpl {
                    trait_name: String::new(),
                    params: imp.generic_params.clone(),
                    target: target.clone(),
                    methods: vec![(method.name.name.clone(), function.clone())],
                }))
            });
            super::note_method_file(&function.name.name, &imp.file);
            CURRENT_METHOD_ASTS.with(|m| {
                let declared = AstFunction {
                    name: method.name.clone(),
                    ..function.clone()
                };
                m.borrow_mut().insert(function.name.name.clone(), declared);
            });
            functions.push(function);
        }
    }
    functions
}

fn written_as_name(ty: &AstType) -> String {
    let shown = crate::meta::ast_type_name(ty);
    let part = |c: char| {
        if c.is_alphanumeric() || c == '_' {
            c
        } else {
            '_'
        }
    };
    shown.chars().map(part).collect()
}

/// Whether a type of the program has a method `name` with type parameters of
/// its own.
pub(super) fn is_generic_method(name: &str) -> bool {
    GENERIC.with(|g| {
        let all = g.borrow();
        let mut names = all.iter().flat_map(|imp| &imp.methods);
        names.any(|(method, _)| method == name)
    })
}

/// The method `method` with type parameters of its own that `ty` has: its
/// full name, and whether it takes `self: &mut Self`.
pub(super) fn generic_method_of(
    ty: &IrType,
    method: &str,
    module: &IrModule,
) -> Option<(String, bool)> {
    let ty = match ty {
        IrType::MutRef(inner) => inner,
        _ => ty,
    };
    GENERIC.with(|g| {
        g.borrow().iter().find_map(|imp| {
            let (name, f) = imp.methods.first()?;
            let receiver = f.params.first().filter(|p| p.name.name == "self")?;
            if name != method || imp.fits(ty, module).is_none() {
                return None;
            }
            let changes = matches!(receiver.ty, AstType::RefMut(..));
            Some((f.name.name.clone(), changes))
        })
    })
}

pub(super) fn register(imp: GenericImpl) {
    IMPLS.with(|i| i.borrow_mut().push(Rc::new(imp)));
}

/// The instances asked for since the last call.
pub(super) fn take_wanted() -> Vec<Wanted> {
    WANTED.with(|w| std::mem::take(&mut *w.borrow_mut()))
}

impl GenericImpl {
    /// What its parameters stand for where it is for `ty`.
    fn fits(&self, ty: &IrType, module: &IrModule) -> Option<HashMap<String, IrType>> {
        let (types, hkts, consts) = split_generic_param_names(&self.params);
        let mut subs = HashMap::new();
        extract_from_ast_type(&self.target, ty, &types, &hkts, &consts, module, &mut subs);
        if types
            .iter()
            .chain(&hkts)
            .chain(&consts)
            .any(|p| !subs.contains_key(p))
        {
            return None;
        }
        let target = resolve_ast_type_with_subs(&self.target, &subs, module).ok()?;
        let same = match (named(&target), named(ty)) {
            (Some(a), Some(b)) => a == b,
            _ => target == *ty,
        };
        same.then(|| {
            subs.insert("Self".to_owned(), ty.clone());
            subs.insert("self".to_owned(), ty.clone());
            subs
        })
    }
}

fn named(ty: &IrType) -> Option<&str> {
    match ty {
        IrType::Struct { name, .. } | IrType::Enum { name, .. } => Some(name),
        _ => None,
    }
}

fn impls() -> Vec<Rc<GenericImpl>> {
    IMPLS.with(|i| i.borrow().clone())
}

/// The method `method` of `ty` from a generic impl, of `of_trait` where that
/// is given: the full name of its declaration.
pub(super) fn method_of(
    of_trait: Option<&str>,
    ty: &IrType,
    method: &str,
    module: &IrModule,
) -> Option<String> {
    impls().iter().find_map(|imp| {
        if of_trait.is_some_and(|t| t != imp.trait_name) {
            return None;
        }
        let (_, f) = imp.methods.iter().find(|(name, _)| name == method)?;
        imp.fits(ty, module).map(|_| f.name.name.clone())
    })
}

/// Whether an impl gives instances of the generic record `record`, or some of
/// them, the trait `of_trait`.
pub(super) fn is_for(of_trait: &str, record: &str, module: &IrModule) -> bool {
    impls().iter().any(|imp| {
        let target = match &imp.target {
            AstType::Generic { name, .. } => super::resolve_brought_name(name, module),
            _ => return false,
        };
        imp.trait_name == of_trait && target == record
    })
}

fn signature(
    f: &AstFunction,
    subs: &HashMap<String, IrType>,
    module: &IrModule,
) -> Result<Signature, LowerError> {
    let params = f
        .params
        .iter()
        .map(|p| resolve_ast_type_with_subs(&p.ty, subs, module))
        .collect::<Result<_, _>>()?;
    let ret = resolve_ast_type_with_subs(&f.return_ty, subs, module)?;
    Ok(match f.is_async {
        true => (params, IrType::Task(Box::new(ret))),
        false => (params, ret),
    })
}

/// The signature the method declared as `full` has for `ty`; `None` where
/// `full` is not a method of a generic impl.
pub(super) fn signature_for(full: &str, ty: &IrType, module: &IrModule) -> Option<Signature> {
    let imp = impls()
        .into_iter()
        .find(|i| i.methods.iter().any(|(_, f)| f.name.name == full))?;
    let (_, f) = imp.methods.iter().find(|(_, f)| f.name.name == full)?;
    signature(f, &imp.fits(ty, module)?, module).ok()
}

/// The name of the method declared as `full` for a `ty`: `full` itself, or
/// that of its instance, which is made if it has not been.
pub(super) fn instance(full: &str, ty: &IrType, module: &IrModule) -> Result<String, LowerError> {
    let impls = impls();
    let found = impls.iter().find_map(|imp| {
        let method = imp.methods.iter().find(|(_, f)| f.name.name == full)?;
        Some((imp, method))
    });
    let Some((imp, (method, f))) = found else {
        return Ok(full.to_owned());
    };
    let Some(subs) = imp.fits(ty, module) else {
        return Ok(full.to_owned());
    };
    let name = format!("{full}__{}", mangle_param_list(&imp.params, &subs));
    if MADE.with(|m| m.borrow().contains_key(&name)) {
        return Ok(name);
    }
    let made = signature(f, &subs, module)?;
    MADE.with(|m| m.borrow_mut().insert(name.clone(), made));
    CURRENT_SHARED_REF_PARAMS.with(|m| {
        let shared = f.params.iter().map(|p| is_shared_ref_ast_ty(&p.ty));
        m.borrow_mut().insert(name.clone(), shared.collect());
    });
    let mut function = f.clone();
    function.name.name.clone_from(&name);
    WANTED.with(|w| {
        w.borrow_mut().push(Wanted {
            function,
            subs,
            trait_name: imp.trait_name.clone(),
            concrete: named(ty).map(str::to_owned),
            method: method.clone(),
        })
    });
    Ok(name)
}

/// The signature of the instance `name`.
pub(super) fn signature_of(name: &str) -> Option<Signature> {
    MADE.with(|m| m.borrow().get(name).cloned())
}

/// Whether a generic impl gives `ty` the trait `name`, whose methods are then
/// made for it: a trait object can call any of them.
pub(super) fn implement(name: &str, ty: &IrType, module: &IrModule) -> Result<bool, LowerError> {
    let impls = impls();
    let imp = impls
        .iter()
        .find(|i| i.trait_name == name && i.fits(ty, module).is_some());
    let Some(imp) = imp else {
        return Ok(false);
    };
    for (method, f) in &imp.methods {
        let key = (name.to_owned(), method.clone());
        if !DYN_UNCALLABLE.with(|d| d.borrow().contains(&key)) {
            instance(&f.name.name, ty, module)?;
        }
    }
    Ok(true)
}

/// Whether a generic type of the program implements `Drop`.
pub(super) fn any_destructor() -> bool {
    IMPLS.with(|i| i.borrow().iter().any(|i| i.trait_name == "Drop"))
}

/// Makes the `drop` of each record in `module` and `functions` that a generic
/// impl gives one.
pub(super) fn want_destructors<'f>(
    functions: impl Iterator<Item = &'f crate::ir::function::IrFunction>,
    module: &IrModule,
) -> Result<(), LowerError> {
    if !any_destructor() {
        return Ok(());
    }
    let mut records = BTreeMap::new();
    for (_, ty) in module.struct_defs.values().flatten() {
        records_in(ty, &mut records);
    }
    for f in functions {
        let types = f.value_types.values().chain(f.params.iter().map(|p| &p.ty));
        for ty in types.chain([&f.return_ty]) {
            records_in(ty, &mut records);
        }
    }
    for ty in records.values() {
        implement("Drop", ty, module)?;
    }
    Ok(())
}

/// The records that make up `ty`, by name.
fn records_in(ty: &IrType, out: &mut BTreeMap<String, IrType>) {
    match ty {
        IrType::Struct { name, fields } => {
            // A type that only names the record lists no fields.
            let known = out.get(name);
            let more = matches!(known, Some(IrType::Struct { fields: f, .. }) if f.is_empty())
                && !fields.is_empty();
            if known.is_none() || more {
                out.insert(name.clone(), ty.clone());
                fields.iter().for_each(|(_, t)| records_in(t, out));
            }
        }
        IrType::Array { elem, .. }
        | IrType::Slice { elem, .. }
        | IrType::Option(elem)
        | IrType::Chan(elem)
        | IrType::Task(elem)
        | IrType::Atomic(elem)
        | IrType::Mutex(elem)
        | IrType::Grad(elem)
        | IrType::Sparse(elem)
        | IrType::List(elem)
        | IrType::WeakRef(elem)
        | IrType::MutRef(elem) => records_in(elem, out),
        IrType::ResultType(a, b) | IrType::Map(a, b) => {
            records_in(a, out);
            records_in(b, out);
        }
        IrType::Tuple(parts) => parts.iter().for_each(|t| records_in(t, out)),
        IrType::Fn { params, ret } => {
            params.iter().for_each(|t| records_in(t, out));
            records_in(ret, out);
        }
        _ => {}
    }
}
