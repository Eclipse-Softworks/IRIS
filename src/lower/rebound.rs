//! AST and THIR rebound-variable, and captured-mutation analyses.

use crate::parser::ast::{AstBlock, AstExpr, AstHandlerArm, AstStmt};

use super::control::Code;
use super::patterns::sure_names_in;
use super::{synth_marker_at, SynthMarker};
use crate::thir::{ThirBlock, ThirExpr, ThirExprKind, ThirStmt};

fn push_rebound_name(names: &mut Vec<String>, name: &str) {
    if name != "_" && !names.iter().any(|n| n == name) {
        names.push(name.to_string());
    }
}

/// Adds to `names` what `find` finds in a scope that has declared `own`:
/// those are its own variables, not the ones around it.
fn push_from_scope<'a>(
    names: &mut Vec<String>,
    own: impl IntoIterator<Item = &'a str>,
    find: impl FnOnce(&mut Vec<String>),
) {
    let mut found = Vec::new();
    find(&mut found);
    for name in own {
        found.retain(|n| n != name);
    }
    for name in &found {
        push_rebound_name(names, name);
    }
}

/// The variable that gets a new value when a part of it, `place`, is written:
/// `r` for `r.n`, `r.inner.n` and `r.row[i]`. None for `xs[i]`, whose elements
/// are written where they are.
fn changed_by_part_thir(place: &ThirExpr) -> Option<&str> {
    let (mut cur, mut part) = (place, false);
    loop {
        (cur, part) = match &cur.kind {
            ThirExprKind::Field { base, .. } | ThirExprKind::TupleIndex { base, .. } => {
                (base, true)
            }
            ThirExprKind::Index { base, .. } => (base, false),
            ThirExprKind::Value { name, .. } if part => return Some(name),
            _ => return None,
        };
    }
}

/// AST counterpart of [`changed_by_part_thir`].
fn changed_by_part(place: &AstExpr) -> Option<&str> {
    let (mut cur, mut part) = (place, false);
    loop {
        (cur, part) = match cur {
            AstExpr::FieldAccess { base, .. } | AstExpr::TupleIndex { base, .. } => (base, true),
            AstExpr::Index { base, .. } => (base, false),
            AstExpr::Ident(id) if part => return Some(&id.name),
            _ => return None,
        };
    }
}

pub(super) fn find_rebound_vars_thir_block(block: &crate::thir::ThirBlock) -> Vec<String> {
    let mut names = Vec::new();
    collect_rebound_vars_in_thir_block(block, &mut names);
    names
}

pub(super) fn collect_rebound_vars_in_thir_block(
    block: &crate::thir::ThirBlock,
    names: &mut Vec<String>,
) -> Option<()> {
    let mut own: Vec<&str> = Vec::new();
    for stmt in &block.stmts {
        push_from_scope(names, own.iter().copied(), |found| {
            let _ = collect_rebound_vars_in_thir_stmt(stmt, found);
        });
        own.extend(declared_thir(stmt));
    }
    if let Some(tail) = &block.tail {
        push_from_scope(names, own, |found| {
            let _ = collect_rebound_vars_in_thir_expr(tail, found);
        });
    }
    Some(())
}

pub(super) fn collect_rebound_vars_in_thir_stmt(
    stmt: &crate::thir::ThirStmt,
    names: &mut Vec<String>,
) -> Option<()> {
    match &stmt.kind {
        crate::thir::ThirStmtKind::Let { init, .. } => {
            collect_rebound_vars_in_thir_expr(init, names)?;
            Some(())
        }
        crate::thir::ThirStmtKind::Expr(e) => {
            collect_rebound_vars_in_thir_expr(e, names)?;
            Some(())
        }
        crate::thir::ThirStmtKind::While { cond, body, .. } => {
            collect_rebound_vars_in_thir_expr(cond, names)?;
            collect_rebound_vars_in_thir_block(body, names)?;
            Some(())
        }
        crate::thir::ThirStmtKind::Loop { body, .. } => {
            collect_rebound_vars_in_thir_block(body, names)?;
            Some(())
        }
        crate::thir::ThirStmtKind::ForRange {
            start,
            end,
            step,
            var,
            body,
            ..
        } => {
            collect_rebound_vars_in_thir_expr(start, names)?;
            collect_rebound_vars_in_thir_expr(end, names)?;
            if let Some(st) = step {
                collect_rebound_vars_in_thir_expr(st, names)?;
            }
            push_from_scope(names, [var.as_str()], |found| {
                let _ = collect_rebound_vars_in_thir_block(body, found);
            });
            Some(())
        }
        crate::thir::ThirStmtKind::ParFor {
            var,
            start,
            end,
            body,
            ..
        } => {
            collect_rebound_vars_in_thir_expr(start, names)?;
            collect_rebound_vars_in_thir_expr(end, names)?;
            push_from_scope(names, [var.as_str()], |found| {
                let _ = collect_rebound_vars_in_thir_block(body, found);
            });
            Some(())
        }
        crate::thir::ThirStmtKind::ForEach {
            var, iter, body, ..
        } => {
            collect_rebound_vars_in_thir_expr(iter, names)?;
            push_from_scope(names, [var.as_str()], |found| {
                let _ = collect_rebound_vars_in_thir_block(body, found);
            });
            Some(())
        }
        crate::thir::ThirStmtKind::Assign { target, value, .. } => {
            if let ThirExprKind::Value { name, .. } = &target.kind {
                push_rebound_name(names, name);
            } else if let Some(name) = changed_by_part_thir(target) {
                push_rebound_name(names, name);
            }
            collect_rebound_vars_in_thir_expr(target, names)?;
            collect_rebound_vars_in_thir_expr(value, names)?;
            Some(())
        }
        crate::thir::ThirStmtKind::Return(value) => {
            if let Some(value) = value {
                collect_rebound_vars_in_thir_expr(value, names)?;
            }
            Some(())
        }
        crate::thir::ThirStmtKind::Spawn { body, group } => {
            collect_rebound_vars_in_thir_block(body, names)?;
            if let Some(g) = group {
                collect_rebound_vars_in_thir_expr(g, names)?;
            }
            Some(())
        }
        crate::thir::ThirStmtKind::Mask { body, .. } => {
            collect_rebound_vars_in_thir_block(body, names)
        }
        crate::thir::ThirStmtKind::Handle { expr, arms, .. } => {
            collect_rebound_vars_in_thir_expr(expr, names)?;
            collect_rebound_vars_in_thir_handlers(arms, names);
            Some(())
        }
        crate::thir::ThirStmtKind::Defer(expr) | crate::thir::ThirStmtKind::Yield(expr) => {
            collect_rebound_vars_in_thir_expr(expr, names)
        }
        crate::thir::ThirStmtKind::Select { arms, default } => {
            for arm in arms {
                collect_rebound_vars_in_thir_expr(&arm.channel, names)?;
                push_from_scope(names, [arm.binding.as_str()], |found| {
                    let _ = collect_rebound_vars_in_thir_block(&arm.body, found);
                });
            }
            if let Some(d) = default {
                collect_rebound_vars_in_thir_block(d, names)?;
            }
            Some(())
        }
        crate::thir::ThirStmtKind::Break { .. } | crate::thir::ThirStmtKind::Continue { .. } => {
            Some(())
        }
    }
}

