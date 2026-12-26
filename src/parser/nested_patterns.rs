//! Patterns inside a payload: `ok(some(x))`, `Op.Bin(Kind.Add, a, _)`.
//!
//! A payload pattern of the tree is a name, so the parser gives each nested
//! pattern a name of its own and this module turns the arms into a `when` on
//! that name (known-issues #189):
//!
//! ```text
//! when e { Op.Bin(Kind.Add, a) => p, Op.Bin(_, a) => q, _ => r }
//! when e { Op.Bin(n, a) => when n { Kind.Add => p, _ => q }, _ => r }
//! ```
//!
//! Arms of one variant are merged in order, together with the arms after them
//! that match anything, so the first arm that fits still wins, a false guard
//! still falls through to the next, and the inner `when` is checked for the
//! cases it leaves out like any other.

use std::collections::HashMap;

use super::ast::{AstExpr, AstWhenArm, AstWhenPattern, Ident};
use super::lexer::Span;
use super::parse::names_a_value;

/// What the names given to nested patterns start with.
pub(crate) const PREFIX: &str = "__payload_";

/// The nested patterns of the `when`s being parsed, by the name given to each.
#[derive(Default)]
pub(super) struct NestedPatterns {
    by_name: HashMap<String, (AstWhenPattern, Span)>,
    next: usize,
}

/// What an arm's pattern selects at its outermost level.
#[derive(PartialEq, Clone)]
enum Head {
    /// A variant with a payload: `some`, `ok`, `err`, or `Enum.Variant`.
    Variant(String, String),
    /// Anything at all.
    Any,
    Other,
}

impl NestedPatterns {
    /// Name the nested `pattern` written at `span`.
    pub(super) fn add(&mut self, pattern: AstWhenPattern, span: Span) -> String {
        let name = self.fresh();
        self.by_name.insert(name.clone(), (pattern, span));
        name
    }

