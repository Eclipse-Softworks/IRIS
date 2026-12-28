//! `val r = &mut h.n`: `r` is another name for the place `h.n`.
//!
//! A field and an element have no cell of their own that a reference could
//! hold; a call that is given one gets a copy, which is stored back after it.
//! A reference that is kept has no such end. So each use of `r` is written as
//! the place itself: `*r = 5` is `h.n = 5`, and `f(r)` is `f(&mut h.n)`. An
//! index is computed once, where the reference is made.

mod lent_names;

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;

use super::{free_symbol_uses, plain, rewrite_block, BoundNames, Names};
use crate::diagnostics::Diagnostic;
use crate::error::LowerError;
use crate::parser::ast::{AstBlock, AstExpr, AstModule, AstStmt, AstType, Ident};
use crate::parser::lexer::Span;
use lent_names::Known;
pub(super) use lent_names::{write_arms, write_loop};

/// The references kept in the scopes around the code being rewritten.
#[derive(Clone, Default)]
pub(super) struct Kept {
    /// The innermost last.
    parts: Vec<Part>,
    /// The first use that no place can stand for.
    wrong: Rc<RefCell<Option<LowerError>>>,
    known: Rc<Known>,
    /// The variables of the function that are `&mut` themselves.
    references: Rc<HashSet<String>>,
}

#[derive(Clone)]
struct Part {
    name: String,
    place: AstExpr,
    /// The variable the place is in.
    root: String,
    /// How many names were bound when the reference was made.
    from: usize,
}

/// Writes the place for every reference to a part that `ast` keeps.
pub(crate) fn expand(ast: &mut AstModule) -> Result<(), LowerError> {
    let known = Rc::new(Known::of(ast));
    let functions =
        (ast.functions.iter_mut()).chain(ast.impls.iter_mut().flat_map(|i| &mut i.methods));
    for f in functions {
        let references = lent_names::references_in(f);
        if !keeps_a_part(&f.body) && !lent_names::takes_apart(f, &references) {
            continue;
        }
        let kept = Kept {
            known: known.clone(),
            references: Rc::new(references),
            ..Kept::default()
        };
        let wrong = kept.wrong.clone();
        let names = Names {
            kept_parts: Some(kept),
            ..Names::default()
        };
        rewrite_block(&mut f.body, &names, &mut super::param_bindings(&f.params));
        if let Some(wrong) = wrong.take() {
            return Err(wrong);
        }
    }
    Ok(())
}

/// Few functions do, and the others are left as they are.
fn keeps_a_part(body: &AstBlock) -> bool {
    let mut found = false;
    crate::pass::binding_checker::each_stmt(body, &mut |s| {
        found |= matches!(s, AstStmt::Let { init, .. } if part_of(init).is_some());
    });
    found
}

/// The place in `&mut h.n` and the variable it is in; `None` for a whole
/// variable, which has a cell.
pub(crate) fn part_of(init: &AstExpr) -> Option<(&AstExpr, &Ident)> {
    let AstExpr::RefMut { expr: place, .. } = init else {
        return None;
    };
    let mut at = place.as_ref();
    let mut is_part = false;
    loop {
        at = match at {
            AstExpr::FieldAccess { base, .. }
            | AstExpr::TupleIndex { base, .. }
            | AstExpr::Index { base, .. } => {
                is_part = true;
                base
            }
            AstExpr::Deref { expr, .. } if is_part => expr,
            AstExpr::Ident(root) if is_part => return Some((place, root)),
            _ => return None,
        }
    }
}

impl Kept {
    /// The reference that `name` is here.
    fn part(&self, name: &str, bound: &BoundNames) -> Option<&Part> {
        let part = self.parts.iter().rev().find(|p| p.name == name)?;
        let hidden = bound[part.from..].iter().any(|(b, _)| b == name);
        (!hidden).then_some(part)
    }

