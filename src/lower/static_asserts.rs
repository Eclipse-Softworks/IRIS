//! `static_assert(condition, "message")`, judged when the program compiles.
//!
//! The condition runs in the interpreter, in a small program of its own: the
//! types of this one, and the constants and `const def` functions it uses. So
//! it has the value it would have in the program. It was computed by an
//! evaluator of its own, in `i64` and `f64` whatever the declared types, and
//! `when`, records, lists and methods were beyond it.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};

use super::{Lowerer, CURRENT_BRING_MAPPINGS, CURRENT_BRING_PREFIXES};
use crate::diagnostics::Diagnostic;
use crate::error::{Error, InterpError, LowerError};
use crate::interp::{eval_untrusted, InterpOptions, IrValue};
use crate::ir::types::IrType;
use crate::ir::value::ValueId;
use crate::parser::ast::{
    AstBlock, AstConst, AstExpr, AstFunction, AstGenericParam, AstModule, AstScalarKind, AstStmt,
    AstType, Ident,
};
use crate::parser::lexer::Span;
use crate::pass::const_eval::BroughtNames;

/// A `static_assert` as one function has it.
#[derive(Default, Clone, PartialEq)]
struct Seen {
    /// The numbers its const generic parameters stand for.
    numbers: Vec<(String, i64)>,
    /// Constants whose name a variable has there.
    hidden: HashSet<String>,
}

thread_local! {
    /// The constants of the function being lowered, as its scope has them.
    static CONSTANTS: RefCell<(String, HashMap<String, ValueId>)> = RefCell::default();
    static SEEN: RefCell<HashMap<Span, Vec<Seen>>> = RefCell::default();
}

pub(super) fn clear() {
    CONSTANTS.with(|c| *c.borrow_mut() = Default::default());
    SEEN.with(|s| s.borrow_mut().clear());
}

pub(super) fn is_static_assert(name: &str) -> bool {
    matches!(name, "static_assert" | "const_assert")
}

impl Lowerer<'_> {
    /// The constants are in scope now, and no variable is.
    pub(super) fn note_constants(&self, function: &str) {
        let values = self
            .const_defs
            .keys()
            .filter_map(|name| Some((name.clone(), self.scope.get(name)?.0)))
            .collect();
        CONSTANTS.with(|c| *c.borrow_mut() = (function.to_owned(), values));
    }

    /// Keeps what the names in the `static_assert` at `span` mean here.
    pub(super) fn see_static_assert(&self, span: Span) {
        let mut numbers: Vec<(String, i64)> = self
            .type_param_subs
            .iter()
            .filter_map(|(name, ty)| match ty {
                IrType::ConstInt(n) => Some((name.clone(), *n)),
                _ => None,
            })
            .collect();
        numbers.sort();
        let hidden = CONSTANTS.with(|c| {
            let (function, values) = &*c.borrow();
            if function != self.builder.func_name() {
                return HashSet::new();
            }
            let is_variable = |name: &&String| {
                self.cell_vars.contains_key(*name)
                    || self.scope.get(*name).map(|v| v.0) != values.get(*name).copied()
            };
            self.const_defs
                .keys()
                .filter(is_variable)
                .cloned()
                .collect()
        });
        let seen = Seen { numbers, hidden };
        SEEN.with(|s| {
            let mut s = s.borrow_mut();
            let at = s.entry(span).or_default();
            if !at.contains(&seen) {
                at.push(seen);
            }
        });
    }
}

/// One condition to judge.
struct Asserted {
    called: String,
    cond: AstExpr,
    text: Option<AstExpr>,
    span: Span,
    numbers: Vec<(String, i64)>,
}

/// What a condition came to.
enum Outcome {
    Holds,
    Fails,
    Text(String),
    /// It stopped: an overflow, an index out of range, a `panic`.
    Stopped(String),
}