    /// The names `p` gives to what it matches, in the order written.
    pub(super) fn bound_names(&self, p: &AstWhenPattern) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for name in names(p) {
            let more = match self.by_name.get(&name) {
                Some((nested, _)) => self.bound_names(nested),
                None => vec![name],
            };
            for name in more {
                if !out.contains(&name) {
                    out.push(name);
                }
            }
        }
        out
    }

    /// Whether `p` fits any value of its type, as far as the pattern shows.
    pub(super) fn always_fits(&self, p: &AstWhenPattern) -> bool {
        match p {
            AstWhenPattern::Binding { pattern, .. } => self.always_fits(pattern),
            AstWhenPattern::Tuple(parts) => parts.iter().all(|p| self.always_fits(p)),
            AstWhenPattern::Struct { fields, .. } => {
                fields.iter().all(|(_, p)| self.always_fits(p))
            }
            p => head(p) == Head::Any,
        }
    }

    /// What `p` looks for, in a few words.
    pub(super) fn describe(&self, p: &AstWhenPattern) -> String {
        match p {
            AstWhenPattern::OptionSome { .. } => "some".to_string(),
            AstWhenPattern::OptionNone => "none".to_string(),
            AstWhenPattern::ResultOk { .. } => "ok".to_string(),
            AstWhenPattern::ResultErr { .. } => "err".to_string(),
            AstWhenPattern::EnumVariant {
                enum_name,
                variant_name,
                ..
            } if !enum_name.is_empty() => {
                format!("{}.{variant_name}", enum_name.replace("__", "."))
            }
            AstWhenPattern::EnumVariant { variant_name, .. } => variant_name.clone(),
            AstWhenPattern::Binding { pattern, .. } => self.describe(pattern),
            _ => "pattern".to_string(),
        }
    }

    fn fresh(&mut self) -> String {
        self.next += 1;
        format!("{PREFIX}{}", self.next)
    }

    /// `arms` with no nested pattern left in them.
    pub(super) fn settle(&mut self, mut arms: Vec<AstWhenArm>) -> Vec<AstWhenArm> {
        // The first arm that fits wins, so nothing after `_` is reached. On a
        // choice, the arms after it won.
        if let Some(last) = arms
            .iter()
            .position(|a| a.guard.is_none() && matches!(a.pattern, AstWhenPattern::Wildcard))
        {
            arms.truncate(last + 1);
        }
        // `(0, x) | (x, 0) => b` is two arms, as each alternative finds `x`
        // elsewhere. So is any `p | q` beside a nested pattern: it may be
        // merged with that one below.
        let nested = arms.iter().any(|a| !self.names_in(&a.pattern).is_empty());
        arms = arms
            .into_iter()
            .flat_map(|arm| {
                let parts = match &arm.pattern {
                    AstWhenPattern::Or(ps) if nested => ps.clone(),
                    one => vec![one.clone()],
                };
                parts
                    .iter()
                    .flat_map(|p| alternatives(p, &|p| !names(p).is_empty()))
                    .map(|pattern| AstWhenArm {
                        pattern,
                        ..arm.clone()
                    })
                    .collect::<Vec<_>>()
            })
            .collect();
        if !nested {
            return arms;
        }
        let mut i = 0;
        while i < arms.len() {
            if !self.names_in(&arms[i].pattern).is_empty() {
                match head(&arms[i].pattern) {
                    key @ Head::Variant(..) => arms = self.merge(arms, i, &key),
                    _ => arms[i] = self.test_then_take(arms[i].clone()),
                }
            }
            i += 1;
        }
        arms
    }

    /// The nested patterns' names that `p` binds.
    fn names_in(&self, p: &AstWhenPattern) -> Vec<String> {
        let mut out = names(p);
        out.retain(|n| self.by_name.contains_key(n));
        out
    }

    /// Every nested pattern inside `p`, at any depth, by its name.
    fn nested_in(&self, p: &AstWhenPattern) -> Vec<(String, AstWhenPattern)> {
        let mut out = Vec::new();
        for name in self.names_in(p) {
            let inner = self.by_name[&name].0.clone();
            let deeper = self.nested_in(&inner);
            out.push((name, inner));
            out.extend(deeper);
        }
        out
    }

    /// One arm for every arm from `at` on that selects the variant `key`.
    fn merge(&mut self, arms: Vec<AstWhenArm>, at: usize, key: &Head) -> Vec<AstWhenArm> {
        let mut rows: Vec<AstWhenArm> = arms[at..]
            .iter()
            .filter(|a| selects(&a.pattern, key) || head(&a.pattern) == Head::Any)
            .cloned()
            .collect();
        // Nothing after an arm that takes every value of the variant.
        if let Some(last) = rows.iter().position(|a| {
            a.guard.is_none()
                && (head(&a.pattern) == Head::Any
                    || payload_names(&a.pattern)
                        .iter()
                        .all(|n| !self.by_name.contains_key(n)))
        }) {
            rows.truncate(last + 1);
        }
        let rows = rows;
        let width = rows
            .iter()
            .filter(|a| selects(&a.pattern, key))
            .map(|a| payload_names(&a.pattern).len())
            .max()
            .unwrap_or(0);
        // A position every arm of the variant binds to one name keeps it; the
        // others are matched inside.
        let mut names: Vec<String> = Vec::with_capacity(width);
        let mut inside: Vec<usize> = Vec::new();
        for k in 0..width {
            let mut given: Vec<String> = Vec::new();
            for row in rows.iter().filter(|a| selects(&a.pattern, key)) {
                let name = payload_names(&row.pattern)
                    .get(k)
                    .cloned()
                    .unwrap_or_else(|| "_".to_string());
                if name != "_" && !given.contains(&name) {
                    given.push(name);
                }
            }
            let nested = given.iter().any(|n| self.by_name.contains_key(n));
            if nested || given.len() > 1 {
                names.push(self.fresh());
                inside.push(k);
            } else {
                names.push(given.pop().unwrap_or_else(|| "_".to_string()));
            }
        }
        // What an arm that names the whole value gives that name to.
        let whole = rows
            .iter()
            .any(|a| whole_name(&a.pattern).is_some())
            .then(|| self.fresh());
        let first = &arms[at];
        let at_span = self
            .names_in(&first.pattern)
            .first()
            .and_then(|n| self.by_name.get(n))
            .map_or(first.span, |(_, s)| *s);
        // The type checker keeps types by span: a part goes by where a nested
        // pattern for it is written.
        let ident = |k: usize| {
            let span = rows
                .iter()
                .filter(|a| selects(&a.pattern, key))
                .find_map(|a| {
                    let name = payload_names(&a.pattern).get(k)?.clone();
                    self.by_name.get(&name).map(|(_, s)| *s)
                })
                .unwrap_or(Span::at(at_span.start.0));
            AstExpr::Ident(Ident {
                name: names[k].clone(),
                span,
            })
        };
        let scrutinee = match inside.as_slice() {
            [only] => ident(*only),
            many => AstExpr::Tuple {
                elements: many.iter().map(|k| ident(*k)).collect(),
                span: Span::at(at_span.start.0),
            },
        };
        let mut inner = Vec::with_capacity(rows.len());
        for row in &rows {
            let own = selects(&row.pattern, key);
            let given = payload_names(&row.pattern);
            let mut parts: Vec<AstWhenPattern> = inside
                .iter()
                .map(|k| match given.get(*k) {
                    Some(name) if own => self.pattern_of(name),
                    _ => AstWhenPattern::Wildcard,
                })
                .collect();
            let pattern = if parts.len() == 1 {
                parts.remove(0)
            } else {
                AstWhenPattern::Tuple(parts)
            };
            let mut arm = AstWhenArm {
                pattern,
                ..row.clone()
            };
            if let (Some(whole), Some(name)) = (&whole, whole_name(&row.pattern)) {
                arm.body = Box::new(bind_whole(whole, &name, *arm.body, row.span));
                arm.guard = arm
                    .guard
                    .map(|g| Box::new(bind_whole(whole, &name, *g, row.span)));
            }
            inner.push(arm);
        }
        let inner = self.settle(inner);
        let pattern = with_names(&first.pattern, names);
        let merged = AstWhenArm {
            pattern: match whole {
                Some(name) => AstWhenPattern::Binding {
                    name,
                    pattern: Box::new(pattern),
                    span: first.pattern_span,
                },
                None => pattern,
            },
            guard: None,
            body: Box::new(AstExpr::When {
                scrutinee: Box::new(scrutinee),
                arms: inner,
                span: first.body.span(),
            }),
            ..first.clone()
        };
        let mut out: Vec<AstWhenArm> = arms[..at].to_vec();
        out.push(merged);
        out.extend(
            arms[at + 1..]
                .iter()
                .filter(|a| !selects(&a.pattern, key))
                .cloned(),
        );
        out
    }

    /// The pattern the payload name `name` stands for.
    fn pattern_of(&self, name: &str) -> AstWhenPattern {
        if name == "_" {
            return AstWhenPattern::Wildcard;
        }
        match self.by_name.get(name) {
            Some((p, _)) => p.clone(),
            None => AstWhenPattern::Binding {
                name: name.to_string(),
                pattern: Box::new(AstWhenPattern::Wildcard),
                span: Span::at(0),
            },
        }
    }

    /// An arm whose nested patterns sit inside a tuple, record or list
    /// pattern: a guard tests them, then the body takes them apart.
    fn test_then_take(&mut self, arm: AstWhenArm) -> AstWhenArm {
        let nested: Vec<(String, AstWhenPattern, Span)> = self
            .names_in(&arm.pattern)
            .into_iter()
            .filter_map(|n| self.by_name.get(&n).map(|(p, s)| (n, p.clone(), *s)))
            .collect();
        // Written by no one: a position without a width, which keeps these out
        // of the types the checker records by span.
        let here = Span::at(arm.span.start.0);
        let truth = |value| AstExpr::BoolLit { value, span: here };
        let never = AstExpr::Call {
            callee: Ident {
                name: "panic".to_string(),
                span: here,
            },
            args: vec![AstExpr::StringLit {
                value: "a tested pattern did not match".to_string(),
                span: here,
            }],
            named_args: Vec::new(),
            span: here,
        };
        let mut test = arm.guard.clone().map_or_else(|| truth(true), |g| *g);
        let mut body = (*arm.body).clone();
        for (name, pattern, span) in nested.into_iter().rev() {
            let on = AstExpr::Ident(Ident { name, span });
            test = self.either(on.clone(), pattern.clone(), test, truth(false), here);
            let at = body.span();
            body = self.either(on, pattern, body, never.clone(), at);
        }
        let nested = match arm.guard {
            None => self.nested_in(&arm.pattern),
            Some(_) => Vec::new(),
        };
        AstWhenArm {
            guard: Some(Box::new(test)),
            body: Box::new(body),
            nested,
            ..arm
        }
    }

    /// `when on { pattern => then, _ => otherwise }`.
    fn either(
        &mut self,
        on: AstExpr,
        pattern: AstWhenPattern,
        then: AstExpr,
        otherwise: AstExpr,
        span: Span,
    ) -> AstExpr {
        let arms = vec![
            AstWhenArm::new(pattern, then, span, span),
            AstWhenArm::new(AstWhenPattern::Wildcard, otherwise, span, span),
        ];
        AstExpr::When {
            scrutinee: Box::new(on),
            arms: self.settle(arms),
            span,
        }
    }
}

