//! The local names of a source file: where each is bound, from where to where
//! it can be used, its type, and which of them a name in the text means.
//!
//! Hover, completion, type hints, "go to definition", "find references" and
//! "rename" all read this one table, so they agree on what a name is.

use super::{ast_type_str, format_ir_type_for_lsp, infer_ast_expr_type};
use crate::lower::typeck::LocalTypes;
use crate::parser::ast::{
    AstBlock, AstExpr, AstFunction, AstHandlerArm, AstModule, AstStmt, AstType, AstWhenArm,
    AstWhenPattern, Ident, SelectArm,
};
use crate::parser::lexer::{Span, Token};
use crate::pass::lint::walk_block_exprs;

/// What binds a local name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BoundBy {
    Parameter,
    Val,
    Var,
    /// `val (a, b) = ..`.
    TuplePart {
        is_var: bool,
    },
    RangeLoop,
    ParallelLoop,
    ElementLoop,
    Pattern,
    /// An arm of `select`.
    Received,
    /// An arm of `handle`.
    Handler,
    Catch,
}

#[derive(Debug, Clone)]
pub(super) struct LocalName {
    pub name: String,
    /// Where the name is written where it is bound.
    pub at: (u32, u32),
    /// The text that binds it: `at`, or the whole pattern, which may write
    /// the name once for each alternative.
    written: (u32, u32),
    /// From where to where it can be used.
    scope: (u32, u32),
    pub by: BoundBy,
    pub ty: Option<String>,
    /// Whether the source gives its type.
    pub annotated: bool,
}

impl LocalName {
    fn covers(&self, byte: u32) -> bool {
        let within = |(from, to): (u32, u32)| from <= byte && byte < to;
        within(self.written) || within(self.scope)
    }

    fn word(&self) -> &'static str {
        match self.by {
            BoundBy::Var | BoundBy::TuplePart { is_var: true } => "var",
            BoundBy::Parameter => "parameter",
            _ => "val",
        }
    }

    /// What completion shows next to the name: `val: i64`.
    pub fn detail(&self) -> String {
        match &self.ty {
            Some(ty) => format!("{}: {ty}", self.word()),
            None => self.word().to_owned(),
        }
    }

    pub fn hover(&self) -> String {
        let (what, note) = match self.by {
            BoundBy::Parameter => ("**Parameter**", ""),
            BoundBy::Val => (
                "**Immutable local binding**",
                " It cannot be assigned again.",
            ),
            BoundBy::Var => ("**Mutable local variable**", ""),
            BoundBy::TuplePart { is_var: false } => (
                "**Immutable local binding** (destructured from tuple)",
                " It cannot be assigned again.",
            ),
            BoundBy::TuplePart { is_var: true } => {
                ("**Mutable local variable** (destructured from tuple)", "")
            }
            BoundBy::RangeLoop => ("**Loop variable**", " It has a new value on each pass."),
            BoundBy::ParallelLoop => (
                "**Parallel loop variable**",
                " Each pass of the `par for` has its own.",
            ),
            BoundBy::ElementLoop => (
                "**Iterator variable**",
                " It is a new element on each pass.",
            ),
            BoundBy::Pattern => ("**Name bound by a pattern**", ""),
            BoundBy::Received => ("**Value received from a channel**", ""),
            BoundBy::Handler => ("**Value given to an effect handler**", ""),
            BoundBy::Catch => ("**Caught error**", ""),
        };
        let name = &self.name;
        let word = match self.by {
            BoundBy::Parameter => String::new(),
            _ => format!("{} ", self.word()),
        };
        let ty = self.ty.as_ref().map(|ty| format!(": {ty}"));
        let code = format!("{word}{name}{}", ty.unwrap_or_default());
        let of_type = match &self.ty {
            Some(ty) => format!(" has type `{ty}`."),
            None => " is a local name.".to_owned(),
        };
        format!("```iris\n{code}\n```\n{what}\n`{name}`{of_type}{note}")
    }
}

