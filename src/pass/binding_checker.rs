//! Source-level checks that need scopes, run on the AST before lowering:
//!
//! * a `val` binding is never assigned again (E0112) -- the lowerer treats
//!   every binding as mutable, so this was not enforced at all;
//! * every type name exists (E0111) -- an unknown name used to lower to an
//!   empty record, so `val x: integer = 1` compiled;
//! * an `if` without `else` is not used as a value (E0119);
//! * a function with a return type returns on every path (E0116);
//! * a closure or a parallel block does not write to a copy (W0005, a warning,
//!   see [`copied_writes`]).
//!
//! Errors carry spans and, where the intent is clear, a fix.

use std::collections::{HashMap, HashSet};

use crate::diagnostics::{Diagnostic, Fix};
use crate::lower::hints;
use crate::parser::ast::{
    AstBlock, AstExpr, AstFunction, AstGenericParam, AstModule, AstStmt, AstType,
};
use crate::parser::lexer::{BytePos, Span};
use crate::pass::lint::{expr_uses_name, walk_block_exprs};

mod copied_writes;
mod doubled_names;
pub use copied_writes::{copied_writes, COPIED_WRITE};
use copied_writes::{Copies, Copying, Holds};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Val,
    Var,
    /// A parameter, a loop's variable or a name in a pattern.
    Other,
}

struct Binding {
    kind: Kind,
    decl: Span,
    holds: Holds,
    /// How many closures and parallel blocks it is in.
    depth: usize,
}

pub struct BindingChecker {
    known_types: HashSet<String>,
    /// The types of brought files that are not `pub`, and their files.
    private_types: HashMap<String, String>,
    known_consts: HashSet<String>,
    scopes: Vec<HashMap<String, Binding>>,
    /// The function being checked and its declared return type, when it
    /// must return a value.
    returning: Option<(String, String)>,
    /// The closures and parallel blocks around the code being checked.
    copies: Vec<Copies>,
    gives_reference: HashSet<String>,
    pub errors: Vec<(&'static str, Diagnostic)>,
    pub warnings: Vec<Diagnostic>,
}

/// Type names that are always defined.
const ALWAYS_KNOWN: &[&str] = &[
    "Self",
    "self",
    "Infer",
    "task_group",
    "any",
    "never",
    "TaskGroup",
];

impl BindingChecker {
    pub fn new(module: &AstModule) -> Self {
        let mut known: HashSet<String> =
            hints::BUILTIN_TYPES.iter().map(|s| s.to_string()).collect();
        known.extend(ALWAYS_KNOWN.iter().map(|s| s.to_string()));
        for s in &module.structs {
            known.insert(s.name.name.clone());
            add_generic_names(&s.type_params, &mut known);
        }
        for e in &module.enums {
            known.insert(e.name.name.clone());
        }
        for a in &module.type_aliases {
            known.insert(a.name.clone());
            known.extend(a.params.iter().cloned());
        }
        for t in &module.traits {
            known.insert(t.name.name.clone());
            add_generic_names(&t.type_params, &mut known);
        }
        for i in &module.impls {
            add_generic_names(&i.generic_params, &mut known);
            for (name, _) in &i.assoc_type_bindings {
                known.insert(name.clone());
            }
            for m in &i.methods {
                add_generic_names(&m.type_params, &mut known);
            }
        }
        for f in &module.functions {
            add_generic_names(&f.type_params, &mut known);
        }
        for e in &module.effects {
            known.insert(e.name.name.clone());
        }
        // Brought modules are merged with their names prefixed by the module
        // (`net__TcpListener`); the bringing file writes them unprefixed.
        let (private, public): (Vec<&String>, Vec<&String>) = known
            .iter()
            .partition(|n| module.private_items.contains(*n));
        let short = |n: &&String| n.rsplit_once("__").map(|(_, short)| short.to_string());
        let unprefixed: Vec<String> = public.iter().filter_map(short).collect();
        let private_types = (private.iter())
            .filter_map(|n| n.rsplit_once("__"))
            .map(|(file, short)| (short.to_string(), file.to_string()))
            .collect();
        known.extend(unprefixed);
        let mut known_consts: HashSet<String> =
            module.consts.iter().map(|c| c.name.name.clone()).collect();
        let unprefixed_consts: Vec<String> = known_consts
            .iter()
            .filter_map(|n| n.rsplit_once("__").map(|(_, short)| short.to_string()))
            .collect();
        known_consts.extend(unprefixed_consts);
        BindingChecker {
            known_types: known,
            private_types,
            known_consts,
            scopes: Vec::new(),
            returning: None,
            copies: Vec::new(),
            gives_reference: copied_writes::functions_giving_references(module),
            errors: Vec::new(),
            warnings: Vec::new(),
        }
    }

