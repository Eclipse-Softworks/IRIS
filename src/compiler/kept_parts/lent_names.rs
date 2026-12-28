//! `when &mut x { some(c) => c.n = 9 }` and `for c in &mut xs { c.n = 9 }`:
//! `c` is another name for the part of `x` that it stands for.
//!
//! A pattern takes the parts out of a value, so a change to `c` changed a copy
//! and was lost without a word. Where an arm or a loop changes such a name,
//! each use of it there is written as the place itself, as for
//! `val r = &mut h.n`. The payload of a variant is a place too:
//! `TupleIndex` with an index from `payload_index`. A name that is only read
//! stays what it was.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use super::super::{pattern_bindings, plain, rewrite_block, rewrite_expr, BoundNames, Names};
use super::{pin_indices, Part};
use crate::parser::ast::{
    payload_index, AstBinOp, AstBlock, AstExpr, AstFunction, AstModule, AstParam, AstStmt, AstType,
    AstWhenArm, AstWhenPattern, Ident,
};
use crate::parser::lexer::Span;

/// What the program says about its functions and choices.
#[derive(Default)]
pub(super) struct Known {
    /// For each function, which parameters are `&mut`.
    functions: HashMap<String, Vec<bool>>,
    /// The same for the methods of this name, `self` included.
    methods: HashMap<String, Vec<bool>>,
    /// The variants of each choice.
    choices: HashMap<String, Vec<String>>,
}

impl Known {
    pub(super) fn of(ast: &AstModule) -> Self {
        fn lent(params: &[AstParam]) -> Vec<bool> {
            params.iter().map(|p| is_mut(&p.ty)).collect()
        }
        let mut methods: HashMap<String, Vec<bool>> = HashMap::new();
        for f in ast.impls.iter().flat_map(|i| &i.methods) {
            let bare = f.name.name.rsplit("__").next().unwrap_or(&f.name.name);
            let all = methods.entry(bare.to_owned()).or_default();
            for (i, is_lent) in lent(&f.params).into_iter().enumerate() {
                if i == all.len() {
                    all.push(is_lent);
                }
                all[i] |= is_lent;
            }
        }
        Known {
            functions: (ast.functions.iter())
                .map(|f| (f.name.name.clone(), lent(&f.params)))
                .collect(),
            methods,
            choices: (ast.enums.iter())
                .map(|e| {
                    let variants = e.variants.iter().map(|v| v.name.name.clone());
                    (e.name.name.clone(), variants.collect())
                })
                .collect(),
        }
    }

    /// The place of `variant` in the choice `choice`, which may be written
    /// without the file it comes from, or left out. `None` when no choice has
    /// it, `Some(None)` when several do in different places.
    fn variant(&self, choice: &str, variant: &str) -> Option<Option<usize>> {
        fn last(name: &str) -> &str {
            name.rsplit("__").next().unwrap_or(name)
        }
        let at = |variants: &Vec<String>| variants.iter().position(|v| v == variant);
        if let Some(place) = self.choices.get(choice).and_then(at) {
            return Some(Some(place));
        }
        let places = |all: bool| -> HashSet<usize> {
            (self.choices.iter())
                .filter(|(name, _)| all || last(name) == last(choice))
                .filter_map(|(_, variants)| at(variants))
                .collect()
        };
        let mut found = places(false);
        if found.is_empty() {
            found = places(true);
        }
        let place = found.iter().next().copied()?;
        Some((found.len() == 1).then_some(place))
    }

    fn is_variant(&self, name: &str) -> bool {
        self.choices.values().flatten().any(|v| v == name)
    }

    fn lends(table: &HashMap<String, Vec<bool>>, name: &str, index: usize) -> bool {
        (table.get(name)).is_some_and(|lent| lent.get(index).copied().unwrap_or(false))
    }