/// The local names of `ast`, whose text is `source`, in no particular order.
pub(super) fn local_names(ast: &AstModule, source: &str, types: &LocalTypes) -> Vec<LocalName> {
    let mut names = Names {
        source,
        types,
        out: Vec::new(),
    };
    for f in &ast.functions {
        names.function(f, None);
    }
    for imp in &ast.impls {
        for m in &imp.methods {
            names.function(m, Some(&imp.type_name));
        }
    }
    for t in &ast.traits {
        for m in &t.methods {
            if let Some(body) = &m.body {
                names.body(body);
            }
        }
    }
    names.out
}

/// The local name that `name`, written at `byte`, means: the one bound last
/// of those that can be used there.
pub(super) fn resolve<'n>(names: &'n [LocalName], name: &str, byte: u32) -> Option<&'n LocalName> {
    names
        .iter()
        .filter(|n| n.name == name && n.covers(byte))
        .max_by_key(|n| (n.scope.0, n.at.0))
}

struct Names<'a> {
    source: &'a str,
    types: &'a LocalTypes,
    out: Vec<LocalName>,
}

impl Names<'_> {
    fn function(&mut self, f: &AstFunction, of: Option<&str>) {
        for p in &f.params {
            let ty = match (&p.ty, of) {
                (AstType::Named(n, _), Some(of)) if n == "Self" => Some(of.to_owned()),
                (ty, _) => annotation(ty),
            };
            let scope = (at(p.name.span).1, f.body.span.end.0);
            self.add(&p.name, scope, BoundBy::Parameter, ty, true);
        }
        self.body(&f.body);
    }

    /// The names bound anywhere in `body`.
    fn body(&mut self, body: &AstBlock) {
        self.block(body);
        walk_block_exprs(body, &mut |e| self.expr(e));
    }

    /// The names that the statements of `block` bind; those inside their
    /// expressions are `expr`'s.
    fn block(&mut self, block: &AstBlock) {
        self.stmts(&block.stmts, block.span.end.0);
    }

    fn stmts(&mut self, stmts: &[AstStmt], end: u32) {
        for stmt in stmts {
            match stmt {
                AstStmt::Let {
                    name,
                    ty,
                    init,
                    is_var,
                    span,
                } => {
                    let by = if *is_var { BoundBy::Var } else { BoundBy::Val };
                    let known = ty.as_ref().and_then(annotation);
                    let annotated = known.is_some();
                    let known = known
                        .or_else(|| self.checked(name.span, &name.name))
                        .or_else(|| infer_ast_expr_type(init));
                    self.add(name, (span.end.0, end), by, known, annotated);
                }
                AstStmt::LetTuple {
                    names,
                    init,
                    is_var,
                    span,
                } => {
                    for (i, name) in names.iter().enumerate() {
                        let known = self
                            .checked(name.span, &name.name)
                            .or_else(|| match &**init {
                                AstExpr::Tuple { elements, .. } => {
                                    elements.get(i).and_then(infer_ast_expr_type)
                                }
                                _ => None,
                            });
                        let by = BoundBy::TuplePart { is_var: *is_var };
                        self.add(name, (span.end.0, end), by, known, false);
                    }
                }
                AstStmt::ForRange { var, body, .. } => {
                    self.loop_variable(var, body, BoundBy::RangeLoop)
                }
                AstStmt::ParFor { var, body, .. } => {
                    self.loop_variable(var, body, BoundBy::ParallelLoop)
                }
                AstStmt::ForEach { var, body, .. } => {
                    self.loop_variable(var, body, BoundBy::ElementLoop)
                }
                AstStmt::While { body, .. }
                | AstStmt::Loop { body, .. }
                | AstStmt::MaskStmt { body, .. } => self.block(body),
                AstStmt::Spawn { body, span, .. } => self.stmts(body, span.end.0),
                AstStmt::Select { arms, default, .. } => {
                    for arm in arms {
                        self.received(arm);
                    }
                    if let Some(block) = default {
                        self.block(block);
                    }
                }
                AstStmt::HandleStmt { arms, .. } => self.handlers(arms),
                _ => {}
            }
        }
    }

    fn loop_variable(&mut self, var: &Ident, body: &AstBlock, by: BoundBy) {
        let known = self.checked(var.span, &var.name).or_else(|| match by {
            BoundBy::ElementLoop => None,
            _ => Some("i64".to_owned()),
        });
        self.add(var, at(body.span), by, known, false);
        self.block(body);
    }

    fn received(&mut self, arm: &SelectArm) {
        let before = (arm.span.start.0, arm.channel.span().start.0);
        if let Some(found) = self.find(before, &arm.binding) {
            let known = self.checked(arm.span, &arm.binding);
            let name = &arm.binding;
            self.add_at(
                name,
                found,
                found,
                at(arm.body.span),
                BoundBy::Received,
                known,
            );
        }
        self.block(&arm.body);
    }

    fn handlers(&mut self, arms: &[AstHandlerArm]) {
        for arm in arms {
            for name in arm.params.iter().chain(&arm.resume_param) {
                let known = self.checked(name.span, &name.name);
                self.add(name, at(arm.body.span()), BoundBy::Handler, known, false);
            }
        }
    }

    fn expr(&mut self, e: &AstExpr) {
        match e {
            AstExpr::Block(block) | AstExpr::Mask { body: block, .. } => self.block(block),
            AstExpr::If {
                then_block,
                else_block,
                ..
            } => {
                self.block(then_block);
                if let Some(block) = else_block {
                    self.block(block);
                }
            }
            AstExpr::When { arms, .. } => {
                for arm in arms {
                    self.arm(arm);
                }
            }
            AstExpr::Lambda { params, body, .. } => {
                for p in params {
                    let known = annotation(&p.ty);
                    let annotated = known.is_some();
                    let known = known.or_else(|| self.checked(p.name.span, &p.name.name));
                    let scope = at(body.span());
                    self.add(&p.name, scope, BoundBy::Parameter, known, annotated);
                }
            }
            AstExpr::Handle { arms, .. } => self.handlers(arms),
            AstExpr::TryCatch {
                body,
                catch_param,
                catch_body,
                ..
            } => {
                let between = (body.span().end.0, catch_body.span().start.0);
                if let Some(found) = self.find(between, catch_param) {
                    let scope = at(catch_body.span());
                    self.add_at(catch_param, found, found, scope, BoundBy::Catch, None);
                }
            }
            _ => {}
        }
    }

    fn arm(&mut self, arm: &AstWhenArm) {
        let written = at(arm.pattern_span);
        // In `for (a, b) in xs { .. }` the names mean nothing in `xs`, which
        // stands between the pattern and the arm.
        let scope = (
            arm.span.start.0.max(written.1),
            arm.span.end.0.max(arm.body.span().end.0),
        );
        for name in crate::lower::patterns::names_in(&arm.pattern) {
            let known = self.checked(arm.pattern_span, name);
            // A name alone may be a variant.
            if known.is_none() && name.starts_with(char::is_uppercase) {
                continue;
            }
            if let Some(found) = self.find(written, name) {
                self.add_at(name, found, written, scope, BoundBy::Pattern, known);
            }
        }
    }

    fn add(
        &mut self,
        name: &Ident,
        scope: (u32, u32),
        by: BoundBy,
        ty: Option<String>,
        annotated: bool,
    ) {
        let found = at(name.span);
        self.add_at(&name.name, found, found, scope, by, ty);
        if let Some(last) = self.out.last_mut().filter(|n| n.at == found) {
            last.annotated = annotated;
        }
    }

    fn add_at(
        &mut self,
        name: &str,
        at: (u32, u32),
        written: (u32, u32),
        scope: (u32, u32),
        by: BoundBy,
        ty: Option<String>,
    ) {
        // The compiler's own names, and names that a macro wrote.
        let text = self.source.get(at.0 as usize..at.1 as usize);
        if name.starts_with("__") || name == "_" || text != Some(name) {
            return;
        }
        self.out.push(LocalName {
            name: name.to_owned(),
            at,
            written,
            scope,
            by,
            ty,
            annotated: false,
        });
    }

    fn checked(&self, at: Span, name: &str) -> Option<String> {
        let ty = self.types.get(&(at.start.0, name.to_owned()))?;
        Some(format_ir_type_for_lsp(ty))
    }

    /// Where the text between `from` and `to` binds `name`: not as the label
    /// of a field, `name: pattern`, nor as a variant, `Kind.name`.
    fn find(&self, (from, to): (u32, u32), name: &str) -> Option<(u32, u32)> {
        words(self.source, from, to, name).find(|&(start, end)| {
            let before = self.source[..start as usize].trim_end();
            let after = self.source[end as usize..].trim_start();
            !after.starts_with(':') && (!before.ends_with('.') || before.ends_with(".."))
        })
    }
}