    pub fn check_module(&mut self, module: &AstModule) {
        for bring in &module.brings {
            if let crate::parser::ast::BringPath::Stdlib(name) = &bring.path {
                let module_name = name.split('.').next().unwrap_or(name);
                if crate::stdlib::stdlib_source(module_name).is_none() {
                    self.unknown_module(module_name, bring.span);
                }
            }
        }
        self.doubled_names(module);
        for s in &module.structs {
            for f in &s.fields {
                self.check_type(&f.ty);
            }
        }
        for e in &module.enums {
            for v in &e.variants {
                for t in &v.fields {
                    self.check_type(t);
                }
            }
        }
        for a in &module.type_aliases {
            self.check_type(&a.ty);
        }
        for f in &module.functions {
            if f.name.name == "main" {
                self.check_main(f);
            }
            self.check_function(f);
        }
        for i in &module.impls {
            for m in &i.methods {
                self.check_function(m);
            }
        }
    }

    fn check_function(&mut self, f: &AstFunction) {
        for p in &f.params {
            self.check_type(&p.ty);
        }
        self.check_type(&f.return_ty);
        self.returning = (returns_value(&f.return_ty) && !f.is_async)
            .then(|| (f.name.name.clone(), crate::lsp::ast_type_str(&f.return_ty)));
        self.scopes.clear();
        self.scopes.push(HashMap::new());
        for p in &f.params {
            self.bind_other(&p.name.name, copied_writes::holds_of_type(&p.ty));
        }
        self.block(&f.body);
        self.scopes.clear();
        // A body with no final expression is checked exactly on the control
        // flow graph after lowering. What that check cannot see is a final
        // `if` without `else`: it lowers to a value of its own, so the
        // function seemed to end in one.
        if returns_value(&f.return_ty)
            && !f.is_async
            && matches!(
                f.body.tail.as_deref(),
                Some(AstExpr::If {
                    else_block: None,
                    ..
                })
            )
            && !f.body.stmts.iter().any(stmt_leaves)
        {
            self.missing_return(f);
        } else if returns_value(&f.return_ty) && !f.body.stmts.iter().any(stmt_leaves) {
            if let Some(tail) = &f.body.tail {
                self.gives_a_value(tail);
            }
        }
    }

    // ── type names ─────────────────────────────────────────────────────

    fn check_type(&mut self, ty: &AstType) {
        match ty {
            AstType::Named(name, span) => self.check_type_name(name, *span),
            AstType::Generic { name, args, span } => {
                self.check_type_name(name, *span);
                for a in args {
                    if let AstType::Named(arg_name, _) = a {
                        if self.known_consts.contains(arg_name) {
                            continue;
                        }
                    }
                    self.check_type(a);
                }
            }
            AstType::Option(inner, _)
            | AstType::Chan(inner, _)
            | AstType::Atomic(inner, _)
            | AstType::Mutex(inner, _)
            | AstType::Grad(inner, _)
            | AstType::Sparse(inner, _)
            | AstType::List(inner, _)
            | AstType::Slice(inner, _)
            | AstType::WeakRef(inner, _)
            | AstType::Ref(inner, _)
            | AstType::RefMut(inner, _) => self.check_type(inner),
            AstType::Result(ok, err, _) => {
                self.check_type(ok);
                self.check_type(err);
            }
            AstType::Map(k, v, _) => {
                self.check_type(k);
                self.check_type(v);
            }
            AstType::Tuple(elems, _) => {
                for e in elems {
                    self.check_type(e);
                }
            }
            AstType::Fn { params, ret, .. } => {
                for p in params {
                    self.check_type(p);
                }
                self.check_type(ret);
            }
            AstType::Array { elem, .. } => self.check_type(elem),
            _ => {}
        }
    }