/// Checks every `static_assert(cond)` and `const_assert(cond)`, whose optional
/// second argument is the message (#145). One that is false, or needs a value
/// only known when the program runs, is E0130. The call itself leaves nothing
/// to run. A program that defines a function of either name calls its own.
pub(super) fn check(ast: &AstModule) -> Vec<(Span, LowerError)> {
    let mut errors = Vec::new();
    let mut wanted: Vec<(Asserted, Result<Uses, String>)> = Vec::new();
    // Names a brought module defines are reached as lowering reaches them.
    let program = Program {
        ast,
        brought: BroughtNames {
            prefixes: CURRENT_BRING_PREFIXES
                .with(|p| p.borrow().last().cloned().unwrap_or_default()),
            qualifiers: CURRENT_BRING_MAPPINGS
                .with(|m| m.borrow().last().cloned().unwrap_or_default()),
            private: ast.private_items.clone(),
        },
    };
    for (call, params) in calls(ast) {
        let AstExpr::Call {
            callee,
            args,
            named_args,
            span,
        } = &call
        else {
            continue;
        };
        if !named_args.is_empty() || args.is_empty() || args.len() > 2 {
            let diag = Diagnostic::error(format!(
                "`{}` takes a condition and an optional message",
                callee.name
            ))
            .with_code("E0109")
            .with_primary_span(span.start.0, span.end.0, None);
            errors.push((*span, LowerError::rich("E0109", diag)));
            continue;
        }
        let mut places = SEEN.with(|s| s.borrow().get(span).cloned().unwrap_or_default());
        // A condition on a const generic parameter is judged for each number
        // the function is used with; any other once.
        let of_params = !crate::compiler::free_symbol_uses(&args[0], &params).is_empty();
        if of_params {
            places.retain(|p| !p.numbers.is_empty());
        } else {
            places.truncate(1);
            if places.is_empty() {
                places.push(Seen::default());
            }
        }
        for place in places {
            let one = Asserted {
                called: callee.name.clone(),
                cond: with_numbers(&args[0], &place.numbers, &params),
                text: args
                    .get(1)
                    .map(|text| with_numbers(text, &place.numbers, &params)),
                span: *span,
                numbers: if of_params { place.numbers } else { Vec::new() },
            };
            let uses = program.uses_of(&args[0], &place.hidden);
            wanted.push((one, uses));
        }
    }

    // All in one program; one that does not compile leaves the others theirs.
    let ready: Vec<(&Asserted, &Uses)> = wanted
        .iter()
        .filter_map(|(a, uses)| Some((a, uses.as_ref().ok()?)))
        .collect();
    let mut together = match ready.len() {
        0 | 1 => None,
        _ => program.run(
            &ready.iter().map(|(a, u)| (&a.cond, *u)).collect::<Vec<_>>(),
            bool_at,
        ),
    }
    .and_then(Result::ok)
    .map(Vec::into_iter);
    for (asserted, uses) in &wanted {
        let outcome = uses.as_ref().map_err(String::clone).and_then(|uses| {
            if let Some(outcome) = together.as_mut().and_then(Iterator::next) {
                return Ok(outcome);
            }
            match program.run(&[(&asserted.cond, uses)], bool_at) {
                Some(Ok(mut one)) => one.pop().ok_or_else(String::new),
                Some(Err(why)) => Err(program.unknown_in(&asserted.cond).unwrap_or(why)),
                None => Err(String::new()),
            }
        });
        if let Some(diag) = program.judge(asserted, outcome) {
            errors.push((asserted.span, LowerError::rich("E0130", diag)));
        }
    }
    errors
}

fn bool_at(at: Span) -> AstType {
    AstType::Scalar(AstScalarKind::Bool, at)
}

/// Every call of `static_assert` in the program, with the const generic
/// parameters of the function it is in.
fn calls(ast: &AstModule) -> Vec<(AstExpr, HashSet<String>)> {
    let own = |name: &str| ast.functions.iter().any(|f| f.name.name == name);
    let mut found = Vec::new();
    let mut within = |params: &HashSet<String>, e: &AstExpr| match e {
        AstExpr::Call { callee, .. } if is_static_assert(&callee.name) && !own(&callee.name) => {
            found.push((e.clone(), params.clone()));
        }
        _ => {}
    };
    let consts_of = |params: &[AstGenericParam]| -> Vec<String> {
        params
            .iter()
            .filter_map(|p| match p {
                AstGenericParam::Const { name, .. } => Some(name.clone()),
                _ => None,
            })
            .collect()
    };
    let methods = ast.impls.iter().flat_map(|i| {
        let of_impl = consts_of(&i.generic_params);
        i.methods.iter().map(move |m| (m, of_impl.clone()))
    });
    for (f, mut params) in ast.functions.iter().map(|f| (f, Vec::new())).chain(methods) {
        params.extend(consts_of(&f.type_params));
        let params: HashSet<String> = params.into_iter().collect();
        crate::pass::lint::walk_block_exprs(&f.body, &mut |e| within(&params, e));
    }
    for c in &ast.consts {
        crate::pass::lint::walk_expr_tree(&c.value, &mut |e| within(&HashSet::new(), e));
    }
    found
}