fn at(span: Span) -> (u32, u32) {
    (span.start.0, span.end.0)
}

fn annotation(ty: &AstType) -> Option<String> {
    match ty {
        AstType::Named(name, _) if name == "Infer" => None,
        ty => Some(ast_type_str(ty)),
    }
}

/// Where the word `name` stands in `source`, from `from` to `to`.
fn words<'a>(
    source: &'a str,
    from: u32,
    to: u32,
    name: &'a str,
) -> impl Iterator<Item = (u32, u32)> + 'a {
    let in_word = |c: char| c.is_alphanumeric() || c == '_';
    let text = source.get(from as usize..to as usize).unwrap_or("");
    let whole = move |i: usize| {
        !name.is_empty()
            && !text[..i].ends_with(in_word)
            && !text[i + name.len()..].starts_with(in_word)
    };
    let found = text.match_indices(name).filter(move |(i, _)| whole(*i));
    found.map(move |(i, _)| (from + i as u32, from + (i + name.len()) as u32))
}

/// A place where a name is written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Mention {
    pub at: (u32, u32),
    /// `Point { x }`: the name of the field and of the value in one.
    pub shorthand: Option<Shorthand>,
}

/// Which of the two a rename changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Shorthand {
    /// `x` becomes `x: new`.
    Value,
    /// `x` becomes `new: x`.
    Field,
}