/// The names `p` binds, those given to nested patterns included. A name that
/// may stand for a variant or a constant is not one.
fn names(p: &AstWhenPattern) -> Vec<String> {
    let parts: Vec<&AstWhenPattern> = match p {
        AstWhenPattern::Tuple(ps) | AstWhenPattern::Or(ps) => ps.iter().collect(),
        AstWhenPattern::Slice { prefix, .. } => prefix.iter().collect(),
        AstWhenPattern::Struct { fields, .. } => fields.iter().map(|(_, p)| p).collect(),
        AstWhenPattern::Binding { pattern, .. } => vec![pattern],
        _ => Vec::new(),
    };
    let mut out: Vec<String> = whole_name(p).into_iter().collect();
    if parts.is_empty() {
        out.extend(payload_names(p));
    }
    out.extend(parts.into_iter().flat_map(names));
    if let AstWhenPattern::Slice { rest, .. } = p {
        out.extend(rest.clone());
    }
    out.retain(|n| n != "_");
    out
}

/// Every pattern `p` stands for once each `|` in it with a part that `splits`
/// is a choice between patterns: `(0, x)` and `(x, 0)` for `(0, x) | (x, 0)`.
pub(crate) fn alternatives(
    p: &AstWhenPattern,
    splits: &dyn Fn(&AstWhenPattern) -> bool,
) -> Vec<AstWhenPattern> {
    let each = |parts: &mut dyn Iterator<Item = &AstWhenPattern>| {
        parts.fold(vec![Vec::new()], |rows: Vec<Vec<AstWhenPattern>>, part| {
            let ways = alternatives(part, splits);
            rows.iter()
                .flat_map(|row| {
                    ways.iter().map(|way| {
                        let mut row = row.clone();
                        row.push(way.clone());
                        row
                    })
                })
                .collect()
        })
    };
    match p {
        AstWhenPattern::Or(ps) if ps.iter().any(splits) => {
            ps.iter().flat_map(|p| alternatives(p, splits)).collect()
        }
        AstWhenPattern::Tuple(ps) => each(&mut ps.iter())
            .into_iter()
            .map(AstWhenPattern::Tuple)
            .collect(),
        AstWhenPattern::Slice { prefix, rest } => each(&mut prefix.iter())
            .into_iter()
            .map(|prefix| AstWhenPattern::Slice {
                prefix,
                rest: rest.clone(),
            })
            .collect(),
        AstWhenPattern::Struct {
            struct_name,
            fields,
            span,
        } => each(&mut fields.iter().map(|(_, p)| p))
            .into_iter()
            .map(|parts| AstWhenPattern::Struct {
                struct_name: struct_name.clone(),
                fields: fields.iter().map(|(f, _)| f.clone()).zip(parts).collect(),
                span: *span,
            })
            .collect(),
        AstWhenPattern::Binding {
            name,
            pattern,
            span,
        } => alternatives(pattern, splits)
            .into_iter()
            .map(|pattern| AstWhenPattern::Binding {
                name: name.clone(),
                pattern: Box::new(pattern),
                span: *span,
            })
            .collect(),
        other => vec![other.clone()],
    }
}