/// `cond` where the const generic parameters are the numbers of one use.
fn with_numbers(cond: &AstExpr, numbers: &[(String, i64)], params: &HashSet<String>) -> AstExpr {
    let numbers: Vec<_> = numbers.iter().filter(|(n, _)| params.contains(n)).collect();
    if numbers.is_empty() {
        return cond.clone();
    }
    // Types are kept by span: these have none that something in `cond` has.
    let at = Span::at(cond.span().end.0);
    let stmts = numbers
        .into_iter()
        .map(|(name, n)| AstStmt::Let {
            name: Ident {
                name: name.clone(),
                span: at,
            },
            ty: Some(AstType::Scalar(AstScalarKind::I64, at)),
            init: Box::new(AstExpr::IntLit {
                value: *n,
                span: at,
            }),
            is_var: false,
            span: at,
        })
        .collect();
    AstExpr::Block(AstBlock {
        scope_id: 0,
        stmts,
        tail: Some(Box::new(cond.clone())),
        span: Span::new(cond.span().start.0, at.end.0 + 1),
    })
}

/// The constants and `const def` functions a condition needs, by name.
#[derive(Default)]
struct Uses {
    functions: BTreeMap<String, AstFunction>,
    constants: BTreeMap<String, AstConst>,
}

struct Program<'a> {
    ast: &'a AstModule,
    brought: BroughtNames,
}