    fn check_type_name(&mut self, name: &str, span: Span) {
        // Qualified names (`json.Value`) and single capital letters (generic
        // parameters of a scope this pass does not track) are left alone.
        if self.known_types.contains(name)
            || name.contains('.')
            || name.contains("::")
            || name.contains("__")
            || (name.len() == 1 && name.chars().all(|c| c.is_ascii_uppercase()))
        {
            return;
        }
        let mut diag = Diagnostic::error(format!("unknown type `{name}`")).with_primary_span(
            span.start.0,
            span.end.0,
            Some("not a type".into()),
        );
        if let Some(file) = self.private_types.get(name) {
            self.errors.push(("E0111", diag.with_help(format!(
                "`{name}` is defined in module `{file}` but is not `pub`; add `pub` to its definition to use it here"
            ))));
            return;
        }
        let suggestion = hints::type_alias(name)
            .map(str::to_string)
            .or_else(|| hints::closest(name, self.known_types.iter().map(String::as_str)));
        match suggestion {
            Some(s) if s == "list" || s == "map" || s == "option" || s == "result" => {
                diag = diag.with_help(format!("IRIS writes this as `{s}<...>`"));
            }
            Some(s) => {
                diag = diag.with_fix(Fix::replace(
                    format!("use `{s}`"),
                    span.start.0,
                    span.end.0,
                    s,
                ));
            }
            None => {
                diag = diag.with_help("the built-in types are i64, f64, bool, str, unit, list<T>, map<K, V>, option<T> and result<T, E>; records, choices and type aliases must be declared");
            }
        }
        self.errors.push(("E0111", diag));
    }

    /// The program starts `main` and ends with it. An `async` one gave a task that nobody waited
    /// for, so nothing ran; one with parameters got whatever was in the registers.
    fn check_main(&mut self, main: &AstFunction) {
        let at = main.name.span;
        let error = |message: &str| {
            Diagnostic::error(message).with_primary_span(at.start.0, at.end.0, None)
        };
        if main.is_async {
            self.errors.push((
                "E0133",
                error("`main` cannot be `async`: nothing waits for the task that it would give")
                    .with_help(
                        "give the `async def` another name and wait for it: `def main() -> i64 { await run() }`",
                    ),
            ));
        } else if !main.params.is_empty() {
            self.errors.push((
                "E0133",
                error("`main` takes no parameters: nothing gives it any")
                    .with_help("`args()` lists what the program was started with"),
            ));
        }
    }

    /// `bring std.name` where there is no such module.
    fn unknown_module(&mut self, name: &str, bring: Span) {
        // The module name ends the `bring` (selective items aside).
        let at_end = bring.end.0.saturating_sub(name.len() as u32);
        let path_start = at_end.saturating_sub(4); // `std.`
        let mut diag = Diagnostic::error(format!("there is no module `std.{name}`"));
        diag = diag.with_primary_span(path_start, bring.end.0, None);
        match hints::closest(name, crate::stdlib::STDLIB_MODULE_NAMES.iter().copied()) {
            Some(near) => {
                diag = diag.with_fix(Fix::replace(
                    format!("did you mean `std.{near}`?"),
                    at_end,
                    bring.end.0,
                    near,
                ));
            }
            None => {
                diag = diag.with_help("docs/stdlib-reference.md lists the standard modules");
            }
        }
        self.errors.push(("E0115", diag));
    }

    // ── bindings ───────────────────────────────────────────────────────

    fn bind(&mut self, name: &str, mutable: bool, decl: Span, holds: Holds) {
        let kind = if mutable { Kind::Var } else { Kind::Val };
        self.bind_as(name, kind, decl, holds);
    }

    /// Binds a name that neither `val` nor `var` declares.
    fn bind_other(&mut self, name: &str, holds: Holds) {
        let nowhere = Span {
            start: BytePos(0),
            end: BytePos(0),
        };
        self.bind_as(name, Kind::Other, nowhere, holds);
    }