/// The names `p`'s own payload binds, `_` for a part it does not name.
fn payload_names(p: &AstWhenPattern) -> Vec<String> {
    let one = |b: &Option<String>| vec![b.clone().unwrap_or_else(|| "_".to_string())];
    match p {
        AstWhenPattern::OptionSome { binding }
        | AstWhenPattern::ResultOk { binding }
        | AstWhenPattern::ResultErr { binding } => one(binding),
        AstWhenPattern::EnumVariant { bindings, .. } => bindings.clone(),
        AstWhenPattern::Binding { pattern, .. } => payload_names(pattern),
        _ => Vec::new(),
    }
}

fn with_names(p: &AstWhenPattern, mut names: Vec<String>) -> AstWhenPattern {
    let one = |names: &mut Vec<String>| names.pop().filter(|n| n != "_");
    match p {
        AstWhenPattern::OptionSome { .. } => AstWhenPattern::OptionSome {
            binding: one(&mut names),
        },
        AstWhenPattern::ResultOk { .. } => AstWhenPattern::ResultOk {
            binding: one(&mut names),
        },
        AstWhenPattern::ResultErr { .. } => AstWhenPattern::ResultErr {
            binding: one(&mut names),
        },
        AstWhenPattern::EnumVariant {
            enum_name,
            variant_name,
            ..
        } => AstWhenPattern::EnumVariant {
            enum_name: enum_name.clone(),
            variant_name: variant_name.clone(),
            bindings: names,
        },
        AstWhenPattern::Binding { pattern, .. } => with_names(pattern, names),
        other => other.clone(),
    }
}