impl Program<'_> {
    fn function(&self, name: &str) -> Option<&AstFunction> {
        self.ast.functions.iter().find(|f| f.name.name == name)
    }

    fn constant(&self, name: &str) -> Option<&AstConst> {
        self.ast.consts.iter().find(|c| c.name.name == name)
    }

    /// The item a plain name means: a brought module's `pub` one first.
    fn item(&self, name: &str) -> String {
        self.brought
            .prefixes
            .iter()
            .map(|prefix| format!("{prefix}__{name}"))
            .find(|full| {
                !self.brought.private.contains(full)
                    && (self.function(full).is_some() || self.constant(full).is_some())
            })
            .unwrap_or_else(|| name.to_owned())
    }

    /// What `cond` needs, or why it cannot be known when compiling. `hidden`
    /// are constants whose name a variable has where it is written.
    fn uses_of(&self, cond: &AstExpr, hidden: &HashSet<String>) -> Result<Uses, String> {
        if let Some(name) = crate::compiler::free_symbol_uses(cond, hidden).iter().min() {
            return Err(only_known_running(name));
        }
        let mut uses = Uses::default();
        self.collect(cond, &mut uses)?;
        Ok(uses)
    }

    fn collect(&self, e: &AstExpr, uses: &mut Uses) -> Result<(), String> {
        // Names a variable inside `e` has are not the program's.
        let mut named: Vec<String> = Vec::new();
        let mut called: Vec<String> = Vec::new();
        let mut of_module: Vec<String> = Vec::new();
        crate::pass::lint::walk_expr_tree(e, &mut |e| match e {
            AstExpr::Ident(id) => named.push(id.name.clone()),
            AstExpr::Call { callee, .. } => {
                named.push(callee.name.clone());
                called.push(callee.name.clone());
            }
            AstExpr::MethodCall { base, method, .. } => match self.module_of(base) {
                Some(prefix) => of_module.push(format!("{prefix}__{method}")),
                None => called.push(method.clone()),
            },
            AstExpr::FieldAccess { base, field, .. } => {
                of_module.extend(
                    self.module_of(base)
                        .map(|prefix| format!("{prefix}__{field}")),
                );
            }
            _ => {}
        });
        let mut symbols: HashSet<String> = named.iter().cloned().collect();
        symbols.retain(|n| {
            let item = self.item(n);
            self.function(&item).is_some() || self.constant(&item).is_some()
        });
        let free = crate::compiler::free_symbol_uses(e, &symbols);
        for name in named.iter().filter(|n| free.contains(*n)) {
            self.need(&self.item(name), name, uses)?;
        }
        for name in &of_module {
            self.need(name, name, uses)?;
        }
        let builtin = |n: &&String| !symbols.contains(*n) && !is_static_assert(n);
        match called
            .iter()
            .filter(builtin)
            .find(|n| self.needs_the_program(n))
        {
            Some(name) => Err(format!("`{name}` can only run when the program does")),
            None => Ok(()),
        }
    }

    /// The module `base` names in `geom.area(3)`.
    fn module_of(&self, base: &AstExpr) -> Option<&String> {
        match base {
            AstExpr::Ident(q) => self.brought.qualifiers.get(&q.name),
            _ => None,
        }
    }

    /// Whether a function that is not the program's own reads or changes
    /// something outside of it, or waits for something.
    fn needs_the_program(&self, name: &str) -> bool {
        thread_local! {
            static EFFECTS: crate::pass::effect_registry::EffectRegistry =
                crate::pass::effect_registry::EffectRegistry::new();
        }
        self.ast.extern_fns.iter().any(|f| f.name.name == name)
            || name == "channel"
            || EFFECTS.with(|known| {
                known.lookup(name).is_some_and(|row| {
                    !row.effects
                        .iter()
                        .all(|e| matches!(e.as_str(), "alloc" | "throw"))
                })
            })
    }

    /// Adds the item `name`, written as `written`, and all that it needs.
    fn need(&self, name: &str, written: &str, uses: &mut Uses) -> Result<(), String> {
        if uses.functions.contains_key(name) || uses.constants.contains_key(name) {
            return Ok(());
        }
        if let Some(c) = self.constant(name) {
            uses.constants.insert(name.to_owned(), c.clone());
            return self.collect(&c.value, uses).map_err(|_| {
                format!("the value of constant `{written}` is only known when the program runs")
            });
        }
        let Some(f) = self.function(name) else {
            return Ok(());
        };
        if !f.is_const {
            return Err(format!("`{written}` is not a `const def` function"));
        }
        uses.functions.insert(name.to_owned(), f.clone());
        // Its parameters are its own.
        let params: Vec<AstStmt> = f
            .params
            .iter()
            .map(|p| AstStmt::Let {
                name: p.name.clone(),
                ty: None,
                init: Box::new(AstExpr::IntLit {
                    value: 0,
                    span: p.name.span,
                }),
                is_var: false,
                span: p.name.span,
            })
            .collect();
        let mut body = f.body.clone();
        body.stmts.splice(0..0, params);
        self.collect(&AstExpr::Block(body), uses)
    }

    /// The first name in `cond` that means nothing to the whole program: a
    /// variable of the function it is written in.
    fn unknown_in(&self, cond: &AstExpr) -> Option<String> {
        let mut names: Vec<String> = Vec::new();
        crate::pass::lint::walk_expr_tree(cond, &mut |e| {
            if let AstExpr::Ident(id) = e {
                names.push(id.name.clone());
            }
        });
        let known = |n: &String| {
            let item = self.item(n);
            self.function(&item).is_some()
                || self.constant(&item).is_some()
                || self.brought.qualifiers.contains_key(n)
                || self
                    .ast
                    .enums
                    .iter()
                    .any(|e| e.name.name == *n || e.variants.iter().any(|v| v.name.name == *n))
        };
        names.retain(|n| !known(n));
        let free = crate::compiler::free_symbol_uses(cond, &names.iter().cloned().collect());
        names
            .iter()
            .find(|n| free.contains(*n))
            .map(|n| only_known_running(n))
    }

    /// Runs `exprs`, each of the type `ty` makes. `None` when no thread could
    /// start; an error, when they do not compile, says why.
    fn run(
        &self,
        exprs: &[(&AstExpr, &Uses)],
        ty: fn(Span) -> AstType,
    ) -> Option<Result<Vec<Outcome>, String>> {
        let program = self.containing(exprs, ty);
        // Lowering keeps what it knows by thread, and is at work in this one.
        std::thread::scope(|scope| {
            std::thread::Builder::new()
                .stack_size(crate::COMPILER_STACK_BYTES)
                .spawn_scoped(scope, || outcomes(&program, exprs.len()))
                .ok()?
                .join()
                .ok()
        })
    }

    /// A program of `exprs`, each the value of a function, and their uses.
    fn containing(&self, exprs: &[(&AstExpr, &Uses)], ty: fn(Span) -> AstType) -> AstModule {
        let ast = self.ast;
        let mut functions: BTreeMap<&String, &AstFunction> = BTreeMap::new();
        let mut constants: BTreeMap<&String, &AstConst> = BTreeMap::new();
        for (_, uses) in exprs {
            functions.extend(&uses.functions);
            constants.extend(&uses.constants);
        }
        let judged = exprs.iter().enumerate().map(|(i, (e, _))| {
            let at = Span::at(e.span().start.0);
            AstFunction::giving(judged_name(i), ty(at), (*e).clone())
        });
        AstModule {
            source_lines: None,
            is_trial: false,
            carries_state: false,
            private_items: ast.private_items.clone(),
            name_uses: crate::compiler::which_file::NameUses::default(),
            module_brings: ast.module_brings.clone(),
            enums: ast.enums.clone(),
            structs: ast.structs.clone(),
            functions: functions.into_values().cloned().chain(judged).collect(),
            models: Vec::new(),
            consts: constants.into_values().cloned().collect(),
            type_aliases: ast.type_aliases.clone(),
            traits: ast.traits.clone(),
            impls: Vec::new(),
            effects: Vec::new(),
            brings: ast.brings.clone(),
            extern_fns: Vec::new(),
            modules: Vec::new(),
            macros: Vec::new(),
            state_vars: Vec::new(),
        }
    }

    /// What is wrong with `asserted`, if anything.
    fn judge(&self, asserted: &Asserted, outcome: Result<Outcome, String>) -> Option<Diagnostic> {
        let at = asserted.cond.span();
        let e0130 = |message: String, label: &str| {
            Diagnostic::error(message)
                .with_code("E0130")
                .with_primary_span(at.start.0, at.end.0, Some(label.into()))
        };
        let numbers: Vec<String> = asserted
            .numbers
            .iter()
            .map(|(name, n)| format!("`{name}` is {n}"))
            .collect();
        let here = |diag: Diagnostic| match numbers.is_empty() {
            true => diag,
            false => diag.with_note(format!("{} here", numbers.join(", "))),
        };
        Some(match outcome {
            Ok(Outcome::Holds) => return None,
            Ok(Outcome::Fails | Outcome::Text(_)) => {
                let text = asserted.text.as_ref().and_then(|text| {
                    let uses = self.uses_of(text, &HashSet::new()).ok()?;
                    let text_at = |at| AstType::Named("str".to_owned(), at);
                    let mut said = self.run(&[(text, &uses)], text_at)?.ok()?;
                    match said.pop()? {
                        Outcome::Text(text) => Some(text),
                        _ => None,
                    }
                });
                here(e0130(
                    match text {
                        Some(text) => format!("static assertion failed: {text}"),
                        None => "static assertion failed".to_owned(),
                    },
                    "this is false",
                ))
            }
            Ok(Outcome::Stopped(why)) => here(
                e0130(
                    format!("the condition of `{}` has no value", asserted.called),
                    "computing this stops",
                )
                .with_note(why),
            ),
            Err(why) => {
                let diag = e0130(
                    format!(
                        "the condition of `{}` must be known when the program compiles",
                        asserted.called
                    ),
                    "not a compile-time value",
                );
                match why.is_empty() {
                    true => diag,
                    false => diag.with_note(why),
                }
                .with_help(
                    "use literals, `const` values and calls of `const def` functions; \
                     check a value computed at run time with `assert`",
                )
            }
        })
    }
}

