//! Writes that change only a copy of an outer variable (W0005).
//!
//! A closure, a `spawn` block, the body of a `par for` and the arm of a
//! handler work on copies of the variables they take from around them, so in
//!
//! ```iris
//! var sum = 0.0
//! xs.each(|x: f64| { sum = sum + x })
//! ```
//!
//! the outer `sum` stays 0. Nothing about the program is wrong, and it runs;
//! but the write is hardly ever meant to be lost, so it is pointed out.
//!
//! Lists, maps and `&mut` parameters are shared, not copied: a write *into*
//! one of them (`xs[0] = 1`, `c.n = 1` with `c: &mut Counter`) is kept, and
//! nothing is said about it.

use std::collections::HashSet;

use super::{Binding, BindingChecker, Kind};
use crate::diagnostics::Diagnostic;
use crate::parser::ast::{AstBlock, AstExpr, AstModule, AstType, AstWhenPattern};
use crate::parser::lexer::Span;

/// The code of these warnings.
pub const COPIED_WRITE: &str = "W0005";

/// Code that gets copies of the variables around it.
#[derive(Clone, Copy)]
pub(super) enum Copying {
    Closure,
    Spawn,
    ParFor,
    Handler,
}

pub(super) struct Copies {
    by: Copying,
    /// The variables already reported there: one warning each is enough.
    reported: HashSet<String>,
}

/// What is known of a variable's value, for telling a copy from a reference.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Holds {
    /// A `&mut` or a slice: writes go through it.
    Reference,
    /// A fixed array: its elements are copied with it.
    Array,
    /// A number, text, record or tuple.
    Value,
    /// Anything else. It may be a list or a map, whose elements are shared.
    Unknown,
}

/// The functions of `module` that return a `&mut`.
pub(super) fn functions_giving_references(module: &AstModule) -> HashSet<String> {
    let methods = module.impls.iter().flat_map(|i| &i.methods);
    (module.functions.iter().chain(methods))
        .filter(|f| holds_of_type(&f.return_ty) == Holds::Reference)
        .map(|f| f.name.name.clone())
        .collect()
}

pub(super) fn holds_of_type(ty: &AstType) -> Holds {
    match ty {
        AstType::RefMut(..) | AstType::Slice(..) => Holds::Reference,
        AstType::Array { .. } => Holds::Array,
        AstType::Scalar(..) | AstType::Tuple(..) => Holds::Value,
        AstType::Named(name, _) if name == "str" => Holds::Value,
        AstType::Ref(inner, _) => holds_of_type(inner),
        _ => Holds::Unknown,
    }
}

/// The warnings of `module` alone, for the editor.
pub fn copied_writes(module: &AstModule) -> Vec<Diagnostic> {
    let mut checker = BindingChecker::new(module);
    checker.check_module(module);
    checker.warnings
}

impl BindingChecker {
    pub(super) fn holds_of_init(&self, init: &AstExpr) -> Holds {
        let called = |name: &str| match self.gives_reference.contains(name) {
            true => Holds::Reference,
            false => Holds::Unknown,
        };
        match init {
            AstExpr::RefMut { .. } => Holds::Reference,
            AstExpr::ArrayLit { .. } => Holds::Array,
            AstExpr::IntLit { .. }
            | AstExpr::FloatLit { .. }
            | AstExpr::BoolLit { .. }
            | AstExpr::StringLit { .. }
            | AstExpr::StructLit { .. }
            | AstExpr::Tuple { .. } => Holds::Value,
            AstExpr::Call { callee, .. } => called(&callee.name),
            AstExpr::MethodCall { method, .. } => called(method),
            AstExpr::Ident(id) => match self.nearest(&id.name) {
                Some(b) => b.holds,
                None => Holds::Unknown,
            },
            _ => Holds::Unknown,
        }
    }

    /// Checks `inside` as code that gets copies of the variables around it.
    pub(super) fn with_copies(&mut self, by: Copying, inside: impl FnOnce(&mut Self)) {
        self.copies.push(Copies {
            by,
            reported: HashSet::new(),
        });
        self.scopes.push(Default::default());
        inside(self);
        self.scopes.pop();
        self.copies.pop();
    }

    /// `body` with the names of `pattern` bound.
    pub(super) fn bind_pattern(&mut self, pattern: &AstWhenPattern) {
        let mut names = Vec::new();
        crate::compiler::pattern_bindings(pattern, &mut names);
        for (name, _) in names {
            self.bind_other(&name, Holds::Unknown);
        }
    }

    /// A block with a variable of its own, such as a loop's.
    pub(super) fn block_with(&mut self, name: &str, body: &AstBlock) {
        self.scopes.push(Default::default());
        self.bind_other(name, Holds::Unknown);
        self.block(body);
        self.scopes.pop();
    }

    /// `target = ...`: a warning if it changes only a copy.
    pub(super) fn assigned(&mut self, target: &AstExpr, span: Span) {
        let Some((root, through_index)) = written_variable(target) else {
            return;
        };
        let lost = |b: &Binding| match b.holds {
            Holds::Reference => false,
            Holds::Array => true,
            Holds::Value | Holds::Unknown => !through_index,
        };
        self.copied_write(root, span, lost);
    }

    /// `&mut place`: what it is passed to changes only a copy.
    pub(super) fn lent(&mut self, place: &AstExpr, span: Span) {
        let Some((root, through_index)) = written_variable(place) else {
            return;
        };
        let lost = |b: &Binding| match b.holds {
            Holds::Array => true,
            Holds::Value => !through_index,
            Holds::Reference | Holds::Unknown => false,
        };
        self.copied_write(root, span, lost);
    }

