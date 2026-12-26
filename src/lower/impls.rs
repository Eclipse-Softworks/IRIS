//! `impl Trait for Type` against the trait: every method the trait asks for is
//! there, and takes and gives what the trait says. A call through `dyn Trait`
//! or a type parameter's bound is compiled from the trait's words alone, so an
//! impl that disagrees read its arguments as something else.

use std::collections::HashMap;

use crate::diagnostics::Diagnostic;
use crate::ir::module::IrModule;
use crate::ir::types::IrType;
use crate::lsp::ast_type_str;
use crate::parser::ast::{
    AstFunction, AstGenericParam, AstImplDef, AstTraitDef, AstTraitMethod, AstType,
};
use crate::parser::lexer::Span;

use super::types::{ast_type_mentions_assoc, type_name_to_ir_type};
use super::{hints, is_mut_ref_ast_ty, is_shared_ref_ast_ty, resolve_ast_type_with_subs};

/// The traits the compiler knows by name, declared or not, and their methods,
/// each with how many parameters it has.
const KNOWN: &[(&str, &[&str], usize)] = &[
    ("Add", &["add"], 2),
    ("Sub", &["sub"], 2),
    ("Mul", &["mul"], 2),
    ("Div", &["div"], 2),
    ("Rem", &["rem"], 2),
    ("Neg", &["neg"], 1),
    ("Eq", &["eq", "ne"], 2),
    ("Ord", &["lt", "le", "gt", "ge"], 2),
    ("Drop", &["drop"], 1),
    ("Clone", &["clone"], 1),
];

/// What is wrong with `imp`, one of the program's impls; `traits` are the
/// program's traits.
pub(super) fn judge(
    imp: &AstImplDef,
    traits: &[AstTraitDef],
    module: &IrModule,
) -> Vec<Diagnostic> {
    if imp.trait_name.is_empty() {
        return Vec::new();
    }
    let own = |full: &str| full.rsplit("__").next().unwrap_or(full).to_owned();
    let shown = format!("impl {} for {}", own(&imp.trait_name), written_target(imp));
    let Some(of) = traits.iter().find(|t| t.name.name == imp.trait_name) else {
        return known_trait(imp, &shown, traits);
    };
    let mut wrong = Vec::new();
    let subs = substitutions(imp, of, module);
    for asked in &of.methods {
        let method = imp.methods.iter().find(|m| m.name.name == asked.name.name);
        match method {
            Some(method) => {
                wrong.extend(disagreement(
                    asked,
                    method,
                    &shown,
                    &own(&of.name.name),
                    &subs,
                    module,
                ));
            }
            // One with a body in the trait was given to the impl already.
            None if asked.body.is_some() => {}
            None => wrong.push(
                Diagnostic::error(format!(
                    "`{shown}` has no method `{}`, which the trait asks for",
                    asked.name.name
                ))
                .with_code("E0108")
                .with_primary_span(imp.span.start.0, imp.span.end.0, None)
                .with_help(format!("add `{}`", signature(asked))),
            ),
        }
    }
    wrong
}

fn written_target(imp: &AstImplDef) -> String {
    match &imp.target_ty {
        Some(ty) => ast_type_str(ty),
        None => imp
            .type_name
            .rsplit("__")
            .next()
            .unwrap_or_default()
            .to_owned(),
    }
}