fn only_known_running(name: &str) -> String {
    format!("`{name}` is not a constant: its value is only known when the program runs")
}

fn judged_name(i: usize) -> String {
    format!("__static_assert_{i}")
}

fn stopped(why: &InterpError) -> String {
    match why {
        InterpError::Located { inner, .. } => stopped(inner),
        InterpError::Panic { msg } => msg.clone(),
        other => other.to_string(),
    }
}

/// Compiles `program` and calls its first `count` judged functions.
fn outcomes(program: &AstModule, count: usize) -> Result<Vec<Outcome>, String> {
    let said = |e: Error| crate::diagnostics::error_to_diagnostic(&e).message;
    let mut module = super::lower(program, "static_assert").map_err(|e| said(Error::Lower(e)))?;
    crate::pass::build_standard_pipeline()
        .run(&mut module)
        .map_err(|(_, e)| said(Error::Pass(e)))?;
    (0..count)
        .map(|i| {
            let name = judged_name(i);
            let func = module
                .functions()
                .iter()
                .find(|f| f.name == name)
                .ok_or_else(String::new)?;
            let options = InterpOptions {
                max_depth: crate::INTERP_DEFAULT_MAX_DEPTH,
                ..InterpOptions::default()
            };
            Ok(match eval_untrusted(&module, func, &[], options) {
                Ok(values) => match values.into_iter().next() {
                    Some(IrValue::Bool(true)) => Outcome::Holds,
                    Some(IrValue::Str(text)) => Outcome::Text(text),
                    _ => Outcome::Fails,
                },
                Err(why) => Outcome::Stopped(stopped(&why)),
            })
        })
        .collect()
}