pub(super) fn collect_rebound_vars_in_thir_expr(
    expr: &crate::thir::ThirExpr,
    names: &mut Vec<String>,
) -> Option<()> {
    match &expr.kind {
        crate::thir::ThirExprKind::Literal(_) | crate::thir::ThirExprKind::Value { .. } => Some(()),
        // `&mut p.f` writes the field back after the call, rebinding `p`
        // (#193).
        crate::thir::ThirExprKind::RefMut(inner) => {
            if let Some(name) = changed_by_part_thir(inner) {
                push_rebound_name(names, name);
            }
            collect_rebound_vars_in_thir_expr(inner, names)
        }
        crate::thir::ThirExprKind::BinOp { lhs, rhs, .. } => {
            collect_rebound_vars_in_thir_expr(lhs, names)?;
            collect_rebound_vars_in_thir_expr(rhs, names)?;
            Some(())
        }
        crate::thir::ThirExprKind::UnaryOp { expr, .. }
        | crate::thir::ThirExprKind::Cast { expr, .. }
        | crate::thir::ThirExprKind::Await(expr)
        | crate::thir::ThirExprKind::Try(expr)
        | crate::thir::ThirExprKind::Ref(expr)
        | crate::thir::ThirExprKind::Deref(expr)
        | crate::thir::ThirExprKind::Move(expr)
        | crate::thir::ThirExprKind::Unsafe(expr)
        | crate::thir::ThirExprKind::Splat(expr) => {
            collect_rebound_vars_in_thir_expr(expr, names)?;
            Some(())
        }
        crate::thir::ThirExprKind::Call {
            args, named_args, ..
        } => {
            for a in args {
                collect_rebound_vars_in_thir_expr(a, names)?;
            }
            for (_, a) in named_args {
                collect_rebound_vars_in_thir_expr(a, names)?;
            }
            Some(())
        }
        crate::thir::ThirExprKind::MethodCall {
            receiver,
            method,
            args,
            ..
        } => {
            // `p.f.m()` with `m(self: &mut T)` writes `p.f` back (#194).
            if super::is_mut_self_method(method) {
                if let Some(name) = changed_by_part_thir(receiver) {
                    push_rebound_name(names, name);
                }
            }
            collect_rebound_vars_in_thir_expr(receiver, names)?;
            for a in args {
                collect_rebound_vars_in_thir_expr(a, names)?;
            }
            Some(())
        }
        crate::thir::ThirExprKind::Field { base, .. }
        | crate::thir::ThirExprKind::TupleIndex { base, .. }
        | crate::thir::ThirExprKind::Destructure { base, .. } => {
            collect_rebound_vars_in_thir_expr(base, names)?;
            Some(())
        }
        crate::thir::ThirExprKind::Mask { body, .. } => {
            collect_rebound_vars_in_thir_block(body, names)?;
            Some(())
        }
        crate::thir::ThirExprKind::StructLit { fields, spread, .. } => {
            for f in fields {
                collect_rebound_vars_in_thir_expr(&f.value, names)?;
            }
            if let Some(s) = spread {
                collect_rebound_vars_in_thir_expr(s, names)?;
            }
            Some(())
        }
        crate::thir::ThirExprKind::Raise { args, .. } => {
            for a in args {
                collect_rebound_vars_in_thir_expr(a, names)?;
            }
            Some(())
        }
        crate::thir::ThirExprKind::If {
            cond,
            then_block,
            else_block,
        } => {
            collect_rebound_vars_in_thir_expr(cond, names)?;
            collect_rebound_vars_in_thir_block(then_block, names)?;
            if let Some(else_block) = else_block {
                collect_rebound_vars_in_thir_block(else_block, names)?;
            }
            Some(())
        }
        crate::thir::ThirExprKind::Block(b) => collect_rebound_vars_in_thir_block(b, names),
        crate::thir::ThirExprKind::When {
            scrutinee, arms, ..
        } => {
            collect_rebound_vars_in_thir_expr(scrutinee, names)?;
            for arm in arms {
                push_from_scope(names, sure_names_in(&arm.pattern), |found| {
                    if let Some(guard) = &arm.guard {
                        let _ = collect_rebound_vars_in_thir_expr(guard, found);
                    }
                    let _ = collect_rebound_vars_in_thir_expr(&arm.body, found);
                });
            }
            Some(())
        }
        crate::thir::ThirExprKind::Handle { expr, arms, .. } => {
            collect_rebound_vars_in_thir_expr(expr, names)?;
            collect_rebound_vars_in_thir_handlers(arms, names);
            Some(())
        }
        crate::thir::ThirExprKind::TryCatch {
            body,
            catch_param,
            catch_body,
        } => {
            collect_rebound_vars_in_thir_expr(body, names)?;
            push_from_scope(names, [catch_param.as_str()], |found| {
                let _ = collect_rebound_vars_in_thir_expr(catch_body, found);
            });
            Some(())
        }
        crate::thir::ThirExprKind::NullCoal { expr, default } => {
            collect_rebound_vars_in_thir_expr(expr, names)?;
            collect_rebound_vars_in_thir_expr(default, names)?;
            Some(())
        }
        crate::thir::ThirExprKind::Map { entries, .. } => {
            for (k, v) in entries {
                collect_rebound_vars_in_thir_expr(k, names)?;
                collect_rebound_vars_in_thir_expr(v, names)?;
            }
            Some(())
        }
        crate::thir::ThirExprKind::Tuple(elements) | crate::thir::ThirExprKind::Array(elements) => {
            for el in elements {
                collect_rebound_vars_in_thir_expr(el, names)?;
            }
            Some(())
        }
        crate::thir::ThirExprKind::Index { base, indices } => {
            collect_rebound_vars_in_thir_expr(base, names)?;
            for i in indices {
                collect_rebound_vars_in_thir_expr(i, names)?;
            }
            Some(())
        }
        crate::thir::ThirExprKind::MacroCall { args, .. } => {
            for a in args {
                collect_rebound_vars_in_thir_expr(a, names)?;
            }
            Some(())
        }
        crate::thir::ThirExprKind::Lambda { params, body } => {
            push_from_scope(names, params.iter().map(|p| p.name.as_str()), |found| {
                let _ = collect_rebound_vars_in_thir_expr(body, found);
            });
            Some(())
        }
    }
}

fn collect_rebound_vars_in_thir_handlers(
    arms: &[crate::thir::ThirHandlerArm],
    names: &mut Vec<String>,
) {
    for arm in arms {
        let own = arm.params.iter().chain(&arm.resume_param);
        push_from_scope(names, own.map(String::as_str), |found| {
            let _ = collect_rebound_vars_in_thir_expr(&arm.body, found);
        });
    }
}