    /// Whether `code` changes `name` or something in it, or lends it to
    /// something that may.
    fn changes(&self, name: &str, code: &AstExpr) -> bool {
        let mut found = false;
        let block = AstBlock {
            scope_id: 0,
            stmts: Vec::new(),
            tail: Some(Box::new(code.clone())),
            span: code.span(),
        };
        crate::pass::binding_checker::each_stmt(&block, &mut |s| {
            found |= match s {
                AstStmt::Assign { target, .. } => {
                    !matches!(target.as_ref(), AstExpr::Ident(_)) && is_in(target, name)
                }
                AstStmt::ForEach {
                    var, iter, body, ..
                } if is_name(iter, name) => self.block_changes(&var.name, body),
                _ => false,
            }
        });
        crate::pass::lint::walk_expr_tree(code, &mut |e| {
            found |= match e {
                AstExpr::RefMut { expr, .. } => is_in(expr, name),
                AstExpr::Call { callee, args, .. } => (args.iter().enumerate()).any(|(i, a)| {
                    is_name(a, name) && Self::lends(&self.functions, &callee.name, i)
                }),
                AstExpr::MethodCall {
                    base, method, args, ..
                } => {
                    (is_in(base, name) && Self::lends(&self.methods, method, 0))
                        || (args.iter().enumerate()).any(|(i, a)| {
                            is_name(a, name) && Self::lends(&self.methods, method, i + 1)
                        })
                }
                AstExpr::When {
                    scrutinee, arms, ..
                } if is_name(scrutinee, name) => arms.iter().any(|a| self.arm_changes(a)),
                _ => false,
            }
        });
        found
    }

    fn block_changes(&self, name: &str, body: &AstBlock) -> bool {
        self.changes(name, &AstExpr::Block(body.clone()))
    }

    fn changes_in_arm(&self, name: &str, arm: &AstWhenArm) -> bool {
        self.changes(name, &arm.body)
            || (arm.guard.as_ref()).is_some_and(|guard| self.changes(name, guard))
    }

    /// Whether `arm` changes a name that its pattern binds.
    fn arm_changes(&self, arm: &AstWhenArm) -> bool {
        let mut names = Vec::new();
        pattern_bindings(&arm.pattern, &mut names);
        (names.iter()).any(|(name, _)| self.changes_in_arm(name, arm))
    }
}

/// The types of expressions are kept by where they are written, so each place
/// that a pattern written at `at` stands for gets a span of its own in it.
fn spot(at: Span, nth: usize) -> Span {
    let start = at.start.0 + nth as u32 + 1;
    Span::new(start, at.end.0.max(start + 1))
}

fn is_mut(ty: &AstType) -> bool {
    matches!(ty, AstType::RefMut(..))
}

fn is_name(e: &AstExpr, name: &str) -> bool {
    matches!(e, AstExpr::Ident(id) if id.name == name)
}

/// The variable that the place `e` is in.
fn root_of(e: &AstExpr) -> Option<&Ident> {
    match e {
        AstExpr::Ident(id) => Some(id),
        AstExpr::FieldAccess { base, .. }
        | AstExpr::TupleIndex { base, .. }
        | AstExpr::Index { base, .. }
        | AstExpr::Deref { expr: base, .. } => root_of(base),
        _ => None,
    }
}

fn is_in(e: &AstExpr, name: &str) -> bool {
    root_of(e).is_some_and(|id| id.name == name)
}