    fn bind_as(&mut self, name: &str, kind: Kind, decl: Span, holds: Holds) {
        let depth = self.copies.len();
        if let Some(scope) = self.scopes.last_mut() {
            scope.insert(
                name.to_string(),
                Binding {
                    kind,
                    decl,
                    holds,
                    depth,
                },
            );
        }
    }

    fn nearest(&self, name: &str) -> Option<&Binding> {
        self.scopes.iter().rev().find_map(|s| s.get(name))
    }

    /// The `val` or `var` that `name` stands for.
    fn lookup(&self, name: &str) -> Option<&Binding> {
        self.nearest(name).filter(|b| b.kind != Kind::Other)
    }

    fn block(&mut self, b: &AstBlock) {
        self.scopes.push(HashMap::new());
        for s in &b.stmts {
            self.stmt(s);
        }
        if let Some(t) = &b.tail {
            self.expr(t);
        }
        self.scopes.pop();
    }

    /// `while x < 5 { val x = x + 1 }`: the `x` of the body is a new variable
    /// on every pass, so the condition never changes.
    fn never_ends(&mut self, cond: &AstExpr, body: &AstBlock) {
        let mut tested = Vec::new();
        if !names_only(cond, &mut tested) || tested.iter().any(|n| self.lookup(n).is_none()) {
            return;
        }
        let mut again = None;
        let mut may_end = false;
        each_stmt(body, &mut |s| match s {
            AstStmt::Let { name, init, .. } if tested.contains(&name.name) => {
                if again.is_none() && expr_uses_name(init, &name.name) {
                    again = Some(name.clone());
                }
            }
            AstStmt::Assign { target, .. } => {
                may_end |= tested.iter().any(|n| expr_uses_name(target, n));
            }
            AstStmt::Break { .. } | AstStmt::Return { .. } => may_end = true,
            _ => {}
        });
        walk_block_exprs(body, &mut |e| match e {
            AstExpr::Try { .. } | AstExpr::Raise { .. } => may_end = true,
            AstExpr::RefMut { expr, .. } => {
                may_end |= tested.iter().any(|n| expr_uses_name(expr, n));
            }
            _ => {}
        });
        let Some(name) = again.filter(|_| !may_end) else {
            return;
        };
        let (n, at) = (&name.name, cond.span());
        self.errors.push((
            "E0112",
            Diagnostic::error(format!(
                "this loop never ends: `{n}` in its condition does not change"
            ))
            .with_primary_span(
                name.span.start.0,
                name.span.end.0,
                Some("a new variable, gone at the end of the loop's body".into()),
            )
            .with_secondary_span(at.start.0, at.end.0, Some(format!("tests the outer `{n}`")))
            .with_help(format!(
                "declare the outer one with `var {n}` and assign to it here, without `val` or `var`"
            )),
        ));
    }