/// Whether `body` changes part of the variable `name` in place (`name[i] = v`)
/// or lends it with `&mut`. By name: a local that shadows it counts too, which
/// costs a parameter a copy it did not need.
pub(super) fn writes_into(body: &AstBlock, name: &str) -> bool {
    fn root_is(e: &AstExpr, name: &str) -> bool {
        match e {
            AstExpr::Ident(id) => id.name == name,
            AstExpr::Index { base, .. }
            | AstExpr::FieldAccess { base, .. }
            | AstExpr::TupleIndex { base, .. } => root_is(base, name),
            _ => false,
        }
    }
    fn stmts_write(stmts: &[AstStmt], name: &str) -> bool {
        stmts.iter().any(|s| match s {
            AstStmt::Assign { target, .. } => {
                !matches!(**target, AstExpr::Ident(_)) && root_is(target, name)
            }
            AstStmt::While { body, .. }
            | AstStmt::Loop { body, .. }
            | AstStmt::MaskStmt { body, .. }
            | AstStmt::ForRange { body, .. }
            | AstStmt::ParFor { body, .. }
            | AstStmt::ForEach { body, .. } => stmts_write(&body.stmts, name),
            AstStmt::Spawn { body, .. } => stmts_write(body, name),
            AstStmt::Select { arms, default, .. } => {
                arms.iter().any(|a| stmts_write(&a.body.stmts, name))
                    || default
                        .as_ref()
                        .is_some_and(|d| stmts_write(&d.stmts, name))
            }
            _ => false,
        })
    }
    if stmts_write(&body.stmts, name) {
        return true;
    }
    let mut found = false;
    crate::pass::lint::walk_block_exprs(body, &mut |e: &AstExpr| match e {
        AstExpr::RefMut { expr, .. } => found |= root_is(expr, name),
        AstExpr::If {
            then_block,
            else_block,
            ..
        } => {
            found |= stmts_write(&then_block.stmts, name)
                || else_block
                    .as_ref()
                    .is_some_and(|b| stmts_write(&b.stmts, name));
        }
        AstExpr::Block(b) | AstExpr::Mask { body: b, .. } => found |= stmts_write(&b.stmts, name),
        _ => {}
    });
    found
}

/// The variables that a part of the program lends mutably, and those it
/// changes. A name that is declared in it hides the variable around it, and
/// does not count.
#[derive(Default)]
pub(super) struct MutBorrows {
    /// Lent by `&mut name`. Such a variable is kept in a cell, so `&mut r`
    /// of a binding `r: &mut T` is a `&mut &mut T`.
    explicit: std::collections::HashSet<String>,
    /// Lent as the receiver of a `self: &mut T` method (#194). A binding
    /// that is already a `&mut T` is passed on as it is.
    receivers: std::collections::HashSet<String>,
    /// Assigned, or a part of it is.
    changed: std::collections::HashSet<String>,
}

impl MutBorrows {
    /// Whether a new binding `name`, which is a `&mut T` when
    /// `is_mut_ref`, must be kept in a cell. Before, a `&mut T` binding lent
    /// by `&mut name` was passed on as well, so `&mut p` of `p: &mut i64`
    /// became a `&mut i64` and `**pp = 99` was refused.
    pub(super) fn needs_cell(&self, name: &str, is_mut_ref: bool) -> bool {
        self.explicit.contains(name) || (!is_mut_ref && self.receivers.contains(name))
    }

    /// Whether `name` is assigned, or a part of it is.
    pub(super) fn changes(&self, name: &str) -> bool {
        self.changed.contains(name)
    }

    /// What `code` lends and changes of the variables around it. The body of
    /// a closure, a `spawn` or a `par for` in it is a function of its own,
    /// and is not looked into.
    pub(super) fn of(code: Code) -> MutBorrows {
        let mut lent = MutBorrows::default();
        match code {
            Code::Ast(e) => collect_mut_borrowed_in_expr(e, &mut lent),
            Code::AstBlock(b) => collect_mut_borrowed_in_block(b, &mut lent),
            Code::Thir(e) => collect_mut_borrowed_in_thir_expr(e, &mut lent),
            Code::ThirBlock(b) => collect_mut_borrowed_in_thir_block(b, &mut lent),
        }
        lent.changed.extend(code.assigns());
        lent
    }

    fn lends(&self, name: &str) -> bool {
        self.explicit.contains(name) || self.receivers.contains(name)
    }

    /// Adds what `find` finds in a scope that has declared `own`: those are
    /// its own variables, not the ones around it.
    fn add_scope<'a>(
        &mut self,
        own: impl IntoIterator<Item = &'a str>,
        find: impl FnOnce(&mut MutBorrows),
    ) {
        let mut found = MutBorrows::default();
        find(&mut found);
        for name in own {
            found.explicit.remove(name);
            found.receivers.remove(name);
        }
        self.explicit.extend(found.explicit);
        self.receivers.extend(found.receivers);
    }
}

/// The statements of a block and its value.
#[derive(Clone, Copy)]
pub(super) enum Stmts<'a> {
    Ast(&'a [AstStmt], Option<&'a AstExpr>),
    Thir(&'a [ThirStmt], Option<&'a ThirExpr>),
}