fn head(p: &AstWhenPattern) -> Head {
    let variant = |v: &str| Head::Variant(String::new(), v.to_string());
    match p {
        AstWhenPattern::Wildcard => Head::Any,
        AstWhenPattern::OptionSome { .. } => variant("some"),
        AstWhenPattern::ResultOk { .. } => variant("ok"),
        AstWhenPattern::ResultErr { .. } => variant("err"),
        AstWhenPattern::EnumVariant {
            enum_name,
            variant_name,
            bindings,
        } if !bindings.is_empty() || !enum_name.is_empty() => {
            Head::Variant(enum_name.clone(), variant_name.clone())
        }
        AstWhenPattern::Binding { pattern, .. } => head(pattern),
        _ if whole_name(p).is_some() => Head::Any,
        _ => Head::Other,
    }
}

/// Whether `p` selects the variant `key`, which either may write without its
/// choice (`Leaf(x)`, `Op.Leaf(x)`).
fn selects(p: &AstWhenPattern, key: &Head) -> bool {
    match (head(p), key) {
        (Head::Variant(e, v), Head::Variant(ke, kv)) => {
            v == *kv && (e == *ke || e.is_empty() || ke.is_empty())
        }
        _ => false,
    }
}

/// The name a pattern gives the whole value.
fn whole_name(p: &AstWhenPattern) -> Option<String> {
    match p {
        AstWhenPattern::EnumVariant {
            enum_name,
            variant_name,
            bindings,
        } if enum_name.is_empty() && bindings.is_empty() && !names_a_value(variant_name) => {
            Some(variant_name.clone())
        }
        AstWhenPattern::Binding { name, .. } => Some(name.clone()),
        _ => None,
    }
}

/// `when whole { name => e }`.
fn bind_whole(whole: &str, name: &str, e: AstExpr, span: Span) -> AstExpr {
    let at = e.span();
    AstExpr::When {
        scrutinee: Box::new(AstExpr::Ident(Ident {
            name: whole.to_string(),
            span: Span::at(span.start.0),
        })),
        arms: vec![AstWhenArm::new(
            AstWhenPattern::Binding {
                name: name.to_string(),
                pattern: Box::new(AstWhenPattern::Wildcard),
                span,
            },
            e,
            span,
            span,
        )],
        span: at,
    }
}