/// An impl of a trait the program does not declare: one the compiler knows,
/// or a mistake.
fn known_trait(imp: &AstImplDef, shown: &str, traits: &[AstTraitDef]) -> Vec<Diagnostic> {
    let at = |span: Span, message: String| {
        Diagnostic::error(message).with_primary_span(span.start.0, span.end.0, None)
    };
    let name = imp.trait_name.as_str();
    let Some((_, methods, arity)) = KNOWN.iter().find(|(known, ..)| *known == name) else {
        let declared = traits.iter().map(|t| t.name.name.as_str());
        let near = hints::closest(name, declared.chain(KNOWN.iter().map(|(known, ..)| *known)));
        let meant = near
            .map(|n| format!(" -- did you mean `{n}`?"))
            .unwrap_or_default();
        let message = format!("there is no trait `{name}`{meant}");
        return vec![at(imp.span, message).with_code("E0111")];
    };
    let own: Vec<&AstFunction> = imp
        .methods
        .iter()
        .filter(|m| methods.contains(&m.name.name.as_str()))
        .collect();
    if own.is_empty() {
        let asked: Vec<String> = methods.iter().map(|m| format!("`{m}`")).collect();
        let message = format!("`{shown}` does not define {}", asked.join(" or "));
        return vec![at(imp.span, message).with_code("E0108")];
    }
    own.iter()
        .filter(|m| m.params.len() != *arity)
        .map(|m| {
            let message = format!(
                "`{}` of `{shown}` takes {arity} parameter{}, `self` first, but this has {}",
                m.name.name,
                if *arity == 1 { "" } else { "s" },
                m.params.len()
            );
            at(m.name.span, message).with_code("E0109")
        })
        .collect()
}

/// What the names in the trait stand for in this impl. A name that stays
/// open agrees with every type.
fn substitutions(imp: &AstImplDef, of: &AstTraitDef, module: &IrModule) -> HashMap<String, IrType> {
    let name = |p: &AstGenericParam| match p {
        AstGenericParam::Type(name, ..)
        | AstGenericParam::Hkt(name, ..)
        | AstGenericParam::Const { name, .. } => name.clone(),
    };
    let open = |n: String| (n.clone(), IrType::TypeParam(n));
    let mut subs: HashMap<String, IrType> = imp.generic_params.iter().map(name).map(open).collect();
    let args: Vec<Option<IrType>> = imp
        .trait_args
        .iter()
        .map(|a| resolve_ast_type_with_subs(a, &subs, module).ok())
        .collect();
    for (i, param) in of.type_params.iter().map(name).enumerate() {
        let bound = args.get(i).cloned().flatten();
        let bound = bound.unwrap_or_else(|| IrType::TypeParam(param.clone()));
        subs.insert(param, bound);
    }
    let target = match &imp.target_ty {
        Some(ty) => resolve_ast_type_with_subs(ty, &subs, module).ok(),
        None => type_name_to_ir_type(&imp.type_name, module),
    };
    let itself = target.unwrap_or_else(|| IrType::TypeParam("Self".to_owned()));
    subs.insert("Self".to_owned(), itself.clone());
    subs.insert("self".to_owned(), itself);
    subs
}