    fn copied_write(&mut self, name: &str, span: Span, lost: impl Fn(&Binding) -> bool) {
        // Names with two underscores are the compiler's own.
        if name.starts_with("__") {
            return;
        }
        let Some(binding) = self.nearest(name) else {
            return;
        };
        if binding.depth >= self.copies.len() || !lost(binding) {
            return;
        }
        let (decl, parameter) = (binding.decl, binding.kind == Kind::Other);
        let Some(copies) = self.copies.last_mut() else {
            return;
        };
        if !copies.reported.insert(name.to_owned()) {
            return;
        }
        let (whose, help) = match copies.by {
            Copying::Closure => (
                "the closure",
                format!(
                    "use a loop, or give the closure a `&mut` parameter; if the copy is meant, \
                     name it inside the closure: `var {name} = {name}`"
                ),
            ),
            Copying::Spawn => (
                "the spawned block",
                "send the new value back over a channel, or share an `atomic`".to_owned(),
            ),
            Copying::ParFor => (
                "each pass of the `par for`",
                "use an `atomic`, or a loop without `par`".to_owned(),
            ),
            Copying::Handler => (
                "the handler's arm",
                "keep it in a list or an `atomic`, which the arm shares".to_owned(),
            ),
        };
        let mut warning = Diagnostic::warning(format!(
            "this changes a copy of `{name}`: the `{name}` outside keeps its value"
        ))
        .with_code(COPIED_WRITE)
        .with_primary_span(
            span.start.0,
            span.end.0,
            Some(format!("changes the copy that {whose} works on")),
        );
        if !parameter {
            warning = warning.with_secondary_span(
                decl.start.0,
                decl.end.0,
                Some("the variable outside".into()),
            );
        }
        self.warnings.push(warning.with_help(help));
    }
}

/// The variable that a write to `place` changes, and whether the write goes
/// through an index: `p` for `p.x` and `a` for `a[0].x`. An index further in
/// (`p.xs[0]`) most likely belongs to a list, which is shared: `None`.
fn written_variable(place: &AstExpr) -> Option<(&str, bool)> {
    match place {
        AstExpr::Ident(id) => Some((&id.name, false)),
        AstExpr::FieldAccess { base, .. } | AstExpr::TupleIndex { base, .. } => {
            written_variable(base)
        }
        AstExpr::Index { base, .. } => match base.as_ref() {
            AstExpr::Ident(id) => Some((&id.name, true)),
            _ => None,
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The variables that `body`, in a function with `c: &mut C` and `k: i64`,
    /// is warned about.
    fn warned(body: &str) -> Vec<String> {
        let source = format!(
            "record C {{ n: i64 }}\ndef f(c: &mut C, k: i64) -> unit {{\n{body}\n}}\n\
             def main() -> i64 {{ return 0 }}\n"
        );
        let tokens = crate::parser::Lexer::new(&source)
            .tokenize()
            .expect("the program has valid tokens");
        let module = crate::parser::Parser::new(&tokens)
            .parse_module()
            .expect("the program parses");
        copied_writes(&module)
            .iter()
            .map(|w| w.message.split('`').nth(1).unwrap_or("").to_owned())
            .collect()
    }

    #[test]
    fn a_write_to_a_copy_is_reported_once_for_each_block() {
        assert_eq!(
            warned("var n = 1\nval g = |x: i64| { n = n + x; n = 2; n }"),
            ["n"]
        );
        assert_eq!(warned("var n = 1\nspawn { n = 2 }"), ["n"]);
        assert_eq!(warned("var n = 1\npar for i in 0..4 { n += i }"), ["n"]);
        assert_eq!(warned("val g = |x: i64| { k = x; k }"), ["k"]);
        assert_eq!(
            warned("var p = C { n: 1 }\nval g = |x: i64| { p.n = x; p.n }"),
            ["p"]
        );
        assert_eq!(
            warned("var a = [1, 2]\nval g = |x: i64| { a[0] = x; x }"),
            ["a"]
        );
        assert_eq!(
            warned("var t = (1, 2)\nval g = |x: i64| { t.0 = x; x }"),
            ["t"]
        );
        assert_eq!(
            warned("var n = 1\nval g = |x: i64| { bump(&mut n); x }"),
            ["n"]
        );
    }

    #[test]
    fn a_variable_of_the_block_itself_is_fine() {
        assert!(warned("var n = 1\nval g = |x: i64| { var n = n\nn = n + x; n }").is_empty());
        assert!(warned("var n = 1\nval g = |n: i64| { n = n + 1; n }").is_empty());
        assert!(warned("var n = 1\nspawn { var m = n\nm = 2 }").is_empty());
        assert!(warned("var n = 1\npar for n in 0..4 { n = 2 }").is_empty());
        assert!(warned("var n = 1\nval g = |x: i64| { for n in 0..x { n = 2 }; x }").is_empty());
        assert!(warned("var n = 1\nn = 2\nwhile n < 5 { n = n + 1 }").is_empty());
    }

    #[test]
    fn a_write_into_something_shared_is_fine() {
        assert!(warned("val g = |x: i64| { c.n = c.n + x; x }").is_empty());
        assert!(warned("var z = 1\nval r = &mut z\nval g = |x: i64| { *r = x; x }").is_empty());
        assert!(warned("val xs: list<i64> = list()\nval g = |x: i64| { xs[0] = x; x }").is_empty());
        assert!(warned("val xs: list<i64> = list()\nspawn { push(xs, 1) }").is_empty());
        assert!(warned("var p = make()\nval g = |x: i64| { p.xs[0] = x; x }").is_empty());
    }
}