impl Mention {
    /// What is written here once `old` is called `new`.
    pub fn renamed(&self, old: &str, new: &str) -> String {
        match self.shorthand {
            None => new.to_owned(),
            Some(Shorthand::Value) => format!("{old}: {new}"),
            Some(Shorthand::Field) => format!("{new}: {old}"),
        }
    }
}

/// Whether `name` is written at `byte` as code, and not to name a field or an
/// argument.
pub(super) fn is_value(ast: &AstModule, source: &str, name: &str, byte: u32) -> bool {
    let labels = Labels::of(ast);
    let written = written(source, name);
    let mut here = written.iter().filter(|w| w.at.0 <= byte && byte <= w.at.1);
    here.any(|w| !labels.is_label(w))
}

/// Everywhere that `name`, written at `byte`, is written in the same meaning:
/// the uses of one local name, or all uses that are not of a local name.
/// Comments and text are not code, except for the values in `f".."`.
pub(super) fn mentions(
    ast: &AstModule,
    source: &str,
    names: &[LocalName],
    name: &str,
    byte: u32,
) -> Vec<Mention> {
    let labels = Labels::of(ast);
    let written = written(source, name);
    let on_cursor = |w: &&Written| w.at.0 <= byte && byte <= w.at.1;
    let meaning = |w: &Written| {
        if labels.is_label(w) {
            return None;
        }
        resolve(names, name, w.at.0).map(|n| n.at)
    };
    let Some(target) = written.iter().find(on_cursor).map(meaning) else {
        return Vec::new();
    };
    let mention = |w: &Written| {
        let local = meaning(w);
        let shorthand = labels.shorthand(w, name);
        let shorthand = match (target, shorthand) {
            (_, false) if local != target => return None,
            (_, false) => None,
            // The value has the meaning that was asked for, or the field.
            (Some(_), true) if local == target => Some(Shorthand::Value),
            (None, true) if local.is_some() => Some(Shorthand::Field),
            (None, true) => None,
            _ => return None,
        };
        Some(Mention {
            at: w.at,
            shorthand,
        })
    };
    written.iter().filter_map(mention).collect()
}

/// A name in the text, with the tokens around it.
struct Written {
    at: (u32, u32),
    before: Option<Token>,
    after: Option<Token>,
}