    fn stmt(&mut self, s: &AstStmt) {
        match s {
            AstStmt::Let {
                name,
                ty,
                init,
                is_var,
                span,
            } => {
                if let Some(t) = ty {
                    self.check_type(t);
                }
                self.value(init);
                let holds = match ty {
                    Some(ty) => copied_writes::holds_of_type(ty),
                    None => self.holds_of_init(init),
                };
                self.bind(&name.name, *is_var, *span, holds);
            }
            AstStmt::LetTuple {
                names,
                init,
                is_var,
                span,
                ..
            } => {
                self.value(init);
                for n in names {
                    self.bind(&n.name, *is_var, *span, Holds::Unknown);
                }
            }
            AstStmt::Assign {
                target,
                value,
                span,
                ..
            } => {
                self.value(value);
                self.assigned(target, *span);
                if let AstExpr::Ident(id) = target.as_ref() {
                    if let Some(b) = self.lookup(&id.name) {
                        if b.kind == Kind::Val {
                            let decl = b.decl;
                            self.errors.push((
                                "E0112",
                                Diagnostic::error(format!(
                                    "cannot assign to `{}`: it was declared with `val`",
                                    id.name
                                ))
                                .with_primary_span(
                                    span.start.0,
                                    span.end.0,
                                    Some("assigned here".into()),
                                )
                                .with_secondary_span(
                                    decl.start.0,
                                    decl.end.0,
                                    Some("declared here".into()),
                                )
                                .with_fix(Fix::replace(
                                    format!("make `{}` a `var` so it can change", id.name),
                                    decl.start.0,
                                    decl.start.0 + 3,
                                    "var",
                                )),
                            ));
                        }
                    }
                } else {
                    self.expr(target);
                }
            }
            AstStmt::Expr(e) => self.expr(e),
            AstStmt::Return { value, span } => match value {
                Some(v) => self.value(v),
                None => {
                    if let Some((func, ret)) = self.returning.clone() {
                        self.errors.push((
                            "E0209",
                            Diagnostic::error(format!(
                                "`return` needs a value: `{func}` returns `{ret}`"
                            ))
                            .with_primary_span(
                                span.start.0,
                                span.end.0,
                                None,
                            ),
                        ));
                    }
                }
            },
            AstStmt::While { cond, body, .. } => {
                self.expr(cond);
                self.never_ends(cond, body);
                self.block(body);
            }
            AstStmt::Loop { body, .. } => self.block(body),
            AstStmt::ForRange {
                var,
                start,
                end,
                body,
                ..
            } => {
                self.expr(start);
                self.expr(end);
                self.scopes.push(HashMap::new());
                self.bind(&var.name, true, var.span, Holds::Value);
                self.block(body);
                self.scopes.pop();
            }
            AstStmt::ForEach {
                var, iter, body, ..
            } => {
                self.expr(iter);
                self.block_with(&var.name, body);
            }
            AstStmt::ParFor {
                var,
                start,
                end,
                body,
                ..
            } => {
                self.expr(start);
                self.expr(end);
                self.with_copies(Copying::ParFor, |this| this.block_with(&var.name, body));
            }
            AstStmt::Spawn { body, group, .. } => {
                self.with_copies(Copying::Spawn, |this| {
                    for s in body {
                        this.stmt(s);
                    }
                });
                if let Some(g) = group {
                    self.expr(g);
                }
            }
            AstStmt::MaskStmt { body, .. } => self.block(body),
            AstStmt::HandleStmt { expr, arms, .. } => {
                self.expr(expr);
                for arm in arms {
                    self.expr(&arm.body);
                }
            }
            AstStmt::Defer { expr, .. } | AstStmt::Yield { expr, .. } => self.expr(expr),
            AstStmt::Select { arms, default, .. } => {
                for arm in arms {
                    self.expr(&arm.channel);
                    self.block(&arm.body);
                }
                if let Some(d) = default {
                    self.block(d);
                }
            }
            AstStmt::Break { .. } | AstStmt::Continue { .. } => {}
        }
    }

    /// An expression whose value is used.
    fn value(&mut self, e: &AstExpr) {
        self.gives_a_value(e);
        self.expr(e);
    }

    /// Every way through `e` that gets to its end must give a value: an `if`
    /// has an `else`, and a block ends with an expression. A block that does
    /// not gave `0`, or whatever its first statement had left behind.
    fn gives_a_value(&mut self, e: &AstExpr) {
        match e {
            AstExpr::If {
                else_block: None,
                span,
                ..
            } => self.no_else(*span),
            AstExpr::If {
                then_block,
                else_block: Some(else_block),
                ..
            } => {
                self.block_gives_a_value(then_block);
                self.block_gives_a_value(else_block);
            }
            AstExpr::When { arms, span, .. } => {
                // `if let` without `else` has an empty arm for the rest.
                let no_else = arms.iter().any(|arm| {
                    arm.pattern_span == *span
                        && matches!(arm.body.as_ref(), AstExpr::Block(b)
                            if b.stmts.is_empty() && b.tail.is_none())
                });
                if no_else {
                    return self.no_else(*span);
                }
                for arm in arms {
                    self.gives_a_value(&arm.body);
                }
            }
            AstExpr::Block(b) | AstExpr::Mask { body: b, .. } => self.block_gives_a_value(b),
            AstExpr::TryCatch {
                body, catch_body, ..
            } => {
                self.gives_a_value(body);
                self.gives_a_value(catch_body);
            }
            AstExpr::Unsafe { body, .. } => self.gives_a_value(body),
            _ => {}
        }
    }