impl<'a> Stmts<'a> {
    pub(super) fn of_ast(block: &'a AstBlock) -> Stmts<'a> {
        Stmts::Ast(&block.stmts, block.tail.as_deref())
    }

    pub(super) fn of_thir(block: &'a ThirBlock) -> Stmts<'a> {
        Stmts::Thir(&block.stmts, block.tail.as_deref())
    }

    /// What each statement declares, and how the rest of the block lends it.
    pub(super) fn lends(self) -> Vec<MutBorrows> {
        let mut anywhere = MutBorrows::default();
        let (names, declares): (Vec<Vec<&str>>, _) = match self {
            Stmts::Ast(stmts, tail) => {
                for stmt in stmts {
                    collect_mut_borrowed_in_stmt(stmt, &mut anywhere);
                }
                if let Some(tail) = tail {
                    collect_mut_borrowed_in_expr(tail, &mut anywhere);
                }
                (stmts.iter().map(declared).collect(), stmts.len())
            }
            Stmts::Thir(stmts, tail) => {
                for stmt in stmts {
                    collect_mut_borrowed_in_thir_stmt(stmt, &mut anywhere);
                }
                if let Some(tail) = tail {
                    collect_mut_borrowed_in_thir_expr(tail, &mut anywhere);
                }
                let own = |s: &'a ThirStmt| declared_thir(s).into_iter().collect();
                (stmts.iter().map(own).collect(), stmts.len())
            }
        };
        (0..declares)
            .map(|at| {
                let mut lent = MutBorrows::default();
                if names[at].iter().any(|name| anywhere.lends(name)) {
                    self.after(at).collect(&mut lent);
                }
                lent
            })
            .collect()
    }

    fn after(self, at: usize) -> Stmts<'a> {
        match self {
            Stmts::Ast(stmts, tail) => Stmts::Ast(&stmts[at + 1..], tail),
            Stmts::Thir(stmts, tail) => Stmts::Thir(&stmts[at + 1..], tail),
        }
    }

    fn collect(self, out: &mut MutBorrows) {
        let mut own: Vec<&str> = Vec::new();
        match self {
            Stmts::Ast(stmts, tail) => {
                for stmt in stmts {
                    out.add_scope(own.iter().copied(), |found| {
                        collect_mut_borrowed_in_stmt(stmt, found)
                    });
                    own.extend(declared(stmt));
                }
                if let Some(tail) = tail {
                    out.add_scope(own, |found| collect_mut_borrowed_in_expr(tail, found));
                }
            }
            Stmts::Thir(stmts, tail) => {
                for stmt in stmts {
                    out.add_scope(own.iter().copied(), |found| {
                        collect_mut_borrowed_in_thir_stmt(stmt, found)
                    });
                    own.extend(declared_thir(stmt));
                }
                if let Some(tail) = tail {
                    out.add_scope(own, |found| collect_mut_borrowed_in_thir_expr(tail, found));
                }
            }
        }
    }
}

/// The names that `stmt` declares for the statements after it.
fn declared(stmt: &AstStmt) -> Vec<&str> {
    match stmt {
        AstStmt::Let { name, .. } => vec![&name.name],
        AstStmt::LetTuple { names, .. } => names.iter().map(|n| n.name.as_str()).collect(),
        _ => Vec::new(),
    }
}

fn declared_thir(stmt: &ThirStmt) -> Option<&str> {
    match &stmt.kind {
        crate::thir::ThirStmtKind::Let { name, .. } => Some(name),
        _ => None,
    }
}

fn collect_mut_borrowed_in_block(block: &AstBlock, out: &mut MutBorrows) {
    if block.stmts.is_empty() && block.tail.is_none() {
        match synth_marker_at(block.span) {
            Some(SynthMarker::Block(tb)) => {
                collect_mut_borrowed_in_thir_block(&tb, out);
                return;
            }
            Some(SynthMarker::Expr(e)) => {
                collect_mut_borrowed_in_thir_expr(&e, out);
                return;
            }
            Some(SynthMarker::Default(_)) => return,
            None => {
                if let Some(tb) = crate::thir::block_at(block.span) {
                    collect_mut_borrowed_in_thir_block(&tb, out);
                    return;
                }
            }
        }
    }
    Stmts::of_ast(block).collect(out);
}

fn collect_mut_borrowed_in_stmt(stmt: &AstStmt, out: &mut MutBorrows) {
    match stmt {
        AstStmt::Let { init, .. } | AstStmt::LetTuple { init, .. } => {
            collect_mut_borrowed_in_expr(init, out)
        }
        AstStmt::Expr(expr) | AstStmt::Defer { expr, .. } | AstStmt::Yield { expr, .. } => {
            collect_mut_borrowed_in_expr(expr, out)
        }
        AstStmt::Assign { target, value, .. } => {
            collect_mut_borrowed_in_expr(target, out);
            collect_mut_borrowed_in_expr(value, out);
        }
        AstStmt::Return { value, .. } => {
            if let Some(e) = value {
                collect_mut_borrowed_in_expr(e, out);
            }
        }
        AstStmt::While { cond, body, .. } => {
            collect_mut_borrowed_in_expr(cond, out);
            collect_mut_borrowed_in_block(body, out);
        }
        AstStmt::Loop { body, .. } | AstStmt::MaskStmt { body, .. } => {
            collect_mut_borrowed_in_block(body, out);
        }
        AstStmt::ForRange {
            start,
            end,
            step,
            var,
            body,
            ..
        } => {
            collect_mut_borrowed_in_expr(start, out);
            collect_mut_borrowed_in_expr(end, out);
            if let Some(s) = step {
                collect_mut_borrowed_in_expr(s, out);
            }
            out.add_scope([var.name.as_str()], |found| {
                collect_mut_borrowed_in_block(body, found)
            });
        }
        AstStmt::ForEach {
            var, iter, body, ..
        } => {
            collect_mut_borrowed_in_expr(iter, out);
            out.add_scope([var.name.as_str()], |found| {
                collect_mut_borrowed_in_block(body, found)
            });
        }
        AstStmt::HandleStmt { expr, arms, .. } => {
            collect_mut_borrowed_in_expr(expr, out);
            for arm in arms {
                let own = arm.params.iter().chain(&arm.resume_param);
                out.add_scope(own.map(|p| p.name.as_str()), |found| {
                    collect_mut_borrowed_in_expr(&arm.body, found)
                });
            }
        }
        AstStmt::Select { arms, default, .. } => {
            for arm in arms {
                collect_mut_borrowed_in_expr(&arm.channel, out);
                out.add_scope([arm.binding.as_str()], |found| {
                    collect_mut_borrowed_in_block(&arm.body, found)
                });
            }
            if let Some(d) = default {
                collect_mut_borrowed_in_block(d, out);
            }
        }
        AstStmt::Break { .. }
        | AstStmt::Continue { .. }
        | AstStmt::Spawn { .. }
        | AstStmt::ParFor { .. } => {}
    }
}

pub(super) fn unwrap_mut_borrow_target_ast(expr: &AstExpr) -> Option<&str> {
    match expr {
        AstExpr::Ident(id) => Some(&id.name),
        AstExpr::Unsafe { body, .. } => unwrap_mut_borrow_target_ast(body),
        AstExpr::Block(b) if b.stmts.is_empty() => {
            b.tail.as_deref().and_then(unwrap_mut_borrow_target_ast)
        }
        _ => None,
    }
}

fn collect_mut_borrowed_in_expr(expr: &AstExpr, out: &mut MutBorrows) {
    match expr {
        AstExpr::RefMut { expr: inner, .. } => {
            if let Some(name) = unwrap_mut_borrow_target_ast(inner) {
                out.explicit.insert(name.to_string());
            }
            collect_mut_borrowed_in_expr(inner, out);
        }
        AstExpr::UnaryOp { expr: inner, .. }
        | AstExpr::Cast { expr: inner, .. }
        | AstExpr::FieldAccess { base: inner, .. }
        | AstExpr::TupleIndex { base: inner, .. }
        | AstExpr::Await { expr: inner, .. }
        | AstExpr::Try { expr: inner, .. }
        | AstExpr::Ref { expr: inner, .. }
        | AstExpr::Deref { expr: inner, .. }
        | AstExpr::Move { expr: inner, .. }
        | AstExpr::Splat { expr: inner, .. }
        | AstExpr::Unsafe { body: inner, .. } => collect_mut_borrowed_in_expr(inner, out),
        AstExpr::BinOp { lhs, rhs, .. }
        | AstExpr::NullCoal {
            expr: lhs,
            default: rhs,
            ..
        } => {
            collect_mut_borrowed_in_expr(lhs, out);
            collect_mut_borrowed_in_expr(rhs, out);
        }
        AstExpr::TryCatch {
            body,
            catch_param,
            catch_body,
            ..
        } => {
            collect_mut_borrowed_in_expr(body, out);
            out.add_scope([catch_param.as_str()], |found| {
                collect_mut_borrowed_in_expr(catch_body, found)
            });
        }
        AstExpr::Call {
            args, named_args, ..
        } => {
            for a in args {
                collect_mut_borrowed_in_expr(a, out);
            }
            for (_, a) in named_args {
                collect_mut_borrowed_in_expr(a, out);
            }
        }
        AstExpr::MethodCall {
            base, method, args, ..
        } => {
            // `x.m()` with `m(self: &mut T)` lends `x` as `&mut x` does (#194).
            if super::is_mut_self_method(method) {
                if let Some(name) = unwrap_mut_borrow_target_ast(base) {
                    out.receivers.insert(name.to_string());
                }
            }
            collect_mut_borrowed_in_expr(base, out);
            for a in args {
                collect_mut_borrowed_in_expr(a, out);
            }
        }
        AstExpr::Raise { args, .. } | AstExpr::MacroCall { args, .. } => {
            for a in args {
                collect_mut_borrowed_in_expr(a, out);
            }
        }
        AstExpr::If {
            cond,
            then_block,
            else_block,
            ..
        } => {
            collect_mut_borrowed_in_expr(cond, out);
            collect_mut_borrowed_in_block(then_block, out);
            if let Some(eb) = else_block {
                collect_mut_borrowed_in_block(eb, out);
            }
        }
        AstExpr::Block(b) | AstExpr::Mask { body: b, .. } => {
            collect_mut_borrowed_in_block(b, out);
        }
        AstExpr::Index { base, indices, .. } => {
            collect_mut_borrowed_in_expr(base, out);
            for i in indices {
                collect_mut_borrowed_in_expr(i, out);
            }
        }
        AstExpr::StructLit { fields, spread, .. } => {
            for (_, v) in fields {
                collect_mut_borrowed_in_expr(v, out);
            }
            if let Some(s) = spread {
                collect_mut_borrowed_in_expr(s, out);
            }
        }
        AstExpr::When {
            scrutinee, arms, ..
        } => {
            collect_mut_borrowed_in_expr(scrutinee, out);
            for arm in arms {
                out.add_scope(sure_names_in(&arm.pattern), |found| {
                    if let Some(g) = &arm.guard {
                        collect_mut_borrowed_in_expr(g, found);
                    }
                    collect_mut_borrowed_in_expr(&arm.body, found);
                });
            }
        }
        AstExpr::Handle { expr, arms, .. } => {
            collect_mut_borrowed_in_expr(expr, out);
            for arm in arms {
                let own = arm.params.iter().chain(&arm.resume_param);
                out.add_scope(own.map(|p| p.name.as_str()), |found| {
                    collect_mut_borrowed_in_expr(&arm.body, found)
                });
            }
        }
        AstExpr::Tuple { elements, .. }
        | AstExpr::ArrayLit {
            elems: elements, ..
        } => {
            for e in elements {
                collect_mut_borrowed_in_expr(e, out);
            }
        }
        AstExpr::MapLiteral { entries, .. } => {
            for (k, v) in entries {
                collect_mut_borrowed_in_expr(k, out);
                collect_mut_borrowed_in_expr(v, out);
            }
        }
        AstExpr::Ident(_)
        | AstExpr::IntLit { .. }
        | AstExpr::FloatLit { .. }
        | AstExpr::BoolLit { .. }
        | AstExpr::StringLit { .. }
        | AstExpr::Lambda { .. } => {}
    }
}

fn collect_mut_borrowed_in_thir_block(block: &ThirBlock, out: &mut MutBorrows) {
    Stmts::of_thir(block).collect(out);
}

fn collect_mut_borrowed_in_thir_stmt(stmt: &crate::thir::ThirStmt, out: &mut MutBorrows) {
    use crate::thir::ThirStmtKind;
    match &stmt.kind {
        ThirStmtKind::Let { init, .. } => collect_mut_borrowed_in_thir_expr(init, out),
        ThirStmtKind::Expr(e) | ThirStmtKind::Defer(e) | ThirStmtKind::Yield(e) => {
            collect_mut_borrowed_in_thir_expr(e, out)
        }
        ThirStmtKind::Assign { target, value, .. } => {
            collect_mut_borrowed_in_thir_expr(target, out);
            collect_mut_borrowed_in_thir_expr(value, out);
        }
        ThirStmtKind::Return(value) => {
            if let Some(e) = value {
                collect_mut_borrowed_in_thir_expr(e, out);
            }
        }
        ThirStmtKind::While { cond, body, .. } => {
            collect_mut_borrowed_in_thir_expr(cond, out);
            collect_mut_borrowed_in_thir_block(body, out);
        }
        ThirStmtKind::Loop { body, .. } | ThirStmtKind::Mask { body, .. } => {
            collect_mut_borrowed_in_thir_block(body, out);
        }
        ThirStmtKind::ForRange {
            start,
            end,
            step,
            var,
            body,
            ..
        } => {
            collect_mut_borrowed_in_thir_expr(start, out);
            collect_mut_borrowed_in_thir_expr(end, out);
            if let Some(s) = step {
                collect_mut_borrowed_in_thir_expr(s, out);
            }
            out.add_scope([var.as_str()], |found| {
                collect_mut_borrowed_in_thir_block(body, found)
            });
        }
        ThirStmtKind::ForEach {
            var, iter, body, ..
        } => {
            collect_mut_borrowed_in_thir_expr(iter, out);
            out.add_scope([var.as_str()], |found| {
                collect_mut_borrowed_in_thir_block(body, found)
            });
        }
        ThirStmtKind::Handle { expr, arms, .. } => {
            collect_mut_borrowed_in_thir_expr(expr, out);
            for arm in arms {
                let own = arm.params.iter().chain(&arm.resume_param);
                out.add_scope(own.map(String::as_str), |found| {
                    collect_mut_borrowed_in_thir_expr(&arm.body, found)
                });
            }
        }
        ThirStmtKind::Select { arms, default } => {
            for arm in arms {
                collect_mut_borrowed_in_thir_expr(&arm.channel, out);
                out.add_scope([arm.binding.as_str()], |found| {
                    collect_mut_borrowed_in_thir_block(&arm.body, found)
                });
            }
            if let Some(d) = default {
                collect_mut_borrowed_in_thir_block(d, out);
            }
        }
        ThirStmtKind::Break { .. }
        | ThirStmtKind::Continue { .. }
        | ThirStmtKind::Spawn { .. }
        | ThirStmtKind::ParFor { .. } => {}
    }
}

pub(super) fn unwrap_mut_borrow_target_thir(expr: &crate::thir::ThirExpr) -> Option<&str> {
    match &expr.kind {
        ThirExprKind::Value { name, .. } => Some(name.as_str()),
        ThirExprKind::Unsafe(inner) => unwrap_mut_borrow_target_thir(inner),
        ThirExprKind::Block(b) if b.stmts.is_empty() => {
            b.tail.as_deref().and_then(unwrap_mut_borrow_target_thir)
        }
        _ => None,
    }
}

fn collect_mut_borrowed_in_thir_expr(expr: &crate::thir::ThirExpr, out: &mut MutBorrows) {
    match &expr.kind {
        ThirExprKind::RefMut(inner) => {
            if let Some(name) = unwrap_mut_borrow_target_thir(inner) {
                out.explicit.insert(name.to_string());
            }
            collect_mut_borrowed_in_thir_expr(inner, out);
        }
        ThirExprKind::UnaryOp { expr: inner, .. }
        | ThirExprKind::Cast { expr: inner, .. }
        | ThirExprKind::Field { base: inner, .. }
        | ThirExprKind::TupleIndex { base: inner, .. }
        | ThirExprKind::Destructure { base: inner, .. }
        | ThirExprKind::Await(inner)
        | ThirExprKind::Try(inner)
        | ThirExprKind::Ref(inner)
        | ThirExprKind::Deref(inner)
        | ThirExprKind::Move(inner)
        | ThirExprKind::Splat(inner)
        | ThirExprKind::Unsafe(inner) => collect_mut_borrowed_in_thir_expr(inner, out),
        ThirExprKind::BinOp { lhs, rhs, .. }
        | ThirExprKind::NullCoal {
            expr: lhs,
            default: rhs,
        } => {
            collect_mut_borrowed_in_thir_expr(lhs, out);
            collect_mut_borrowed_in_thir_expr(rhs, out);
        }
        ThirExprKind::TryCatch {
            body,
            catch_param,
            catch_body,
        } => {
            collect_mut_borrowed_in_thir_expr(body, out);
            out.add_scope([catch_param.as_str()], |found| {
                collect_mut_borrowed_in_thir_expr(catch_body, found)
            });
        }
        ThirExprKind::Call {
            args, named_args, ..
        } => {
            for a in args {
                collect_mut_borrowed_in_thir_expr(a, out);
            }
            for (_, a) in named_args {
                collect_mut_borrowed_in_thir_expr(a, out);
            }
        }
        ThirExprKind::MethodCall {
            receiver,
            method,
            args,
            ..
        } => {
            // `x.m()` with `m(self: &mut T)` lends `x` as `&mut x` does (#194).
            if super::is_mut_self_method(method) {
                if let Some(name) = unwrap_mut_borrow_target_thir(receiver) {
                    out.receivers.insert(name.to_string());
                }
            }
            collect_mut_borrowed_in_thir_expr(receiver, out);
            for a in args {
                collect_mut_borrowed_in_thir_expr(a, out);
            }
        }
        ThirExprKind::Raise { args, .. } | ThirExprKind::MacroCall { args, .. } => {
            for a in args {
                collect_mut_borrowed_in_thir_expr(a, out);
            }
        }
        ThirExprKind::If {
            cond,
            then_block,
            else_block,
        } => {
            collect_mut_borrowed_in_thir_expr(cond, out);
            collect_mut_borrowed_in_thir_block(then_block, out);
            if let Some(eb) = else_block {
                collect_mut_borrowed_in_thir_block(eb, out);
            }
        }
        ThirExprKind::Block(b) | ThirExprKind::Mask { body: b, .. } => {
            collect_mut_borrowed_in_thir_block(b, out);
        }
        ThirExprKind::Index { base, indices } => {
            collect_mut_borrowed_in_thir_expr(base, out);
            for i in indices {
                collect_mut_borrowed_in_thir_expr(i, out);
            }
        }
        ThirExprKind::StructLit { fields, spread, .. } => {
            for f in fields {
                collect_mut_borrowed_in_thir_expr(&f.value, out);
            }
            if let Some(s) = spread {
                collect_mut_borrowed_in_thir_expr(s, out);
            }
        }
        ThirExprKind::When { scrutinee, arms } => {
            collect_mut_borrowed_in_thir_expr(scrutinee, out);
            for arm in arms {
                out.add_scope(sure_names_in(&arm.pattern), |found| {
                    if let Some(g) = &arm.guard {
                        collect_mut_borrowed_in_thir_expr(g, found);
                    }
                    collect_mut_borrowed_in_thir_expr(&arm.body, found);
                });
            }
        }
        ThirExprKind::Handle { expr, arms, .. } => {
            collect_mut_borrowed_in_thir_expr(expr, out);
            for arm in arms {
                let own = arm.params.iter().chain(&arm.resume_param);
                out.add_scope(own.map(String::as_str), |found| {
                    collect_mut_borrowed_in_thir_expr(&arm.body, found)
                });
            }
        }
        ThirExprKind::Tuple(elems) | ThirExprKind::Array(elems) => {
            for e in elems {
                collect_mut_borrowed_in_thir_expr(e, out);
            }
        }
        ThirExprKind::Map { entries, .. } => {
            for (k, v) in entries {
                collect_mut_borrowed_in_thir_expr(k, out);
                collect_mut_borrowed_in_thir_expr(v, out);
            }
        }
        ThirExprKind::Value { .. } | ThirExprKind::Literal(_) | ThirExprKind::Lambda { .. } => {}
    }
}

/// The names that `block` assigns, at any depth. A name it declares hides an
/// outer variable rather than changing it: counted as a change, a `val a` in
/// a loop inside a loop left the outer `a` without a value (#255).
pub(super) fn find_rebound_vars(block: &AstBlock) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    if block.stmts.is_empty() && block.tail.is_none() {
        // Synthetic marker (see lower_expr): walk the THIR block it stands for.
        let marker = synth_marker_at(block.span);
        let tb = match marker {
            Some(SynthMarker::Block(tb)) => Some(tb),
            Some(SynthMarker::Expr(_) | SynthMarker::Default(_)) => None,
            None => crate::thir::block_at(block.span),
        };
        if let Some(tb) = tb {
            let _ = collect_rebound_vars_in_thir_block(&tb, &mut names);
            names.sort();
            names.dedup();
            return names;
        }
    }
    collect_rebound_vars_in_block(block, &mut names);
    names
}