/// Where `name` is written in the code of `source`.
fn written(source: &str, name: &str) -> Vec<Written> {
    let tokens = crate::parser::lexer::Lexer::new(source).tokenize();
    let tokens = tokens.unwrap_or_default();
    let node = |i: usize| tokens.get(i).map(|t| t.node.clone());
    let mut out = Vec::new();
    for (i, token) in tokens.iter().enumerate() {
        let (from, to) = at(token.span);
        if matches!(token.node, Token::FStringLit(_)) {
            for (start, end) in interpolated(source, from, to) {
                out.extend(words(source, start, end, name).map(|at| {
                    let field = source[..at.0 as usize].ends_with('.');
                    Written {
                        at,
                        before: field.then_some(Token::Dot),
                        after: None,
                    }
                }));
            }
        } else if source.get(from as usize..to as usize) == Some(name) {
            out.push(Written {
                at: (from, to),
                before: i.checked_sub(1).and_then(node),
                after: node(i + 1),
            });
        }
    }
    out
}

/// The parts of the literal `f".."` from `from` to `to` that are code.
fn interpolated(source: &str, from: u32, to: u32) -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    let mut open = None;
    let mut escaped = false;
    for (i, c) in source[from as usize..to as usize].char_indices() {
        let here = from + i as u32;
        match c {
            _ if escaped => escaped = false,
            '\\' if open.is_none() => escaped = true,
            '{' if open.is_none() => open = Some(here + 1),
            '}' => out.extend(open.take().map(|start| (start, here))),
            _ => {}
        }
    }
    out
}

/// Where the names of fields are written that are not after a `.`.
#[derive(Default)]
struct Labels {
    /// In literals: `Point { x: 1 }`.
    literals: Vec<u32>,
    /// Patterns with records in them, and the fields that they name alone:
    /// `Point { x }`.
    patterns: Vec<((u32, u32), Vec<String>)>,
}

impl Labels {
    fn of(ast: &AstModule) -> Self {
        let mut labels = Self::default();
        let mut visit = |e: &AstExpr| labels.note(e);
        let methods = ast.impls.iter().flat_map(|i| &i.methods);
        for f in ast.functions.iter().chain(methods) {
            walk_block_exprs(&f.body, &mut visit);
        }
        for c in &ast.consts {
            crate::pass::lint::walk_expr_tree(&c.value, &mut visit);
        }
        labels
    }

    fn note(&mut self, e: &AstExpr) {
        match e {
            AstExpr::StructLit { field_spans, .. } => {
                self.literals.extend(field_spans.iter().map(|s| s.start.0));
            }
            AstExpr::When { arms, .. } => {
                for arm in arms {
                    let mut alone = Vec::new();
                    if records_in(&arm.pattern, &mut alone) {
                        self.patterns.push((at(arm.pattern_span), alone));
                    }
                }
            }
            _ => {}
        }
    }

    /// Whether `w` names a field, or an argument: `f(x = 1)`.
    fn is_label(&self, w: &Written) -> bool {
        let in_pattern = || {
            let within = |((from, to), _): &&((u32, u32), _)| *from <= w.at.0 && w.at.1 <= *to;
            self.patterns.iter().any(|p| within(&p))
        };
        match (&w.before, &w.after) {
            (Some(Token::Dot), _) => true,
            (Some(Token::LParen | Token::Comma), Some(Token::Eq)) => true,
            (_, Some(Token::Colon)) => self.literals.contains(&w.at.0) || in_pattern(),
            _ => false,
        }
    }

    /// Whether `w` names a field and a value in one.
    fn shorthand(&self, w: &Written, name: &str) -> bool {
        matches!(w.after, Some(Token::Comma | Token::RBrace))
            && self.patterns.iter().any(|((from, to), alone)| {
                *from <= w.at.0 && w.at.1 <= *to && alone.iter().any(|n| n == name)
            })
    }
}