    fn block_gives_a_value(&mut self, b: &AstBlock) {
        match &b.tail {
            Some(tail) => self.gives_a_value(tail),
            None if b.stmts.iter().any(leaves_block) => {}
            None => self.errors.push((
                "E0119",
                Diagnostic::error("this block gives no value, but its value is used")
                    .with_primary_span(b.span.start.0, b.span.end.0, None)
                    .with_help("end the block with the value, without a `;` after it"),
            )),
        }
    }

    fn no_else(&mut self, span: Span) {
        self.errors.push((
            "E0119",
            Diagnostic::error(
                "this `if` has no `else`, so it has no value when its condition is false",
            )
            .with_primary_span(span.start.0, span.end.0, None)
            .with_help("add an `else` branch with the value for the other case"),
        ));
    }

    fn expr(&mut self, e: &AstExpr) {
        match e {
            AstExpr::BinOp { lhs, rhs, .. } => {
                self.value(lhs);
                self.value(rhs);
            }
            AstExpr::UnaryOp { expr, .. }
            | AstExpr::Ref { expr, .. }
            | AstExpr::Deref { expr, .. }
            | AstExpr::Move { expr, .. }
            | AstExpr::Await { expr, .. }
            | AstExpr::Try { expr, .. }
            | AstExpr::Splat { expr, .. } => self.value(expr),
            AstExpr::RefMut { expr, span } => {
                self.lent(expr, *span);
                self.value(expr);
            }
            AstExpr::Cast { expr, ty, .. } => {
                self.value(expr);
                self.check_type(ty);
            }
            AstExpr::Call {
                args, named_args, ..
            } => {
                for a in args {
                    self.value(a);
                }
                for (_, a) in named_args {
                    self.value(a);
                }
            }
            AstExpr::MethodCall { base, args, .. } => {
                self.value(base);
                for a in args {
                    self.value(a);
                }
            }
            AstExpr::If {
                cond,
                then_block,
                else_block,
                ..
            } => {
                self.value(cond);
                self.block(then_block);
                if let Some(b) = else_block {
                    self.block(b);
                }
            }
            AstExpr::Block(b) => self.block(b),
            AstExpr::Mask { body, .. } => self.block(body),
            AstExpr::Lambda { params, body, .. } => {
                self.with_copies(Copying::Closure, |this| {
                    for p in params {
                        this.check_type(&p.ty);
                        this.bind_other(&p.name.name, copied_writes::holds_of_type(&p.ty));
                    }
                    this.expr(body);
                });
            }
            AstExpr::Index { base, indices, .. } => {
                self.value(base);
                for i in indices {
                    self.value(i);
                }
            }
            AstExpr::StructLit { fields, spread, .. } => {
                for (_, v) in fields {
                    self.value(v);
                }
                if let Some(s) = spread {
                    self.value(s);
                }
            }
            AstExpr::FieldAccess { base, .. } | AstExpr::TupleIndex { base, .. } => {
                self.value(base)
            }
            AstExpr::When {
                scrutinee, arms, ..
            } => {
                self.value(scrutinee);
                for arm in arms {
                    self.scopes.push(HashMap::new());
                    self.bind_pattern(&arm.pattern);
                    if let Some(guard) = &arm.guard {
                        self.value(guard);
                    }
                    self.expr(&arm.body);
                    self.scopes.pop();
                }
            }
            AstExpr::Tuple { elements, .. } => {
                for x in elements {
                    self.value(x);
                }
            }
            AstExpr::ArrayLit { elems, .. } => {
                for x in elems {
                    self.value(x);
                }
            }
            AstExpr::MapLiteral { entries, .. } => {
                for (k, v) in entries {
                    self.value(k);
                    self.value(v);
                }
            }
            AstExpr::Handle { expr, arms, .. } => {
                self.expr(expr);
                for arm in arms {
                    self.with_copies(Copying::Handler, |this| {
                        for name in arm.params.iter().chain(&arm.resume_param) {
                            this.bind_other(&name.name, Holds::Unknown);
                        }
                        this.expr(&arm.body);
                    });
                }
            }
            AstExpr::NullCoal { expr, default, .. } => {
                self.value(expr);
                self.value(default);
            }
            AstExpr::TryCatch {
                body,
                catch_param,
                catch_body,
                ..
            } => {
                self.expr(body);
                self.scopes.push(HashMap::new());
                self.bind_other(catch_param, Holds::Unknown);
                self.expr(catch_body);
                self.scopes.pop();
            }
            AstExpr::Raise { args, .. } | AstExpr::MacroCall { args, .. } => {
                for a in args {
                    self.expr(a);
                }
            }
            AstExpr::Unsafe { body, .. } => self.expr(body),
            AstExpr::Ident(_)
            | AstExpr::IntLit { .. }
            | AstExpr::FloatLit { .. }
            | AstExpr::BoolLit { .. }
            | AstExpr::StringLit { .. } => {}
        }
    }