pub(super) fn collect_rebound_vars_in_block(block: &AstBlock, names: &mut Vec<String>) {
    if block.stmts.is_empty() && block.tail.is_none() {
        // Synthetic marker (see lower_expr): facts live in the THIR registry
        // payload, not in the AST.
        match synth_marker_at(block.span) {
            Some(SynthMarker::Block(tb)) => {
                let _ = collect_rebound_vars_in_thir_block(&tb, names);
                return;
            }
            Some(SynthMarker::Expr(e)) => {
                collect_rebound_vars_in_thir_expr(&e, names)
                    .map(|_| ())
                    .unwrap_or(());
                return;
            }
            Some(SynthMarker::Default(_)) => return,
            None => {
                if let Some(tb) = crate::thir::block_at(block.span) {
                    let _ = collect_rebound_vars_in_thir_block(&tb, names);
                    return;
                }
            }
        }
    }
    collect_rebound_vars_in_scope(&block.stmts, block.tail.as_deref(), names);
}

fn collect_rebound_vars_in_scope(
    stmts: &[AstStmt],
    tail: Option<&AstExpr>,
    names: &mut Vec<String>,
) {
    let mut own: Vec<&str> = Vec::new();
    for stmt in stmts {
        push_from_scope(names, own.iter().copied(), |found| {
            collect_rebound_vars_in_stmt(stmt, found);
        });
        own.extend(declared(stmt));
    }
    if let Some(tail) = tail {
        push_from_scope(names, own, |found| {
            collect_rebound_vars_in_expr(tail, found)
        });
    }
}