    /// The place to write for the reference `r`.
    fn place(&self, r: &Ident, bound: &BoundNames) -> Option<AstExpr> {
        let part = self.part(&r.name, bound)?;
        if bound[part.from..].iter().any(|(b, _)| *b == part.root) {
            let what = format!("`{}` refers to a part of `{}`", r.name, part.root);
            self.refuse(
                r.span,
                format!("{what}, which is another variable here"),
                "give the inner variable another name",
            );
        }
        Some(part.place.clone())
    }

    fn refuse(&self, at: Span, what: String, help: &str) {
        self.wrong.borrow_mut().get_or_insert_with(|| {
            LowerError::rich(
                "E0128",
                Diagnostic::error(what)
                    .with_primary_span(at.start.0, at.end.0, None)
                    .with_help(help),
            )
        });
    }

    /// Writes the place in `e` itself; what is inside it is up to the caller.
    pub(super) fn write(&self, e: &mut AstExpr, bound: &BoundNames) -> bool {
        let r = match &*e {
            AstExpr::Ident(r) => r,
            AstExpr::Deref { expr, .. } => match expr.as_ref() {
                AstExpr::Ident(r) => r,
                _ => return false,
            },
            _ => return false,
        };
        let Some(place) = self.place(r, bound) else {
            return false;
        };
        *e = place;
        true
    }

    /// `f(r)` lends what `r` refers to.
    pub(super) fn lend(&self, args: &mut [AstExpr], bound: &BoundNames) {
        for arg in args {
            let AstExpr::Ident(r) = &*arg else { continue };
            if let Some(place) = self.place(r, bound) {
                *arg = AstExpr::RefMut {
                    span: r.span,
                    expr: Box::new(place),
                };
            }
        }
    }

    /// The body of a `spawn` or `par for` is a task.
    pub(super) fn leave_in(&self, stmt: &AstStmt, bound: &BoundNames) {
        let (stmts, span) = match stmt {
            AstStmt::Spawn { body, span, .. } => (body, *span),
            AstStmt::ParFor { body, span, .. } => (&body.stmts, *span),
            _ => return,
        };
        let task = AstBlock {
            scope_id: 0,
            stmts: stmts.clone(),
            tail: None,
            span,
        };
        self.leaves(&AstExpr::Block(task), span, bound);
    }

    /// A closure or a task has its own copy of `h`, so a write through `r`
    /// would be lost.
    pub(super) fn leaves(&self, code: &AstExpr, at: Span, bound: &BoundNames) {
        let here = |p: &&Part| self.part(&p.name, bound).is_some();
        let names = self.parts.iter().filter(here).map(|p| p.name.clone());
        let used = free_symbol_uses(code, &names.collect());
        if let Some(name) = used.iter().min() {
            self.refuse(
                at,
                format!(
                    "a closure or task cannot use `{name}`, which refers to a part of a variable"
                ),
                &format!("give it the value: `val v = *{name}`, then use `v`"),
            );
        }
    }
}