/// The names of `f` that are `&mut` wherever they are bound: parameters, and
/// `val r = &mut x`.
pub(super) fn references_in(f: &AstFunction) -> HashSet<String> {
    let mut yes: HashSet<String> = HashSet::new();
    let mut no: HashSet<String> = HashSet::new();
    let mut note = |name: &str, is_ref: bool| {
        let set = if is_ref { &mut yes } else { &mut no };
        set.insert(name.to_owned());
    };
    for p in &f.params {
        note(&p.name.name, is_mut(&p.ty));
    }
    crate::pass::binding_checker::each_stmt(&f.body, &mut |s| match s {
        AstStmt::Let { name, ty, init, .. } => note(
            &name.name,
            ty.as_ref().is_some_and(is_mut) || matches!(init.as_ref(), AstExpr::RefMut { .. }),
        ),
        AstStmt::LetTuple { names, .. } => names.iter().for_each(|n| note(&n.name, false)),
        AstStmt::ForRange { var, .. }
        | AstStmt::ParFor { var, .. }
        | AstStmt::ForEach { var, .. } => note(&var.name, false),
        _ => {}
    });
    crate::pass::lint::walk_block_exprs(&f.body, &mut |e| match e {
        AstExpr::When { arms, .. } => {
            let mut bound = Vec::new();
            arms.iter()
                .for_each(|a| pattern_bindings(&a.pattern, &mut bound));
            bound.iter().for_each(|(name, _)| note(name, false));
        }
        AstExpr::Lambda { params, .. } => {
            params
                .iter()
                .for_each(|p| note(&p.name.name, is_mut(&p.ty)));
        }
        _ => {}
    });
    yes.retain(|name| !no.contains(name));
    yes
}

/// Whether `f` matches or iterates anything that may be a reference.
pub(super) fn takes_apart(f: &AstFunction, references: &HashSet<String>) -> bool {
    let may = |e: &AstExpr| match e {
        AstExpr::RefMut { expr, .. } => root_of(expr).is_some(),
        AstExpr::Ident(id) => references.contains(&id.name),
        _ => false,
    };
    let mut found = false;
    crate::pass::binding_checker::each_stmt(&f.body, &mut |s| {
        found |= matches!(s, AstStmt::ForEach { iter, .. } if may(iter));
    });
    crate::pass::lint::walk_block_exprs(&f.body, &mut |e| {
        found |= matches!(e, AstExpr::When { scrutinee, .. } if may(scrutinee));
    });
    found
}

/// A name in a pattern, and the place that it stands for.
struct Found {
    name: String,
    /// `None` where no place can stand for it.
    place: Option<AstExpr>,
}

/// The names in `pattern`, which is matched with `of`.
fn places(pattern: &AstWhenPattern, of: &AstExpr, known: &Known, at: Span, out: &mut Vec<Found>) {
    use AstWhenPattern as P;
    let part = |index: usize, nth: usize| AstExpr::TupleIndex {
        base: Box::new(of.clone()),
        index,
        span: spot(at, nth),
    };
    let nth = out.len();
    let mut add = |name: &str, place: Option<AstExpr>| {
        out.push(Found {
            name: name.to_owned(),
            place,
        });
    };
    match pattern {
        P::OptionSome { binding: Some(b) } => add(b, Some(part(payload_index(1, 0), nth))),
        P::ResultOk { binding: Some(b) } => add(b, Some(part(payload_index(0, 0), nth))),
        P::ResultErr { binding: Some(b) } => add(b, Some(part(payload_index(1, 0), nth))),
        P::EnumVariant {
            enum_name,
            variant_name,
            bindings,
        } => {
            if enum_name.is_empty() && bindings.is_empty() {
                if !known.is_variant(variant_name) {
                    add(variant_name, Some(of.clone()));
                }
                return;
            }
            // An unknown variant is an error of its own.
            let Some(variant) = known.variant(enum_name, variant_name) else {
                return;
            };
            for (field, b) in bindings.iter().enumerate() {
                add(
                    b,
                    variant.map(|v| part(payload_index(v, field), nth + field)),
                );
            }
        }
        P::Binding { name, pattern, .. } => {
            add(name, Some(of.clone()));
            places(pattern, of, known, at, out);
        }
        P::Struct { fields, .. } => {
            for (field, inner) in fields {
                let place = AstExpr::FieldAccess {
                    base: Box::new(of.clone()),
                    field: field.clone(),
                    span: spot(at, out.len()),
                };
                places(inner, &place, known, at, out);
            }
        }
        P::Tuple(parts) => {
            for (index, inner) in parts.iter().enumerate() {
                let place = part(index, out.len());
                places(inner, &place, known, at, out);
            }
        }
        P::Slice { prefix, .. } => {
            for (index, inner) in prefix.iter().enumerate() {
                let span = spot(at, out.len());
                let place = AstExpr::Index {
                    base: Box::new(of.clone()),
                    indices: vec![AstExpr::IntLit {
                        value: index as i64,
                        span,
                    }],
                    span,
                };
                places(inner, &place, known, at, out);
            }
        }
        // `A(x) | B(x)`: `x` is in one place or in the other.
        P::Or(any) => {
            let mut inside = Vec::new();
            any.iter()
                .for_each(|p| places(p, of, known, at, &mut inside));
            inside.iter().for_each(|f| add(&f.name, None));
        }
        _ => {}
    }
}