pub(super) fn collect_rebound_vars_in_stmt(stmt: &AstStmt, names: &mut Vec<String>) {
    match stmt {
        AstStmt::Let { init, .. } => {
            collect_rebound_vars_in_expr(init, names);
        }
        AstStmt::Expr(expr) => collect_rebound_vars_in_expr(expr, names),
        AstStmt::While { cond, body, .. } => {
            collect_rebound_vars_in_expr(cond, names);
            collect_rebound_vars_in_block(body, names);
        }
        AstStmt::Loop { body, .. } => {
            collect_rebound_vars_in_block(body, names);
        }
        AstStmt::Break { .. } | AstStmt::Continue { .. } => {}
        AstStmt::ForRange {
            start,
            end,
            step,
            var,
            body,
            ..
        } => {
            collect_rebound_vars_in_expr(start, names);
            collect_rebound_vars_in_expr(end, names);
            if let Some(step) = step {
                collect_rebound_vars_in_expr(step, names);
            }
            push_from_scope(names, [var.name.as_str()], |found| {
                collect_rebound_vars_in_block(body, found);
            });
        }
        AstStmt::ParFor {
            var,
            start,
            end,
            body,
            ..
        } => {
            collect_rebound_vars_in_expr(start, names);
            collect_rebound_vars_in_expr(end, names);
            push_from_scope(names, [var.name.as_str()], |found| {
                collect_rebound_vars_in_block(body, found);
            });
        }
        AstStmt::Assign { target, value, .. } => {
            if let AstExpr::Ident(ident) = target.as_ref() {
                push_rebound_name(names, &ident.name);
            } else if let Some(name) = changed_by_part(target) {
                push_rebound_name(names, name);
            }
            collect_rebound_vars_in_expr(target, names);
            collect_rebound_vars_in_expr(value, names);
        }
        AstStmt::LetTuple { init, .. } => {
            collect_rebound_vars_in_expr(init, names);
        }
        AstStmt::Return { value, .. } => {
            if let Some(value) = value {
                collect_rebound_vars_in_expr(value, names);
            }
        }
        AstStmt::Spawn { body, .. } => {
            collect_rebound_vars_in_scope(body, None, names);
        }
        AstStmt::ForEach {
            var, iter, body, ..
        } => {
            collect_rebound_vars_in_expr(iter, names);
            push_from_scope(names, [var.name.as_str()], |found| {
                collect_rebound_vars_in_block(body, found);
            });
        }
        AstStmt::MaskStmt { body, .. } => collect_rebound_vars_in_block(body, names),
        AstStmt::HandleStmt { expr, arms, .. } => {
            collect_rebound_vars_in_expr(expr, names);
            collect_rebound_vars_in_handlers(arms, names);
        }
        AstStmt::Defer { expr, .. } => collect_rebound_vars_in_expr(expr, names),
        AstStmt::Yield { expr, .. } => {
            collect_rebound_vars_in_expr(expr, names);
        }
        AstStmt::Select { arms, default, .. } => {
            for arm in arms {
                collect_rebound_vars_in_expr(&arm.channel, names);
                push_from_scope(names, [arm.binding.as_str()], |found| {
                    collect_rebound_vars_in_block(&arm.body, found);
                });
            }
            if let Some(d) = default {
                collect_rebound_vars_in_block(d, names);
            }
        }
    }
}