/// Rewrites the statements of `block` up to the first `val r = &mut h.n`,
/// and what follows with `r` known. Returns whether there was one.
pub(super) fn split_block(block: &mut AstBlock, names: &Names, bound: &mut BoundNames) -> bool {
    let Some(kept) = &names.kept_parts else {
        return false;
    };
    let made = |s: &AstStmt| match s {
        AstStmt::Let { init, .. } => match init.as_ref() {
            AstExpr::Ident(r) => kept.parts.iter().any(|p| p.name == r.name),
            // `c` of `some(c)` may be such a name itself.
            AstExpr::RefMut { expr, .. } if matches!(expr.as_ref(), AstExpr::Ident(_)) => {
                matches!(expr.as_ref(), AstExpr::Ident(r) if kept.part(&r.name, bound).is_some())
            }
            init => part_of(init).is_some(),
        },
        _ => false,
    };
    let Some(at) = block.stmts.iter().position(made) else {
        return false;
    };
    let mark = bound.len();
    let mut after = AstBlock {
        scope_id: 0,
        stmts: block.stmts.split_off(at),
        tail: block.tail.take(),
        span: block.span,
    };
    rewrite_block_open(block, names, bound);
    let AstStmt::Let {
        name,
        ty,
        mut init,
        is_var,
        span,
    } = after.stmts.remove(0)
    else {
        unreachable!("found by `made`");
    };
    // `val s = r` is one more name for the same place.
    if let AstExpr::Ident(r) = init.as_ref() {
        match kept.place(r, bound) {
            Some(place) => {
                init = Box::new(AstExpr::RefMut {
                    expr: Box::new(place),
                    span: r.span,
                })
            }
            None => {
                bound.push(plain(&name.name));
                block.stmts.push(AstStmt::Let {
                    name,
                    ty,
                    init,
                    is_var,
                    span,
                });
                rewrite_block(&mut after, names, bound);
                block.stmts.append(&mut after.stmts);
                block.tail = after.tail;
                bound.truncate(mark);
                return true;
            }
        }
    }
    if is_var {
        kept.refuse(
            span,
            format!(
                "`{}` cannot be a `var`: it refers to one part of a variable",
                name.name
            ),
            "write `val`, and make another reference for another part",
        );
    }
    super::rewrite_expr(&mut init, names, bound);
    let (_, root) = part_of(&init).expect("a place, and a place in it, are parts");
    let root = root.name.clone();
    let AstExpr::RefMut {
        expr: mut place, ..
    } = *init
    else {
        unreachable!("`part_of` takes only `&mut`");
    };
    pin_indices(&mut place, &mut block.stmts);
    block.stmts.push(checked(&place, ty, span));
    let mut names = names.clone();
    if let Some(kept) = &mut names.kept_parts {
        kept.parts.push(Part {
            name: name.name,
            place: *place,
            root,
            from: bound.len(),
        });
    }
    rewrite_block(&mut after, &names, bound);
    block.stmts.append(&mut after.stmts);
    block.tail = after.tail;
    bound.truncate(mark);
    true
}

/// `rewrite_block` whose bindings stay for what follows.
fn rewrite_block_open(block: &mut AstBlock, names: &Names, bound: &mut BoundNames) {
    for stmt in &mut block.stmts {
        super::rewrite_stmt(stmt, names, bound);
    }
}

/// Computes each index of `place` in a `val` of its own.
fn pin_indices(place: &mut AstExpr, before: &mut Vec<AstStmt>) {
    match place {
        AstExpr::FieldAccess { base, .. } | AstExpr::TupleIndex { base, .. } => {
            pin_indices(base, before);
        }
        AstExpr::Deref { expr, .. } => pin_indices(expr, before),
        AstExpr::Index { base, indices, .. } => {
            pin_indices(base, before);
            for index in indices {
                if matches!(index, AstExpr::IntLit { .. }) {
                    continue;
                }
                let span = index.span();
                let name = Ident {
                    name: format!("__at_{}_{}", span.start.0, before.len()),
                    span,
                };
                let init = std::mem::replace(index, AstExpr::Ident(name.clone()));
                before.push(AstStmt::Let {
                    name,
                    ty: None,
                    init: Box::new(init),
                    is_var: false,
                    span,
                });
            }
        }
        _ => {}
    }
}

/// `if false { val _ = &h.n }`: the place is checked where the reference is
/// made, against the type written for it, also when nothing uses it.
fn checked(place: &AstExpr, ty: Option<AstType>, span: Span) -> AstStmt {
    let ty = ty.map(|ty| match ty {
        AstType::RefMut(of, at) => AstType::Ref(of, at),
        other => other,
    });
    let look = AstStmt::Let {
        name: Ident {
            name: format!("__part_{}", span.start.0),
            span,
        },
        ty,
        init: Box::new(AstExpr::Ref {
            expr: Box::new(place.clone()),
            span,
        }),
        is_var: false,
        span,
    };
    AstStmt::Expr(Box::new(AstExpr::If {
        cond: Box::new(AstExpr::BoolLit { value: false, span }),
        then_block: AstBlock {
            scope_id: 0,
            stmts: vec![look],
            tail: None,
            span,
        },
        else_block: None,
        span,
    }))
}