/// Whether `pattern` has a record in it; adds the fields that are written as
/// a name alone, `Point { x }`.
fn records_in(pattern: &AstWhenPattern, alone: &mut Vec<String>) -> bool {
    use AstWhenPattern as P;
    match pattern {
        P::Struct { fields, .. } => {
            for (field, part) in fields {
                match part {
                    // `x: x @ _` is longer than the name.
                    P::Binding { name, span, .. }
                        if name == field && at(*span).1 - at(*span).0 == name.len() as u32 =>
                    {
                        alone.push(field.clone())
                    }
                    part => {
                        records_in(part, alone);
                    }
                }
            }
            true
        }
        P::Binding { pattern, .. } => records_in(pattern, alone),
        P::Tuple(parts) | P::Or(parts) | P::Slice { prefix: parts, .. } => {
            let mut any = false;
            for part in parts {
                any |= records_in(part, alone);
            }
            any
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use crate::lsp::LspState;

    const URI: &str = "file:///tmp/local_names.iris";

    /// Opens `marked` without its `^`, and gives the position of the `^`.
    fn open(marked: &str) -> (LspState, u32, u32) {
        let (before, after) = marked.split_once('^').expect("a `^` marks the cursor");
        let line = before.matches('\n').count() as u32;
        let character = before.rsplit('\n').next().unwrap_or("").len() as u32;
        let mut state = LspState::new();
        state.open_document(URI, &format!("{before}{after}"));
        (state, line, character)
    }

    /// The text after the name at `^` is renamed to `new`.
    fn renamed(marked: &str, new: &str) -> String {
        let (state, line, character) = open(marked);
        let mut lines: Vec<String> = marked.replace('^', "").lines().map(str::to_owned).collect();
        let mut edits = state.rename(URI, line, character, new);
        edits.sort_by_key(|e| std::cmp::Reverse((e.0, e.1)));
        for (line, from, _, to, text) in edits {
            lines[line as usize].replace_range(from as usize..to as usize, &text);
        }
        lines.join("\n")
    }

    fn hover(marked: &str) -> String {
        let (state, line, character) = open(marked);
        state.hover(URI, line, character).unwrap_or_default()
    }

    fn defined_at(marked: &str) -> Option<(u32, u32)> {
        let (state, line, character) = open(marked);
        let found = state.definition(URI, line, character)?;
        Some((found.1, found.2))
    }

    fn completed(marked: &str) -> Vec<(String, String)> {
        let (state, line, character) = open(marked);
        let items = state.completion_items(URI, line as usize, character as usize);
        let local = items.into_iter().filter(|i| i.kind == 6);
        local
            .map(|i| (i.label, i.detail.unwrap_or_default()))
            .collect()
    }

    fn hints(source: &str) -> Vec<String> {
        let mut state = LspState::new();
        state.open_document(URI, source);
        let hints = state.inlay_hints(URI);
        hints.into_iter().map(|h| h.label).collect()
    }

    #[test]
    fn a_rename_of_a_local_name_stays_in_its_scope() {
        let source = "// a comment on x
record P { x: i64 }
def f(x: i64) -> i64 { x }
def main() -> i64 {
    val ^x = 1
    println(\"x\")
    println(f\"x is {x}\")
    val p = P { x: x }
    if x == 1 {
        val x = p.x + x
        println(x)
    }
    val g = |x: i64| x + 1
    f(x = x) + g(x)
}";
        let expected = "// a comment on x
record P { x: i64 }
def f(x: i64) -> i64 { x }
def main() -> i64 {
    val n = 1
    println(\"x\")
    println(f\"x is {n}\")
    val p = P { x: n }
    if n == 1 {
        val x = p.x + n
        println(x)
    }
    val g = |x: i64| x + 1
    f(x = n) + g(n)
}";
        assert_eq!(renamed(source, "n"), expected);
    }

    #[test]
    fn a_rename_of_a_field_leaves_local_names() {
        let source = "record P { ^x: i64 }
def f(x: i64) -> P { P { x: x } }
def main() -> i64 { when f(1) { P { x } => x } }";
        let expected = "record P { y: i64 }
def f(x: i64) -> P { P { y: x } }
def main() -> i64 { when f(1) { P { y: x } => x } }";
        assert_eq!(renamed(source, "y"), expected);
        let source = source.replace('^', "").replace("=> x }", "=> ^x }");
        let expected = "record P { x: i64 }
def f(x: i64) -> P { P { x: x } }
def main() -> i64 { when f(1) { P { x: y } => y } }";
        assert_eq!(renamed(&source, "y"), expected);
    }

    #[test]
    fn a_rename_reaches_every_alternative_of_a_pattern() {
        let source = "choice C { One(i64), Two(i64) }
def f(c: C) -> i64 { when c { C.One(n) | C.Two(n) => ^n } }";
        let expected = "choice C { One(i64), Two(i64) }
def f(c: C) -> i64 { when c { C.One(m) | C.Two(m) => m } }";
        assert_eq!(renamed(source, "m"), expected);
    }

    #[test]
    fn a_rename_of_a_function_leaves_a_local_name() {
        let source = "def ^size() -> i64 { 3 }
def main() -> i64 { val n = size(); val size = 4; size + n }";
        let expected = "def width() -> i64 { 3 }
def main() -> i64 { val n = width(); val size = 4; size + n }";
        assert_eq!(renamed(source, "width"), expected);
    }

    #[test]
    fn a_name_leads_to_what_binds_it() {
        let two = "def f(x: i64) -> i64 { x }\ndef g(x: str) -> str { ^x }";
        assert_eq!(defined_at(two), Some((1, 6)));
        let parts = "def main() -> i64 { for (a, b) in [(1, 2)] { println(^b) }; 0 }";
        assert_eq!(defined_at(parts), Some((0, 28)));
        let list = "def f(a: list<(i64, i64)>) -> i64 { for (a, b) in ^a { println(a) }; 0 }";
        assert_eq!(defined_at(list), Some((0, 6)));
        let hidden = "def main() -> i64 { val x = 1; val x = ^x + 1; x }";
        assert_eq!(defined_at(hidden), Some((0, 24)));
    }

    #[test]
    fn hover_shows_the_checked_type() {
        let some =
            "def main() -> i64 { when some((1, \"a\")) { some(p) => len(^p.1), none => 0 } }";
        assert!(hover(some).contains("p: (i64, str)"), "{}", hover(some));
        let part = "def main() -> i64 { for (n, name) in [(1, \"a\")] { println(^name) }; 0 }";
        assert!(hover(part).contains("name: str"), "{}", hover(part));
        // A local name, not the built-in function.
        let hides = "def main() -> i64 { val len = 2.5; println(^len); 0 }";
        assert!(hover(hides).contains("val len: f64"), "{}", hover(hides));
    }

    #[test]
    fn completion_offers_the_names_that_can_be_used() {
        let source = "def f(other: i64) -> i64 { other }
def main() -> i64 {
    val pairs = [(1, \"a\")]
    for (n, name) in pairs {
        println(^)
    }
    val later = 2
    later
}";
        let offered = completed(source);
        let detail = |name: &str| {
            let found = offered.iter().find(|(label, _)| label == name);
            found.map(|(_, detail)| detail.as_str())
        };
        assert_eq!(detail("n"), Some("val: i64"));
        assert_eq!(detail("name"), Some("val: str"));
        assert_eq!(detail("pairs"), Some("val: [(i64, str); 1]"));
        assert_eq!(detail("other"), None);
        assert_eq!(detail("later"), None);
        assert!(offered.iter().all(|(label, _)| !label.starts_with("__")));
    }

    #[test]
    fn completion_after_a_type_offers_names() {
        for source in [
            "def main() -> i64 { val a = 1\n    val b: i64 = ^\n    b }",
            "def f(a: i64) -> i64 { ^ }",
        ] {
            let offered = completed(source);
            assert!(offered.iter().any(|(label, _)| label == "a"), "{source}");
        }
        let types = completed("def f(a: ^) -> i64 { 1 }");
        assert!(types.is_empty(), "{types:?}");
    }

    #[test]
    fn an_unused_name_of_a_loop_is_reported() {
        let mut state = LspState::new();
        let source = "def main() -> i64 { for (n, name) in [(1, 2)] { println(name) }; 0 }";
        let found = state.open_document(URI, source);
        let messages: Vec<_> = found.iter().map(|d| d.message.as_str()).collect();
        assert_eq!(messages, ["variable 'n' is never used"]);
    }

    #[test]
    fn hints_show_types_and_leave_out_what_is_not_known() {
        let source = "def two() -> (i64, str) { (1, \"a\") }
def main() -> i64 {
    val t = two()
    val s: str = t.1
    if t.0 == 1 { val inside = some(s); println(is_some(inside)) }
    val missing = not_there()
    0
}";
        assert_eq!(hints(source), [": (i64, str)", ": option<str>"]);
    }
}