/// Builtins that change which elements a collection has. First argument is the
/// target. A pass may set its own element of a list (`own_parts`).
const MUTATING_COLLECTION_BUILTINS: &[&str] = &[
    "push",
    "pop",
    "list_push",
    "list_pop",
    "list_insert",
    "list_remove",
    "list_sort",
    "map_set",
    "map_insert",
    "map_remove",
];

/// Find the first call of a mutating collection builtin whose target is one of
/// `captured`. Records `(collection name, builtin name)`.
///
/// Deliberately conservative: it only inspects statement and expression forms
/// that can contain a call, so an unhandled form yields a missed violation
/// rather than a spurious one.
pub(super) fn find_captured_mutation(
    block: &AstBlock,
    captured: &std::collections::HashSet<&str>,
    out: &mut Option<(String, String)>,
) {
    for stmt in &block.stmts {
        find_captured_mutation_stmt(stmt, captured, out);
    }
    if let Some(tail) = &block.tail {
        find_captured_mutation_expr(tail, captured, out);
    }
}

pub(super) fn find_captured_mutation_stmt(
    stmt: &AstStmt,
    captured: &std::collections::HashSet<&str>,
    out: &mut Option<(String, String)>,
) {
    if out.is_some() {
        return;
    }
    match stmt {
        AstStmt::Expr(e) => find_captured_mutation_expr(e, captured, out),
        AstStmt::Let { init, .. } => find_captured_mutation_expr(init, captured, out),
        AstStmt::Assign { value, .. } => find_captured_mutation_expr(value, captured, out),
        AstStmt::Return { value: Some(e), .. } => find_captured_mutation_expr(e, captured, out),
        AstStmt::While { body, cond, .. } => {
            find_captured_mutation_expr(cond, captured, out);
            find_captured_mutation(body, captured, out);
        }
        AstStmt::Loop { body, .. } => find_captured_mutation(body, captured, out),
        AstStmt::ForRange { body, .. } => find_captured_mutation(body, captured, out),
        AstStmt::ForEach { body, .. } => find_captured_mutation(body, captured, out),
        AstStmt::ParFor { body, .. } => find_captured_mutation(body, captured, out),
        _ => {}
    }
}

pub(super) fn find_captured_mutation_expr(
    expr: &AstExpr,
    captured: &std::collections::HashSet<&str>,
    out: &mut Option<(String, String)>,
) {
    if out.is_some() {
        return;
    }
    match expr {
        AstExpr::Call { callee, args, .. } => {
            if MUTATING_COLLECTION_BUILTINS.contains(&callee.name.as_str()) {
                if let Some(AstExpr::Ident(target)) = args.first() {
                    if captured.contains(target.name.as_str()) {
                        *out = Some((target.name.clone(), callee.name.clone()));
                        return;
                    }
                }
            }
            for a in args {
                find_captured_mutation_expr(a, captured, out);
            }
        }
        AstExpr::BinOp { lhs, rhs, .. } => {
            find_captured_mutation_expr(lhs, captured, out);
            find_captured_mutation_expr(rhs, captured, out);
        }
        AstExpr::UnaryOp { expr, .. } => find_captured_mutation_expr(expr, captured, out),
        AstExpr::If {
            cond,
            then_block,
            else_block,
            ..
        } => {
            find_captured_mutation_expr(cond, captured, out);
            find_captured_mutation(then_block, captured, out);
            if let Some(eb) = else_block {
                find_captured_mutation(eb, captured, out);
            }
        }
        AstExpr::Block(b) => find_captured_mutation(b, captured, out),
        _ => {}
    }
}

pub(super) fn find_captured_mutation_thir(
    block: &crate::thir::ThirBlock,
    captured: &std::collections::HashSet<&str>,
    out: &mut Option<(String, String)>,
) {
    for stmt in &block.stmts {
        find_captured_mutation_thir_stmt(stmt, captured, out);
    }
    if let Some(tail) = &block.tail {
        find_captured_mutation_thir_expr(tail, captured, out);
    }
}

pub(super) fn find_captured_mutation_thir_stmt(
    stmt: &crate::thir::ThirStmt,
    captured: &std::collections::HashSet<&str>,
    out: &mut Option<(String, String)>,
) {
    if out.is_some() {
        return;
    }
    match &stmt.kind {
        crate::thir::ThirStmtKind::Expr(e) => find_captured_mutation_thir_expr(e, captured, out),
        crate::thir::ThirStmtKind::Let { init, .. } => {
            find_captured_mutation_thir_expr(init, captured, out)
        }
        crate::thir::ThirStmtKind::Assign { value, .. } => {
            find_captured_mutation_thir_expr(value, captured, out)
        }
        crate::thir::ThirStmtKind::Return(Some(e)) => {
            find_captured_mutation_thir_expr(e, captured, out)
        }
        crate::thir::ThirStmtKind::While { body, cond, .. } => {
            find_captured_mutation_thir_expr(cond, captured, out);
            find_captured_mutation_thir(body, captured, out);
        }
        crate::thir::ThirStmtKind::Loop { body, .. } => {
            find_captured_mutation_thir(body, captured, out)
        }
        crate::thir::ThirStmtKind::ForRange { body, .. } => {
            find_captured_mutation_thir(body, captured, out)
        }
        crate::thir::ThirStmtKind::ForEach { body, .. } => {
            find_captured_mutation_thir(body, captured, out)
        }
        crate::thir::ThirStmtKind::ParFor { body, .. } => {
            find_captured_mutation_thir(body, captured, out)
        }
        _ => {}
    }
}