/// Where the impl's `method` is not what the trait's `asked` promises.
fn disagreement(
    asked: &AstTraitMethod,
    method: &AstFunction,
    shown: &str,
    of: &str,
    subs: &HashMap<String, IrType>,
    module: &IrModule,
) -> Option<Diagnostic> {
    let types = |ret: &AstType, params: &[AstType]| {
        std::iter::once(ret)
            .chain(params)
            .any(ast_type_mentions_assoc)
    };
    let param_types = |params: &[crate::parser::ast::AstParam]| -> Vec<AstType> {
        params.iter().map(|p| p.ty.clone()).collect()
    };
    let (theirs, ours) = (param_types(&asked.params), param_types(&method.params));
    // `Self::Item`: only this impl knows it, and `dyn` cannot call it.
    if types(&asked.return_ty, &theirs) || types(&method.return_ty, &ours) {
        return None;
    }
    let name = &method.name.name;
    let wrong = |code: &str, at: Span, message: String| {
        Some(
            Diagnostic::error(message)
                .with_code(code)
                .with_primary_span(at.start.0, at.end.0, None)
                .with_note(format!("`{of}` declares `{}`", signature(asked))),
        )
    };
    if ours.len() != theirs.len() {
        let count = |n: usize| format!("{n} parameter{}", if n == 1 { "" } else { "s" });
        return wrong(
            "E0109",
            method.name.span,
            format!(
                "`{name}` of `{shown}` has {}, but the trait's has {}",
                count(ours.len()),
                count(theirs.len())
            ),
        );
    }
    let resolved = |ty: &AstType| resolve_ast_type_with_subs(ty, subs, module).ok();
    for (i, (our, their)) in ours.iter().zip(&theirs).enumerate() {
        let param = &method.params[i];
        let at = param.name.span.merge(param.ty.span());
        let receiver = i == 0 && param.name.name == "self";
        let lent = match receiver {
            // `self` and `&self` are called the same way.
            true => is_mut_ref_ast_ty(our) == is_mut_ref_ast_ty(their),
            false => {
                is_mut_ref_ast_ty(our) == is_mut_ref_ast_ty(their)
                    && is_shared_ref_ast_ty(our) == is_shared_ref_ast_ty(their)
            }
        };
        let agrees = match (resolved(our), resolved(their)) {
            (Some(our), Some(their)) => receiver || agree(&our, &their),
            _ => true,
        };
        if !lent || !agrees {
            return wrong(
                "E0101",
                at,
                format!(
                    "`{}` of `{name}` in `{shown}` is `{}`, but the trait's is `{}`",
                    param.name.name,
                    ast_type_str(our),
                    ast_type_str(their)
                ),
            );
        }
    }
    let given = resolved(&method.return_ty).map(|ty| match method.is_async {
        true => IrType::Task(Box::new(ty)),
        false => ty,
    });
    if let (Some(given), Some(promised)) = (given, resolved(&asked.return_ty)) {
        if !agree(&given, &promised) {
            return wrong(
                "E0101",
                method.return_ty.span(),
                format!(
                    "`{name}` of `{shown}` returns `{}`, but the trait's returns `{}`",
                    hints::type_name(&given),
                    hints::type_name(&promised)
                ),
            );
        }
    }
    None
}

/// Whether the types are one, as far as both are known.
fn agree(a: &IrType, b: &IrType) -> bool {
    let all = |a: &[IrType], b: &[IrType]| {
        a.len() == b.len() && a.iter().zip(b).all(|(a, b)| agree(a, b))
    };
    match (a, b) {
        (IrType::TypeParam(_) | IrType::Infer, _) | (_, IrType::TypeParam(_) | IrType::Infer) => {
            true
        }
        (IrType::Struct { name: a, .. }, IrType::Struct { name: b, .. })
        | (IrType::Enum { name: a, .. }, IrType::Enum { name: b, .. })
        | (IrType::TraitObject { name: a, .. }, IrType::TraitObject { name: b, .. }) => a == b,
        (IrType::List(a), IrType::List(b))
        | (IrType::Option(a), IrType::Option(b))
        | (IrType::Chan(a), IrType::Chan(b))
        | (IrType::Task(a), IrType::Task(b))
        | (IrType::MutRef(a), IrType::MutRef(b)) => agree(a, b),
        (IrType::ResultType(a, x), IrType::ResultType(b, y))
        | (IrType::Map(a, x), IrType::Map(b, y)) => agree(a, b) && agree(x, y),
        (IrType::Tuple(a), IrType::Tuple(b)) => all(a, b),
        (IrType::Fn { params: a, ret: x }, IrType::Fn { params: b, ret: y }) => {
            all(a, b) && agree(x, y)
        }
        _ => a == b,
    }
}

/// `def n(self, k: i64) -> i64`, as the trait declares it.
fn signature(asked: &AstTraitMethod) -> String {
    let params: Vec<String> = asked
        .params
        .iter()
        .map(|p| match &p.ty {
            AstType::Named(ty, _) if p.name.name == "self" && ty == "self" => "self".to_owned(),
            ty => format!("{}: {}", p.name.name, ast_type_str(ty)),
        })
        .collect();
    format!(
        "def {}({}) -> {}",
        asked.name.name,
        params.join(", "),
        ast_type_str(&asked.return_ty)
    )
}