/// What `e`, matched or iterated, refers to; `None` when it is a value.
fn referred(e: &AstExpr, names: &Names, bound: &BoundNames) -> Option<AstExpr> {
    let kept = names.kept_parts.as_ref()?;
    match e {
        AstExpr::RefMut { expr, .. } => root_of(expr).map(|_| expr.as_ref().clone()),
        AstExpr::Ident(r) if kept.part(&r.name, bound).is_some() => kept.place(r, bound),
        AstExpr::Ident(r) if kept.references.contains(&r.name) => Some(AstExpr::Deref {
            expr: Box::new(e.clone()),
            span: r.span,
        }),
        _ => None,
    }
}

/// `{ first; e }`, or `e` alone.
fn after(first: Vec<AstStmt>, e: AstExpr) -> AstExpr {
    if first.is_empty() {
        return e;
    }
    AstExpr::Block(AstBlock {
        scope_id: 0,
        stmts: first,
        span: e.span(),
        tail: Some(Box::new(e)),
    })
}

/// Writes places for the names that the arms of `e`, a `when`, change. False
/// when there are none, and nothing is done.
pub(in crate::compiler) fn write_arms(
    e: &mut AstExpr,
    names: &Names,
    bound: &mut BoundNames,
) -> bool {
    let AstExpr::When {
        scrutinee, arms, ..
    } = e
    else {
        return false;
    };
    let Some(mut place) = referred(scrutinee, names, bound) else {
        return false;
    };
    let kept = names.kept_parts.as_ref().expect("`referred` has them");
    let known: Rc<Known> = kept.known.clone();
    if !arms.iter().any(|a| known.arm_changes(a)) {
        return false;
    }
    let mark = bound.len();
    // The place may itself be in what another name stands for.
    rewrite_expr(&mut place, names, bound);
    let mut first = Vec::new();
    pin_indices(&mut place, &mut first);
    bound.extend(first.iter().filter_map(|s| match s {
        AstStmt::Let { name, .. } => Some(plain(&name.name)),
        _ => None,
    }));
    let root = root_of(&place)
        .expect("a place is in a variable")
        .name
        .clone();
    **scrutinee = AstExpr::RefMut {
        span: scrutinee.span(),
        expr: Box::new(place.clone()),
    };
    for arm in arms.iter_mut() {
        let before = bound.len();
        pattern_bindings(&arm.pattern, bound);
        let mut found = Vec::new();
        places(&arm.pattern, &place, &known, arm.pattern_span, &mut found);
        found.retain(|f| known.changes_in_arm(&f.name, arm));
        let mut inner = names.clone();
        let parts = inner.kept_parts.as_mut().expect("as above");
        for f in found {
            let Some(place) = f.place else {
                kept.refuse(
                    arm.pattern_span,
                    format!(
                        "`{}` cannot be changed here: the pattern does not say which part of the value it is",
                        f.name
                    ),
                    "write an arm for each variant, with the name of its choice",
                );
                continue;
            };
            parts.parts.push(Part {
                name: f.name,
                place,
                root: root.clone(),
                from: bound.len(),
            });
        }
        if let Some(guard) = &mut arm.guard {
            rewrite_expr(guard, &inner, bound);
        }
        rewrite_expr(&mut arm.body, &inner, bound);
        bound.truncate(before);
    }
    bound.truncate(mark);
    if !first.is_empty() {
        let nothing = AstExpr::BoolLit {
            value: false,
            span: e.span(),
        };
        let when = std::mem::replace(e, nothing);
        *e = after(first, when);
    }
    true
}