pub(super) fn find_captured_mutation_thir_expr(
    expr: &crate::thir::ThirExpr,
    captured: &std::collections::HashSet<&str>,
    out: &mut Option<(String, String)>,
) {
    if out.is_some() {
        return;
    }
    match &expr.kind {
        crate::thir::ThirExprKind::Call { callee, args, .. } => {
            if MUTATING_COLLECTION_BUILTINS.contains(&callee.as_str()) {
                if let Some(first) = args.first() {
                    if let crate::thir::ThirExprKind::Value { name, .. } = &first.kind {
                        if captured.contains(name.as_str()) {
                            *out = Some((name.clone(), callee.clone()));
                            return;
                        }
                    }
                }
            }
            for a in args {
                find_captured_mutation_thir_expr(a, captured, out);
            }
        }
        crate::thir::ThirExprKind::BinOp { lhs, rhs, .. } => {
            find_captured_mutation_thir_expr(lhs, captured, out);
            find_captured_mutation_thir_expr(rhs, captured, out);
        }
        crate::thir::ThirExprKind::UnaryOp { expr, .. } => {
            find_captured_mutation_thir_expr(expr, captured, out)
        }
        crate::thir::ThirExprKind::If {
            cond,
            then_block,
            else_block,
            ..
        } => {
            find_captured_mutation_thir_expr(cond, captured, out);
            find_captured_mutation_thir(then_block, captured, out);
            if let Some(eb) = else_block {
                find_captured_mutation_thir(eb, captured, out);
            }
        }
        crate::thir::ThirExprKind::Block(b) => find_captured_mutation_thir(b, captured, out),
        _ => {}
    }
}

fn collect_rebound_vars_in_handlers(arms: &[AstHandlerArm], names: &mut Vec<String>) {
    for arm in arms {
        let own = arm.params.iter().chain(&arm.resume_param);
        push_from_scope(names, own.map(|p| p.name.as_str()), |found| {
            collect_rebound_vars_in_expr(&arm.body, found);
        });
    }
}

pub(super) fn collect_rebound_vars_in_expr(expr: &AstExpr, names: &mut Vec<String>) {
    match expr {
        AstExpr::Ident(_)
        | AstExpr::IntLit { .. }
        | AstExpr::FloatLit { .. }
        | AstExpr::BoolLit { .. }
        | AstExpr::StringLit { .. } => {}
        AstExpr::BinOp { lhs, rhs, .. } => {
            collect_rebound_vars_in_expr(lhs, names);
            collect_rebound_vars_in_expr(rhs, names);
        }
        AstExpr::Call {
            args, named_args, ..
        } => {
            for arg in args.iter().chain(named_args.iter().map(|(_, arg)| arg)) {
                collect_rebound_vars_in_expr(arg, names);
            }
        }
        AstExpr::Tuple { elements, .. } => {
            for element in elements {
                collect_rebound_vars_in_expr(element, names);
            }
        }
        AstExpr::UnaryOp { expr, .. }
        | AstExpr::Cast { expr, .. }
        | AstExpr::Await { expr, .. }
        | AstExpr::Try { expr, .. } => {
            collect_rebound_vars_in_expr(expr, names);
        }
        AstExpr::Lambda { params, body, .. } => {
            let own = params.iter().map(|p| p.name.name.as_str());
            push_from_scope(names, own, |found| {
                collect_rebound_vars_in_expr(body, found)
            });
        }
        AstExpr::If {
            cond,
            then_block,
            else_block,
            ..
        } => {
            collect_rebound_vars_in_expr(cond, names);
            collect_rebound_vars_in_block(then_block, names);
            if let Some(else_block) = else_block {
                collect_rebound_vars_in_block(else_block, names);
            }
        }
        AstExpr::Block(block) => {
            // Synthetic marker (see lower_expr): the block carries no AST, all
            // the facts live in the THIR registry payload.
            if block.stmts.is_empty() && block.tail.is_none() {
                match synth_marker_at(block.span) {
                    Some(SynthMarker::Expr(e)) => {
                        collect_rebound_vars_in_thir_expr(&e, names)
                            .map(|_| ())
                            .unwrap_or(());
                        return;
                    }
                    Some(SynthMarker::Block(tb)) => {
                        let _ = collect_rebound_vars_in_thir_block(&tb, names);
                        return;
                    }
                    Some(SynthMarker::Default(_)) => return,
                    None => {}
                }
            }
            collect_rebound_vars_in_block(block, names);
        }
        AstExpr::Index { base, indices, .. } => {
            collect_rebound_vars_in_expr(base, names);
            for index in indices {
                collect_rebound_vars_in_expr(index, names);
            }
        }
        AstExpr::StructLit { fields, spread, .. } => {
            for (_, value) in fields {
                collect_rebound_vars_in_expr(value, names);
            }
            if let Some(s) = spread {
                collect_rebound_vars_in_expr(s, names);
            }
        }
        AstExpr::FieldAccess { base, .. } | AstExpr::TupleIndex { base, .. } => {
            collect_rebound_vars_in_expr(base, names);
        }
        AstExpr::When {
            scrutinee, arms, ..
        } => {
            collect_rebound_vars_in_expr(scrutinee, names);
            for arm in arms {
                push_from_scope(names, sure_names_in(&arm.pattern), |found| {
                    if let Some(guard) = &arm.guard {
                        collect_rebound_vars_in_expr(guard, found);
                    }
                    collect_rebound_vars_in_expr(&arm.body, found);
                });
            }
        }
        AstExpr::ArrayLit { elems, .. } => {
            for elem in elems {
                collect_rebound_vars_in_expr(elem, names);
            }
        }
        AstExpr::MethodCall {
            base, method, args, ..
        } => {
            // `p.f.m()` with `m(self: &mut T)` writes `p.f` back (#194).
            if super::is_mut_self_method(method) {
                if let Some(name) = changed_by_part(base) {
                    push_rebound_name(names, name);
                }
            }
            collect_rebound_vars_in_expr(base, names);
            for arg in args {
                collect_rebound_vars_in_expr(arg, names);
            }
        }
        AstExpr::Mask { body, .. } => collect_rebound_vars_in_block(body, names),
        AstExpr::Handle { expr, arms, .. } => {
            collect_rebound_vars_in_expr(expr, names);
            collect_rebound_vars_in_handlers(arms, names);
        }
        AstExpr::NullCoal { expr, default, .. } => {
            collect_rebound_vars_in_expr(expr, names);
            collect_rebound_vars_in_expr(default, names);
        }
        AstExpr::MapLiteral { entries, .. } => {
            for (k, v) in entries {
                collect_rebound_vars_in_expr(k, names);
                collect_rebound_vars_in_expr(v, names);
            }
        }
        AstExpr::Ref { expr, .. } | AstExpr::Deref { expr, .. } | AstExpr::Move { expr, .. } => {
            collect_rebound_vars_in_expr(expr, names);
        }
        // `&mut p.f` writes the field back after the call, rebinding `p`
        // (#193).
        AstExpr::RefMut { expr, .. } => {
            if let Some(name) = changed_by_part(expr) {
                push_rebound_name(names, name);
            }
            collect_rebound_vars_in_expr(expr, names);
        }
        AstExpr::Unsafe { body, .. } => collect_rebound_vars_in_expr(body, names),
        AstExpr::Splat { expr, .. } => collect_rebound_vars_in_expr(expr, names),
        AstExpr::MacroCall { args, .. } => {
            for a in args {
                collect_rebound_vars_in_expr(a, names);
            }
        }
        AstExpr::TryCatch {
            body,
            catch_param,
            catch_body,
            ..
        } => {
            collect_rebound_vars_in_expr(body, names);
            push_from_scope(names, [catch_param.as_str()], |found| {
                collect_rebound_vars_in_expr(catch_body, found);
            });
        }
        AstExpr::Raise { args, .. } => {
            for a in args {
                collect_rebound_vars_in_expr(a, names);
            }
        }
    }
}