    // ── returns ────────────────────────────────────────────────────────

    fn missing_return(&mut self, f: &AstFunction) {
        let ret = crate::lsp::ast_type_str(&f.return_ty);
        let mut diag = Diagnostic::error(format!(
            "`{}` may end without returning a value: it returns `{ret}`",
            f.name.name
        ))
        .with_primary_span(f.name.span.start.0, f.name.span.end.0, None);
        if let Some(AstExpr::If {
            span,
            else_block: None,
            ..
        }) = f.body.tail.as_deref()
        {
            diag = diag.with_secondary_span(
                span.start.0,
                span.end.0,
                Some("this `if` has no `else`: when its condition is false, the function reaches its end".into()),
            );
        }
        diag = diag.with_help(format!(
            "return a `{ret}` on every path: add a final `return`, or an `else` branch"
        ));
        self.errors.push(("E0116", diag));
    }
}

fn add_generic_names(params: &[AstGenericParam], known: &mut HashSet<String>) {
    for p in params {
        match p {
            AstGenericParam::Type(name, _, _) => {
                known.insert(name.clone());
            }
            AstGenericParam::Hkt(name, inner, _, _) => {
                known.insert(name.clone());
                add_generic_names(inner, known);
            }
            AstGenericParam::Const { name, .. } => {
                known.insert(name.clone());
            }
        }
    }
}

/// Whether a function declared with this return type must produce a value.
fn returns_value(ty: &AstType) -> bool {
    match ty {
        AstType::Named(n, _) => !matches!(n.as_str(), "unit" | "Infer" | "never"),
        AstType::Tuple(elems, _) => !elems.is_empty(),
        _ => true,
    }
}

/// `b` always leaves the function (returns, panics, loops forever).
fn block_leaves(b: &AstBlock) -> bool {
    b.stmts.iter().any(stmt_leaves) || b.tail.as_deref().is_some_and(expr_leaves)
}

/// Whether control never gets past `s` in the block it is in: it leaves the
/// function, or goes on with a loop around the block.
fn leaves_block(s: &AstStmt) -> bool {
    fn block(b: &AstBlock) -> bool {
        b.stmts.iter().any(leaves_block) || b.tail.as_deref().is_some_and(expr)
    }
    fn expr(e: &AstExpr) -> bool {
        match e {
            AstExpr::If {
                then_block,
                else_block: Some(else_block),
                ..
            } => block(then_block) && block(else_block),
            AstExpr::Block(b) | AstExpr::Mask { body: b, .. } => block(b),
            AstExpr::When { arms, .. } => !arms.is_empty() && arms.iter().all(|a| expr(&a.body)),
            AstExpr::TryCatch {
                body, catch_body, ..
            } => expr(body) && expr(catch_body),
            AstExpr::Unsafe { body, .. } => expr(body),
            e => expr_leaves(e),
        }
    }
    match s {
        AstStmt::Break { .. } | AstStmt::Continue { .. } => true,
        AstStmt::Expr(e) => expr(e),
        s => stmt_leaves(s),
    }
}

fn stmt_leaves(s: &AstStmt) -> bool {
    match s {
        AstStmt::Return { .. } => true,
        AstStmt::Expr(e) => expr_leaves(e),
        AstStmt::Loop { body, .. } => !contains_break(body),
        AstStmt::While { cond, body, .. } => {
            matches!(cond.as_ref(), AstExpr::BoolLit { value: true, .. }) && !contains_break(body)
        }
        _ => false,
    }
}

/// Whether `e` is made of names, literals and operators; `out` gets the names.
fn names_only(e: &AstExpr, out: &mut Vec<String>) -> bool {
    match e {
        AstExpr::Ident(id) => out.push(id.name.clone()),
        AstExpr::BinOp { lhs, rhs, .. } => {
            return names_only(lhs, out) && names_only(rhs, out);
        }
        AstExpr::UnaryOp { expr, .. } | AstExpr::Cast { expr, .. } => {
            return names_only(expr, out);
        }
        AstExpr::IntLit { .. }
        | AstExpr::FloatLit { .. }
        | AstExpr::BoolLit { .. }
        | AstExpr::StringLit { .. } => {}
        _ => return false,
    }
    true
}

/// Visits every statement of `block`, in nested blocks and loops too.
pub(crate) fn each_stmt(block: &AstBlock, visit: &mut impl FnMut(&AstStmt)) {
    fn of(stmts: &[AstStmt], visit: &mut impl FnMut(&AstStmt)) {
        for s in stmts {
            visit(s);
            match s {
                AstStmt::While { body, .. }
                | AstStmt::Loop { body, .. }
                | AstStmt::ForRange { body, .. }
                | AstStmt::ForEach { body, .. }
                | AstStmt::ParFor { body, .. }
                | AstStmt::MaskStmt { body, .. } => of(&body.stmts, visit),
                AstStmt::Spawn { body, .. } => of(body, visit),
                AstStmt::Select { arms, default, .. } => {
                    for body in arms.iter().map(|a| &a.body).chain(default.as_deref()) {
                        of(&body.stmts, visit);
                    }
                }
                _ => {}
            }
        }
    }
    of(&block.stmts, visit);
    walk_block_exprs(block, &mut |e| match e {
        AstExpr::If {
            then_block,
            else_block,
            ..
        } => {
            of(&then_block.stmts, visit);
            if let Some(b) = else_block {
                of(&b.stmts, visit);
            }
        }
        AstExpr::Block(b) | AstExpr::Mask { body: b, .. } => of(&b.stmts, visit),
        _ => {}
    });
}

fn expr_leaves(e: &AstExpr) -> bool {
    match e {
        AstExpr::Call { callee, .. } => matches!(
            callee.name.as_str(),
            "panic" | "exit" | "unreachable" | "fail" | "abort"
        ),
        AstExpr::Raise { .. } => true,
        AstExpr::If {
            then_block,
            else_block: Some(else_block),
            ..
        } => block_leaves(then_block) && block_leaves(else_block),
        AstExpr::Block(b) => block_leaves(b),
        // A `when` that is used as a statement: assume its arms are total.
        AstExpr::When { arms, .. } => !arms.is_empty() && arms.iter().all(|a| expr_leaves(&a.body)),
        _ => false,
    }
}

/// Whether a `break` (of any loop, conservatively) appears in `b`.
fn contains_break(b: &AstBlock) -> bool {
    fn s(st: &AstStmt) -> bool {
        match st {
            AstStmt::Break { .. } => true,
            AstStmt::Expr(e) => x(e),
            AstStmt::While { body, .. }
            | AstStmt::Loop { body, .. }
            | AstStmt::ForRange { body, .. }
            | AstStmt::ForEach { body, .. } => contains_break(body),
            _ => false,
        }
    }
    fn x(e: &AstExpr) -> bool {
        match e {
            AstExpr::If {
                then_block,
                else_block,
                ..
            } => contains_break(then_block) || else_block.as_ref().is_some_and(contains_break),
            AstExpr::Block(b) => contains_break(b),
            AstExpr::When { arms, .. } => arms.iter().any(|a| x(&a.body)),
            _ => false,
        }
    }
    b.stmts.iter().any(s) || b.tail.as_deref().is_some_and(x)
}