/// `for c in &mut xs`, where the body changes `c`, counts along, so that `c`
/// is `xs[i]`. False when it does not, and nothing is done.
pub(in crate::compiler) fn write_loop(
    s: &mut AstStmt,
    names: &Names,
    bound: &mut BoundNames,
) -> bool {
    let AstStmt::ForEach {
        var,
        iter,
        body,
        span,
        ..
    } = s
    else {
        return false;
    };
    let Some(mut place) = referred(iter, names, bound) else {
        return false;
    };
    // An element is found through the reference itself, a slice only so.
    let is_reference =
        matches!(&place, AstExpr::Deref { .. }) && matches!(**iter, AstExpr::Ident(_));
    if is_reference {
        place = iter.as_ref().clone();
    }
    let kept = names.kept_parts.as_ref().expect("`referred` has them");
    if !kept.known.block_changes(&var.name, body) {
        return false;
    }
    let at = var.span;
    let named = |what: &str| Ident {
        name: format!("__{what}_{}", at.start.0),
        span: at,
    };
    let number = |value: i64| AstExpr::IntLit { value, span: at };
    let (count, index) = (named("count"), named("at"));
    let mark = bound.len();
    rewrite_expr(&mut place, names, bound);
    let mut first = Vec::new();
    pin_indices(&mut place, &mut first);
    bound.extend(first.iter().filter_map(|s| match s {
        AstStmt::Let { name, .. } => Some(plain(&name.name)),
        _ => None,
    }));
    let root = root_of(&place)
        .expect("a place is in a variable")
        .name
        .clone();
    if !is_reference {
        **iter = AstExpr::RefMut {
            span: iter.span(),
            expr: Box::new(place.clone()),
        };
    }
    bound.push(plain(&count.name));
    bound.push(plain(&var.name));
    bound.push(plain(&index.name));
    let mut inner = names.clone();
    let parts = inner.kept_parts.as_mut().expect("as above");
    parts.parts.push(Part {
        name: var.name.clone(),
        place: AstExpr::Index {
            base: Box::new(place),
            indices: vec![AstExpr::Ident(index.clone())],
            span: at,
        },
        root,
        from: bound.len(),
    });
    rewrite_block(body, &inner, bound);
    bound.truncate(mark);
    let counted = AstExpr::Ident(count.clone());
    let binds = |name: &Ident, init: AstExpr, is_var: bool| AstStmt::Let {
        name: name.clone(),
        ty: None,
        init: Box::new(init),
        is_var,
        span: at,
    };
    let next = AstStmt::Assign {
        target: Box::new(counted.clone()),
        op: None,
        value: Box::new(AstExpr::BinOp {
            op: AstBinOp::Add,
            lhs: Box::new(counted.clone()),
            rhs: Box::new(number(1)),
            span: at,
        }),
        span: at,
    };
    body.stmts
        .splice(0..0, [binds(&index, counted, false), next]);
    first.push(binds(&count, number(0), true));
    let span = *span;
    let nothing = AstStmt::Break { label: None, span };
    first.push(std::mem::replace(s, nothing));
    *s = AstStmt::Expr(Box::new(AstExpr::Block(AstBlock {
        scope_id: 0,
        stmts: first,
        tail: None,
        span,
    })));
    true
}
